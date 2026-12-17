/* The MCR desk's Email tab (plan P7.10).
 *
 * One entry per mail (and per link added by hand), newest first. An entry
 * opens in place: the mail's text on the left, with every link tagged by
 * the file it became and coloured by how that file is doing, and the mail's
 * videos on the right. Pointing at a video lights up its link in the text;
 * clicking either pins the pair, shows the video's history and what can be
 * done about it.
 *
 * Everything shown here comes from email: subjects, names, the text itself.
 * Nothing is built from an HTML string; `el()` makes nodes and text goes in
 * as text (see app.js), so a mail whose body is markup shows as markup.
 *
 * The list refreshes every few seconds. Only what changed is redrawn, so a
 * mail being read does not jump, the pointer's highlight stays put, and a
 * half-typed link is never lost.
 */

import { api, el, render, fmtTime, fmtDuration, safeHref, icon } from '/static/app.js?v=8';
import { toast } from '/static/toast.js?v=23';
import {
  STAGE_TEXT, STAGE_ORDER, clock, timelineNode, limitNote, fileName, deliveredName,
  waitLine, stepTimeNode, stepIsLong, pager, retryJob, overrideJob, removeJob, restoreJob, cancelJob, redownloadJob, queueOffer, canRename,
  renameForm, renameOpen, autoDeliveredNode, finishButton, unfinishJob, archiveButton, canArchive, canFinish, sameVideoNode,
  ingestButton, uningestJob, canIngest,
} from '/static/desk.js?v=40';
import { visible, undoToast } from '/static/undo.js?v=24';
import {
  STATUS, jobInfo, tone, needsAttention, isPhoto, isDone, statusBadge, statusTag, legendNode, markNode,
  rowState, mostUrgent, rowClass, isCompactState, ROW_STATES,
} from '/static/status.js?v=23';
import { whyText } from '/static/worklist.js?v=22';
import { t, tn } from '/static/text.js?v=21';
import { navCard } from '/static/keys.js?v=21';
import { confirmDialog, formDialog } from '/static/dialog.js?v=23';

/* ------------------------------------------------------------------ *
 * State
 * ------------------------------------------------------------------ */

const list = { filter: 'all', q: '', page: 1, perPage: 20 };
let entries = [];
let windowDays = 30;
/** The newest arrival already shown: anything newer slides in as news. */
let newestShown = null;

/** entry id -> { card, head, inner, entry, sig } */
const cards = new Map();
/** Day key (`YYYY-MM-DD`) -> its header: today's heading or an earlier day's bar (P19.1). */
const dayNodes = new Map();
/** The day groups on screen, newest first: { key, at, day, cards, n, k }. */
let dayGroups = [];
/** How many entries the list has over all its pages (the pager's total). */
let listTotal = 0;

/** The open entry: { id, kind, key } */
let open = null;
/** Its full view, and lookups over it. */
let detail = null;
let index = null;
/** What is pinned: { job } | { url, chip } */
let selected = null;
/** Jobs whose «Άλλος σύνδεσμος» field is open. */
const overrideOpen = new Set();
/** The open mail shows the videos MCR removed (P18.12). */
let removedShown = false;
/** The open mail shows the videos MCR archived one by one (P18.17). */
let archivedShown = false;
/** Finished videos opened out of their one line, by job id, for the page's
 *  lifetime: a poll does not fold them again (P18.17). */
const expandedJobs = new Set();
/** Job id -> its timeline, fetched when it is selected. */
const timelines = new Map();
/** Job ids whose technical details are unfolded. */
const techOpen = new Set();

let hooks = {
  onCounts: () => {},
  refresh: () => {},
  groupName: (c) => c,
  onLoadError: (e) => { if (e.code !== 'UNAUTHENTICATED') toast(e.message, 'bad'); },
};

const reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)');
const smooth = () => (reducedMotion.matches ? 'auto' : 'smooth');

const entryId = (e) => `${e.kind}:${e.key}`;
const isActiveTab = () => {
  const section = document.getElementById('tab-email');
  return !!section && !section.hidden;
};

/* ------------------------------------------------------------------ *
 * Words
 * ------------------------------------------------------------------ */

/** Short stage names, for the one-line summary of a mail (`stage_short.<STAGE>`). */
const SHORT_STAGES = ['EXTRACT', 'DOWNLOAD', 'PROBE', 'TRANSCODE', 'REWRAP', 'VERIFY', 'DELIVER'];

function shortStatus(j) {
  if (j.status === 'RUNNING') {
    const stage = SHORT_STAGES.includes(j.stage) ? t(`stage_short.${j.stage}`) : STATUS.RUNNING.phrase;
    return `${stage} ${pct(j)}%`;
  }
  return jobInfo(j).phrase;
}

const pct = (j) => Math.max(0, Math.min(100, Math.round(Number(j.progress) || 0)));

/** The state in a word or two: the rail is narrow, and the file name
 *  beside it is what an operator reads first. */
function railBadge(j) {
  return statusBadge(j, 'short');
}

/** "3 βίντεο · 1 απέτυχε · 1B: μετατροπή 63% · 1 παραδόθηκε". Counted by
 *  tone, so a cancelled video is never counted as one still waiting. */
function summary(e) {
  if (e.state === 'failed') return [el('b', {}, t('mail.unread_failed')), t('mail.unread_failed.hint')];
  if (e.state === 'ignored') return [t('mail.ignored.by', { name: e.ignored_rule || '' })];
  const js = e.jobs || [];
  if (!js.length) {
    return [t(e.outcome === 'PHOTOS_ONLY' ? 'mail.photos_only' : 'mail.no_video')];
  }
  const c = { ok: 0, run: 0, wait: 0, warn: 0, bad: 0, approval: 0, off: 0, photo: 0, ingested: 0 };
  for (const j of js) c[tone(j)] += 1;
  const head = el('b', {}, tn('mail.videos', js.length));
  // «Έγινε ingest» (P18.28) is a delivered video: counted as done, and how many said apart.
  const ingest = c.ingested ? ` · ${t('mail.ingest.count', { ingested: c.ingested, total: js.length })}` : '';
  c.ok += c.ingested;
  // Closed by MCR (P18.17) counts as done, in its own words.
  if (c.ok === js.length) return [head, tn(js.some(isDone) ? 'mail.sum.all_settled' : 'mail.sum.all_done', js.length), ingest];
  const parts = [];
  if (c.bad) parts.push(tn('mail.sum.failed', c.bad));
  if (c.approval) parts.push(`${c.approval} ${STATUS.AWAITING_APPROVAL.phrase}`);
  if (c.warn) parts.push(tn('mail.sum.check', c.warn));
  if (c.run) {
    const r = js.find((j) => j.status === 'RUNNING');
    parts.push(c.run === 1 ? `${r.index_str}: ${shortStatus(r)}` : `${c.run} ${STATUS.RUNNING.phrase}`);
  }
  if (c.wait) parts.push(`${c.wait} ${STATUS.PENDING.phrase}`);
  if (c.off) parts.push(tn('mail.sum.cancelled', c.off));
  if (c.photo) parts.push(tn('mail.sum.photo', c.photo));
  if (c.ok) parts.push(tn('mail.sum.done', c.ok));
  return [head, ' · ', parts.join(' · '), ingest];
}

function dayLabel(at) {
  const d = at ? new Date(at) : null;
  if (!d || Number.isNaN(d.getTime())) return t('day.none');
  const today = new Date();
  const yesterday = new Date(today.getFullYear(), today.getMonth(), today.getDate() - 1);
  const same = (a, b) => a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
  const long = d.toLocaleDateString(t('locale'), { weekday: 'long', day: 'numeric', month: 'long' });
  if (same(d, today)) return t('day.today');
  if (same(d, yesterday)) return t('day.yesterday', { date: long });
  return long;
}

/** The day of `at` in this browser's zone, `YYYY-MM-DD` ('none' without a date). */
function dayKey(at) {
  const d = at instanceof Date ? at : (at ? new Date(at) : null);
  if (!d || Number.isNaN(d.getTime())) return 'none';
  const p = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`;
}

/** A job's link as a person reads it: without our own `#omni-item=K` (P18.29b). */
const shownUrl = (url) => String(url ?? '').replace(/#omni-item=\d{1,2}$/, '');

/** `portal.gr/kosmos/…`: enough of a link to recognise it. */
function shortUrl(url) {
  const s = shownUrl(url).replace(/^https?:\/\/(www\.)?/i, '');
  return s.length > 64 ? `${s.slice(0, 61)}…` : s;
}

/* ------------------------------------------------------------------ *
 * What this browser has opened (per-browser, best effort)
 * ------------------------------------------------------------------ */

const SEEN_KEY = 'omni.mcr.inbox.seen';

function loadSeen() {
  try {
    const v = JSON.parse(localStorage.getItem(SEEN_KEY) || 'null');
    if (v && typeof v.since === 'string' && Array.isArray(v.ids)) return { since: Date.parse(v.since) || Date.now(), ids: new Set(v.ids) };
  } catch { /* storage blocked: nothing is "new" */ }
  // First visit: what is already there is not news.
  const fresh = { since: Date.now(), ids: new Set() };
  saveSeen(fresh);
  return fresh;
}

function saveSeen(s) {
  try {
    localStorage.setItem(SEEN_KEY, JSON.stringify({ since: new Date(s.since).toISOString(), ids: [...s.ids].slice(-500) }));
  } catch { /* ignore */ }
}

const seen = loadSeen();

function isUnread(e) {
  // An ignored mail (P18.13) is never news.
  if (e.state === 'ignored') return false;
  // Nor is one MCR archived (P18.14).
  if (e.state === 'archived') return false;
  const at = Date.parse(e.at || '');
  return !Number.isNaN(at) && at > seen.since && !seen.ids.has(entryId(e));
}

function markSeen(id) {
  if (seen.ids.has(id)) return;
  seen.ids.add(id);
  saveSeen(seen);
}

function updateUnreadBadge() {
  const badge = document.getElementById('email-count');
  if (!badge) return;
  const n = entries.filter(isUnread).length;
  badge.hidden = n === 0;
  badge.textContent = String(n);
  badge.title = t('mail.unread_count');
}

/* ------------------------------------------------------------------ *
 * Which earlier days are open (P19.1): for this browser sitting
 * ------------------------------------------------------------------ */

const DAYS_KEY = 'omni.mcr.inbox.days';

function loadDays() {
  try {
    const v = JSON.parse(sessionStorage.getItem(DAYS_KEY) || '[]');
    if (Array.isArray(v)) return new Set(v.filter((k) => typeof k === 'string'));
  } catch { /* storage blocked: this page's memory only */ }
  return new Set();
}

function saveDays() {
  try {
    sessionStorage.setItem(DAYS_KEY, JSON.stringify([...openedDays].slice(-60)));
  } catch { /* ignore: the in-memory set still holds them */ }
}

/** Days the operator opened (remembered for the sitting). */
const openedDays = loadDays();
/** Days that were today at some render of this page load: one that turns
 *  «Χθες» at midnight stays open under the operator's hands. */
const wasToday = new Set();
/** Days folded by hand while a filter or a search shows every day open;
 *  forgotten when the filter or the search changes. */
const foldedNow = new Set();
let foldCtx = '';

/* ------------------------------------------------------------------ *
 * Loading
 * ------------------------------------------------------------------ */

export function initInbox(h) {
  hooks = { ...hooks, ...h };
  const search = document.getElementById('inbox-search');
  search.after(el('button', {
    class: 'btn', type: 'button', title: t('mail.clean.title'),
    onClick: (ev) => cleanList(ev.currentTarget),
  }, t('mail.clean.button')));
  let timer = null;
  search.addEventListener('input', () => {
    clearTimeout(timer);
    timer = setTimeout(() => {
      list.q = search.value.trim();
      list.page = 1;
      loadInbox();
    }, 300);
  });
  document.addEventListener('keydown', (ev) => {
    if (ev.key !== 'Escape' || !open || !isActiveTab()) return;
    if (ev.target.closest && ev.target.closest('input, textarea, select')) return;
    if (document.querySelector('.modal:not([hidden])')) return;
    const c = cards.get(open.id);
    close();
    if (c) c.head.focus();
  });
}

let running = null;
let again = false;
/** The entry the next load must show (`openMail`). */
let focus = null;

/** Refresh the list (and the open mail). One request at a time; a call
 *  made meanwhile runs once more after it, and waits for that. */
export function loadInbox() {
  if (running) {
    again = true;
    return running;
  }
  running = (async () => {
    try {
      do {
        again = false;
        await loadOnce();
      } while (again);
    } finally {
      running = null;
    }
  })();
  return running;
}

async function loadOnce() {
  let data;
  try {
    const params = new URLSearchParams({ filter: list.filter, page: String(list.page), per_page: String(list.perPage) });
    if (list.q) params.set('q', list.q);
    if (focus) params.set('focus', focus);
    data = await api(`/api/mails?${params}`);
  } catch (e) {
    hooks.onLoadError(e);
    return;
  }
  windowDays = data.window_days || windowDays;
  list.page = data.page || list.page;
  hooks.onCounts(data.job_counts);
  entries = data.entries || [];
  listTotal = data.total || 0;
  renderFilters(data.counts || {});
  renderList();
  pager('inbox-pager', list, data.total || 0, loadInbox);
  updateUnreadBadge();
  for (const e of entries) {
    const at = Date.parse(e.at || '');
    if (!Number.isNaN(at) && (newestShown === null || at > newestShown)) newestShown = at;
  }
  if (newestShown === null) newestShown = 0;
  if (open && detail) await refreshOpen();
}

/* ------------------------------------------------------------------ *
 * Filter chips
 * ------------------------------------------------------------------ */

// The pip's colour is a class (`pip run` …, status.css), not an inline style (P12.5).
// Each filter's name is `filter.<key>` in text.el.js.
const FILTERS = [
  ['all', null],
  ['active', 'run'],
  ['attention', 'warn'],
  ['done', 'ok'],
  ['empty', 'none'],
  ['archived', 'none'],
  ['ignored', 'none'],
];
let filtersSig = '';

function renderFilters(counts) {
  const sig = JSON.stringify([list.filter, counts]);
  if (sig === filtersSig) return;
  filtersSig = sig;
  render('inbox-filters', FILTERS.map(([key, color]) => el('button', {
    class: 'fchip',
    type: 'button',
    'aria-pressed': String(list.filter === key),
    onClick: () => {
      if (list.filter === key) return;
      list.filter = key;
      list.page = 1;
      loadInbox();
    },
  }, color ? el('span', { class: `pip ${color}`, 'aria-hidden': 'true' }) : null, t(`filter.${key}`),
  el('span', { class: 'n' }, String(counts[key] ?? 0)))));
}

/* ------------------------------------------------------------------ *
 * The list
 * ------------------------------------------------------------------ */

function renderList() {
  const host = document.getElementById('inbox-list');
  if (!entries.length && !open) {
    cards.clear();
    dayGroups = [];
    render(host, el('div', { class: 'card center' }, list.q || list.filter !== 'all'
      ? t('mail.list.no_match')
      : t('mail.list.empty', { n: windowDays })));
    return;
  }
  const today = dayKey(new Date());
  wasToday.add(today);
  // A fold made by hand under a filter or a search lasts as long as they do.
  // Their change (and the page's first load) is the operator's act: the only
  // render that may fold a showing day; the poll's renders never do.
  const ctx = `${list.filter}\n${list.q}`;
  const byOperator = ctx !== foldCtx;
  if (byOperator) {
    foldCtx = ctx;
    foldedNow.clear();
  }
  const wanted = [];
  const ids = new Set(entries.map(entryId));
  // The open mail stays where the operator is reading it, even if it no
  // longer matches the filter (it just finished, say).
  if (open && !ids.has(open.id) && cards.has(open.id)) {
    const c = cards.get(open.id);
    c.card.hidden = false;
    wanted.push(openHead(), c.card);
  }
  const groups = [];
  let group = null;
  for (const e of entries) {
    const id = entryId(e);
    const key = dayKey(e.at);
    if (!group || group.key !== key) {
      group = { key, at: e.at, day: null, cards: [], n: 0, k: 0 };
      groups.push(group);
    }
    let c = cards.get(id);
    if (!c) {
      c = createCard(id);
      cards.set(id, c);
      // News, not an older mail a filter or a page brought into view.
      const at = Date.parse(e.at || '');
      if (newestShown !== null && !Number.isNaN(at) && at > newestShown) {
        c.card.classList.add('arrived');
        // Once: a card moved later must not arrive again.
        setTimeout(() => c.card.classList.remove('arrived'), 2600);
      }
    }
    c.entry = e;
    paintHead(c);
    group.cards.push(c);
    group.n += 1;
    if (NEEDS_MCR.has(e.state)) group.k += 1;
  }
  const more = list.page * list.perPage < listTotal;
  groups.forEach((g, i) => {
    g.day = dayNode(g.key, g.key === today);
    paintDay(g, dayLabel(g.at), more && i === groups.length - 1);
    wanted.push(g.day.node, ...g.cards.map((c) => c.card));
  });
  for (const id of [...cards.keys()]) {
    if (!ids.has(id) && !(open && open.id === id)) cards.delete(id);
  }
  dayGroups = groups;
  applyFolds({ byOperator });
  reconcile(host, wanted);
}

/** A mail's `state` that still needs MCR: what a day's bar counts. */
const NEEDS_MCR = new Set(['attention', 'approval', 'failed']);

let openHeadNode = null;
/** «Ανοιχτό»: the heading over the open mail when it is not on this page. */
function openHead() {
  if (!openHeadNode) openHeadNode = el('div', { class: 'ib-day' }, t('day.open'));
  return openHeadNode;
}

/** The header of day `key`, kept across refreshes (focus on a bar survives
 *  them): today a heading that never folds, an earlier day a bar that does. */
function dayNode(key, isToday) {
  let d = dayNodes.get(key);
  if (d && d.today === isToday) return d;
  const label = el('span', { class: 'db-label' });
  const cont = el('span', { class: 'db-cont' });
  if (isToday) {
    const sum = el('span', { class: 'day-sum' });
    d = { today: true, label, sum, cont, node: el('div', { class: 'ib-day ib-day-head' }, label, el('span', { class: 'day-end' }, cont, sum)) };
  } else {
    const count = el('span', { class: 'badge db-count' });
    const attText = el('span');
    const att = el('span', { class: 'badge warn db-att' }, el('span', { class: 'mark', 'aria-hidden': 'true' }, '!'), attText);
    const act = el('span', { class: 'db-act' });
    const node = el('button', {
      class: 'ib-day day-bar', type: 'button', 'aria-expanded': 'false', 'data-day': key,
      onClick: () => flipDay(key),
    }, el('span', { class: 'db-chev', 'aria-hidden': 'true' }, '▸'), label, count, att, cont, act);
    // A stop for J/K between the mails around it; Enter and Space open it, as a button does.
    navCard(node);
    d = { today: false, label, count, att, attText, cont, act, node };
  }
  dayNodes.set(key, d);
  return d;
}

const setText = (node, text) => { if (node.textContent !== text) node.textContent = text; };

/** A day header's words: its label, how many mails, how many need MCR. */
function paintDay(g, label, lastOfMany) {
  const d = g.day;
  setText(d.label, label);
  d.cont.hidden = !lastOfMany;
  setText(d.cont, `· ${t('day.more_pages')}`);
  if (d.today) {
    setText(d.sum, g.k ? `${t('day.count', { n: g.n })} · ${tn('day.attention', g.k)}` : t('day.count', { n: g.n }));
    return;
  }
  setText(d.count, t('day.count', { n: g.n }));
  d.att.hidden = g.k === 0;
  setText(d.attText, tn('day.attention', g.k));
  const controls = g.cards.map((c) => c.card.id).join(' ');
  if (d.node.getAttribute('aria-controls') !== controls) d.node.setAttribute('aria-controls', controls);
}

/** Whether day `g` shows its mails. Today always; a day holding the open (or
 *  sought) mail always; a filter or a search opens every day unless folded
 *  by hand meanwhile; otherwise what the operator opened, or a day that was
 *  today during this page load. */
function dayShown(g) {
  if (g.day && g.day.today) return true;
  if (holdsOpenMail(g)) return true;
  if (foldedNow.has(g.key)) return false;
  if (list.filter !== 'all' || list.q) return true;
  return openedDays.has(g.key) || wasToday.has(g.key);
}

/** Day `g` holds the open mail, or the one `openMail` is loading. */
const holdsOpenMail = (g) => g.cards.some((c) => c.entry && ((open && open.id === entryId(c.entry)) || focus === entryId(c.entry)));
/** The keyboard focus is on one of day `g`'s rows. */
const holdsFocus = (g) => g.cards.some((c) => c.card.contains(document.activeElement));

/** Show or hide each day's mails, in place: no row is rebuilt.
 *
 *  The one guard: only the operator folds a day that is showing (a click on
 *  its bar, a page load, a filter or a search they changed). Any other call
 *  (the 5 s poll, a job event, closing a mail) leaves a showing day open and
 *  remembers it; under the operator's own change a day still holding the
 *  focus or the open mail stays open, remembered too. */
function applyFolds({ byOperator = false } = {}) {
  let remembered = false;
  for (const g of dayGroups) {
    let show = dayShown(g);
    const wasShown = !g.day.today && g.day.node.isConnected && g.day.node.getAttribute('aria-expanded') === 'true';
    const keep = wasShown && (byOperator ? (holdsFocus(g) || holdsOpenMail(g)) : !show);
    if (keep) {
      foldedNow.delete(g.key);
      openedDays.add(g.key);
      remembered = true;
      show = true;
    }
    for (const c of g.cards) if (c.card.hidden === show) c.card.hidden = !show;
    if (g.day.today) continue;
    const expanded = String(show);
    if (g.day.node.getAttribute('aria-expanded') !== expanded) g.day.node.setAttribute('aria-expanded', expanded);
    setText(g.day.act, t(show ? 'day.hide' : 'day.show'));
  }
  if (remembered) saveDays();
}

/** A click on a day's bar. Folding the day of the open mail closes the mail
 *  first; a fold under a filter or a search is not remembered. */
function flipDay(key) {
  const g = dayGroups.find((x) => x.key === key);
  if (!g) return;
  const filtered = list.filter !== 'all' || !!list.q;
  if (dayShown(g)) {
    if (open && g.cards.some((c) => c.card.dataset.id === open.id)) close({ keepDay: false });
    if (filtered) {
      foldedNow.add(key);
    } else {
      openedDays.delete(key);
      wasToday.delete(key);
    }
  } else if (filtered) {
    foldedNow.delete(key);
  } else {
    openedDays.add(key);
  }
  saveDays();
  applyFolds({ byOperator: true });
}

/** Put `wanted` in `host` in that order, moving only what is out of place:
 *  a node that is not moved keeps its focus, scroll and hover. */
function reconcile(host, wanted) {
  let cur = host.firstChild;
  for (const node of wanted) {
    if (node === cur) {
      cur = cur.nextSibling;
      continue;
    }
    host.insertBefore(node, cur);
  }
  while (cur) {
    const next = cur.nextSibling;
    cur.remove();
    cur = next;
  }
}

function createCard(id) {
  // The id lets a day's bar name the rows it folds (`aria-controls`).
  const card = el('article', { class: 'mail', 'data-id': id, id: `ib-${id.replace(/[^A-Za-z0-9_-]/g, '_')}` });
  const head = el('button', { class: 'mail-head', type: 'button', 'aria-expanded': 'false' });
  head.addEventListener('click', () => toggle(id));
  head.addEventListener('keydown', moveFocus);
  // J/K walk the mails too (keys.js); Enter on the head opens it, as a button does.
  navCard(head);
  const inner = el('div', { class: 'mail-x-inner' });
  // «Απόρριψη» / «Επαναφορά» (P18.14) beside the head, not in it: a button holds no button.
  const quick = el('div', { class: 'mail-quick' });
  card.append(el('div', { class: 'mail-top' }, head, quick), el('div', { class: 'mail-x' }, inner));
  return { card, head, quick, inner, entry: null, sig: '' };
}

function moveFocus(ev) {
  if (ev.key !== 'ArrowDown' && ev.key !== 'ArrowUp') return;
  ev.preventDefault();
  // A folded day's rows are skipped; its bar is a stop (P19.1).
  const heads = [...document.querySelectorAll('#inbox-list .mail-head, #inbox-list .day-bar')].filter((n) => n.offsetParent !== null);
  const i = heads.indexOf(ev.currentTarget);
  const next = heads[i + (ev.key === 'ArrowDown' ? 1 : -1)];
  if (next) next.focus();
}

function initials(e) {
  if (e.kind === 'manual') return '+';
  const name = (e.from_name || e.from_address || '?').replace(/[<>"]/g, ' ');
  const words = name.split(/[\s.@_-]+/).filter(Boolean);
  return words.slice(0, 2).map((w) => w[0]).join('').toUpperCase() || '?';
}

/** The state of a mail's row (P18.17): the most urgent of its videos'. A mail
 *  that could not be read is failed; an ignored one, or one with no video
 *  left, is grey; links still waiting past the limit wait for MCR. */
function entryRowState(e) {
  if (e.state === 'failed') return 'failed';
  if (e.state === 'ignored') return 'off';
  const states = (e.jobs || []).map(rowState);
  if ((e.state === 'attention' || e.state === 'approval') && !states.includes('failed')) states.push('mcr');
  return mostUrgent(states);
}

function paintHead(c) {
  const e = c.entry;
  if (!e) return;
  const id = entryId(e);
  const isOpen = !!open && open.id === id;
  const unread = isUnread(e);
  const row = entryRowState(e);
  // A finished mail is one line until it is opened (P18.17); toggled before the
  // signature check, so opening and closing it fold it without a rebuild.
  const compact = isCompactState(row) && !isOpen;
  c.card.dataset.state = e.state;
  for (const s of ROW_STATES) c.card.classList.toggle(rowClass(s), s === row);
  c.card.classList.toggle('compact', compact);
  c.card.classList.toggle('unread', unread);
  c.card.classList.toggle('ignored', e.state === 'ignored');
  c.card.classList.toggle('archived', e.state === 'archived');
  c.card.classList.toggle('open', isOpen);
  c.head.setAttribute('aria-expanded', String(isOpen));
  const sig = JSON.stringify([e.subject, e.from_name, e.from_address, e.journalist, e.how, e.group_code, e.urgent,
    e.state, e.outcome, e.preview, e.attachments, e.added_by_name, e.jobs, unread, e.at, e.ignored_rule,
    compact, e.mail_archived, e.archived_jobs, e.to_ingest, e.ingested]);
  if (sig === c.sig) return;
  c.sig = sig;
  c.quick.replaceChildren(...quickButtons(e));

  const who = e.kind === 'manual'
    ? t('mail.manual_by', { name: e.added_by_name || 'MCR' })
    : (e.from_name || e.from_address || t('mail.unknown_sender'));
  let journalist = null;
  if (e.kind === 'manual') {
    journalist = e.journalist && e.journalist !== 'MCR' ? el('span', { class: 'badge info' }, e.journalist) : null;
  } else if (e.state !== 'failed') {
    journalist = !e.journalist || e.journalist === 'MCR'
      ? el('span', { class: 'badge warn', title: t('mail.no_journalist.title') }, t('mail.no_journalist'))
      : el('span', { class: 'badge info', title: t('mail.journalist.title', { how: e.how || '' }) }, e.journalist);
  }
  c.head.replaceChildren(
    el('span', { class: `avatar ${e.kind === 'manual' ? 'manual' : ''}`.trim(), 'aria-hidden': 'true' }, initials(e)),
    el('span', { class: 'mail-main' },
      el('span', { class: 'mail-from' },
        el('span', { class: 'who', title: e.from_address || '' }, who),
        journalist,
        e.group_code ? el('span', { class: 'badge', title: hooks.groupName(e.group_code) }, e.group_code) : null,
        e.urgent ? el('span', { class: 'badge bad' }, t('mail.urgent')) : null,
        e.state === 'ignored' ? el('span', { class: 'badge', title: e.ignored_rule || '' }, t('mail.ignored.badge')) : null,
        e.state === 'archived' ? el('span', { class: 'badge' }, t('mail.archived.badge')) : null,
        e.attachments ? el('span', { class: 'clip', title: t('mail.attachments') }, icon('paperclip'), String(e.attachments)) : null,
        unread ? el('span', { class: 'new-pill' }, t('mail.new')) : null,
      ),
      el('span', { class: 'mail-subject' }, e.subject || t('mail.no_subject')),
      el('span', { class: 'mail-preview' }, e.preview || ''),
    ),
    compact ? compactStatus(e, row) : el('span', { class: 'mail-status' }, segbar(e), el('span', { class: 'mail-sum' }, summary(e))),
    el('span', { class: 'mail-time', title: fmtTime(e.at) }, clock(e.at)),
    icon('chevron-down', 'chev'),
  );
}

/** A one-line mail's status (P18.17): the mark and the count of its videos
 *  that are done («3/3»), or its summary when it has none. */
function compactStatus(e, row) {
  const js = e.jobs || [];
  if (!js.length) return el('span', { class: 'mail-status' }, el('span', { class: 'mail-sum' }, summary(e)));
  // A video marked «Έγινε ingest» (P18.28) is done too.
  const ingested = js.filter((j) => rowState(j) === 'ingested').length;
  const done = js.filter((j) => rowState(j) === 'done').length + ingested;
  const photos = js.filter((j) => tone(j) === 'photo').length;
  const off = js.length - done - photos;
  // Colour is never the only signal: the mark, the count and the words.
  const words = [];
  if (done === js.length) words.push(tn(js.some(isDone) ? 'mail.sum.all_settled' : 'mail.sum.all_done', js.length));
  if (ingested > 0) words.push(` · ${t('mail.ingest.count', { ingested, total: js.length })}`);
  if (off > 0) words.push(` · ${tn('mail.sum.cancelled', off)}`);
  if (photos > 0) words.push(` · ${tn('mail.sum.photo', photos)}`);
  const mark = row === 'done' ? 'ok' : row === 'ingested' ? 'ingested' : 'off';
  return el('span', { class: 'mail-status' },
    el('span', { class: 'mail-sum' }, markNode(mark), t('mail.done_count', { done, total: js.length }), ...words));
}

/** One segment per video: the mail's progress at a glance. */
function segbar(e) {
  const bar = el('span', { class: 'segbar', 'aria-hidden': 'true' });
  const js = e.jobs || [];
  if (!js.length) {
    bar.append(el('span', { class: e.state === 'failed' ? 'seg bad' : 'seg none' }));
    return bar;
  }
  for (const j of js) {
    const family = tone(j);
    const seg = el('span', { class: `seg ${family}`, title: `${j.index_str}: ${shortStatus(j)}` });
    if (family === 'run') {
      seg.style.setProperty('--p', `${pct(j)}%`);
      seg.append(el('i'));
    }
    bar.append(seg);
  }
  return bar;
}

/* ------------------------------------------------------------------ *
 * Opening and closing
 * ------------------------------------------------------------------ */

function toggle(id) {
  if (open && open.id === id) {
    close();
    return;
  }
  const c = cards.get(id);
  if (!c || !c.entry) return;
  if (open) close();
  open = { id, kind: c.entry.kind, key: c.entry.key };
  detail = null;
  index = null;
  selected = null;
  markSeen(id);
  c.sig = '';
  paintHead(c);
  updateUnreadBadge();
  render(c.inner, el('div', { class: 'md-loading' }, t('loading')));
  loadDetail(c, open);
}

async function loadDetail(c, want) {
  try {
    const d = await api(`/api/mails/view?${new URLSearchParams({ kind: want.kind, key: want.key })}`);
    if (!open || open.id !== want.id) return;
    setDetail(d);
    render(c.inner, detailNode(d));
    setTimeout(() => {
      if (open && open.id === want.id) c.card.scrollIntoView({ block: 'nearest', behavior: smooth() });
    }, 330);
  } catch (e) {
    if (open && open.id === want.id) render(c.inner, el('div', { class: 'md-loading note bad' }, e.message));
  }
}

/** Close the open mail. Its day stays open (remembered) when it was showing,
 *  unless the operator is folding that day (`keepDay: false`, P19.1). */
function close({ keepDay = true } = {}) {
  const c = open && cards.get(open.id);
  const day = c ? dayGroups.find((g) => g.cards.includes(c)) : null;
  const dayWasShown = !!day && !day.day.today && dayShown(day);
  open = null;
  // The day showed only for this mail: it stays, remembered, so the next poll does not fold it.
  if (keepDay && dayWasShown && !dayShown(day)) {
    openedDays.add(day.key);
    saveDays();
    applyFolds();
  }
  detail = null;
  index = null;
  selected = null;
  overrideOpen.clear();
  removedShown = false;
  archivedShown = false;
  if (!c) return;
  c.card.classList.remove('open');
  c.head.setAttribute('aria-expanded', 'false');
  // A finished mail folds back to its one line (P18.17).
  if (c.entry) paintHead(c);
  setTimeout(() => {
    if (!c.card.classList.contains('open')) c.inner.replaceChildren();
  }, 320);
  if (!entries.some((e) => entryId(e) === c.card.dataset.id)) renderList();
}

const openRoot = () => (open ? cards.get(open.id)?.inner : null);

/** After an action: refresh the desk (list, counts and the open mail). */
const afterAction = () => hooks.refresh();

/* ------------------------------------------------------------------ *
 * The open mail
 * ------------------------------------------------------------------ */

function setDetail(d) {
  // A video being removed (its «Αναίρεση» still showing) is already gone here.
  d.jobs = visible('email', d.jobs || []);
  detail = d;
  const push = (m, k, v) => { if (!m.has(k)) m.set(k, []); m.get(k).push(v); };
  const linkById = new Map(d.links.map((l) => [l.id, l]));
  const jobById = new Map(d.jobs.map((j) => [j.id, j]));
  const chipsOfJob = new Map();
  const jobsOfChip = new Map();
  for (const l of d.links) {
    jobsOfChip.set(l.id, l.jobs);
    for (const id of l.jobs) push(chipsOfJob, id, l.id);
  }
  for (const a of d.attachments) {
    jobsOfChip.set(a.id, a.jobs);
    for (const id of a.jobs) push(chipsOfJob, id, a.id);
  }
  index = { linkById, jobById, chipsOfJob, jobsOfChip };
}

function detailNode(d) {
  const root = el('div', { class: 'md' });
  root.append(metaNode(d));
  if (d.notes && d.notes.length) {
    root.append(el('div', { class: 'md-notes' }, d.notes.map((n) => el('div', { class: `note-line ${n.level === 'warn' ? 'warn' : ''}`.trim() },
      icon(n.level === 'warn' ? 'alert-triangle' : 'info'), el('span', {}, n.text)))));
  }
  if (d.kind !== 'manual') root.append(archiveNode(d));
  if (d.outcome === 'FAILED') {
    // An archived mail is read again only after «Επαναφορά» (the server refuses it).
    if (!d.archived_at) root.append(failedNode());
    return root;
  }
  if (d.ignored_rule) root.append(ignoredNode(d));
  const rail = el('div', { class: 'rail-sticky' });
  paintRail(rail);
  root.append(el('div', { class: 'reader' },
    el('div', { class: 'letter-pane' },
      el('div', { class: 'pane-title' }, el('span', {}, t(d.kind === 'manual' ? 'mail.pane.link' : 'mail.pane.text')), legend()),
      letterNode(d)),
    el('div', { class: 'rail' }, rail)));
  return root;
}

function metaNode(d) {
  const entry = open && cards.get(open.id)?.entry;
  const rows = [];
  const add = (label, ...value) => rows.push(el('dt', {}, label), el('dd', {}, ...value));
  if (d.kind === 'manual') {
    add(t('mail.meta.from'), el('b', {}, entry?.added_by_name || 'MCR'), t('mail.meta.via_form'));
    add(t('mail.meta.added'), fmtTime(d.received_at));
  } else {
    add(t('mail.meta.from'), el('b', {}, d.from_name || d.from_address || '—'), d.from_name && d.from_address ? ` <${d.from_address}>` : '',
      ignoreOffered(d) ? el('button', {
        class: 'btn remember-btn', type: 'button',
        onClick: () => ignoreNext(d),
      }, t('mail.ignore.button')) : null);
    if (d.to && d.to.length) add(t('mail.meta.to'), d.to.join(', '), d.cc && d.cc.length ? t('mail.meta.cc', { list: d.cc.join(', ') }) : '');
    add(t('mail.meta.received'), fmtTime(d.received_at || d.processed_at));
  }
  if (d.journalist && d.outcome !== 'FAILED') {
    const offer = rememberOffer(d);
    add(t('mail.meta.journalist'), el('b', {}, d.journalist === 'MCR' ? t('mail.meta.nobody') : d.journalist), d.how ? el('span', { class: 'how' }, `  ·  ${d.how}`) : '',
      offer ? el('button', {
        class: 'btn remember-btn', type: 'button', title: t('mail.remember.title', offer),
        onClick: (ev) => rememberSender(ev.currentTarget, offer),
      }, t('mail.remember.button')) : null);
  }
  if (d.group_code) add(t('mail.meta.group'), `${d.group_code} — ${hooks.groupName(d.group_code)}`);
  if (d.attachments && d.attachments.length) {
    add(t('mail.attachments'), d.attachments.map((a) => chipNode(a.id, `${a.name} · ${fmtSize(a.size)}`)));
  }
  return el('dl', { class: 'md-meta' }, rows);
}

/**
 * «Να το θυμάμαι για αυτή τη διεύθυνση» (P12.10): the sender of a mail
 * whose journalist MCR has set is not on the roster yet. Offered only when
 * the server says so (`sender_on_roster === false`; a server without the
 * field offers nothing), for a real mail with a sender address and a real
 * journalist (never MCR). Pure: what to offer, or null.
 */
export function rememberOffer(d) {
  if (!d || d.kind === 'manual' || d.outcome === 'FAILED') return null;
  if (d.sender_on_roster !== false) return null;
  if (!d.journalist || d.journalist === 'MCR' || !d.from_address) return null;
  return { surname: d.journalist, address: d.from_address };
}

/** Asks first (only the administrator can undo it), then remembers the address. */
async function rememberSender(button, offer) {
  if (!open) return;
  const key = open.key;
  if (!(await confirmDialog({
    title: t('mail.remember.ask', offer),
    body: t('mail.remember.body', offer),
    confirm: t('mail.remember.confirm'),
  }))) return;
  button.disabled = true;
  try {
    const r = await api('/api/mails/remember-sender', { method: 'POST', body: { key, surname: offer.surname } });
    const done = { address: r.address || offer.address, surname: r.surname || offer.surname };
    toast(t(r.already ? 'mail.remember.already' : 'mail.remember.done', done), 'ok');
    if (detail && open && open.key === key) detail.sender_on_roster = true;
    button.remove();
  } catch (e) {
    // 409 ADDRESS_TAKEN: the address is another journalist's; only the administrator changes that.
    toast(e.code === 'ADDRESS_TAKEN' ? t('mail.remember.taken', offer) : e.message, 'bad');
    button.disabled = false;
  }
}

function fmtSize(bytes) {
  const n = Number(bytes) || 0;
  if (n >= 1024 * 1024 * 1024) return `${(n / 1024 / 1024 / 1024).toFixed(1).replace('.', ',')} GB`;
  if (n >= 1024 * 1024) return `${Math.round(n / 1024 / 1024)} MB`;
  return `${Math.max(1, Math.round(n / 1024))} KB`;
}

function failedNode() {
  return el('div', { class: 'md-failed' },
    el('p', {}, t('mail.failed.text')),
    el('div', { class: 'row' },
      el('button', { class: 'btn btn-primary', type: 'button', onClick: (ev) => reprocess(ev.currentTarget) }, icon('refresh'), t('mail.reprocess')),
      el('span', { class: 'note' }, t('mail.reprocess.note'))));
}

async function reprocess(button, done = 'mail.reprocess.done') {
  if (!open) return;
  button.disabled = true;
  try {
    await api('/api/mails/reprocess', { method: 'POST', body: { key: open.key } });
    toast(t(done), 'ok');
  } catch (e) {
    toast(e.message, 'bad');
    button.disabled = false;
  }
}

/* ------------------------------------------------------------------ *
 * «Απόρριψη» of a whole mail (P18.14)
 * ------------------------------------------------------------------ */

/** The quick button of a list line (P18.17): none for a link added by hand
 *  (it is not a mail); «Επαναφορά» for a mail MCR archived (none when only its
 *  videos were archived: each has its own «Επαναφορά»); «Αρχειοθέτηση» for a
 *  finished mail, which stops nothing; otherwise «Απόρριψη». */
function quickButtons(e) {
  // «Έγινε ingest (n)» (P18.28) first, while a delivered video waits for it.
  const ingest = e.to_ingest > 0 ? [ingestMailButton(e)] : [];
  if (e.kind === 'manual') return ingest;
  if (e.state === 'archived') return [...ingest, ...(e.mail_archived ? mailButtons(e.kind, e.key, true) : [])];
  if (e.state === 'done') {
    return [...ingest, el('button', {
      class: 'btn', type: 'button', title: t('mail.archive_done.title'),
      onClick: (ev) => archiveDoneMail(ev.currentTarget, e.key),
    }, t('mail.archive_done.button'))];
  }
  return [...ingest, ...mailButtons(e.kind, e.key, false)];
}

/** «Έγινε ingest (n)» of a list line (P18.28). */
function ingestMailButton(e) {
  return el('button', {
    class: 'btn btn-primary', type: 'button', title: t('desk.ingest.title'),
    onClick: (ev) => ingestMail(ev.currentTarget, e),
  }, t('mail.ingest.button', { n: e.to_ingest }));
}

/** Every delivered video of the entry not yet marked: a mail through its own
 *  route (the server picks the videos), a link added by hand through its
 *  video's. One toast for what was done, one for what was refused, and
 *  «Αναίρεση» for each video that was marked. */
async function ingestMail(button, e) {
  button.disabled = true;
  let jobs = [];
  try {
    if (e.kind === 'manual') {
      for (const j of (e.jobs || []).filter((x) => x.status === 'COMPLETED' && !x.ingested_at)) {
        try {
          const r = await api(`/api/jobs/${j.id}/ingested`, { method: 'POST' });
          jobs.push(r.status === 'pending' ? { id: j.id, kind: 'pending', message: r.message } : { id: j.id, kind: r.kind });
        } catch (err) { jobs.push({ id: j.id, code: err.code, message: err.message }); }
      }
    } else {
      const r = await api('/api/mails/ingested', { method: 'POST', body: { key: e.key } });
      jobs = (r && r.jobs) || [];
    }
  } catch (err) {
    toast(err.message, 'bad');
    button.disabled = false;
    return;
  }
  afterAction();
  const moved = jobs.filter((j) => j.kind === 'moved').length;
  const missing = jobs.filter((j) => j.kind === 'missing').length;
  const refused = jobs.filter((j) => j.code || j.kind === 'pending');
  if (refused.length) toast(refused.map((j) => `#${j.id}: ${j.message}`).join(' · '), refused.some((j) => j.code) ? 'bad' : 'warn');
  const marked = jobs.filter((j) => j.kind === 'moved' || j.kind === 'missing').map((j) => j.id);
  if (!marked.length) return;
  const words = [moved ? tn('mail.ingest.done', moved) : '', missing ? tn('mail.ingest.missing', missing) : ''].filter(Boolean).join(' ');
  // «Αναίρεση»: as the press, how many went back, how many lost only the
  // mark, and each one that stayed (its file kept in Ingested, in words).
  undoToast(words, async () => {
    let back = 0;
    let cleared = 0;
    const stayed = [];
    for (const id of marked) {
      try {
        const r = await api(`/api/jobs/${id}/uningested`, { method: 'POST' });
        if (r && r.kind === 'moved_back') back += 1;
        else if (r && r.kind === 'left') cleared += 1;
        else stayed.push(`#${id}: ${(r && r.message) || t('desk.ingest.pending')}`);
      } catch (err) { stayed.push(`#${id}: ${err.message}`); }
    }
    const done = [back ? tn('mail.ingest.undone.back', back) : '', cleared ? tn('mail.ingest.undone.cleared', cleared) : ''].filter(Boolean).join(' ');
    if (done) toast(done, 'ok');
    if (stayed.length) toast(stayed.join(' · '), 'warn');
    afterAction();
  });
}

/** «Αρχειοθέτηση» of a finished mail: the «Καθαρισμός λίστας» of one mail,
 *  so the server archives it only while it is still finished. «Αναίρεση»
 *  lists it again. */
async function archiveDoneMail(button, key) {
  button.disabled = true;
  let r;
  try {
    r = await api('/api/mails/archive-finished', { method: 'POST', body: { keys: [key] } });
  } catch (e) {
    toast(e.message, 'bad');
    button.disabled = false;
    return;
  }
  afterAction();
  if (!(r?.keys || []).includes(key)) return;
  undoToast(t('mail.archive.done'), async () => {
    try {
      await api('/api/mails/unarchive-batch', { method: 'POST', body: { keys: [key] } });
      toast(t('mail.unarchive.done'), 'ok');
    } catch (e) { toast(e.message, 'bad'); }
    afterAction();
  });
}

/** The mail's «Απόρριψη», or «Επαναφορά» once archived. None for a link
 *  added by hand: it is not a mail. */
function mailButtons(kind, key, archived) {
  if (kind === 'manual') return [];
  return [archived
    ? el('button', {
      class: 'btn', type: 'button', title: t('mail.unarchive.title'),
      onClick: (ev) => unarchiveMail(ev.currentTarget, key),
    }, t('action.restore'))
    : el('button', {
      class: 'btn btn-danger', type: 'button', title: t('mail.archive.title'),
      onClick: (ev) => archiveMail(ev.currentTarget, key),
    }, t('mail.archive.button'))];
}

/** The open mail's line: archived or not, with the same button. */
function archiveNode(d) {
  const archived = !!d.archived_at;
  return el('div', { class: 'md-actions row' },
    ...mailButtons(d.kind, d.key, archived),
    el('span', { class: 'note' }, archived ? t('mail.archived.text') : t('mail.archive.title')));
}

/**
 * One click, no dialog: sent at once, so a running tool stops now. The
 * server says which videos it stopped and what each was doing; «Αναίρεση»
 * brings the mail back and runs again only the ones that waited or ran
 * (as removeJob in desk.js does for one video).
 */
async function archiveMail(button, key) {
  button.disabled = true;
  let r;
  try {
    r = await api('/api/mails/archive', { method: 'POST', body: { key } });
  } catch (e) {
    toast(e.message, 'bad');
    button.disabled = false;
    return;
  }
  afterAction();
  if (r?.already) return;
  // The server's status before the archive, never this page's (it may be a refresh old).
  const live = (r?.jobs || []).filter((j) => j.was === 'PENDING' || j.was === 'RUNNING');
  const removed = Number(r?.removed) || 0;
  let text = removed ? tn('mail.archive.done_jobs', removed) : t('mail.archive.done');
  if (r?.delivering) text += tn('mail.archive.delivering', r.delivering);
  undoToast(text, async () => {
    try {
      await unarchiveWhenStopped(key);
    } catch (e) {
      toast(e.message, 'bad');
      afterAction();
      return;
    }
    // Each video on its own: one that is still stopping does not keep the others back.
    let failed = null;
    for (const j of live) {
      try { await api(`/api/jobs/${j.id}/retry`, { method: 'POST' }); } catch (e) { failed = failed || e; }
    }
    if (failed) toast(failed.message, 'bad');
    else toast(t(live.length ? 'mail.archive.undone' : 'mail.unarchive.done'), 'ok');
    afterAction();
  });
}

/** The undo's unarchive. A video that ran a moment ago may still be stopping
 *  (the server answers STILL_STOPPING): ask again every second, for up to 10 s,
 *  then give up with the server's message. */
async function unarchiveWhenStopped(key) {
  const until = Date.now() + 10000;
  for (;;) {
    try {
      return await api('/api/mails/unarchive', { method: 'POST', body: { key } });
    } catch (e) {
      if (e.code !== 'STILL_STOPPING' || Date.now() + 1000 > until) throw e;
      await new Promise((resolve) => setTimeout(resolve, 1000));
    }
  }
}

/** «Επαναφορά» of an archived mail: listed again, its videos shown with the status they have. */
async function unarchiveMail(button, key) {
  button.disabled = true;
  try {
    await api('/api/mails/unarchive', { method: 'POST', body: { key } });
    toast(t('mail.unarchive.done'), 'ok');
  } catch (e) {
    toast(e.message, 'bad');
    button.disabled = false;
  }
  afterAction();
}

/**
 * «Καθαρισμός λίστας» (P18.15): every email whose videos have all ended goes
 * to «Αρχειοθετημένα»; nothing is stopped. The server counts first, MCR
 * confirms that count, and only those emails (still finished) are archived.
 * «Αναίρεση» lists exactly that batch again.
 */
async function cleanList(button) {
  button.disabled = true;
  try {
    const p = await api('/api/mails/archive-finished', { method: 'POST', body: { preview: true } });
    const keys = p?.keys || [];
    if (!keys.length) {
      toast(t('mail.clean.none'), 'ok');
      return;
    }
    if (!(await confirmDialog({
      title: t('mail.clean.button'),
      body: [tn('mail.clean.confirm', keys.length), p.kept_open ? tn('mail.clean.kept', p.kept_open) : null],
      confirm: t('mail.clean.button'),
    }))) return;
    const r = await api('/api/mails/archive-finished', { method: 'POST', body: { keys } });
    afterAction();
    const archived = r?.keys || [];
    if (!archived.length) return;
    undoToast(tn('mail.clean.done', archived.length), async () => {
      try {
        await api('/api/mails/unarchive-batch', { method: 'POST', body: { keys: archived } });
        toast(t('mail.clean.undone'), 'ok');
      } catch (e) {
        toast(e.message, 'bad');
      }
      afterAction();
    });
  } catch (e) {
    toast(e.message, 'bad');
  } finally {
    button.disabled = false;
  }
}

/* ------------------------------------------------------------------ *
 * Ignore rules (P18.13)
 * ------------------------------------------------------------------ */

/** A mail an ignore rule matched: which rule, and «Επεξεργασία κανονικά». */
function ignoredNode(d) {
  return el('div', { class: 'md-failed' },
    el('p', {}, t('mail.ignored.by', { name: d.ignored_rule.name || '' })),
    d.can_reprocess ? el('div', { class: 'row' },
      el('button', { class: 'btn btn-primary', type: 'button', onClick: (ev) => reprocess(ev.currentTarget, 'mail.ignored.reprocess.done') },
        icon('refresh'), t('mail.ignored.reprocess'))) : null);
}

/** «Αγνόηση και των επόμενων»: a real mail with a sender address, read. Pure. */
export function ignoreOffered(d) {
  return !!d && d.kind !== 'manual' && d.outcome !== 'FAILED' && String(d.from_address || '').includes('@');
}

/**
 * The dialog: the sender is the mail's own (the server takes it from the
 * stored mail, never from here); the subject phrase starts as the server's
 * proposal; a live count of the stored mails the rule matches.
 */
async function ignoreNext(d) {
  if (!open) return;
  const key = open.key;
  const address = String(d.from_address || '').trim().toLowerCase();
  const domain = address.slice(address.lastIndexOf('@') + 1);
  const whole = el('input', { type: 'checkbox', id: 'ign-domain' });
  const subject = el('input', { type: 'text', id: 'ign-subject', autocomplete: 'off', maxlength: '120' });
  const body = el('input', { type: 'text', id: 'ign-body', autocomplete: 'off', maxlength: '120' });
  const name = el('input', { type: 'text', id: 'ign-name', autocomplete: 'off', maxlength: '80' });
  const count = el('p', { class: 'note dlg-text', 'aria-live': 'polite' });
  const jobs = el('p', { class: 'note warn dlg-text' });
  const field = (id, label, input) => el('label', { for: id, class: 'stack' }, el('span', {}, label), input);
  const ask = (proposal) => ({
    key,
    whole_domain: whole.checked,
    subject_phrase: proposal ? null : subject.value,
    body_phrase: body.value,
    name: name.value,
  });

  let timer = null;
  let asked = 0;
  const preview = async (proposal = false) => {
    const mine = ++asked;
    try {
      const p = await api('/api/mails/ignore-rule/preview', { method: 'POST', body: ask(proposal) });
      if (mine !== asked) return;
      if (proposal && typeof p.proposed_subject === 'string') subject.value = p.proposed_subject;
      count.textContent = tn('mail.ignore.preview', p.matched, { days: p.days });
      jobs.textContent = p.with_jobs > 0 ? tn('mail.ignore.preview_jobs', p.with_jobs) : '';
    } catch (e) {
      if (mine !== asked) return;
      count.textContent = e.message;
      jobs.textContent = '';
    }
  };
  const later = () => {
    clearTimeout(timer);
    timer = setTimeout(() => preview(false), 300);
  };
  for (const input of [whole, subject, body]) input.addEventListener(input === whole ? 'change' : 'input', later);
  preview(true);

  let saved = null;
  const done = await formDialog({
    title: t('mail.ignore.title'),
    confirm: t('mail.ignore.save'),
    content: [
      field('ign-sender', t('mail.ignore.sender'), el('input', { type: 'text', id: 'ign-sender', value: address, readonly: true })),
      el('label', { for: 'ign-domain', class: 'row' }, whole, el('span', {}, t('mail.ignore.domain', { domain }))),
      field('ign-subject', t('mail.ignore.subject'), subject),
      field('ign-body', t('mail.ignore.body'), body),
      field('ign-name', t('mail.ignore.name'), name),
      count, jobs,
      el('p', { class: 'note dlg-text' }, t('mail.ignore.note')),
    ],
    onConfirm: async () => {
      try {
        const r = await api('/api/mails/ignore-rule', { method: 'POST', body: ask(false) });
        saved = r.rule;
        return '';
      } catch (e) {
        return e.message;
      }
    },
  });
  clearTimeout(timer);
  asked += 1;
  if (done && saved) toast(t('mail.ignore.done', { name: saved.name || '' }), 'ok');
}

function legend() {
  return legendNode();
}

/* The text, block by block: what the parser read; a forward's headers,
 * dimmed; quoted history and the signature, folded. */
function letterNode(d) {
  const box = el('div', { class: 'letter' });
  if (!d.text) {
    box.append(el('p', { class: 'note' },
      t('mail.text_gone', { n: windowDays })));
    return box;
  }
  for (const block of d.text) {
    const body = el('div', { class: 'blk' });
    block.lines.forEach((line, i) => {
      if (i) body.append('\n');
      for (const seg of line) body.append(seg.l ? chipNode(seg.l, seg.t) : seg.t);
    });
    if (block.role === 'read') {
      box.append(body);
    } else if (block.role === 'forwarded') {
      body.classList.add('fwd');
      body.title = t('mail.forwarded');
      box.append(body);
    } else {
      box.append(folded(t(block.role === 'signature' ? 'mail.signature' : 'mail.older'), body));
    }
  }
  return box;
}

function folded(label, body) {
  body.hidden = true;
  const text = el('span', {}, t('mail.fold.show', { label }));
  const button = el('button', { type: 'button', class: 'fold', 'aria-expanded': 'false' }, icon('eye'), text);
  const wrap = el('div', { class: 'skipped', 'data-label': label }, button, body);
  button.addEventListener('click', () => setFold(wrap, body.hidden));
  return wrap;
}

function setFold(wrap, show) {
  const button = wrap.querySelector('.fold');
  const body = wrap.querySelector('.blk');
  body.hidden = !show;
  button.setAttribute('aria-expanded', String(show));
  button.lastChild.textContent = t(show ? 'mail.fold.hide' : 'mail.fold.show', { label: wrap.dataset.label });
}

/* A link (or an attachment) in the text, tagged with the files it became. */
function chipNode(id, text) {
  // A real button (P12.8): Enter and Space work as they do on any button.
  const chip = el('button', { class: 'lnk', type: 'button', 'data-chip': id });
  chip.dataset.text = text;
  paintChip(chip);
  chip.addEventListener('mouseenter', () => hover({ chip: id }, true));
  chip.addEventListener('mouseleave', () => hover({ chip: id }, false));
  chip.addEventListener('focus', () => hover({ chip: id }, true));
  chip.addEventListener('blur', () => hover({ chip: id }, false));
  chip.addEventListener('click', () => pickChip(id));
  return chip;
}

function paintChip(chip) {
  if (!index) return;
  const id = chip.dataset.chip;
  const jobs = (index.jobsOfChip.get(id) || []).map((x) => index.jobById.get(x)).filter(Boolean);
  const link = index.linkById.get(id);
  chip.classList.toggle('skip', jobs.length === 0);
  chip.classList.toggle('hl', pinnedChips().includes(id));
  chip.title = jobs.length
    ? jobs.map((j) => `${j.index_str}: ${shortStatus(j)}`).join(' · ')
    : (link && link.skip ? link.skip.reason : t('mail.link.not_downloaded'));
  const tags = jobs.length
    ? jobs.map((j) => statusTag(j, j.index_str))
    : [el('span', { class: 'tag' }, '—')];
  chip.replaceChildren(...tags, chip.dataset.text);
}

/* ------------------------------------------------------------------ *
 * The videos beside the text
 * ------------------------------------------------------------------ */

function paintRail(rail) {
  const d = detail;
  const shown = d.jobs.filter((j) => !j.removed_at);
  const removed = d.jobs.filter((j) => j.removed_at && j.removed_kind !== 'archive');
  const archived = d.jobs.filter((j) => j.removed_at && j.removed_kind === 'archive');
  const nodes = [el('div', { class: 'pane-title' }, el('span', {},
    t(d.kind === 'manual' ? 'mail.rail.link' : 'mail.rail.mail', { n: shown.length })))];
  if (!shown.length) nodes.push(el('p', { class: 'empty-mail' }, t('mail.rail.none')));
  for (const j of shown) {
    nodes.push(jobCard(j));
    for (const o of d.offers.filter((x) => x.job_id === j.id)) nodes.push(offerCard(j, o));
  }
  // Videos MCR removed (P18.12) or archived (P18.17): one line each, and greyed cards when it is open.
  const hiddenGroup = (jobs, isOpen, setOpen, hide, show) => {
    if (!jobs.length) return;
    nodes.push(el('button', {
      class: 'btn rail-sep', type: 'button', 'aria-expanded': String(isOpen),
      onClick: () => {
        setOpen(!isOpen);
        paintRail(rail);
      },
    }, isOpen ? t(hide) : t(show, { n: jobs.length })));
    if (isOpen) for (const j of jobs) nodes.push(jobCard(j));
  };
  hiddenGroup(removed, removedShown, (v) => { removedShown = v; }, 'mail.removed.hide', 'mail.removed.show');
  hiddenGroup(archived, archivedShown, (v) => { archivedShown = v; }, 'mail.archived_jobs.hide', 'mail.archived_jobs.show');
  const skipped = [];
  const urls = new Set();
  for (const l of d.links) {
    if (l.jobs.length || !l.skip || l.role === 'signature' || urls.has(l.url)) continue;
    urls.add(l.url);
    skipped.push(l);
  }
  if (skipped.length) {
    nodes.push(el('div', { class: 'rail-sep' }, t('mail.rail.skipped', { n: skipped.length })));
    for (const l of skipped) nodes.push(skipCard(l));
  }
  rail.replaceChildren(...nodes);
  rail.dataset.shape = railShape();
}

/** What, if it changes, means the rail is rebuilt rather than patched. */
function railShape() {
  return JSON.stringify([
    detail.jobs.map((j) => [j.id, j.place, !!j.removed_at, j.removed_kind]),
    removedShown,
    archivedShown,
    detail.offers.map((o) => o.url),
    detail.links.filter((l) => !l.jobs.length && l.skip).map((l) => l.url),
    detail.next_index,
  ]);
}

/* A video's card beside the text. Not a button itself (it holds buttons,
 * P12.8): its name is the button that selects it; a click anywhere else on
 * the card does the same, for the mouse. */
function jobCard(j) {
  const card = el('div', { class: 'jcard', 'data-job': String(j.id) });
  const id = j.id;
  card.addEventListener('mouseenter', () => hover({ job: id }, true));
  card.addEventListener('mouseleave', () => hover({ job: id }, false));
  card.addEventListener('click', (ev) => {
    if (ev.target.closest('button, input, a, summary, details')) return;
    // A one-line card opens out and stays open across polls (P18.17).
    if (card.classList.contains('compact')) expandedJobs.add(id);
    select({ job: id }, 'rail');
  });
  paintJob(card, j, true);
  return card;
}

const jobSig = (j) => JSON.stringify([j.status, j.stage, pct(j), j.speed, j.eta, j.error_code, j.hint, j.file_path,
  j.completed_at, j.slug, j.index_str, j.attempts, j.url, j.place, j.max_videos, waitLine(j), j.status === 'RUNNING' && stepIsLong(j), j.repair,
  j.removed_at, j.done_at, j.done_by, j.removed_kind, j.same_video_as, j.late, j.ingested_at, j.ingested_by]);

function paintJob(card, j, force) {
  const sel = !!selected && selected.job === j.id;
  const state = rowState(j);
  const auto = autoDeliveredNode(j, afterAction);
  // A finished video is one line (P18.17) until it is opened, selected or has
  // something to decide (a pending «Λάθος βίντεο», an open field).
  const compact = isCompactState(state) && !sel && !auto && !expandedJobs.has(j.id)
    && !overrideOpen.has(j.id) && !renameOpen.has(j.id);
  const sig = `${jobSig(j)}|${sel}|${compact}|${overrideOpen.has(j.id)}|${renameOpen.has(j.id)}|${sel ? (timelines.get(j.id) || []).length : ''}`;
  if (!force && card.dataset.sig === sig) return;
  // Never rebuild a card under a field being typed in.
  if (!force && card.contains(document.activeElement) && document.activeElement.tagName === 'INPUT') return;
  card.dataset.sig = sig;
  card.classList.toggle('child', !!j.place.parent);
  card.classList.toggle('sel', sel);
  card.classList.toggle('off', !!j.removed_at);
  card.classList.toggle('compact', compact);
  for (const s of ROW_STATES) card.classList.toggle(rowClass(s), s === state);
  const hadFocus = !!card.querySelector('.jc-name') && card.querySelector('.jc-name') === document.activeElement;

  const done = j.status === 'COMPLETED' || j.status === 'COMPLETED_MANUAL';
  const name = done ? deliveredName(j) : fileName(j);
  let badge = railBadge(j);
  if (j.removed_at) badge = el('span', { class: 'badge' }, t(j.removed_kind === 'archive' ? 'mail.archived.badge' : 'mail.removed.tag'));
  const top = el('div', { class: 'jc-top' },
    statusTag(j, j.index_str),
    // The card's own button (P12.8): selects it, with its history and the link in the text;
    // on a one-line card it opens it out (P18.17).
    el('button', {
      class: 'jc-name', type: 'button', title: name, 'aria-pressed': String(sel), 'aria-expanded': String(!compact),
      onClick: () => {
        if (compact) expandedJobs.add(j.id);
        else if (sel) expandedJobs.delete(j.id);
        select({ job: j.id }, 'rail');
      },
    }, name),
    sameVideoNode(j),
    compact ? el('span', { class: 'jc-when' }, clock(j.done_at || j.completed_at || j.delivered_at)) : null,
    badge);
  if (compact) {
    // One line, its actions still on it (small; a touch screen has no hover).
    const more = moreNode(j, false, true);
    card.replaceChildren(top, ...(more ? [more] : []));
    if (hadFocus) card.querySelector('.jc-name')?.focus({ preventScroll: true });
    return;
  }
  const parts = [top, subLine(j)];
  if (j.done_at) parts.push(el('div', { class: 'jc-found' }, t('mail.job.done_by', { who: j.done_by || 'MCR', at: clock(j.done_at) })));
  if (j.ingested_at) parts.push(el('div', { class: 'jc-found' }, t('mail.job.ingested_by', { who: j.ingested_by || 'MCR', at: clock(j.ingested_at) })));
  if (j.status === 'RUNNING') {
    parts.push(el('div', { class: 'progress jc-progress' }, el('span', { style: `width:${Math.max(2, pct(j))}%` })));
  }
  const origin = originLine(j);
  if (origin) parts.push(origin);
  const limit = limitNote(j);
  if (limit) parts.push(el('div', { class: 'jc-found' }, limit));
  if (auto) parts.push(auto);
  const more = moreNode(j, sel, false);
  if (more) parts.push(more);
  card.replaceChildren(...parts);
  if (hadFocus) card.querySelector('.jc-name')?.focus({ preventScroll: true });
}

function subLine(j) {
  let left = [];
  let right = '';
  switch (j.status) {
    case 'RUNNING': {
      const step = STAGE_ORDER.indexOf(j.stage);
      left = [step >= 0 ? t('mail.job.step', { n: step + 1, of: STAGE_ORDER.length }) : '', el('span', { class: 'st' }, STAGE_TEXT[j.stage] || STATUS.RUNNING.label)];
      if (j.stage === 'DOWNLOAD' && j.speed && !/^0(\.0+)? /.test(j.speed)) left.push(` · ${j.speed}`);
      left.push(stepTimeNode(j));
      right = j.stage === 'DOWNLOAD' && j.eta && j.eta !== '--:--' ? `${pct(j)}% · ${j.eta}` : `${pct(j)}%`;
      break;
    }
    case 'PENDING':
      left = [waitLine(j)];
      if (j.attempts >= 1 && j.not_before) left.push(t('mail.job.attempts', { n: j.attempts, of: j.max_attempts }));
      break;
    case 'COMPLETED':
    case 'COMPLETED_MANUAL':
      left = [t('mail.job.delivered', { at: fmtTime(j.completed_at || j.delivered_at) })];
      right = fmtDuration(j.duration_secs);
      break;
    case 'MANUAL_DOWNLOAD':
      left = [el('span', { class: 'st' }, t('mail.job.manual'))];
      break;
    case 'CANCELLED':
      left = [jobInfo(j).label];
      break;
    case 'AWAITING_APPROVAL':
      // To the review tab, with this video's card in view (mcr.js listens).
      left = [el('button', {
        class: 'badge approval', type: 'button', title: t('mail.job.to_review'),
        onClick: (ev) => {
          ev.stopPropagation();
          window.dispatchEvent(new CustomEvent('desk:approval', { detail: { id: j.id } }));
        },
      }, markNode('approval'), STATUS.AWAITING_APPROVAL.label)];
      break;
    default:
      left = [el('span', { class: 'st' }, t('mail.job.not_auto'))];
  }
  return el('div', { class: 'jc-sub' }, el('span', {}, left), el('span', {}, right));
}

/** Where the video came from, when that is not just «its link». */
function originLine(j) {
  if (j.place.parent) {
    return el('div', { class: 'jc-found', title: shownUrl(j.url) }, t('mail.origin.in_article', { url: shortUrl(j.url) }));
  }
  if (j.place.shared) {
    return el('div', { class: 'jc-found' }, t('mail.origin.shared', { id: j.id }));
  }
  if (String(j.url).startsWith('attachment://')) return el('div', { class: 'jc-found' }, t('mail.origin.attachment'));
  const link = j.place.link ? index.linkById.get(j.place.link) : null;
  if (!j.place.link) return el('div', { class: 'jc-found' }, t('mail.origin.not_in_text'));
  if (link && link.url !== j.url) {
    return el('div', { class: 'jc-found', title: shownUrl(j.url) }, t('mail.origin.mcr_link', { url: shortUrl(j.url) }));
  }
  return null;
}

function moreNode(j, sel, compact) {
  const box = el('div', { class: compact ? 'jc-more jc-compact' : 'jc-more' });
  // «Ολοκληρώθηκε» and «Αρχειοθέτηση» (P18.17), beside «Αφαίρεση».
  const finish = (cls = 'btn') => (canFinish(j) ? finishButton(j, afterAction, cls) : null);
  const archive = () => (canArchive(j) ? archiveButton(j, afterAction) : null);
  const remove = (cls = 'btn btn-danger') => el('button', { class: cls, type: 'button', onClick: () => removeJob(j, afterAction) }, t('action.remove'));
  const href = safeHref(j.url);
  const openLink = href ? el('a', { class: 'btn', href, target: '_blank', rel: 'noopener noreferrer', title: shownUrl(j.url) }, icon('external-link'), t('mail.open')) : null;
  // «Άλλος σύνδεσμος»: the button that opens the card's own field, and the field.
  const otherLinkButton = () => el('button', {
    class: 'btn btn-warn',
    type: 'button',
    'aria-expanded': String(overrideOpen.has(j.id)),
    onClick: () => {
      if (overrideOpen.has(j.id)) overrideOpen.delete(j.id); else overrideOpen.add(j.id);
      repaintJob(j.id, true);
      if (overrideOpen.has(j.id)) openRoot()?.querySelector(`.jcard[data-job="${j.id}"] input`)?.focus();
    },
  }, t('mail.other_link'));
  const otherLinkForm = () => {
    if (!overrideOpen.has(j.id)) return;
    const input = el('input', { type: 'url', class: 'mono', placeholder: t('mail.other_link.placeholder'), 'aria-label': t('mail.other_link.label') });
    const submit = async () => {
      if (await overrideJob(j, input.value, afterAction)) overrideOpen.delete(j.id);
    };
    input.addEventListener('keydown', (ev) => { if (ev.key === 'Enter') submit(); });
    box.append(el('div', { class: 'jc-override' }, el('div', { class: 'grow' }, input),
      el('button', { class: 'btn btn-warn', type: 'button', onClick: submit }, t('mail.other_link.use'))));
  };
  if (j.removed_at) {
    // Removed or archived by MCR (P18.12, P18.17): only «Επαναφορά»; nothing runs from here.
    box.append(el('div', { class: 'jc-actions' },
      openLink,
      el('button', { class: 'btn', type: 'button', onClick: () => restoreJob(j, afterAction) }, t('action.restore'))));
  } else if (j.done_at) {
    // Closed by MCR (P18.17): «Αναίρεση» takes the mark back; the job stays stopped.
    box.append(el('div', { class: 'jc-actions' },
      openLink,
      el('button', { class: 'btn', type: 'button', onClick: () => unfinishJob(j, afterAction) }, t('action.undo_done')),
      archive(),
      remove()));
  } else if (isPhoto(j)) {
    // P15.12a: a photo link (P15.5). Not something to look at (never in
    // needsAttention), but the hint asks the journalist for the video's link,
    // so the card takes it: «Άλλος σύνδεσμος», as on a review card.
    box.append(el('div', { class: 'jc-actions' },
      el('button', { class: 'btn btn-primary', type: 'button', onClick: () => retryJob(j, afterAction) }, t('action.retry')),
      otherLinkButton(),
      openLink,
      finish(),
      archive(),
      remove()));
    otherLinkForm();
  } else if (needsAttention(j)) {
    const locker = j.status === 'MANUAL_DOWNLOAD';
    box.append(el('div', { class: `jc-hint ${j.status === 'FAILED' ? 'bad' : ''}`.trim() },
      // The same sentence as the review tab's card: by state as well as code (P12.2).
      el('strong', {}, whyText(j)),
      j.error_code ? el('span', { class: 'note mono' }, t('card.code', { code: j.error_code })) : null));
    // Every action is on the card without selecting it first (P12.4).
    box.append(el('div', { class: 'jc-actions' },
      locker ? null : el('button', { class: 'btn btn-primary', type: 'button', onClick: () => retryJob(j, afterAction) }, t('action.retry')),
      locker ? null : otherLinkButton(),
      finish(locker ? 'btn btn-primary' : 'btn'),
      openLink,
      canRename(j) ? renameButton(j) : null,
      archive(),
      remove()));
    if (renameOpen.has(j.id)) box.append(renameForm(j, afterAction, () => repaintJob(j.id, true)));
    otherLinkForm();
  } else if (j.status !== 'AWAITING_APPROVAL') {
    // A held video's actions are on its approval card (the chip above leads there).
    const done = j.status === 'COMPLETED' || j.status === 'COMPLETED_MANUAL';
    const live = j.status === 'PENDING' || j.status === 'RUNNING';
    box.append(el('div', { class: 'jc-actions' },
      openLink,
      canRename(j) ? renameButton(j) : null,
      j.status === 'CANCELLED' ? el('button', { class: 'btn btn-primary', type: 'button', onClick: () => retryJob(j, afterAction) }, t('action.retry')) : null,
      done
        // «Έγινε ingest» first on a delivered video (P18.28); «Αναίρεση» once it is marked.
        ? [canIngest(j) ? ingestButton(j, afterAction, compact ? 'btn' : 'btn btn-primary') : null,
          j.ingested_at ? el('button', { class: 'btn', type: 'button', onClick: () => uningestJob(j, afterAction) }, t('action.undo_ingest')) : null,
          el('button', { class: 'btn', type: 'button', onClick: () => redownloadJob(j, afterAction) }, t('desk.redownload.button')), archive()]
        : live
          // A running video can be removed too (P18.12): it stops at once, as on «Ακύρωση».
          ? [el('button', { class: 'btn btn-danger', type: 'button', onClick: () => cancelJob(j, afterAction) }, t('action.cancel')),
            finish(), remove('btn')]
          : [finish(), archive(), remove()]));
    if (renameOpen.has(j.id)) box.append(renameForm(j, afterAction, () => repaintJob(j.id, true)));
  }
  if (sel) box.append(historyNode(j.id));
  return box.childNodes.length ? box : null;
}

/** «Μετονομασία…»: opens the card's own field (P12.4), focused. */
function renameButton(j) {
  return el('button', {
    class: 'btn',
    type: 'button',
    'aria-expanded': String(renameOpen.has(j.id)),
    onClick: () => {
      if (renameOpen.has(j.id)) renameOpen.delete(j.id); else renameOpen.add(j.id);
      repaintJob(j.id, true);
      if (renameOpen.has(j.id)) document.getElementById(`rename-${j.id}`)?.focus();
    },
  }, t('action.rename'));
}

function offerCard(j, o) {
  const href = safeHref(o.url);
  return el('div', { class: 'skipcard offer' },
    el('div', { class: 'why' }, t('mail.offer', { index: o.index_str })),
    el('div', { class: 'u', title: o.url }, shortUrl(o.url)),
    el('div', { class: 'row tight' },
      href ? el('a', { class: 'btn', href, target: '_blank', rel: 'noopener noreferrer' }, icon('external-link'), t('mail.open')) : null,
      el('button', { class: 'btn btn-warn', type: 'button', onClick: () => queueOffer(j.id, o, afterAction) }, icon('plus'), t('mail.offer.queue', { index: o.index_str }))));
}

function skipCard(l) {
  const href = safeHref(l.url);
  const canQueue = l.skip.can_queue && detail.kind === 'mail';
  const button = canQueue
    ? el('button', { class: 'btn', type: 'button', onClick: (ev) => queueLink(l, ev.currentTarget) }, icon('plus'), t('mail.skip.queue', { index: detail.next_index }))
    : null;
  const card = el('div', { class: 'skipcard', 'data-url': l.url },
    el('div', { class: 'u', title: l.url }, shortUrl(l.url)),
    el('div', { class: 'why' }, l.skip.reason),
    (href || button) ? el('div', { class: 'row tight' },
      href ? el('a', { class: 'btn', href, target: '_blank', rel: 'noopener noreferrer' }, icon('external-link'), t('mail.open')) : null,
      button) : null);
  card.addEventListener('mouseenter', () => hover({ url: l.url }, true));
  card.addEventListener('mouseleave', () => hover({ url: l.url }, false));
  return card;
}

async function queueLink(l, button) {
  if (!open) return;
  button.disabled = true;
  try {
    const r = await api('/api/mails/queue-link', { method: 'POST', body: { key: open.key, url: l.url } });
    toast(r.duplicate
      ? t('mail.queue_link.duplicate', { id: r.job_id })
      : t('mail.queue_link.done', { name: `${r.slug}.mxf`, id: r.job_id }), 'ok');
    selected = { job: r.job_id };
    afterAction();
  } catch (e) {
    toast(e.message, 'bad');
    button.disabled = false;
  }
}

/* ------------------------------------------------------------------ *
 * A video's history, in words, with the raw lines underneath
 * ------------------------------------------------------------------ */

/* A history that could not be fetched: stays in `timelines` (so the card does
 * not ask again on every repaint) until «Ξανά» is pressed. */
const TIMELINE_FAILED = [];

function historyNode(jobId) {
  const events = timelines.get(jobId);
  if (events === TIMELINE_FAILED) {
    return el('p', { class: 'note jc-history' }, t('history.failed'),
      el('button', {
        class: 'btn', type: 'button',
        onClick: () => { timelines.delete(jobId); loadTimeline(jobId); repaintJob(jobId, true); },
      }, t('history.again')));
  }
  if (!events) return el('p', { class: 'note jc-history' }, t('history.loading'));
  return timelineNode(events, techOpen.has(jobId), (open) => { if (open) techOpen.add(jobId); else techOpen.delete(jobId); });
}

async function loadTimeline(jobId) {
  try {
    const r = await api(`/api/jobs/${jobId}`);
    timelines.set(jobId, r.events || []);
  } catch {
    // A failed re-fetch must not blank a history that already loaded.
    if (!timelines.has(jobId)) timelines.set(jobId, TIMELINE_FAILED);
  }
  if (selected && selected.job === jobId) repaintJob(jobId, true);
}

/* ------------------------------------------------------------------ *
 * Highlight and selection
 * ------------------------------------------------------------------ */

function chipsFor(target) {
  if (!target || !index) return [];
  if (target.job != null) return index.chipsOfJob.get(target.job) || [];
  if (target.url) return detail.links.filter((l) => l.url === target.url).map((l) => l.id);
  if (target.chip) return [target.chip];
  return [];
}

function jobsFor(target) {
  if (!target || !index) return [];
  if (target.job != null) return [target.job];
  if (target.chip) return index.jobsOfChip.get(target.chip) || [];
  return [];
}

const pinnedChips = () => chipsFor(selected);

function hover(target, on) {
  const root = openRoot();
  if (!root || !index) return;
  const pinned = pinnedChips();
  for (const id of chipsFor(target)) {
    for (const n of root.querySelectorAll(`[data-chip="${id}"]`)) n.classList.toggle('hl', on || pinned.includes(id));
  }
  for (const id of jobsFor(target)) {
    for (const n of root.querySelectorAll(`.jcard[data-job="${id}"]`)) n.classList.toggle('hl', on);
  }
  const url = target.url || (target.chip && index.linkById.get(target.chip)?.url);
  if (url) {
    for (const n of root.querySelectorAll('.skipcard[data-url]')) {
      if (n.dataset.url === url) n.classList.toggle('hl', on || (selected && selected.url === url));
    }
  }
}

function select(target, from) {
  const same = selected && ((target.job != null && selected.job === target.job) || (target.url && selected.url === target.url));
  selected = same && from === 'rail' ? null : target;
  if (selected && selected.job != null && !timelines.has(selected.job)) loadTimeline(selected.job);
  repaintOpen(true);
  if (!selected) return;
  const root = openRoot();
  const chipId = chipsFor(selected)[0];
  const chip = chipId ? root.querySelector(`[data-chip="${chipId}"]`) : null;
  const fold = chip && chip.closest('.skipped');
  if (fold && fold.querySelector('.blk').hidden) setFold(fold, true);
  if (from === 'rail') {
    if (chip) {
      chip.scrollIntoView({ block: 'center', behavior: smooth() });
      pulse(chip);
    }
  } else {
    const card = selected.job != null
      ? root.querySelector(`.jcard[data-job="${selected.job}"]`)
      : [...root.querySelectorAll('.skipcard[data-url]')].find((n) => n.dataset.url === selected.url);
    if (card) {
      card.scrollIntoView({ block: 'nearest', behavior: smooth() });
      pulse(card);
    }
    if (chip) pulse(chip);
  }
}

function pickChip(id) {
  const jobs = index ? index.jobsOfChip.get(id) || [] : [];
  if (jobs.length) {
    select({ job: jobs[0] }, 'text');
    return;
  }
  const link = index && index.linkById.get(id);
  if (link) select({ url: link.url, chip: id }, 'text');
}

function pulse(node) {
  node.classList.remove('pulse');
  void node.offsetWidth;
  node.classList.add('pulse');
  node.addEventListener('animationend', () => node.classList.remove('pulse'), { once: true });
}

function repaintJob(jobId, force) {
  const root = openRoot();
  const j = index && index.jobById.get(jobId);
  const card = root && root.querySelector(`.jcard[data-job="${jobId}"]`);
  if (j && card) paintJob(card, j, force);
}

function repaintOpen(force) {
  const root = openRoot();
  if (!root || !detail) return;
  for (const chip of root.querySelectorAll('[data-chip]')) paintChip(chip);
  for (const j of detail.jobs) repaintJob(j.id, force);
  for (const n of root.querySelectorAll('.skipcard[data-url]')) {
    n.classList.toggle('hl', !!selected && selected.url === n.dataset.url);
  }
}

/* The open mail, refreshed with the list: chips and cards are patched in
 * place; the rail is rebuilt only when a video was added or removed. */
async function refreshOpen() {
  const want = open;
  let part;
  try {
    part = await api(`/api/mails/view?${new URLSearchParams({ kind: want.kind, key: want.key, parts: 'jobs' })}`);
  } catch {
    return;
  }
  if (!open || open.id !== want.id || !detail) return;
  const before = new Map(detail.jobs.map((j) => [j.id, jobSig(j)]));
  Object.assign(detail, part);
  setDetail(detail);
  const root = openRoot();
  if (!root) return;
  const rail = root.querySelector('.rail-sticky');
  if (rail && rail.dataset.shape !== railShape()) {
    const typing = rail.contains(document.activeElement) && document.activeElement.tagName === 'INPUT';
    if (!typing) paintRail(rail);
  }
  if (selected && selected.job != null && before.get(selected.job) !== jobSig(index.jobById.get(selected.job) || {})) {
    loadTimeline(selected.job);
  }
  repaintOpen(false);
}

/* ------------------------------------------------------------------ *
 * From elsewhere on the desk (plan P7.11)
 * ------------------------------------------------------------------ */

/** Open the entry `kind:key` from elsewhere on the desk: on the page that
 *  holds it, whatever filter or search was on. */
export async function openMail(kind, key) {
  const id = `${kind}:${key}`;
  if (!cards.has(id)) {
    list.filter = 'all';
    list.q = '';
    const search = document.getElementById('inbox-search');
    if (search) search.value = '';
    focus = id;
    try {
      await loadInbox();
    } finally {
      focus = null;
    }
  }
  const c = cards.get(id);
  if (!c) {
    toast(t('mail.gone', { n: windowDays }), 'bad');
    return;
  }
  // A mail in a folded day (P19.1): its day opens, and stays open once the mail is closed.
  const g = dayGroups.find((x) => x.cards.includes(c));
  if (g && !g.day.today) {
    foldedNow.delete(g.key);
    openedDays.add(g.key);
    saveDays();
  }
  if (!open || open.id !== id) toggle(id);
  applyFolds();
  c.card.scrollIntoView({ block: 'start', behavior: smooth() });
}
