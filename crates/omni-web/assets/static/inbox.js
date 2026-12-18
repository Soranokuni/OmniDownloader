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
  waitLine, stepTimeNode, stepIsLong, pager, overrideJob, queueOffer, canRename,
  renameForm, renameOpen, autoDeliveredNode, sameVideoNode, jobActions,
  keepFocus, focusAddress, restoreFocus,
  menuButton, menuOpenIn, closeMenuIn, reapMenu, showOlder,
} from '/static/desk.js?v=40';
import { visible, undoToast, receiptFor, keptInPlace, withReceipts } from '/static/undo.js?v=24';
import {
  STATUS, jobInfo, tone, needsAttention, isDone, statusBadge, statusTag, legendNode, markNode,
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
    // Links MCR may well want (P19.2): said, in the text's own colour. Only unlikely
    // ones (`other_links`, a front page): the row stays as it always was.
    if (e.open_links > 0) {
      return [el('span', { class: 'open-links' }, markNode('warn'), ' ', tn('mail.sum.open_links', e.open_links))];
    }
    return [t(e.outcome === 'PHOTOS_ONLY' ? 'mail.photos_only' : 'mail.no_video')];
  }
  const c = { ok: 0, run: 0, wait: 0, warn: 0, bad: 0, approval: 0, off: 0, photo: 0, ingested: 0 };
  for (const j of js) c[tone(j)] += 1;
  const head = el('b', {}, tn('mail.videos', js.length));
  // «Έγινε ingest» (P18.28) is a delivered video: counted as done, and how many said apart.
  const ingest = c.ingested ? [' · ', sumPart('ingested', t('mail.ingest.count', { ingested: c.ingested, total: js.length }))] : [];
  c.ok += c.ingested;
  // Closed by MCR (P18.17) counts as done, in its own words.
  if (c.ok === js.length) return [head, tn(js.some(isDone) ? 'mail.sum.all_settled' : 'mail.sum.all_done', js.length), ...ingest];
  // What asks MCR for something stands out on a row that needs MCR (P19.4).
  const need = NEEDS_MCR.has(e.state);
  const parts = [];
  if (c.bad) parts.push(sumPart('bad', tn('mail.sum.failed', c.bad), need));
  if (c.approval) parts.push(sumPart('approval', `${c.approval} ${STATUS.AWAITING_APPROVAL.phrase}`, need));
  if (c.warn) parts.push(sumPart('warn', tn('mail.sum.check', c.warn), need));
  if (c.run) {
    const r = js.find((j) => j.status === 'RUNNING');
    parts.push(sumPart('run', c.run === 1 ? `${r.index_str}: ${shortStatus(r)}` : `${c.run} ${STATUS.RUNNING.phrase}`));
  }
  if (c.wait) parts.push(sumPart('wait', `${c.wait} ${STATUS.PENDING.phrase}`));
  if (c.off) parts.push(sumPart('off', tn('mail.sum.cancelled', c.off)));
  if (c.photo) parts.push(sumPart('photo', tn('mail.sum.photo', c.photo)));
  if (c.ok) parts.push(sumPart('ok', tn('mail.sum.done', c.ok)));
  return [head, ' · ', ...parts.flatMap((p, i) => (i ? [' · ', p] : [p])), ...ingest];
}

/** One part of a mail's summary, its tone's mark before the words: the state is never told by
 *  colour alone (P19.4). `need`: it asks MCR for something on a row that needs MCR (strong text). */
function sumPart(name, text, need = false) {
  return el('span', { class: need ? `sum-part ${name} need` : `sum-part ${name}` }, markNode(name), text);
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
 * The list holds still while the operator aims (P19.10)
 *
 * While the pointer is over the list, the keyboard focus is in it, or a
 * finger is on it (and 3 s after), a refresh moves nothing: new mail waits in
 * «↑ N νέα email», a mail that left the list stays in place, a row that
 * finished keeps its height. Text, colours and counts still change. The
 * operator's own acts (a filter, a search, a page, the bar, an action on a
 * row) are drawn at once: the same `byOperator` that may fold a day (P19.1).
 * ------------------------------------------------------------------ */

/** New mail waits at most this long while the operator is in the list. */
const HOLD_NEW_MS = 30000;
/** After a finger leaves the screen the list stays still this long. */
const TOUCH_GRACE_MS = 3000;

let mouseIn = false;
let touching = false;
let touchUntil = 0;
let touchTimer = null;
let holdTimer = null;
/** Ids of new entries not drawn yet (newest first). */
let held = [];
/** The last render kept something back. */
let renderedFrozen = false;
/** Ids of finished rows kept at full height. */
const heightHeld = new Set();
/** Rows the operator acted on: id -> { seq: the last load requested before the server answered, at }. */
const acted = new Map();
/** Where the focus was when the operator acted on a row. */
let actedFocus = null;
/** Loads started; the load whose entries are drawn. */
let loadSeq = 0;
let shownSeq = 0;
/** The next load is the operator's own (a filter, a search, a page). */
let operatorNext = false;
/** The ids drawn last time, in their order on screen; the one under «Ανοιχτό». */
let shownOrder = [];
let openAbove = null;

const listHost = () => document.getElementById('inbox-list');

/** The operator is in the list: pointer over it, keyboard focus in it, a finger on it (and 3 s after). */
function inList() {
  const host = listHost();
  // A tab not on screen is aimed at by no one.
  if (!host || !isActiveTab()) return false;
  // A menu opened from a row (P19.4) is the operator aiming, wherever the pointer is.
  if (menuOpenIn(host)) return true;
  return mouseIn || touching || Date.now() < touchUntil || !!host.querySelector(':focus-visible');
}

/** Load the list for the operator's own act: nothing is held back. */
function operatorLoad() {
  operatorNext = true;
  return loadInbox();
}

/** The operator acts on the row of `button`: remember where the focus is
 *  (it goes to the next row if this one leaves). Returns the row's id. */
function actOn(button) {
  const card = button && button.closest('.mail');
  if (!card) return null;
  actedFocus = focusAddress(listHost());
  return card.dataset.id;
}

/** An acted row stays exempt from the freeze this long at most (a lost answer cannot exempt it for ever). */
const ACTED_MS = 15000;

/** The server answered the action on row `id`. The first load REQUESTED after
 *  this (a higher request number, whatever order the answers arrive in) draws
 *  the row's change at once; a poll that was already on its way does not.
 *  `seq` below the drawn one: the data on screen already holds the change (a
 *  receipt's end, P19.3), so the next render draws it. */
function markActed(id, seq = loadSeq) {
  if (id) acted.set(id, { seq, at: Date.now() });
}

/** A row's receipt ended (P19.3): its time ran out and it folded, «Αναίρεση» put the row
 *  back, or it went on in the strip. Its fold is the operator's own act on that row: the
 *  row is drawn as it is now at once, even while the operator is in the list. */
function receiptEnded(ev) {
  const id = ev.detail && ev.detail.key;
  if (id != null && cards.has(id)) {
    markActed(id, shownSeq - 1);
    renderList();
  }
  // A video's card in the open mail: the rail is drawn again when what it shows changed.
  const rail = openRoot()?.querySelector('.rail-sticky');
  if (rail && detail && rail.dataset.shape !== railShape()) paintRail(rail);
}

/** The operator left the list: draw what was kept back. */
function leftSoon() {
  if (renderedFrozen && !inList()) renderList();
}

/** One set of listeners on the list itself (none per row, P19.10). */
function watchList(host) {
  host.addEventListener('pointerenter', (ev) => { if (ev.pointerType !== 'touch') mouseIn = true; });
  host.addEventListener('pointerleave', (ev) => {
    if (ev.pointerType === 'touch') return;
    mouseIn = false;
    leftSoon();
  });
  host.addEventListener('pointerdown', (ev) => { if (ev.pointerType === 'touch') touching = true; });
  const lift = (ev) => {
    if (ev.pointerType !== 'touch') return;
    touching = false;
    touchUntil = Date.now() + TOUCH_GRACE_MS;
    clearTimeout(touchTimer);
    touchTimer = setTimeout(leftSoon, TOUCH_GRACE_MS + 50);
  };
  host.addEventListener('pointerup', lift);
  host.addEventListener('pointercancel', lift);
  host.addEventListener('focusout', (ev) => {
    releaseRow(ev);
    setTimeout(leftSoon, 0);
  });
  host.addEventListener('pointerout', releaseRow);
}

/** A finished row kept at full height folds once the pointer and the focus have left it. */
function releaseRow(ev) {
  const card = ev.target && ev.target.closest ? ev.target.closest('.mail') : null;
  const id = card ? card.dataset.id : null;
  if (!id || !heightHeld.has(id) || (ev.relatedTarget && card.contains(ev.relatedTarget))) return;
  setTimeout(() => {
    const c = cards.get(id);
    if (!c || c.card !== card || card.matches(':hover') || card.contains(document.activeElement)) return;
    heightHeld.delete(id);
    paintHead(c);
  }, 0);
}

/** «↑ N νέα email · Εμφάνιση», above the first day; its wrapper announces it. */
const newWrap = el('div', { class: 'new-wrap', 'aria-live': 'polite' });

function paintNewBar() {
  if (!held.length) {
    if (newWrap.firstChild) newWrap.replaceChildren();
    return;
  }
  let bar = newWrap.firstChild;
  if (!bar) {
    bar = el('button', { class: 'new-bar', type: 'button', 'data-act': 'new-bar', onClick: showHeld });
    newWrap.append(bar);
  }
  setText(bar, `↑ ${tn('inbox.new_bar', held.length)} · ${t('inbox.new_bar.show')}`);
}

/** The bar's click: the held mail in, the focus on the first of them. */
function showHeld() {
  const first = held[0];
  renderList({ byOperator: true });
  const c = first ? cards.get(first) : null;
  if (!c) return;
  c.head.focus();
  c.card.scrollIntoView({ block: 'nearest', behavior: smooth() });
}

/** Held mail goes in 30 s after the first of it, at the latest. */
function holdClock() {
  if (!held.length) {
    clearTimeout(holdTimer);
    holdTimer = null;
    return;
  }
  if (!holdTimer) {
    holdTimer = setTimeout(() => {
      holdTimer = null;
      renderList({ release: true });
    }, HOLD_NEW_MS);
  }
}

/* ------------------------------------------------------------------ *
 * Loading
 * ------------------------------------------------------------------ */

export function initInbox(h) {
  hooks = { ...hooks, ...h };
  const search = document.getElementById('inbox-search');
  // «Καθαρισμός λίστας»: quiet, at the end of the chips, after «?» (P19.11); the same act.
  document.getElementById('inbox-tail').append(el('button', {
    class: 'btn btn-quiet', type: 'button', title: t('mail.clean.title'), 'data-act': 'clean-list',
    onClick: (ev) => cleanList(ev.currentTarget),
  }, t('mail.clean.button')));
  let timer = null;
  search.addEventListener('input', () => {
    clearTimeout(timer);
    timer = setTimeout(() => {
      list.q = search.value.trim();
      list.page = 1;
      operatorLoad();
    }, 300);
  });
  watchList(listHost());
  window.addEventListener('undo:place', receiptEnded);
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
  const seq = ++loadSeq;
  const byOperator = operatorNext;
  operatorNext = false;
  try {
    const params = new URLSearchParams({ filter: list.filter, page: String(list.page), per_page: String(list.perPage) });
    if (list.q) params.set('q', list.q);
    if (focus) params.set('focus', focus);
    data = await api(`/api/mails?${params}`);
  } catch (e) {
    // The operator's act is still to be drawn by the next load.
    operatorNext = operatorNext || byOperator;
    hooks.onLoadError(e);
    return;
  }
  windowDays = data.window_days || windowDays;
  list.page = data.page || list.page;
  hooks.onCounts(data.job_counts);
  entries = data.entries || [];
  listTotal = data.total || 0;
  shownSeq = seq;
  renderFilters(data.counts || {});
  renderList({ byOperator });
  pager('inbox-pager', list, data.total || 0, operatorLoad);
  // From the data, so a mail held back in «↑ N νέα email» is counted too.
  updateUnreadBadge();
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
/** filter key -> { chip, count }: built once, then changed in place (P19.10). */
const chips = new Map();

function renderFilters(counts) {
  // A poll changes a count or the pressed chip, never the chips themselves:
  // a chip with the focus keeps it.
  if (!chips.size || ![...chips.values()].every((x) => x.chip.isConnected)) {
    chips.clear();
    render('inbox-filters', FILTERS.map(([key, color]) => {
      const count = el('span', { class: 'n' });
      // «Θέλουν προσοχή»: today's number, and the older ones beside it, muted (P19.7).
      const older = key === 'attention' ? el('span', { class: 'tab-older', hidden: true }) : null;
      const chip = el('button', {
        class: 'fchip',
        type: 'button',
        'data-act': `filter-${key}`,
        onClick: () => {
          if (list.filter === key) return;
          list.filter = key;
          list.page = 1;
          operatorLoad();
        },
      }, color ? el('span', { class: `pip ${color}`, 'aria-hidden': 'true' }) : null, t(`filter.${key}`), count, older);
      chips.set(key, { chip, count, older });
      return chip;
    }));
  }
  for (const [key, { chip, count, older }] of chips) {
    const pressed = String(list.filter === key);
    if (chip.getAttribute('aria-pressed') !== pressed) chip.setAttribute('aria-pressed', pressed);
    if (older) {
      // The chip still filters every attention mail; only its number is today's. An older server: all.
      const split = typeof counts.attention_today === 'number';
      const today = split ? counts.attention_today : (counts.attention ?? 0);
      const before = split ? counts.attention_older || 0 : 0;
      // Only older ones: only the muted part, as the review tab.
      const hide = today === 0 && before > 0;
      if (count.hidden !== hide) count.hidden = hide;
      setText(count, String(today));
      showOlder(older, before, 'counts.older.title.mails');
      continue;
    }
    setText(count, String(counts[key] ?? 0));
  }
}

/* ------------------------------------------------------------------ *
 * The list
 * ------------------------------------------------------------------ */

/**
 * Draw the list from `entries`. `byOperator`: the operator's own act (a
 * filter, a search, a page, «↑ N νέα email»); `release`: the 30 s cap of held
 * mail. Any other call is a refresh: while the operator is in the list it
 * moves nothing (see «holds still» above).
 */
function renderList({ byOperator: asked = false, release = false } = {}) {
  const host = document.getElementById('inbox-list');
  const today = dayKey(new Date());
  wasToday.add(today);
  // A fold made by hand under a filter or a search lasts as long as they do.
  // Their change (and the page's first load) is the operator's act: the only
  // render that may fold a showing day; the poll's renders never do.
  const ctx = `${list.filter}\n${list.q}`;
  const ctxChanged = ctx !== foldCtx;
  if (ctxChanged) {
    foldCtx = ctx;
    foldedNow.clear();
  }
  // One notion of the operator's act (P19.1, P19.10): it may fold a showing
  // day and move rows. A refresh while the operator is in the list may not.
  const byOperator = asked || ctxChanged;
  const frozen = !byOperator && !release && shownOrder.length > 0 && inList();
  // Rows the operator acted on, now that a load after the act came back: drawn at once.
  for (const [id, a] of [...acted]) if (Date.now() - a.at > ACTED_MS) acted.delete(id);
  const applied = new Set([...acted].filter(([, a]) => shownSeq > a.seq).map(([id]) => id));
  const data = new Map(entries.map((e) => [entryId(e), e]));
  let order = entries;
  let above = null;
  const waiting = [];
  if (frozen) {
    // Same rows, same places: one that left the data stays until the operator leaves the list.
    const onScreen = new Set(shownOrder);
    order = [];
    for (const id of shownOrder) {
      const e = data.get(id) || (applied.has(id) ? null : cards.get(id)?.entry);
      if (e) order.push(e);
    }
    for (const e of entries) {
      const id = entryId(e);
      if (onScreen.has(id)) continue;
      // An urgent mail is never held; nor is the operator's own.
      if (e.urgent || applied.has(id)) {
        const at = Date.parse(e.at || '');
        const i = order.findIndex((x) => !(Date.parse(x.at || '') >= at));
        order.splice(i < 0 ? order.length : i, 0, e);
      } else {
        waiting.push(id);
      }
    }
    // Under «Ανοιχτό» it was, under «Ανοιχτό» it stays.
    if (open && openAbove === open.id) order = order.filter((e) => entryId(e) !== openAbove);
  }
  // A row answering an action in its place (P19.3: its receipt, or its «Αναίρεση» bringing it
  // back) keeps that place though the server no longer lists it. Another filter, search or page
  // lets it go; its «Αναίρεση» goes on in the strip (undo.js).
  const sameList = !ctxChanged && list.page === drawnPage;
  drawnPage = list.page;
  if (sameList) {
    for (const id of shownOrder) {
      const e = cards.get(id)?.entry;
      if (!e || !keptInPlace(id) || order.some((x) => entryId(x) === id)) continue;
      if (order === entries) order = [...entries];
      placeByDate(order, e);
    }
  }
  // The open mail stays where the operator is reading it, even if it no
  // longer matches the filter (it just finished, say).
  if (open && cards.has(open.id) && !order.some((e) => entryId(e) === open.id)) above = open.id;
  held = waiting;
  holdClock();
  paintNewBar();
  renderedFrozen = frozen;
  if (!order.length && !above) {
    for (const c of cards.values()) forgetCard(c);
    cards.clear();
    stripNodes.clear();
    dayGroups = [];
    shownOrder = [];
    heightHeld.clear();
    render(host, el('div', { class: 'card center' }, list.q || list.filter !== 'all'
      ? t('mail.list.no_match')
      : t('mail.list.empty', { n: windowDays })));
    reapMenu();
    return;
  }
  const wanted = [newWrap];
  if (above) {
    const c = cards.get(above);
    c.card.hidden = false;
    wanted.push(openHead(), c.card);
  }
  // Each day's counts come from the data, held mail included (P19.10).
  const perDay = new Map();
  for (const e of entries) {
    const d = perDay.get(dayKey(e.at)) || { n: 0, k: 0 };
    d.n += 1;
    if (NEEDS_MCR.has(e.state)) d.k += 1;
    perDay.set(dayKey(e.at), d);
  }
  const ids = new Set(order.map(entryId));
  if (above) ids.add(above);
  const groups = [];
  let group = null;
  for (const e of order) {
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
    paintHead(c, { frozen: frozen && !applied.has(id) });
    group.cards.push(c);
  }
  const more = list.page * list.perPage < listTotal;
  // Mail with no video goes to the end of its day, under one folded strip (P19.2); under the
  // «Χωρίς βίντεο» filter it is the whole list, so there is no strip.
  const strips = list.filter !== 'empty';
  groups.forEach((g, i) => {
    Object.assign(g, perDay.get(g.key) || { n: g.cards.length, k: 0 });
    g.quiet = strips ? g.cards.filter((c) => inStrip(c, frozen && !applied.has(c.card.dataset.id))) : [];
    const loud = g.cards.filter((c) => !g.quiet.includes(c));
    g.cards = [...loud, ...g.quiet];
    g.strip = g.quiet.length ? stripNode(g.key) : null;
    g.day = dayNode(g.key, g.key === today);
    paintDay(g, dayLabel(g.at), more && i === groups.length - 1);
    wanted.push(g.day.node, ...loud.map((c) => c.card));
    if (g.strip) {
      paintStrip(g);
      wanted.push(g.strip.node, g.strip.rows);
    }
  });
  for (const key of [...stripNodes.keys()]) {
    if (!groups.some((g) => g.strip && g.key === key)) stripNodes.delete(key);
  }
  for (const id of [...cards.keys()]) {
    if (!ids.has(id) && !(open && open.id === id)) {
      forgetCard(cards.get(id));
      cards.delete(id);
    }
  }
  for (const id of [...heightHeld]) if (!cards.has(id)) heightHeld.delete(id);
  dayGroups = groups;
  shownOrder = [...(above ? [above] : []), ...order.map(entryId)];
  openAbove = above;
  applyFolds({ byOperator });
  // The focus stays on its control, or its row's head; a row the operator
  // removed hands it to the next row's head (the previous one at the end).
  const addr = focusAddress(host) || (applied.size ? actedFocus : null);
  // A row with a live receipt is drawn as its receipt (P19.3): kept, never rebuilt.
  for (const g of groups) if (g.strip) reconcile(g.strip.rows, withReceipts(g.quiet.map((c) => c.card)));
  reconcile(host, withReceipts(wanted));
  restoreFocus(host, addr);
  // A row's menu (P19.4) goes with its row: drawn as a receipt, gone from the list or folded away.
  reapMenu();
  if (applied.size) actedFocus = null;
  for (const id of applied) acted.delete(id);
  // Only what is drawn is "seen": held mail arrives (and slides in) when drawn.
  for (const e of order) {
    const at = Date.parse(e.at || '');
    if (!Number.isNaN(at) && (newestShown === null || at > newestShown)) newestShown = at;
  }
  if (newestShown === null) newestShown = 0;
}

/** The page of the list drawn last: a row keeps its receipt's place only on it (P19.3). */
let drawnPage = 1;

/** Put entry `e` into `order` (newest first) at its time: after every row as new or newer. */
function placeByDate(order, e) {
  const at = Date.parse(e.at || '');
  const i = order.findIndex((x) => !(Date.parse(x.at || '') >= at));
  order.splice(i < 0 ? order.length : i, 0, e);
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
      class: 'ib-day day-bar', type: 'button', 'aria-expanded': 'false', 'data-day': key, 'data-act': `day-${key}`,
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
/** The keyboard focus is on one of day `g`'s rows (or on the receipt standing for one, P19.3). */
const holdsFocus = (g) => g.cards.some((c) => c.card.contains(document.activeElement)
  || !!receiptFor(c.card.dataset.id)?.contains(document.activeElement));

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
    for (const c of g.cards) {
      if (c.card.hidden === show) c.card.hidden = !show;
      // A row's receipt (P19.3) folds with its day; its «Αναίρεση» goes on in the strip (undo.js).
      const receipt = receiptFor(c.card.dataset.id);
      if (receipt && receipt.hidden === show) receipt.hidden = !show;
    }
    if (foldStrip(g, show, byOperator)) remembered = true;
    if (g.day.today) continue;
    const expanded = String(show);
    if (g.day.node.getAttribute('aria-expanded') !== expanded) g.day.node.setAttribute('aria-expanded', expanded);
    setText(g.day.act, t(show ? 'day.hide' : 'day.show'));
  }
  if (remembered) saveDays();
  // A folded row's menu shuts (P19.4).
  reapMenu();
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

/* ------------------------------------------------------------------ *
 * «Χωρίς βίντεο» (P19.2): a day's mail with no video, at its end,
 * under one folded strip. It needs no action; the nightly archive takes it.
 * ------------------------------------------------------------------ */

/** The strips on screen, by day key: kept across refreshes, as the day bars are. */
const stripNodes = new Map();
/** A strip's fold, remembered with the days (`openedDays`, `foldedNow`). */
const stripKey = (day) => `${day}:novideo`;

/** A mail that needs no action: no video, no journalist of the roster (the row's
 *  «Χωρίς δημοσιογράφο»), and no link its view offers to download, likely
 *  (`open_links`) or not (`other_links`). An answer without either (an older
 *  server) counts as links to check. */
const quietMail = (e) => e.state === 'empty' && noJournalist(e) && e.open_links === 0 && e.other_links === 0;

/** Whether row `c` goes in its day's strip: only a quiet mail. While the list
 *  holds still (`still`, P19.10) a row keeps its side, except that a mail that
 *  is no longer quiet never stays hidden in a folded strip. */
function inStrip(c, still) {
  const quiet = quietMail(c.entry);
  if (!still || !c.card.isConnected) return quiet;
  const box = c.card.parentElement;
  if (!box || !box.classList.contains('novideo-rows')) return false;
  return quiet || !box.hidden;
}

/** The strip of day `key`: a bar like a day's (J/K stop on it) and the box of its rows. */
function stripNode(key) {
  let s = stripNodes.get(key);
  if (s) return s;
  const count = el('span', { class: 'badge db-count' });
  const who = el('span', { class: 'nv-who' });
  const pill = el('span', { class: 'new-pill' }, t('mail.new'));
  const act = el('span', { class: 'db-act' });
  const rows = el('div', { class: 'novideo-rows', id: `nv-${key}`, hidden: true });
  const node = el('button', {
    class: 'day-bar novideo-bar', type: 'button', 'aria-expanded': 'false', 'aria-controls': rows.id,
    'data-act': `novideo-${key}`, onClick: () => flipStrip(key),
  }, el('span', { class: 'db-chev', 'aria-hidden': 'true' }, '▸'), el('span', { class: 'nv-title' }, t('inbox.novideo.title')),
  count, who, pill, el('span', { class: 'nv-why' }, t('inbox.novideo.note')), act);
  navCard(node);
  s = { key: stripKey(key), node, rows, count, who, whoText: null, pill, act };
  stripNodes.set(key, s);
  return s;
}

/** A strip's words: how many mails, who sent them (three names at most), «Νέο»
 *  while one is unread. From the rows in the strip: what is on screen (held new
 *  mail is counted in «↑ N νέα email», P19.10). */
function paintStrip(g) {
  const s = g.strip;
  const mails = g.quiet.map((c) => c.entry);
  setText(s.count, t('day.count', { n: mails.length }));
  const names = [...new Set(mails.map(senderName))];
  const text = names.join('\n');
  if (s.whoText !== text) {
    s.whoText = text;
    s.who.title = names.join(', ');
    const parts = names.slice(0, 3).map((n, i) => el('span', {}, i ? `, ${n}` : n));
    if (names.length > 3) parts.push(el('span', {}, ', …'));
    s.who.replaceChildren(...parts);
  }
  const unread = mails.some(isUnread);
  if (s.pill.hidden === unread) s.pill.hidden = !unread;
}

/** Whether day `g`'s strip shows its rows: when it holds the open or sought mail or
 *  the keyboard focus; under a search unless folded by hand meanwhile; otherwise
 *  only when the operator opened it. Folded by default. */
function stripShown(g) {
  const quiet = { cards: g.quiet || [] };
  if (holdsOpenMail(quiet) || holdsFocus(quiet)) return true;
  const key = stripKey(g.key);
  if (foldedNow.has(key)) return false;
  if (list.q) return true;
  return openedDays.has(key);
}

/** Fold or show day `g`'s strip in place (`dayShows`: its day is open). The guard of
 *  the days: a refresh never folds a strip that is showing, it remembers it. */
function foldStrip(g, dayShows, byOperator) {
  const s = g.strip;
  if (!s) return false;
  let show = stripShown(g);
  let remembered = false;
  const wasShown = s.node.isConnected && s.node.getAttribute('aria-expanded') === 'true';
  if (wasShown && !show && !byOperator) {
    foldedNow.delete(s.key);
    openedDays.add(s.key);
    remembered = true;
    show = true;
  }
  if (s.node.hidden === dayShows) s.node.hidden = !dayShows;
  const rows = dayShows && show;
  if (s.rows.hidden === rows) s.rows.hidden = !rows;
  const expanded = String(show);
  if (s.node.getAttribute('aria-expanded') !== expanded) s.node.setAttribute('aria-expanded', expanded);
  setText(s.act, t(show ? 'day.hide' : 'day.show'));
  return remembered;
}

/** A click on a strip's bar. Folding it over the open mail closes the mail first;
 *  a fold under a search is not remembered. */
function flipStrip(day) {
  const g = dayGroups.find((x) => x.key === day);
  if (!g || !g.strip) return;
  const key = g.strip.key;
  if (stripShown(g)) {
    if (open && g.quiet.some((c) => c.card.dataset.id === open.id)) close({ keepDay: false });
    if (list.q) {
      foldedNow.add(key);
    } else {
      openedDays.delete(key);
    }
  } else if (list.q) {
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

/** A running segment shimmers only while its row is on screen (P19.9): the row is `.in-view` then
 *  (app.css). Each row is watched while it is in `cards`. */
const inView = typeof IntersectionObserver === 'function'
  ? new IntersectionObserver((seen) => { for (const x of seen) x.target.classList.toggle('in-view', x.isIntersecting); })
  : null;

/** A row leaves `cards`: it is no longer watched (the observer would keep it alive). */
function forgetCard(c) {
  if (inView && c) inView.unobserve(c.card);
}

function createCard(id) {
  // The id lets a day's bar name the rows it folds (`aria-controls`).
  // `data-key`: the row's address for the focus kept across redraws (desk.js, P19.10).
  const card = el('article', { class: 'mail', 'data-id': id, 'data-key': id, id: `ib-${id.replace(/[^A-Za-z0-9_-]/g, '_')}` });
  const head = el('button', { class: 'mail-head', type: 'button', 'aria-expanded': 'false' });
  head.addEventListener('click', () => toggle(id));
  head.addEventListener('keydown', moveFocus);
  // «Απόρριψη» / «Επαναφορά» (P18.14) beside the head, not in it: a button holds no button.
  const quick = el('div', { class: 'mail-quick' });
  // J/K walk the mails too (keys.js); Enter on the head opens it, as a button does. E (P19.8)
  // presses the slot's own «Απόρριψη», only on this focused head. «Έγινε ingest (n)» has no key:
  // it moves delivered files, so it stays a deliberate click.
  navCard(head, { reject: () => pressKeyed(quick, 'E') });
  const inner = el('div', { class: 'mail-x-inner' });
  card.append(el('div', { class: 'mail-top' }, head, quick), el('div', { class: 'mail-x' }, inner));
  if (inView) inView.observe(card);
  return { card, head, quick, inner, entry: null, sig: '', quickSig: '' };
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

/** Who a mail is from, as its row says it (and the «Χωρίς βίντεο» strip). */
function senderName(e) {
  if (e.kind === 'manual') return t('mail.manual_by', { name: e.added_by_name || 'MCR' });
  return e.from_name || e.from_address || t('mail.unknown_sender');
}

/** The row shows «Χωρίς δημοσιογράφο»: a mail (not a manual link, not an
 *  unreadable one) filed under no journalist of the roster. */
function noJournalist(e) {
  return e.kind !== 'manual' && e.state !== 'failed' && (!e.journalist || e.journalist === 'MCR');
}

/** Paint a mail's row. `frozen`: a refresh while the operator is in the list
 *  (P19.10); every other caller (open, close, an action) draws at once. */
function paintHead(c, { frozen = false } = {}) {
  const e = c.entry;
  if (!e) return;
  const id = entryId(e);
  const isOpen = !!open && open.id === id;
  const unread = isUnread(e);
  const row = entryRowState(e);
  // A finished mail is one line until it is opened (P18.17); toggled before the
  // signature check, so opening and closing it fold it without a rebuild.
  let compact = isCompactState(row) && !isOpen;
  // While the operator is in the list a refresh does not fold (or unfold) a
  // row: it takes its new colour and words, and keeps its height until the
  // pointer and the focus have left it (releaseRow) or the operator leaves the list.
  const shownCompact = c.card.classList.contains('compact');
  if (frozen && c.card.isConnected && compact !== shownCompact) {
    compact = shownCompact;
    heightHeld.add(id);
  } else {
    heightHeld.delete(id);
  }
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
    compact, e.mail_archived, e.archived_jobs, e.to_ingest, e.ingested, e.open_links, e.other_links]);
  if (sig === c.sig) return;
  c.sig = sig;
  // The quick buttons are rebuilt only when the set of them changes, never on
  // a video's progress, and a focused one keeps the focus (P19.10). Their open
  // menu stays across every other redraw; a rebuild shuts it first (P19.4).
  const quickSig = JSON.stringify([e.kind, e.key, e.state, e.mail_archived, e.to_ingest]);
  if (quickSig !== c.quickSig) {
    c.quickSig = quickSig;
    closeMenuIn(c.quick);
    keepFocus(c.card, () => c.quick.replaceChildren(...quickButtons(e)));
  }

  const who = senderName(e);
  let journalist = null;
  if (e.kind === 'manual') {
    journalist = e.journalist && e.journalist !== 'MCR' ? el('span', { class: 'badge info' }, e.journalist) : null;
  } else if (e.state !== 'failed') {
    journalist = noJournalist(e)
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
      // The line cuts a long subject: the whole of it on pointing (and as the opened mail's heading).
      el('span', { class: 'mail-subject', title: e.subject || '' }, e.subject || t('mail.no_subject')),
      el('span', { class: 'mail-preview' }, e.preview || ''),
    ),
    compact ? compactStatus(e, row) : el('span', { class: 'mail-status' }, segbar(e), el('span', { class: 'mail-sum' }, summary(e))),
    el('span', { class: 'mail-time', title: fmtTime(e.at) }, clock(e.at)),
    icon('chevron-down', 'chev'),
  );
  // The opened mail's heading follows its row's new line (P19.9).
  if (isOpen) watchTitle();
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
  // Each part with its mark (P19.4).
  if (ingested > 0) words.push(' · ', sumPart('ingested', t('mail.ingest.count', { ingested, total: js.length })));
  if (off > 0) words.push(' · ', sumPart('off', tn('mail.sum.cancelled', off)));
  if (photos > 0) words.push(' · ', sumPart('photo', tn('mail.sum.photo', photos)));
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
  // Its strip's «Νέο» goes at once: the operator's act (P19.2).
  const strip = dayGroups.find((g) => g.strip && g.quiet.includes(c));
  if (strip) paintStrip(strip);
  render(c.inner, el('div', { class: 'md-loading' }, t('loading')));
  loadDetail(c, open);
}

async function loadDetail(c, want) {
  try {
    const d = await api(`/api/mails/view?${new URLSearchParams({ kind: want.kind, key: want.key })}`);
    if (!open || open.id !== want.id) return;
    setDetail(d);
    render(c.inner, detailNode(d));
    watchTitle();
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
  // Its «Χωρίς βίντεο» strip (P19.2) likewise.
  const strip = day && day.strip && day.quiet.includes(c) ? day : null;
  const stripWasShown = !!strip && stripShown(strip);
  open = null;
  if (subjectWatch) subjectWatch.disconnect();
  // The day showed only for this mail: it stays, remembered, so the next poll does not fold it.
  if (keepDay && dayWasShown && !dayShown(day)) {
    openedDays.add(day.key);
    saveDays();
    applyFolds();
  }
  if (keepDay && stripWasShown && !stripShown(strip)) {
    openedDays.add(strip.strip.key);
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
  // Closing is the operator's act: a mail no longer in the list leaves it now.
  if (!entries.some((e) => entryId(e) === c.card.dataset.id)) renderList({ byOperator: true });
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
  root.append(titleNode(d), metaNode(d));
  if (d.notes && d.notes.length) {
    root.append(el('div', { class: 'md-notes' }, d.notes.map((n) => el('div', { class: `note-line ${n.level === 'warn' ? 'warn' : ''}`.trim() },
      icon(n.level === 'warn' ? 'alert-triangle' : 'info'), el('span', {}, n.text)))));
  }
  // «Απόρριψη» / «Επαναφορά» are in the slot at the top right of the open mail, once (P19.4).
  // An archived mail still says what that means, as a notice line with no button in it.
  if (d.archived_at) {
    root.append(el('div', { class: 'md-notes md-archived' }, el('div', { class: 'note-line' }, icon('info'), el('span', {}, t('mail.archived.text')))));
  }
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

/** The whole subject, first in the opened mail, wrapping (P19.9); none, the row's own words, muted.
 *  Shut until `syncTitle` finds the row's line cutting it: a subject the row shows whole is not
 *  said twice. */
function titleNode(d) {
  const subject = (open && cards.get(open.id)?.entry?.subject) || d.subject || '';
  return subject
    ? el('h3', { class: 'mail-title', hidden: true }, subject)
    : el('h3', { class: 'mail-title none', hidden: true }, t('mail.no_subject'));
}

/** The opened mail's row line, watched for its width (a window resized, the rail moved). */
const subjectWatch = typeof ResizeObserver === 'function' ? new ResizeObserver(() => syncTitle()) : null;

/** The heading shows while the row cuts the subject (or the row is one compact line). */
function syncTitle() {
  const c = open && cards.get(open.id);
  const heading = c && c.inner.querySelector('.mail-title');
  const line = c && c.head.querySelector('.mail-subject');
  if (!heading || !line) return;
  const cut = c.card.classList.contains('compact') || line.scrollWidth > line.clientWidth;
  if (heading.hidden === cut) heading.hidden = !cut;
}

/** Watch the opened mail's row line (it is new after every redraw of the row's head), then check. */
function watchTitle() {
  if (subjectWatch) subjectWatch.disconnect();
  const c = open && cards.get(open.id);
  const line = c && c.head.querySelector('.mail-subject');
  if (subjectWatch && line) subjectWatch.observe(line);
  syncTitle();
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
      // «κανόνας…» (P19.4): the rule dialog, one quiet click where it always was; also in «Απόρριψη ▾».
      ignoreOffered(d) ? el('button', {
        class: 'rule-link', type: 'button', title: t('mail.ignore.button'), 'data-act': 'rule-link',
        onClick: () => ignoreNext(d),
      }, t('mail.rule.link')) : null);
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
      // MCR's next step on the mail: the amber outline, never filled cyan (P19.9).
      el('button', { class: 'btn btn-state warn', type: 'button', onClick: (ev) => reprocess(ev.currentTarget) }, icon('refresh'), t('mail.reprocess')),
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

/** The action slot of a list line, also the open mail's (P18.17, P19.4): one
 *  text button and one icon button at most, never red, never filled cyan.
 *  None for a link added by hand (it is not a mail); «Επαναφορά» for a mail
 *  MCR archived (none when only its videos were archived: each has its own
 *  «Επαναφορά»); «Αρχειοθέτηση» for a finished mail, which stops nothing;
 *  otherwise «Απόρριψη ▾». While a delivered video waits for «Έγινε ingest
 *  (n)», that is the row's next step and the other action goes under «⋯». */
function quickButtons(e) {
  if (e.to_ingest > 0) return [ingestMailButton(e), secondItems(e).length ? moreButton(e) : null].filter(Boolean);
  if (e.kind === 'manual') return [];
  if (e.state === 'archived') return e.mail_archived ? mailButtons(e.kind, e.key, true) : [];
  if (e.state === 'done') {
    return [el('button', {
      class: 'btn', type: 'button', title: t('mail.archive_done.title'), 'data-act': 'archive-done',
      onClick: (ev) => archiveDoneMail(ev.currentTarget, e.key),
    }, t('mail.archive_done.button'))];
  }
  return mailButtons(e.kind, e.key, false);
}

/** The `title` of a slot button that has a key (P19.8): «Απόρριψη (E): …», so the key can be found. */
function keyTitle(labelKey, key, noteKey) {
  return t('keys.button_title', { label: t(labelKey), key, note: t(noteKey) });
}

/** E on a mail's head (P19.8): the button of `slot` that carries the key (`aria-keyshortcuts`),
 *  pressed. The act, its receipt and the focus on its «Αναίρεση» are the button's own (undo.js takes
 *  a press with no pointer as one from the keyboard). Nothing when the slot does not show that
 *  button now (a finished or archived mail, «Απόρριψη» under «⋯») or it is busy. */
function pressKeyed(slot, key) {
  const button = [...slot.querySelectorAll('button[aria-keyshortcuts]')].find((b) => b.getAttribute('aria-keyshortcuts') === key);
  if (button && !button.disabled && button.offsetParent !== null) button.click();
}

/** A mail «Απόρριψη» applies to: not a link added by hand, not finished, not archived. */
const rejectable = (e) => e.kind !== 'manual' && e.state !== 'archived' && e.state !== 'done';

/** «Κανόνας για τα επόμενα…» from a row: only where the open mail offers its rule (`ignoreOffered`). */
const ruleOffered = (e) => e.state !== 'failed' && ignoreOffered(e);

/** Row `id` as the newest data has it, else as its row shows it: a menu line acts on this, read at
 *  the click, never on the entry its menu was made from (P19.4). */
const liveEntry = (id) => entries.find((x) => entryId(x) === id) || cards.get(id)?.entry || null;

/** While an action started from the slot of `button` runs, every control of that slot is off:
 *  both halves of «Απόρριψη ▾», «⋯», «Έγινε ingest (n)» (one request per press, never two).
 *  A failure turns them on again; a success redraws the slot (its set of buttons changed). */
function slotBusy(button, on) {
  const slot = button.closest('.mail-quick');
  for (const b of slot ? slot.querySelectorAll('button') : [button]) b.disabled = on;
}

/** A menu line's act on row `id` as it is at the click. When the row changed meanwhile so the act
 *  no longer applies, nothing is sent and the row is drawn as it is now. */
function whenStill(id, applies, act) {
  return (button) => {
    const now = liveEntry(id);
    if (now && applies(now)) return act(button, now);
    const c = cards.get(id);
    if (!c) return;
    c.sig = '';
    c.quickSig = '';
    paintHead(c);
  };
}

/** A rule in one click, with no preview (P19.5b): only where the mail offers its rule
 *  (`ruleOffered`, so `ignoreOffered`) AND the row shows «Χωρίς δημοσιογράφο». A roster
 *  journalist's mail gets the dialog only, with its preview of the videos it would drop. */
const oneClickRule = (e) => ruleOffered(e) && noJournalist(e);

/** The lines of «Απόρριψη ▾», in order. «Απόρριψη και αγνόηση…» (P19.5b) only under
 *  `oneClickRule`: the address, or its whole domain, as the line says (shortened in the
 *  middle when long, the whole of it in `title`). */
function rejectMenuItems(e) {
  const id = entryId(e);
  const items = [
    { act: 'reject-this', label: t('mail.reject.this'), note: t('mail.archive.title'), run: whenStill(id, rejectable, (b, now) => archiveMail(b, now.key)) },
  ];
  if (oneClickRule(e)) {
    const { address, domain } = senderOf(e);
    const both = (x) => rejectable(x) && oneClickRule(x) && senderOf(x).address === address;
    items.push(
      { act: 'reject-sender', label: t('mail.reject.sender', { address: middle(address) }), title: address, note: t('mail.reject.sender.note'), run: whenStill(id, both, (b, now) => rejectAndIgnore(b, now, false)) },
      { act: 'reject-domain', label: t('mail.reject.domain', { domain: middle(domain) }), title: `@${domain}`, note: t('mail.reject.domain.note', { domain: middle(domain) }), run: whenStill(id, both, (b, now) => rejectAndIgnore(b, now, true)) },
    );
  }
  if (ruleOffered(e)) {
    items.push('sep', { act: 'reject-rule', label: t('mail.reject.rule'), note: t('mail.ignore.title'), run: whenStill(id, ruleOffered, ruleFromRow) });
  }
  return items;
}

/** The row's second action, under «⋯» beside «Έγινε ingest (n)»: what the slot shows without it. */
function secondItems(e) {
  if (e.kind === 'manual') return [];
  const id = entryId(e);
  if (e.state === 'archived') {
    if (!e.mail_archived) return [];
    const archived = (x) => x.state === 'archived' && !!x.mail_archived;
    return [{ act: 'restore', label: t('action.restore'), note: t('mail.unarchive.title'), run: whenStill(id, archived, (b, now) => unarchiveMail(b, now.key)) }];
  }
  if (e.state === 'done') {
    const done = (x) => x.state === 'done';
    return [{ act: 'archive-done', label: t('mail.archive_done.button'), note: t('mail.archive_done.title'), run: whenStill(id, done, (b, now) => archiveDoneMail(b, now.key)) }];
  }
  return rejectMenuItems(e);
}

/** A row's menu shut: what the list held back while it was open is drawn once the operator left. */
const menuClosed = () => setTimeout(leftSoon, 0);

/** «⋯» beside «Έγινε ingest (n)». */
function moreButton(e) {
  const id = entryId(e);
  return el('div', { class: 'menu-wrap' }, menuButton(
    { class: 'btn btn-icon btn-more', 'aria-label': t('action.more'), title: t('action.more'), 'data-act': 'more' },
    el('span', { 'aria-hidden': 'true' }, '⋯'),
    () => secondItems(liveEntry(id) || e),
    { onClose: menuClosed },
  ));
}

/** «Κανόνας για τα επόμενα…» from a row's menu: the dialog of the open mail's «κανόνας…». A row
 *  that is not open has no view yet: it is loaded first (the call that opens a mail), the button
 *  busy meanwhile. The mail is not opened. */
async function ruleFromRow(button, e) {
  if (button.getAttribute('aria-busy') === 'true') return;
  let d = open && open.id === entryId(e) && detail ? detail : null;
  if (!d) {
    button.setAttribute('aria-busy', 'true');
    try {
      d = await api(`/api/mails/view?${new URLSearchParams({ kind: e.kind, key: e.key })}`);
    } catch (err) {
      toast(err.message, 'bad');
      return;
    } finally {
      button.removeAttribute('aria-busy');
    }
  }
  if (ignoreOffered(d)) await ignoreNext(d);
}

/** «Έγινε ingest (n)» of a list line (P18.28): the row's next step, in its done colour as an
 *  outline (P19.4), never filled. */
function ingestMailButton(e) {
  return el('button', {
    class: 'btn btn-state', type: 'button', title: t('desk.ingest.title'), 'data-act': 'ingest',
    // The row's entry as it is now: the button outlives refreshes that change only progress (P19.10).
    onClick: (ev) => ingestMail(ev.currentTarget, cards.get(entryId(e))?.entry || e),
  }, t('mail.ingest.button', { n: e.to_ingest }));
}

/** Every delivered video of the entry not yet marked: a mail through its own
 *  route (the server picks the videos), a link added by hand through its
 *  video's. One toast for what was done, one for what was refused, and
 *  «Αναίρεση» for each video that was marked. */
async function ingestMail(button, e) {
  const row = actOn(button);
  button.disabled = true;
  slotBusy(button, true);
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
    slotBusy(button, false);
    return;
  }
  markActed(row);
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
    // Not one mark taken back: the row is not shown as restored (undo.js, P19.3).
    return back + cleared > 0;
  }, answerAt(row));
}

/** Where a mail action answers (P19.3): in the row `id`, with its subject. */
function answerAt(id) {
  const c = id ? cards.get(id) : null;
  return { anchor: c ? c.card : null, name: (c && c.entry && c.entry.subject) || null };
}

/** «Αρχειοθέτηση» of a finished mail: the «Καθαρισμός λίστας» of one mail,
 *  so the server archives it only while it is still finished. «Αναίρεση»
 *  lists it again. */
async function archiveDoneMail(button, key) {
  const row = actOn(button);
  button.disabled = true;
  slotBusy(button, true);
  let r;
  try {
    r = await api('/api/mails/archive-finished', { method: 'POST', body: { keys: [key] } });
  } catch (e) {
    toast(e.message, 'bad');
    button.disabled = false;
    slotBusy(button, false);
    return;
  }
  markActed(row);
  afterAction();
  if (!(r?.keys || []).includes(key)) {
    // Not archived (no longer finished): nothing changed, so the slot works again.
    slotBusy(button, false);
    return;
  }
  undoToast(t('mail.archive.done'), async () => {
    try {
      await api('/api/mails/unarchive-batch', { method: 'POST', body: { keys: [key] } });
      toast(t('mail.unarchive.done'), 'ok');
    } catch (e) {
      toast(e.message, 'bad');
      afterAction();
      // Still archived: the row is not shown as restored (undo.js, P19.3).
      return false;
    }
    afterAction();
  }, answerAt(row));
}

/** The mail's «Απόρριψη ▾», or «Επαναφορά» once archived. None for a link
 *  added by hand: it is not a mail. «Απόρριψη ▾» is one control in two
 *  halves (P19.4): the word does what it always did, in one click, with no
 *  question; «▾» opens its menu. Neutral: what it does can be taken back. */
function mailButtons(kind, key, archived) {
  if (kind === 'manual') return [];
  if (archived) {
    return [el('button', {
      class: 'btn', type: 'button', title: t('mail.unarchive.title'), 'data-act': 'restore',
      onClick: (ev) => unarchiveMail(ev.currentTarget, key),
    }, t('action.restore'))];
  }
  const id = `${kind}:${key}`;
  return [el('div', { class: 'split menu-wrap' },
    el('button', {
      class: 'btn btn-split', type: 'button', title: keyTitle('mail.archive.button', 'E', 'mail.archive.title'), 'data-act': 'reject',
      'aria-keyshortcuts': 'E',
      onClick: (ev) => archiveMail(ev.currentTarget, key),
    }, t('mail.archive.button')),
    menuButton(
      { class: 'btn btn-split btn-caret', 'aria-label': t('mail.reject.menu'), title: t('mail.reject.menu'), 'data-act': 'reject-menu' },
      el('span', { 'aria-hidden': 'true' }, '▾'),
      () => { const e = liveEntry(id); return e ? rejectMenuItems(e) : []; },
      { onClose: menuClosed },
    ))];
}

/**
 * One click, no dialog: sent at once, so a running tool stops now. The
 * server says which videos it stopped and what each was doing; «Αναίρεση»
 * brings the mail back and runs again only the ones that waited or ran
 * (as removeJob in desk.js does for one video).
 *
 * `rule` (P19.5b, «Απόρριψη και αγνόηση…»): the ignore rule the same click has
 * just saved, `{ id, name, who }`. A mail that is not archived takes it back at
 * once; the receipt says it; «Αναίρεση» brings the mail back first, then takes
 * the rule back, and says what came of each.
 */
async function archiveMail(button, key, rule = null) {
  const row = actOn(button);
  button.disabled = true;
  slotBusy(button, true);
  // A plain «Απόρριψη»: its sender, for the offer on the second one today.
  const before = rule ? null : liveEntry(row);
  let r;
  try {
    r = await api('/api/mails/archive', { method: 'POST', body: { key } });
  } catch (e) {
    toast(e.message, 'bad');
    // Never a rule kept for a mail that was not rejected; the slot waits for its answer.
    if (rule) await ruleNotKept(rule);
    button.disabled = false;
    slotBusy(button, false);
    return;
  }
  markActed(row);
  // An opened mail closes first; then its row answers in its place (P19.3).
  if (open && open.id === row) close();
  afterAction();
  if (r?.already) {
    // Archived meanwhile (another desk): the rule is all this click changed, with its own «Αναίρεση».
    if (rule) ruleReceipt(rule, answerAt(row));
    return;
  }
  // The server's status before the archive, never this page's (it may be a refresh old).
  const live = (r?.jobs || []).filter((j) => j.was === 'PENDING' || j.was === 'RUNNING');
  const removed = Number(r?.removed) || 0;
  let text = removed ? tn('mail.archive.done_jobs', removed) : t('mail.archive.done');
  if (r?.delivering) text += tn('mail.archive.delivering', r.delivering);
  if (rule) text += ` ${t('mail.reject.done_rule', { who: rule.who })}`;
  // Counted and offered only for a mail with no roster journalist (`oneClickRule`).
  const sender = before && oneClickRule(before) ? senderOf(before).address : null;
  const offer = sender && countReject(sender, 1) >= 2 ? ruleOffer(before) : null;
  undoToast(text, async () => {
    try {
      await unarchiveWhenStopped(key);
    } catch (e) {
      // Still archived, and a rule made with it still holds: both said.
      toast(rule ? `${e.message} ${t('mail.reject.rule_kept')}` : e.message, 'bad');
      afterAction();
      // Still archived: the row is not shown as restored (undo.js, P19.3).
      return false;
    }
    if (sender) countReject(sender, -1);
    // Each video on its own: one that is still stopping does not keep the others back.
    let failed = null;
    for (const j of live) {
      try { await api(`/api/jobs/${j.id}/retry`, { method: 'POST' }); } catch (e) { failed = failed || e; }
    }
    if (failed) toast(failed.message, 'bad');
    else if (!rule) toast(t(live.length ? 'mail.archive.undone' : 'mail.unarchive.done'), 'ok');
    // The mail is back: now its rule (P19.5b).
    if (rule) await ruleAfterMail(rule);
    afterAction();
  }, { ...answerAt(row), extra: offer });
}

/* ------------------------------------------------------------------ *
 * «Απόρριψη και αγνόηση…» in one click (P19.5b)
 * ------------------------------------------------------------------ */

/** A long address or domain shortened in the middle, for display only. Pure. */
function middle(text, max = 36) {
  const s = String(text);
  if (s.length <= max) return s;
  const head = Math.ceil((max - 1) / 2);
  return `${s.slice(0, head)}…${s.slice(s.length - (max - 1 - head))}`;
}

/** The sender of a mail as a rule names it: its address and its domain. Pure. */
function senderOf(e) {
  const address = String((e && e.from_address) || '').trim().toLowerCase();
  return { address, domain: address.slice(address.lastIndexOf('@') + 1) };
}

/** Plain «Απόρριψη» per sender address today, for this page load only. */
const rejectsToday = new Map();
let rejectsDay = '';

/** Count a plain «Απόρριψη» of `address` (`by` -1: its «Αναίρεση»); the count today. */
function countReject(address, by) {
  const day = new Date().toDateString();
  if (day !== rejectsDay) {
    rejectsToday.clear();
    rejectsDay = day;
  }
  const n = Math.max(0, (rejectsToday.get(address) || 0) + by);
  rejectsToday.set(address, n);
  return n;
}

/** The quiet «Αγνόηση και των επόμενων» on the receipt of a second plain «Απόρριψη» of a sender
 *  today. Only an offer: no rule exists until it is pressed. */
function ruleOffer(e) {
  const { address } = senderOf(e);
  return { act: 'ignore-offer', label: t('mail.reject.offer_rule'), title: t('mail.reject.offer_rule.title', { address }), run: (b) => ignoreSenderLater(b, e) };
}

/** `POST /api/mails/ignore-rule` for the sender of `e` (no phrase: the server names it).
 *  `{ rule: { id, name, who } }` when saved; `{ refused }` (400) or nothing when not, its reason shown. */
async function saveSenderRule(e, wholeDomain) {
  const { address, domain } = senderOf(e);
  try {
    // `quick`: the server refuses a protected sender (the roster, the station's own) here; the dialog stays the way.
    const r = await api('/api/mails/ignore-rule', { method: 'POST', body: { key: e.key, whole_domain: wholeDomain, quick: true } });
    return { rule: { id: r.rule.id, name: r.rule.name || '', who: wholeDomain ? `@${domain}` : address } };
  } catch (err) {
    // No HTTP answer at all (api() throws code NETWORK): the rule may have been saved; said plainly.
    toast(err.code === 'NETWORK' ? t('mail.rule.no_answer') : err.message, 'bad');
    return { refused: err.status === 400 };
  }
}

/** «Απόρριψη και αγνόηση του {address}» / «…όλου του {domain}»: the rule first, then the same archive
 *  as «Απόρριψη». The whole slot is off meanwhile. A rule the server refuses (a transfer service, a
 *  public provider, the station's own domain, several senders…): nothing is rejected, its reason
 *  shows, and the rule dialog opens, where a phrase can narrow it. */
async function rejectAndIgnore(button, e, wholeDomain) {
  if (button.disabled) return;
  slotBusy(button, true);
  const saved = await saveSenderRule(e, wholeDomain);
  if (!saved.rule) {
    slotBusy(button, false);
    if (saved.refused) await ruleFromRow(button, e);
    return;
  }
  await archiveMail(button, e.key, saved.rule);
}

/** `POST /api/mails/ignore-rule/undo`: `{ gone, matched }`; 404 (already gone) counts as gone;
 *  otherwise (409 and the rest) `{ gone: false, message }` in the server's words. */
async function takeBackRule(id) {
  try {
    const r = await api('/api/mails/ignore-rule/undo', { method: 'POST', body: { id } });
    return { gone: true, matched: Number(r?.matched) || 0 };
  } catch (e) {
    if (e.status === 404) return { gone: true, matched: 0 };
    return { gone: false, message: e.message };
  }
}

/** The words for a rule taken back: `done`, and the mails it ignored meanwhile, which stay ignored. */
const ruleGone = (done, back) => [t(done), back.matched ? tn('mail.reject.undone_matched', back.matched) : ''].filter(Boolean).join(' ');

/** The mail was not rejected after its rule was saved: the rule is taken back at once, and the
 *  operator is told either way. */
async function ruleNotKept(rule) {
  const back = await takeBackRule(rule.id);
  if (back.gone) toast(t('mail.reject.rule_back'), 'warn');
  else toast(t('mail.reject.rule_stuck', { name: rule.name || rule.who, message: back.message }), 'bad');
}

/** «Αναίρεση» of «Απόρριψη και αγνόηση…», after the mail came back: its rule. Not known to be gone
 *  (409, no answer, a server error): the mail is back and the rule, by name, still holds; an error
 *  that stays until closed. */
async function ruleAfterMail(rule) {
  const back = await takeBackRule(rule.id);
  if (back.gone) toast(ruleGone('mail.reject.undone_rule', back), 'ok');
  else toast(`${t('mail.unarchive.done')} ${t('mail.rule.holds', { name: rule.name || rule.who, message: back.message })}`, 'bad');
}

/** «Ο κανόνας αποθηκεύτηκε.» with an «Αναίρεση» that takes back only the rule. */
function ruleReceipt(rule, where = {}) {
  undoToast(t('mail.rule.saved'), async () => {
    const back = await takeBackRule(rule.id);
    if (!back.gone) {
      toast(t('mail.rule.holds', { name: rule.name || rule.who, message: back.message }), 'bad');
      return false;
    }
    toast(ruleGone('mail.rule.undone', back), 'ok');
  }, where);
}

/** «Αγνόηση και των επόμενων» on a receipt: the sender's rule only (the mail is already rejected).
 *  Refused: its reason, and the rule dialog. */
async function ignoreSenderLater(button, e) {
  if (button.disabled) return;
  button.disabled = true;
  const saved = await saveSenderRule(e, false);
  if (!saved.rule) {
    button.disabled = false;
    if (saved.refused) await ruleFromRow(button, e);
    return;
  }
  const next = button.parentElement && button.parentElement.querySelector('[data-act="undo"]');
  const had = document.activeElement === button;
  button.remove();
  if (had && next) next.focus({ preventScroll: true });
  ruleReceipt(saved.rule);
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
  const row = actOn(button);
  button.disabled = true;
  slotBusy(button, true);
  try {
    await api('/api/mails/unarchive', { method: 'POST', body: { key } });
    markActed(row);
    toast(t('mail.unarchive.done'), 'ok');
  } catch (e) {
    toast(e.message, 'bad');
    button.disabled = false;
    slotBusy(button, false);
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
      el('button', { class: 'btn btn-state warn', type: 'button', onClick: (ev) => reprocess(ev.currentTarget, 'mail.ignored.reprocess.done') },
        icon('refresh'), t('mail.ignored.reprocess'))) : null);
}

/** «Αγνόηση και των επόμενων» (since P19.4 «κανόνας…» and the line of «Απόρριψη ▾»): a real
 *  mail with a sender address, read. Pure; a row's entry has the same fields. */
export function ignoreOffered(d) {
  return !!d && d.kind !== 'manual' && d.outcome !== 'FAILED' && String(d.from_address || '').includes('@');
}

/**
 * The dialog: the sender is the mail's own (the server takes it from the
 * stored mail, never from here); the subject phrase starts as the server's
 * proposal; a live count of the stored mails the rule matches. `d` is the
 * mail's view: the open mail's, or one a row's menu loaded (P19.4).
 */
async function ignoreNext(d) {
  const key = d.key;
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

let legendSeq = 0;

/** «Υπόμνημα» (P19.9): the colours' key behind a quiet button at the right of the text's title,
 *  shut until asked for; the button again or Escape shuts it (the focus back on the button). The
 *  key opens in the flow, as a line under the title: never cut by the opened mail's edge. */
function legend() {
  const box = el('div', { class: 'legend-pop', id: `legend-${++legendSeq}`, hidden: true }, legendNode());
  const button = el('button', {
    class: 'btn btn-quiet legend-btn', type: 'button', 'aria-expanded': 'false', 'aria-controls': box.id, 'data-act': 'legend',
  }, t('mail.legend.button'));
  const show = (on) => {
    box.hidden = !on;
    button.setAttribute('aria-expanded', String(on));
  };
  button.addEventListener('click', () => show(box.hidden));
  // Escape shuts the key, not the mail as well.
  const escape = (ev) => {
    if (ev.key !== 'Escape' || box.hidden) return;
    ev.preventDefault();
    ev.stopPropagation();
    show(false);
    button.focus();
  };
  button.addEventListener('keydown', escape);
  box.addEventListener('keydown', escape);
  return [button, box];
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
  // A card answering an action in its place keeps it, though the video was removed or archived (P19.3).
  const kept = (j) => keptInPlace(String(j.id));
  const shown = d.jobs.filter((j) => !j.removed_at || kept(j));
  const removed = d.jobs.filter((j) => j.removed_at && !kept(j) && j.removed_kind !== 'archive');
  const archived = d.jobs.filter((j) => j.removed_at && !kept(j) && j.removed_kind === 'archive');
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
      class: 'btn rail-sep', type: 'button', 'aria-expanded': String(isOpen), 'data-act': show,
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
  // A video archived or removed here hands the focus to the next video (P19.10).
  // A card with a live receipt is drawn as its receipt (P19.3): kept, never rebuilt.
  // A card's open menu shuts first (focus back to its button, which the keeper finds again, P19.6).
  closeMenuIn(rail);
  keepFocus(rail, () => rail.replaceChildren(...withReceipts(nodes)));
  reapMenu();
  rail.dataset.shape = railShape();
}

/** What, if it changes, means the rail is rebuilt rather than patched. */
function railShape() {
  return JSON.stringify([
    detail.jobs.map((j) => [j.id, j.place, !!j.removed_at, j.removed_kind, keptInPlace(String(j.id))]),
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
    // A press in its open menu (a separator too) is not a press on the card.
    if (ev.target.closest('button, input, a, summary, details, .menu')) return;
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
  // Nor under its open «Περισσότερα ▾» (P19.6): a running video's tick would shut it; the next
  // poll draws the card once it is shut. A forced redraw shuts it first (focus back to its button).
  if (!force && menuOpenIn(card)) return;
  closeMenuIn(card);
  card.dataset.sig = sig;
  card.classList.toggle('child', !!j.place.parent);
  card.classList.toggle('sel', sel);
  card.classList.toggle('off', !!j.removed_at);
  card.classList.toggle('compact', compact);
  for (const s of ROW_STATES) card.classList.toggle(rowClass(s), s === state);

  const done = j.status === 'COMPLETED' || j.status === 'COMPLETED_MANUAL';
  const name = done ? deliveredName(j) : fileName(j);
  let badge = railBadge(j);
  if (j.removed_at) badge = el('span', { class: 'badge' }, t(j.removed_kind === 'archive' ? 'mail.archived.badge' : 'mail.removed.tag'));
  const top = el('div', { class: 'jc-top' },
    statusTag(j, j.index_str),
    // The card's own button (P12.8): selects it, with its history and the link in the text;
    // on a one-line card it opens it out (P18.17).
    el('button', {
      class: 'jc-name', type: 'button', title: name, 'aria-pressed': String(sel), 'aria-expanded': String(!compact), 'data-head': true,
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
    // Any focused control of the card keeps the focus, not only its name (P19.10).
    keepFocus(card, () => card.replaceChildren(top, ...(more ? [more] : [])));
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
  keepFocus(card, () => card.replaceChildren(...parts));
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

/* A video's actions: desk.js's jobActions, the same three groups as on every tab (P19.6), on the
 * card without selecting it first (P12.4). Here they have «Άλλος σύνδεσμος…» (a review video or a
 * photo link, P15.12a), «Μετονομασία…» and «Αναίρεση ingest»; the history shows on selection. A held
 * video has none: its chip leads to its approval card. A one-line card keeps the same groups. */
function moreNode(j, sel, compact) {
  const box = el('div', { class: compact ? 'jc-more jc-compact' : 'jc-more' });
  // A video that waits for MCR says why, in the review tab's sentence: by state as well as code (P12.2).
  if (!j.removed_at && !j.done_at && needsAttention(j)) {
    box.append(el('div', { class: `jc-hint ${j.status === 'FAILED' ? 'bad' : ''}`.trim() },
      el('strong', {}, whyText(j)),
      j.error_code ? el('span', { class: 'note mono' }, t('card.code', { code: j.error_code })) : null));
  }
  const actions = jobActions(j, {
    ctx: 'mail',
    after: afterAction,
    live: () => (index && index.jobById.get(j.id)) || null,
    rename: (now) => toggleRename(now.id),
    otherLink: { open: overrideOpen.has(j.id), toggle: () => toggleOtherLink(j.id) },
  });
  if (actions) box.append(actions);
  if (renameOpen.has(j.id) && !j.removed_at && !j.done_at && canRename(j)) {
    box.append(renameForm(j, afterAction, () => repaintJob(j.id, true)));
  }
  // «Άλλος σύνδεσμος…»'s field, while its button has it open.
  if (overrideOpen.has(j.id) && actions && actions.querySelector('[data-act="other-link"]')) {
    const input = el('input', { type: 'url', class: 'mono', placeholder: t('mail.other_link.placeholder'), 'aria-label': t('mail.other_link.label') });
    const submit = async () => {
      if (await overrideJob(j, input.value, afterAction)) overrideOpen.delete(j.id);
    };
    input.addEventListener('keydown', (ev) => { if (ev.key === 'Enter') submit(); });
    box.append(el('div', { class: 'jc-override' }, el('div', { class: 'grow' }, input),
      // The same look as the review card's «Χρήση αυτού του συνδέσμου»: the amber outline (P19.9).
      el('button', { class: 'btn btn-state warn', type: 'button', onClick: submit }, t('mail.other_link.use'))));
  }
  if (sel) box.append(historyNode(j.id));
  return box.childNodes.length ? box : null;
}

/** «Μετονομασία…» (in «Περισσότερα ▾»): opens the card's own field (P12.4), focused; again, shuts it. */
function toggleRename(id) {
  if (renameOpen.has(id)) renameOpen.delete(id); else renameOpen.add(id);
  repaintJob(id, true);
  if (renameOpen.has(id)) document.getElementById(`rename-${id}`)?.focus();
}

/** «Άλλος σύνδεσμος…»: opens the card's own field, focused; again, shuts it. */
function toggleOtherLink(id) {
  if (overrideOpen.has(id)) overrideOpen.delete(id); else overrideOpen.add(id);
  repaintJob(id, true);
  if (overrideOpen.has(id)) openRoot()?.querySelector(`.jcard[data-job="${id}"] .jc-override input`)?.focus();
}

function offerCard(j, o) {
  const href = safeHref(o.url);
  // Keyed, so a focused «Λήψη και αυτού ως N» is found again after a redraw (P19.10).
  return el('div', { class: 'skipcard offer', 'data-key': `offer:${j.id}:${o.url}` },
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
  const card = el('div', { class: 'skipcard', 'data-url': l.url, 'data-key': `skip:${l.url}` },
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
      await operatorLoad();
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
  // Likewise a mail in a folded «Χωρίς βίντεο» strip (P19.2).
  if (g && g.strip && g.quiet.includes(c)) {
    foldedNow.delete(g.strip.key);
    openedDays.add(g.strip.key);
    saveDays();
  }
  if (!open || open.id !== id) toggle(id);
  applyFolds();
  c.card.scrollIntoView({ block: 'start', behavior: smooth() });
}
