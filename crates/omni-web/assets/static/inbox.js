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

import { api, el, render, fmtTime, fmtDuration, safeHref, icon } from '/static/app.js?v=11';
import { toast } from '/static/toast.js?v=30';
import {
  STAGE_TEXT, STAGE_ORDER, clock, timelineNode, limitNote, fileName, deliveredName,
  waitLine, stepTimeNode, stepIsLong, overrideJob, queueOffer, canRename,
  renameForm, renameOpen, autoDeliveredNode, sameVideoNode, jobActions,
  keepFocus, focusAddress, restoreFocus,
  menuButton, menuOpenIn, closeMenuIn, reapMenu, showOlder, pieceNote, linkTitleNode,
  ingestCopy, isCopying, copyTrouble, copySig, copyNote, startCopy, followCopies, modeChanged,
  offerUrl, waitsToday,
} from '/static/desk.js?v=47';
import { visible, undoToast, receiptFor, keptInPlace, withReceipts } from '/static/undo.js?v=31';
import {
  STATUS, jobInfo, tone, needsAttention, isDone, statusBadge, statusTag, legendNode, markNode,
  rowState, mostUrgent, rowClass, isCompactState, ROW_STATES,
} from '/static/status.js?v=30';
import { whyText } from '/static/worklist.js?v=29';
import { waitingNow, expectOwn, forgetOwn } from '/static/notify.js?v=42';
import { t, tn } from '/static/text.js?v=28';
import { navCard } from '/static/keys.js?v=28';
import { confirmDialog, formDialog } from '/static/dialog.js?v=30';
import { heldPanel, heldWhy } from '/static/approval.js?v=42';

/* ------------------------------------------------------------------ *
 * State
 * ------------------------------------------------------------------ */

const list = { filter: 'all', q: '', page: 1, perPage: 20 };
let entries = [];
let windowDays = 30;
/** The newest arrival already shown: anything newer slides in as news. */
let newestShown = null;

/** entry id -> { card, head, quick, inner, entry, place, sig, quickSig } */
const cards = new Map();
/** Day key (`YYYY-MM-DD`) -> its header: today's heading or an earlier day's bar (P19.1). */
const dayNodes = new Map();
/** The day groups on screen, newest first: { key, at, day, blocks, folds, box, cards, n, k }. */
let dayGroups = [];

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

/** One part of a mail's status, its tone's mark before the words: the state is never told by
 *  colour alone (P19.4). */
function sumPart(name, text) {
  return el('span', { class: `sum-part ${name}` }, markNode(name), text);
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
 * «↑ N νέα email», a mail that left the list stays in place, a row keeps its
 * section (every row of one is as high). Text, colours and counts still change. The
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
  if ((renderedFrozen || tipWaits) && !inList()) renderList();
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
  host.addEventListener('focusout', () => setTimeout(leftSoon, 0));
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

/** The bar's click: the held mail in, the focus on the first of them that is not in a fold
 *  (all of them are: on that fold's bar). */
function showHeld() {
  const ids = held;
  renderList({ byOperator: true });
  const shown = ids.map((id) => cards.get(id)).filter(Boolean);
  const c = shown.find((x) => x.head.offsetParent !== null);
  const fold = c ? null : dayGroups.flatMap((g) => g.folds).find((f) => shown.some((x) => f.cards.includes(x)));
  const stop = c ? c.head : fold && fold.bar;
  if (!stop) return;
  stop.focus();
  stop.scrollIntoView({ block: 'nearest', behavior: smooth() });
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
  loadTips();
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
  shownSeq = seq;
  renderFilters(data.counts || {});
  // The pager first: the list says when its last day goes on to the next page.
  paintPager(data);
  renderList({ byOperator });
  // From the data, so a mail held back in «↑ N νέα email» is counted too.
  updateUnreadBadge();
  if (open && detail) await refreshOpen();
}

/** How many pages the list has, as the server counts them. */
let pageCount = 1;

/** The pager under the list. The pages are the server's: page 1 of «Όλα» holds the whole of
 *  today, however long, so neither their number nor «a–b» follows from the page's size. */
function paintPager(data) {
  const total = data.total || 0;
  const size = data.per_page || list.perPage;
  pageCount = data.pages || Math.max(1, Math.ceil(total / size));
  const host = document.getElementById('inbox-pager');
  if (pageCount <= 1) {
    render(host);
    return;
  }
  const shown = pageRange({ ...data, total, per_page: size, whole: list.filter === 'all' && !list.q });
  const go = (p) => {
    list.page = p;
    operatorLoad();
    window.scrollTo({ top: 0, behavior: smooth() });
  };
  const button = (key, to, off) => el('button', { class: 'btn', type: 'button', disabled: off, onClick: () => go(to) }, t(key));
  const { page } = list;
  // A pressed «Επόμενη ›» keeps the focus across the redraw (P19.10).
  keepFocus(host, () => render(host, el('div', { class: 'section-head card pager' },
    el('span', { class: 'note' }, t('pager.showing', { ...shown, total })),
    el('div', { class: 'row tight' },
      button('pager.first', 1, page <= 1),
      button('pager.prev', page - 1, page <= 1),
      el('span', { class: 'note pager-page' }, t('pager.page', { page, count: pageCount })),
      button('pager.next', page + 1, page >= pageCount),
      button('pager.last', pageCount, page >= pageCount)))));
}

/** The rows of a page, «first–last»: page 1 of the whole list holds today's (the sum of
 *  `sections`) or a page of them, whichever is more; the others a page each. Pure. */
export function pageRange({ page = 1, total, per_page: size, entries: rows = [], sections, whole }) {
  const today = whole && sections ? Object.values(sections).reduce((a, b) => a + b, 0) : 0;
  const before = page <= 1 ? 0 : Math.max(today, size) + (page - 2) * size;
  return { first: Math.min(before + 1, total), last: Math.min(before + rows.length, total) };
}

/* ------------------------------------------------------------------ *
 * Filter chips
 * ------------------------------------------------------------------ */

// Each filter's name is `filter.<key>` in text.el.js.
const FILTERS = ['all', 'active', 'attention', 'done', 'empty', 'archived', 'ignored'];
/** Under «Περισσότερα ▾» while neither is pressed: what is out of the list. */
const REST = ['archived', 'ignored'];
/** filter key -> { chip, count }: built once, then changed in place (P19.10). */
const chips = new Map();
/** «Περισσότερα ▾» and its wrap. */
let moreChip = null;
/** The newest counts, for the menu's lines. */
let filterCounts = {};

function pickFilter(key) {
  if (list.filter === key) return;
  list.filter = key;
  list.page = 1;
  operatorLoad();
}

function renderFilters(counts) {
  filterCounts = counts;
  // A poll changes a count or the pressed chip, never the chips themselves:
  // a chip with the focus keeps it.
  if (!chips.size || ![...chips.values()].every((x) => x.chip.isConnected)) {
    chips.clear();
    const nodes = FILTERS.map((key) => {
      const count = el('span', { class: 'n' });
      // «Θέλουν προσοχή»: today's number, and the older ones beside it, muted (P19.7).
      const older = key === 'attention' ? el('span', { class: 'tab-older', hidden: true }) : null;
      const chip = el('button', { class: 'fchip', type: 'button', 'data-act': `filter-${key}`, onClick: () => pickFilter(key) }, t(`filter.${key}`), count, older);
      chips.set(key, { chip, count, older });
      return chip;
    });
    moreChip = el('div', { class: 'menu-wrap' }, menuButton(
      { class: 'fchip', 'data-act': 'filter-more' },
      [t('action.more'), el('span', { class: 'caret', 'aria-hidden': 'true' }, '▾')],
      () => [
        ...REST.map((key) => ({ act: `filter-${key}`, label: `${t(`filter.${key}`)} · ${filterCounts[key] ?? 0}`, run: () => pickFilter(key) })),
        'sep',
        { act: 'clean-list', label: t('mail.clean.button'), note: t('mail.clean.title'), run: (b) => cleanList(b) },
      ],
    ));
    render('inbox-filters', nodes, moreChip);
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
  // The two of «Περισσότερα ▾» stand as chips while one of them is pressed.
  const out = REST.includes(list.filter);
  for (const key of REST) if (chips.get(key).chip.hidden === out) chips.get(key).chip.hidden = !out;
  const hadFocus = moreChip.contains(document.activeElement);
  if (moreChip.hidden !== out) moreChip.hidden = out;
  if (out && hadFocus) chips.get(list.filter).chip.focus({ preventScroll: true });
}

/* ------------------------------------------------------------------ *
 * The list
 *
 * Today under «Όλα» is grouped by what each mail needs (P22.2): the server's
 * `section`. Four sections stand open, each one surface; «Τελείωσαν» and
 * «Χωρίς βίντεο» are folded lines under them. An earlier day is one bar and,
 * opened, one surface newest first, with its «Χωρίς βίντεο» line. A filter or
 * a search: the same days, with no sections and no folds.
 * ------------------------------------------------------------------ */

/** Today's sections, in order (their names are `section.<name>` in text.el.js). */
const SECTIONS = ['needs', 'ask', 'active', 'ready'];
/** The folded ones, after them. */
const FOLDS = ['finished', 'novideo'];
/** The dot before a section's name; the name says the same in words. */
const SECTION_DOT = { needs: 'warn', active: 'info', ready: 'ok' };

/** How the list is grouped now: 'sections' (today by need), 'days' (an older
 *  server, whose entries have no `section`: each day newest first, its mail
 *  without video folded) or 'plain' (a filter or a search: nothing folded). */
function listMode() {
  if (list.filter !== 'all' || list.q) return 'plain';
  return entries.every((e) => e.section) ? 'sections' : 'days';
}

/** The day entry `e` is listed under. The server's `today` decides: a mail of
 *  yesterday whose video MCR retried today is today's work. */
const dayOf = (e) => (e.today ? dayKey(new Date()) : dayKey(e.at));

/** Where entry `e` belongs by its data: its day, and the group of rows in it. */
function homeOf(e, mode) {
  const day = dayOf(e);
  if (mode === 'plain') return { day, sec: 'all' };
  if (mode === 'sections' && day === dayKey(new Date())) {
    // A section this page does not know yet (a newer server) is shown, never hidden.
    return { day, sec: SECTIONS.includes(e.section) || FOLDS.includes(e.section) ? e.section : 'needs' };
  }
  return { day, sec: quietMail(e) ? 'novideo' : 'all' };
}

/** Where row `c` is drawn. While the list holds still (`still`, P19.10), while
 *  its receipt stands in its place (P19.3) and while it is open, a row keeps
 *  the place it has; except that a mail that needs MCR never stays hidden in
 *  a fold. */
function placeOf(c, mode, still) {
  const home = homeOf(c.entry, mode);
  const id = entryId(c.entry);
  const keeps = still || keptInPlace(id) || (!!open && open.id === id);
  if (!keeps || !c.place || c.place.mode !== mode) return { ...home, mode };
  const fold = FOLDS.includes(c.place.sec) ? blocks.get(`${c.place.day}:${c.place.sec}`) : null;
  const mustShow = c.entry.section ? needsMcr(c.entry) : !quietMail(c.entry);
  if (fold && fold.rows.hidden && mustShow) return { ...home, mode };
  return c.place;
}

/** Newest first; a mail with no date last. */
const byNewest = (a, b) => (Date.parse(b.entry.at || '') || 0) - (Date.parse(a.entry.at || '') || 0);
/** «Χωρίς βίντεο»: what the desk advises to reject comes first. */
const byAdvice = (a, b) => (b.entry.advice ? 1 : 0) - (a.entry.advice ? 1 : 0) || byNewest(a, b);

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
  const mode = listMode();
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
      if (e.urgent || applied.has(id)) placeByDate(order, e, mode);
      else waiting.push(id);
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
      placeByDate(order, e, mode);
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
    blocks.clear();
    dayGroups = [];
    shownOrder = [];
    render(host, el('div', { class: 'card center' }, list.q || list.filter !== 'all'
      ? t('mail.list.no_match')
      : t('mail.list.empty', { n: windowDays })));
    reapMenu();
    return;
  }
  const hadFocus = host.contains(document.activeElement);
  const wanted = [newWrap];
  const tipped = tipNode(mode === 'sections');
  if (tipped) wanted.push(tipped);
  /** The boxes to fill: [box, its cards]. */
  const fills = [];
  if (above) {
    const b = rowsBlock('open', 'all');
    fills.push([b.rows, [cards.get(above)]]);
    wanted.push(openHead(), b.node);
  }
  // Each day's counts come from the data, held mail included (P19.10).
  const perDay = new Map();
  for (const e of entries) {
    const d = perDay.get(dayOf(e)) || { n: 0, k: 0 };
    d.n += 1;
    if (needsMcr(e)) d.k += 1;
    perDay.set(dayOf(e), d);
  }
  const ids = new Set(order.map(entryId));
  if (above) ids.add(above);
  const days = new Map();
  for (const e of order) {
    const id = entryId(e);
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
    c.place = placeOf(c, mode, frozen && !applied.has(id));
    paintHead(c);
    // One group per day, whatever the order the rows come in: a day's header is one node.
    let g = days.get(c.place.day);
    if (!g) {
      g = { key: c.place.day, at: e.at, day: null, secs: new Map(), blocks: [], folds: [], box: null, cards: [], n: 0, k: 0 };
      days.set(g.key, g);
    }
    if (!g.secs.has(c.place.sec)) g.secs.set(c.place.sec, []);
    g.secs.get(c.place.sec).push(c);
  }
  const rank = (g) => (g.key === 'none' ? '' : g.key);
  const groups = [...days.values()].sort((a, b) => (rank(a) < rank(b) ? 1 : -1));
  const more = list.page < pageCount;
  groups.forEach((g, i) => {
    const isToday = g.key === today;
    // While the list holds still its rows are in the order they are on screen.
    if (!frozen) for (const [sec, cs] of g.secs) cs.sort(sec === 'novideo' ? byAdvice : byNewest);
    Object.assign(g, perDay.get(g.key) || { n: [...g.secs.values()].flat().length, k: 0 });
    g.day = dayNode(g.key, isToday);
    wanted.push(g.day.node);
    for (const sec of [...SECTIONS, 'all']) {
      if (!g.secs.has(sec)) continue;
      const b = rowsBlock(g.key, sec);
      b.cards = g.secs.get(sec);
      g.blocks.push(b);
      fills.push([b.rows, b.cards]);
      paintSection(b);
      wanted.push(b.node);
    }
    if (isToday && mode === 'sections' && !g.blocks.length) wanted.push(calmNode());
    for (const sec of FOLDS) {
      if (!g.secs.has(sec)) continue;
      const f = foldNode(g.key, sec);
      f.cards = g.secs.get(sec);
      g.folds.push(f);
      fills.push([f.rows, f.cards]);
      paintFold(f);
    }
    if (g.folds.length) {
      // The folds of a day share one surface.
      g.box = foldsBox(g.key);
      reconcile(g.box, g.folds.map((f) => f.node));
      wanted.push(g.box);
    }
    g.cards = [...g.blocks, ...g.folds].flatMap((b) => b.cards);
    paintDay(g, isToday ? t('day.today') : dayLabel(g.at), // Page 1 holds the whole of today (P22.1): only an earlier day goes on.
      more && i === groups.length - 1 && !isToday);
  });
  const used = new Set(above ? ['open:all'] : []);
  for (const g of groups) {
    for (const b of [...g.blocks, ...g.folds]) used.add(b.key);
    if (g.box) used.add(`${g.key}:folds`);
  }
  for (const key of [...blocks.keys()]) if (!used.has(key)) blocks.delete(key);
  for (const id of [...cards.keys()]) {
    if (!ids.has(id) && !(open && open.id === id)) {
      forgetCard(cards.get(id));
      cards.delete(id);
    }
  }
  dayGroups = groups;
  // As drawn, top to bottom: the order the list holds while the operator is in it.
  shownOrder = [...(above ? [above] : []), ...groups.flatMap((g) => g.cards.map((c) => c.card.dataset.id))];
  openAbove = above;
  applyFolds({ byOperator });
  // The focus stays on its control, or its row's head; a row the operator
  // removed hands it to the next row's head (the previous one at the end).
  const addr = focusAddress(host) || (applied.size ? actedFocus : null);
  // A row with a live receipt is drawn as its receipt (P19.3): kept, never rebuilt.
  for (const [box, cs] of fills) reconcile(box, withReceipts(cs.map((c) => c.card)));
  reconcile(host, wanted);
  restoreFocus(host, addr);
  // What had the focus is gone with no row to take it (a fold's button, the suggestion's line).
  if (hadFocus && document.activeElement === document.body) firstStop(host)?.focus({ preventScroll: true });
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

/** The first row or bar of `host` on screen. */
const firstStop = (host) => [...host.querySelectorAll('[data-nav]')].find((n) => n.offsetParent !== null) || null;

/** Put entry `e` into `order` at its time among the rows of its own group: after every one as new or newer. */
function placeByDate(order, e, mode) {
  const where = (x) => {
    const p = cards.get(entryId(x))?.place || homeOf(x, mode);
    return `${p.day}:${p.sec}`;
  };
  const mine = where(e);
  const at = Date.parse(e.at || '');
  let last = -1;
  for (let i = 0; i < order.length; i += 1) {
    if (where(order[i]) !== mine) continue;
    if (!(Date.parse(order[i].at || '') >= at)) {
      order.splice(i, 0, e);
      return;
    }
    last = i;
  }
  order.splice(last < 0 ? order.length : last + 1, 0, e);
}

/** A mail's `state` that needs MCR (an older server gives no `section`). */
const NEEDS_MCR = new Set(['attention', 'approval', 'failed']);
/** The mail needs MCR: what «Θέλουν εσάς» holds and an earlier day's bar counts. */
const needsMcr = (e) => (e.section ? e.section === 'needs' : NEEDS_MCR.has(e.state));

let openHeadNode = null;
/** «Ανοιχτό»: the heading over the open mail when it is not on this page. */
function openHead() {
  if (!openHeadNode) openHeadNode = el('div', { class: 'ib-day' }, t('day.open'));
  return openHeadNode;
}

let calm = null;
/** «Τίποτα δεν περιμένει εσάς.»: today's four open sections are empty. */
function calmNode() {
  if (!calm) calm = el('p', { class: 'ib-calm' }, markNode('ok'), t('inbox.calm'));
  return calm;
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
    // «Θέλουν εσάς» has a count of its own: the heading says it only when there are no sections.
    const say = g.k && !g.secs.has('needs');
    setText(d.sum, say ? `${t('day.count', { n: g.n })} · ${tn('day.attention', g.k)}` : t('day.count', { n: g.n }));
    return;
  }
  setText(d.count, t('day.count', { n: g.n }));
  d.att.hidden = g.k === 0;
  setText(d.attText, tn('day.attention', g.k));
  const controls = [...g.blocks.map((b) => b.node), ...(g.box ? [g.box] : [])].map((n) => n.id).join(' ');
  if (d.node.getAttribute('aria-controls') !== controls) d.node.setAttribute('aria-controls', controls);
}

/** The groups of rows on screen, kept across refreshes: `<day>:<section>` -> its nodes. */
const blocks = new Map();

/** The rows on screen of a group, without the ones that are only a receipt now. */
const liveCards = (b) => b.cards.filter((c) => !receiptFor(c.card.dataset.id));

/** The surface of day `day`'s rows in section `sec`: today's sections have a heading and are
 *  regions named by it; 'all' (an earlier day, a filter, a search) is the surface alone. */
function rowsBlock(day, sec) {
  const key = `${day}:${sec}`;
  let b = blocks.get(key);
  if (b) return b;
  const rows = el('div', { class: 'ib-panel', 'data-sec': sec });
  if (sec === 'all') {
    rows.id = `ib-${day}-all`;
    b = { key, sec, node: rows, rows, count: null, cards: [] };
  } else {
    const title = el('h2', { class: 'sec-title', id: `sec-${day}-${sec}` }, t(`section.${sec}`));
    const count = el('span', { class: 'sec-count' });
    const node = el('section', { class: 'ib-sec', id: `ib-${day}-${sec}`, 'aria-labelledby': title.id },
      el('div', { class: 'sec-head' },
        SECTION_DOT[sec] ? el('span', { class: `dot ${SECTION_DOT[sec]}`, 'aria-hidden': 'true' }) : null,
        title, count, sec === 'ask' ? el('span', { class: 'sec-hint' }, t('section.ask.hint')) : null),
      rows);
    b = { key, sec, node, rows, count, cards: [] };
  }
  blocks.set(key, b);
  return b;
}

function paintSection(b) {
  if (b.count) setText(b.count, String(liveCards(b).length));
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

/** Day (or fold) `g` holds the open mail, or the one `openMail` is loading. */
const holdsOpenMail = (g) => g.cards.some((c) => c.entry && ((open && open.id === entryId(c.entry)) || focus === entryId(c.entry)));
/** The keyboard focus is on one of the rows of `g` (or on the receipt standing for one, P19.3). */
const holdsFocus = (g) => g.cards.some((c) => c.card.contains(document.activeElement)
  || !!receiptFor(c.card.dataset.id)?.contains(document.activeElement));

/** Show or hide each day's mails, in place: no row is rebuilt.
 *
 *  The one guard: only the operator folds a day that is showing (a click on
 *  its bar, a page load, a filter or a search they changed). Any other call
 *  (the 5 s poll, a job event, closing a mail) leaves a showing day open and
 *  remembers it; under the operator's own change a day still holding the
 *  focus or the open mail stays open, remembered too. A receipt in a folded
 *  day goes on in the strip (undo.js). */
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
    for (const node of [...g.blocks.map((b) => b.node), ...(g.box ? [g.box] : [])]) {
      if (node.hidden === show) node.hidden = !show;
    }
    for (const f of g.folds) if (applyFold(f, byOperator)) remembered = true;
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
 * The folds: «Τελείωσαν» and «Χωρίς βίντεο» (P19.2, P22.2). One line each,
 * shut until asked for; the nightly archive takes what is in them. Whether
 * one is open is remembered with the days (`openedDays`, by its key).
 * ------------------------------------------------------------------ */

/** A mail that needs no action: the server's «Χωρίς βίντεο». From an older server: no
 *  video, no journalist of the roster, and no link its view offers to download. */
const quietMail = (e) => (e.section
  ? e.section === 'novideo'
  : e.state === 'empty' && noJournalist(e) && e.open_links === 0 && e.other_links === 0);

/** The surface the folds of day `day` share. */
function foldsBox(day) {
  const key = `${day}:folds`;
  let box = blocks.get(key);
  if (!box) {
    box = el('div', { class: 'ib-panel ib-folds', id: `ib-${day}-folds` });
    blocks.set(key, box);
  }
  return box;
}

/** The fold `sec` of day `day`: a bar like a day's (J/K stop on it), its one act beside it
 *  (a button holds no button) and the box of its rows. */
function foldNode(day, sec) {
  const key = `${day}:${sec}`;
  let f = blocks.get(key);
  if (f) return f;
  const title = el('span', { class: 'sec-title', id: `sec-${day}-${sec}` }, t(`section.${sec}`));
  const count = el('span', { class: 'sec-count' });
  const who = el('span', { class: 'fold-who' });
  const fresh = newDot();
  const rows = el('div', { class: 'fold-rows', id: `ib-${day}-${sec}`, 'data-sec': sec, hidden: true });
  const bar = el('button', {
    class: 'day-bar fold-bar', type: 'button', 'aria-expanded': 'false', 'aria-controls': rows.id,
    'data-act': `fold-${sec}-${day}`, onClick: () => flipFold(key),
  }, el('span', { class: 'db-chev', 'aria-hidden': 'true' }, '▸'), title, count, fresh, who);
  navCard(bar);
  const act = el('button', { class: 'btn btn-quiet fold-act', type: 'button', 'data-act': `fold-act-${sec}-${day}`, hidden: true });
  f = { key, sec, bar, rows, count, who, whoText: null, fresh, act, cards: [], node: null };
  act.addEventListener('click', () => (sec === 'finished' ? cleanFold(f) : dismissAdvised(f)));
  f.node = el('section', { class: 'ib-fold', 'aria-labelledby': title.id }, el('div', { class: 'fold-line' }, bar, act), rows);
  blocks.set(key, f);
  return f;
}

/** The mails of fold `f` its button acts on, as they are on screen now: in «Χωρίς βίντεο»
 *  the ones the desk is sure about, as many as one request takes; else every one. */
function foldKeys(f) {
  // A row may still stand in the fold though its mail moved on (open, or the list holds still):
  // «Αναίρεση ingest» makes it ready again, and it must not go with the finished ones.
  const mails = liveCards(f).map((c) => c.entry).filter((e) => e.kind === 'mail');
  if (f.sec !== 'novideo') return mails.filter((e) => e.section === 'finished').map((e) => e.key);
  return mails.filter((e) => e.advice && e.advice.sure).slice(0, MAX_ADVISED).map((e) => e.key);
}
/** The server's limit for one `dismiss-advised` (mail_advice.rs). */
const MAX_ADVISED = 200;

/** A fold's words: how many mails, who sent them (three names at most), a dot while one is
 *  unread, and its button. From the rows on screen (held new mail is counted in «↑ N νέα email»). */
function paintFold(f) {
  const mails = liveCards(f).map((c) => c.entry);
  setText(f.count, String(mails.length));
  const names = [...new Set(mails.map(senderName))];
  const text = names.join('\n');
  if (f.whoText !== text) {
    f.whoText = text;
    f.who.title = names.join(', ');
    const parts = names.slice(0, 3).map((n, i) => el('span', {}, i ? `, ${n}` : n));
    if (names.length > 3) parts.push(el('span', {}, ', …'));
    f.who.replaceChildren(...parts);
  }
  const unread = mails.some(isUnread);
  if (f.fresh.hidden === unread) f.fresh.hidden = !unread;
  const n = foldKeys(f).length;
  setText(f.act, f.sec === 'finished' ? t('mail.clean.fold') : tn('mail.advised.button', n));
  f.act.title = t(f.sec === 'finished' ? 'mail.clean.fold.title' : 'mail.advised.title');
  // The button goes with the focus on it: to its bar.
  if (n === 0 && document.activeElement === f.act) f.bar.focus({ preventScroll: true });
  if (f.act.hidden !== (n === 0)) f.act.hidden = n === 0;
}

/** Whether fold `f` shows its rows: when it holds the open or sought mail or the
 *  keyboard focus, otherwise only when the operator opened it. Folded by default. */
function foldShown(f) {
  if (holdsOpenMail(f) || holdsFocus(f)) return true;
  return openedDays.has(f.key);
}

/** Fold or show `f` in place. The guard of the days: a refresh never folds one that
 *  is showing, it remembers it (true then). */
function applyFold(f, byOperator) {
  let show = foldShown(f);
  let remembered = false;
  const wasShown = f.bar.isConnected && f.bar.getAttribute('aria-expanded') === 'true';
  if (wasShown && !show && !byOperator) {
    openedDays.add(f.key);
    remembered = true;
    show = true;
  }
  if (f.rows.hidden === show) f.rows.hidden = !show;
  const expanded = String(show);
  if (f.bar.getAttribute('aria-expanded') !== expanded) f.bar.setAttribute('aria-expanded', expanded);
  return remembered;
}

/** A click on a fold's bar. Folding it over the open mail closes the mail first. */
function flipFold(key) {
  const f = dayGroups.flatMap((g) => g.folds).find((x) => x.key === key);
  if (!f) return;
  if (foldShown(f)) {
    if (open && f.cards.some((c) => c.card.dataset.id === open.id)) close({ keepDay: false });
    openedDays.delete(key);
  } else {
    openedDays.add(key);
  }
  saveDays();
  applyFolds({ byOperator: true });
}

/** «Απόρριψη N προτεινόμενων»: exactly the sure mails on screen at the click. The server judges
 *  each again and leaves one that changed; one receipt says both, its «Αναίρεση» lists them again. */
async function dismissAdvised(f) {
  forgetOwn();
  if (f.act.getAttribute('aria-busy') === 'true') return;
  const keys = foldKeys(f);
  if (!keys.length) return;
  // Not `disabled`: the button keeps the focus while the server answers.
  f.act.setAttribute('aria-busy', 'true');
  let r;
  try {
    r = await api('/api/mails/dismiss-advised', { method: 'POST', body: { keys } });
  } catch (e) {
    toast(e.message, 'bad');
    return;
  } finally {
    f.act.removeAttribute('aria-busy');
  }
  const done = r?.done || [];
  const skipped = (r?.skipped || []).length;
  // An opened one closes first, as with «Απόρριψη».
  if (open && done.includes(open.key)) close();
  for (const key of done) markActed(`mail:${key}`);
  offerTip(r?.suggestion);
  afterAction();
  const left = skipped ? tn('mail.advised.skipped', skipped) : '';
  if (!done.length) {
    if (left) toast(left, 'warn');
    return;
  }
  undoBatch(done, [tn('mail.advised.done', done.length), left].filter(Boolean).join(' · '));
}

/* ------------------------------------------------------------------ *
 * The suggested rule (P22.2): one line above the sections, after MCR
 * rejected the same kind of mail again and again. No rule exists until it
 * is accepted; «Όχι» keeps it away (the server remembers).
 * ------------------------------------------------------------------ */

/** The server's suggestions, the one to show first. */
let tips = [];
/** The line on screen: { s, sig, node }. */
let tip = null;
/** A line waits for the operator to leave the list, as new mail does (P19.10). */
let tipWaits = false;

const sameTip = (a, b) => a.sender === b.sender && (a.phrase || '') === (b.phrase || '');

async function loadTips() {
  try {
    const r = await api('/api/mails/suggestions');
    tips = (r && r.suggestions) || [];
  } catch {
    return; // Only an offer: the next page load asks again.
  }
  // Before the first list it is drawn with it.
  if (shownSeq > 0) renderList();
}

/** The suggestion a rejection's answer carries: shown next. */
function offerTip(s) {
  if (s) tips = [s, ...tips.filter((x) => !sameTip(x, s))];
}

/** Suggestion `s` was answered: its line goes at once. */
function dropTip(s) {
  tips = tips.filter((x) => !sameTip(x, s));
  renderList();
}

/** The one line to draw (`on`: today's sections are on screen), or null. It never comes or
 *  changes while the operator is in the list; an answered one goes at once. */
function tipNode(on) {
  const want = on ? tips[0] || null : null;
  const sig = want && JSON.stringify([want.sender, want.phrase, want.dismissed]);
  if (!on || (tip && !tips.some((s) => sameTip(s, tip.s)))) tip = null;
  if (!want || (tip && tip.sig === sig)) {
    tipWaits = false;
    return tip ? tip.node : null;
  }
  tipWaits = inList();
  if (!tipWaits) tip = { s: want, sig, node: makeTip(want) };
  return tip ? tip.node : null;
}

function makeTip(s) {
  const words = t(s.phrase ? 'mail.tip.phrase' : 'mail.tip', { n: s.dismissed, phrase: s.phrase || '' });
  const [before, after = ''] = words.split('{name}');
  const button = (name, cls, act) => el('button', { class: `btn ${cls}`, type: 'button', 'data-act': `tip-${name}`, onClick: () => act(s, node) }, t(`mail.tip.${name}`));
  const node = el('div', { class: 'ib-tip', role: 'status' },
    el('span', { class: 'tip-text' }, before, el('b', { title: s.sender }, s.sender_name || s.sender), after),
    el('span', { class: 'tip-acts' }, button('yes', 'tip-yes', acceptTip), button('what', 'btn-quiet', previewTip), button('no', 'btn-quiet', declineTip)));
  return node;
}

/** One request at a time for the line's buttons. */
function tipBusy(node, on) {
  for (const b of node.querySelectorAll('button')) b.disabled = on;
}

/** «Ναι, να αγνοούνται»: the rule, with the undo of every rule. Refused: its reason, and the dialog. */
async function acceptTip(s, node) {
  tipBusy(node, true);
  const saved = await saveSenderRule({ key: s.last_key, from_address: s.sender }, false, s.phrase);
  tipBusy(node, false);
  if (saved.rule) {
    dropTip(s);
    ruleReceipt(saved.rule);
  } else if (saved.refused) {
    await previewTip(s);
  }
}

/** «Τι θα άλλαζε;»: the rule dialog with the suggestion filled in and its count. */
async function previewTip(s) {
  if (await ignoreNext({ key: s.last_key, from_address: s.sender }, s.phrase || '')) dropTip(s);
}

async function declineTip(s, node) {
  tipBusy(node, true);
  try {
    await api('/api/mails/suggestions/decline', { method: 'POST', body: { sender: s.sender, phrase: s.phrase || null } });
  } catch (e) {
    toast(e.message, 'bad');
    tipBusy(node, false);
    return;
  }
  dropTip(s);
}

/** Put exactly `wanted` in `host`, in that order. A node that stays is never taken out: a video
 *  playing in it goes on (P28.3). One that changes place is moved whole where the browser can. */
function reconcile(host, wanted) {
  const stay = new Set(wanted);
  for (const node of [...host.childNodes]) if (!stay.has(node)) node.remove();
  let cur = host.firstChild;
  for (const node of wanted) {
    if (node === cur) {
      cur = cur.nextSibling;
      continue;
    }
    if (host.moveBefore && host.isConnected && node.isConnected) host.moveBefore(node, cur);
    else host.insertBefore(node, cur);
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
  // `data-key`: the row's address for the focus kept across redraws (desk.js, P19.10).
  const card = el('article', { class: 'mail', 'data-id': id, 'data-key': id });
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
  // `place`: its day and section on screen (`placeOf`).
  return { card, head, quick, inner, entry: null, place: null, sig: '', quickSig: '' };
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

/** The cyan dot of what was not opened yet, with its word for a screen reader. */
const newDot = () => el('span', { class: 'new-dot' }, el('span', { class: 'visually-hidden' }, t('mail.new')));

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

/** Who a mail is from, as its row says it (and a fold's bar). */
function senderName(e) {
  if (e.kind === 'manual') return t('mail.manual_by', { name: e.added_by_name || 'MCR' });
  return e.from_name || e.from_address || t('mail.unknown_sender');
}

/** The row shows «χωρίς δημοσιογράφο»: a mail (not a manual link, not an
 *  unreadable one) filed under no journalist of the roster. */
function noJournalist(e) {
  return e.kind !== 'manual' && e.state !== 'failed' && (!e.journalist || e.journalist === 'MCR');
}

/** `21:40`, whatever the browser's own habit is. */
function hhmm(at) {
  const d = at ? new Date(at) : null;
  if (!d || Number.isNaN(d.getTime())) return '—';
  const p = (n) => String(n).padStart(2, '0');
  return `${p(d.getHours())}:${p(d.getMinutes())}`;
}

/** The time of `at` in a list of day `day`; one of another day says which:
 *  «χθες 22:10», «19/12 22:10». */
function timeIn(at, day) {
  const key = dayKey(at);
  if (key === 'none' || key === day) return hhmm(at);
  const now = new Date();
  const yesterday = dayKey(new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1));
  return `${key === yesterday ? t('day.yesterday.short') : key.slice(5).split('-').reverse().join('/')} ${hhmm(at)}`;
}

/** Paint a mail's row: one line, as high as every row of its section, so a
 *  refresh changes its words and colours and never the rows under it (P19.10). */
function paintHead(c) {
  const e = c.entry;
  if (!e) return;
  const id = entryId(e);
  const isOpen = !!open && open.id === id;
  const unread = isUnread(e);
  const row = entryRowState(e);
  c.card.dataset.state = e.state;
  for (const s of ROW_STATES) c.card.classList.toggle(rowClass(s), s === row);
  // Colour is rationed (P22.2): only what needs MCR, and what is ready for ingest, has any.
  c.card.classList.toggle('needs', needsMcr(e));
  c.card.classList.toggle('ready', isReady(e));
  c.card.classList.toggle('unread', unread);
  c.card.classList.toggle('ignored', e.state === 'ignored');
  c.card.classList.toggle('archived', e.state === 'archived');
  c.card.classList.toggle('open', isOpen);
  c.head.setAttribute('aria-expanded', String(isOpen));
  const time = timeIn(e.at, c.place ? c.place.day : dayOf(e));
  const titled = !!c.place && c.place.sec === 'novideo';
  const sig = JSON.stringify([e.subject, e.from_name, e.from_address, e.journalist, e.how, e.group_code, e.urgent,
    e.state, e.outcome, e.preview, e.video_name, e.attachments, e.added_by_name, e.jobs, unread, time, e.ignored_rule,
    isOpen, titled, e.mail_archived, e.archived_jobs, e.to_ingest, e.ingested, e.open_links, e.other_links,
    e.section, e.advice, e.dismissed, ingestCopy(), copyingOf(e)]);
  if (sig === c.sig) return;
  c.sig = sig;
  // The quick buttons are rebuilt only when the set of them changes, never on
  // a video's progress, and a focused one keeps the focus (P19.10). Their open
  // menu stays across every other redraw; a rebuild shuts it first (P19.4).
  const quickSig = JSON.stringify([e.kind, e.key, e.state, e.mail_archived, e.to_ingest, e.advice, ingestCopy(), copyingOf(e)]);
  if (quickSig !== c.quickSig) {
    c.quickSig = quickSig;
    closeMenuIn(c.quick);
    keepFocus(c.card, () => c.quick.replaceChildren(...quickButtons(e)));
  }

  const status = rowStatus(e, titled);
  c.head.replaceChildren(
    el('span', { class: 'mail-time', title: fmtTime(e.at) }, time),
    el('span', { class: 'mail-who' },
      el('span', { class: 'who-line' },
        unread ? newDot() : null,
        el('span', { class: 'who', title: e.from_address || '' }, senderName(e))),
      whoSub(e, isOpen)),
    subjectLine(e),
    el('span', { class: 'mail-status', title: statusTitle(e) },
      status.main ? el('span', { class: 'mail-sum' }, status.main) : null,
      status.more && status.more.length ? el('span', { class: 'mail-more' }, status.more) : null),
  );
  // The opened mail's heading follows its row's new line (P19.9).
  if (isOpen) watchTitle();
}

/** Under the sender, small and dim: the journalist the files are named after, and the group.
 *  With no journalist the opened mail says it in amber, a row in the list in plain words. */
function whoSub(e, isOpen) {
  const parts = [];
  if (noJournalist(e)) {
    parts.push(isOpen
      ? el('span', { class: 'badge warn', title: t('mail.no_journalist.title') }, t('mail.no_journalist'))
      : el('span', { title: t('mail.no_journalist.title') }, t('mail.no_journalist.row')));
  } else if (e.state !== 'failed' && e.journalist && e.journalist !== 'MCR') {
    parts.push(el('span', { title: e.how ? t('mail.journalist.title', { how: e.how }) : null }, e.journalist));
  }
  if (e.group_code) parts.push(el('span', { title: hooks.groupName(e.group_code) }, e.group_code));
  return parts.length ? el('span', { class: 'who-sub' }, parts.flatMap((p, i) => (i ? [' · ', p] : [p]))) : null;
}

/** `text` with each link as its site alone, a site once in a row: a long address says nothing at a glance. */
function shortLinks(text) {
  const sites = text.replace(/(?:https?:\/\/)?(?:www\.)?((?:[a-z0-9-]+\.)+[a-z]{2,})\/\S*/gi, '$1');
  return sites.replace(/(\b(?:[a-z0-9-]+\.)+[a-z]{2,})(?:\s+\1\b)+/gi, '$1').trim();
}

/** The subject and, after it on the same line, how the text starts. With no subject the text's
 *  first words stand in its place, in regular weight. The preview is for the eye only: the row's
 *  name for a screen reader stays short. */
function subjectLine(e) {
  const subject = e.subject || '';
  const text = shortLinks(e.preview || '');
  const preview = subject ? text : e.video_name || text;
  // The line cuts a long subject: the whole of it on pointing (and as the opened mail's heading).
  const words = subject || !preview
    ? el('span', { class: 'mail-subject', title: subject }, subject || t('mail.no_subject'))
    : el('span', { class: 'mail-subject none', title: t('mail.no_subject.title') }, preview);
  return el('span', { class: 'mail-line' },
    e.urgent ? el('span', { class: 'badge bad' }, t('mail.urgent')) : null,
    words,
    subject && preview ? el('span', { class: 'mail-preview', 'aria-hidden': 'true' }, preview) : null,
    e.attachments ? el('span', { class: 'clip', title: t('mail.attachments') }, icon('paperclip'), String(e.attachments)) : null);
}

/** Delivered videos of it wait for «Έγινε ingest», and nothing else does. */
const isReady = (e) => (e.section ? e.section === 'ready' : e.state === 'done' && e.to_ingest > 0);

/** How many of a mail's videos are being copied to Dalet now (P27.1); `to_ingest` counts them too. */
const copyingOf = (e) => (e.jobs || []).filter(isCopying).length;

/** On pointing at the row's status: each video and its state, or the line the row may cut. */
function statusTitle(e) {
  if (e.state === 'archived') return archivedText(e);
  if (e.state === 'ignored') return e.ignored_rule || null;
  return (e.jobs || []).slice(0, 20).map((j) => `${j.index_str}: ${shortStatus(j)}`).join(' · ') || null;
}

/** What of a mail's videos needs MCR, most urgent first: [tone, words, which videos]. */
const NEEDS = [
  ['bad', 'mail.need.failed', (j) => tone(j) === 'bad'],
  ['approval', 'mail.need.approval', (j) => tone(j) === 'approval'],
  ['warn', 'mail.need.check', (j) => tone(j) === 'warn' && j.status !== 'MANUAL_DOWNLOAD'],
  ['warn', 'mail.need.manual', (j) => j.status === 'MANUAL_DOWNLOAD'],
];

/** A row's status: `main`, the one thing to read, and `more`, dim under it. Each part has its
 *  mark (P19.4); the colour is the row's (app.css). `titled`: the fold's name says already that
 *  there is no video. */
function rowStatus(e, titled) {
  if (e.state === 'failed') return { main: [sumPart('bad', t('mail.unread_failed'))], more: [t('mail.unread_failed.hint')] };
  if (e.state === 'ignored') return { main: [t('mail.ignored.by', { name: e.ignored_rule || '' })] };
  if (e.state === 'archived') return { main: [archivedText(e)] };
  if (e.advice) return { main: [t(`mail.advice.${e.advice.code}`)] };
  const js = e.jobs || [];
  const total = js.length;
  if (!total) {
    // Links MCR may well want (P19.2): said. Unlikely ones (`other_links`, a front page): not.
    if (e.open_links > 0) return { main: [sumPart('warn', tn('mail.sum.open_links', e.open_links))], more: [t('mail.sum.open_links.hint')] };
    // Its links past the limit wait for MCR.
    if (needsMcr(e)) return { main: [sumPart('warn', t('mail.need.check'))] };
    if (e.outcome === 'PHOTOS_ONLY') return { main: [t('mail.photos_only')] };
    return { main: titled || e.section === 'ask' ? null : [t('mail.no_video')] };
  }
  const c = { ok: 0, run: 0, wait: 0, off: 0, photo: 0, ingested: 0 };
  // One on its way to Dalet is said by `onWay` below, never among the delivered too.
  for (const j of js) if (tone(j) in c && !isCopying(j)) c[tone(j)] += 1;
  const part = (name, key) => (c[name] ? [sumPart(name, tn(key, c[name]))] : []);
  const working = [...part('run', 'mail.sum.run'), ...part('wait', 'mail.sum.wait')];
  const rest = [...part('ingested', 'mail.sum.ingested'), ...part('off', 'mail.sum.cancelled'), ...part('photo', 'mail.sum.photo')];
  // Their copies to Dalet (P27.1), first in the dim line: a video that did not get there is never left unsaid.
  const troubles = js.map(copyTrouble);
  const copies = [['failed', 'bad'], ['move', 'warn']].flatMap(([kind, name]) => {
    const n = troubles.filter((x) => x === kind).length;
    return n ? [sumPart(name, tn(`mail.dalet.sum.${kind}`, n))] : [];
  });
  const copying = copyingOf(e);
  const onWay = copying ? [sumPart('run', tn('mail.dalet.sum.running', copying))] : [];
  const joined = (parts) => parts.flatMap((p, i) => (i ? [' · ', p] : [p]));

  if (NEEDS_MCR.has(e.state)) {
    const need = NEEDS.map(([name, key, test]) => [name, key, js.filter(test).length]).filter(([, , n]) => n > 0)
      .map(([name, key, n]) => sumPart(name, total === 1 ? t(key) : tn(`${key}.some`, n, { total })));
    // None of its videos: its links past the limit wait for MCR.
    if (!need.length) need.push(sumPart('warn', t('mail.need.check')));
    return { main: [need[0]], more: joined([...need.slice(1), ...copies, ...onWay, ...working, ...part('ok', 'mail.sum.done'), ...rest]) };
  }
  if (e.state === 'active') {
    const words = c.run ? `${Math.round(js.reduce((sum, j) => sum + progressOf(j), 0) / total)}%` : t('status.PENDING.phrase');
    return { main: [el('span', { class: 'mail-progress' }, segbar(e), words)], more: joined([...copies, ...onWay, ...part('ok', 'mail.sum.done'), ...rest]) };
  }
  if (e.to_ingest > 0) {
    const ready = e.to_ingest - copying;
    const other = c.ok - ready;
    const closed = other > 0 ? [sumPart('ok', tn('mail.sum.settled', other))] : [];
    // Every one of them is on its way to Dalet: that is the one thing to read.
    if (ready <= 0) return { main: onWay, more: joined([...copies, ...closed, ...rest]) };
    return { main: [sumPart('ok', t('mail.sum.ready', { n: ready, total }))], more: joined([...copies, ...onWay, ...closed, ...rest]) };
  }
  // Finished: nothing waits.
  if (c.ingested === total) return { main: [sumPart('ingested', t('mail.sum.in_dalet'))] };
  const ended = [...rest.slice(0, c.ingested ? 1 : 0), ...part('ok', js.some(isDone) ? 'mail.sum.settled' : 'mail.sum.done'), ...rest.slice(c.ingested ? 1 : 0)];
  return { main: ended.slice(0, 1), more: joined(ended.slice(1)) };
}

/** How far a video is, 0–100: a waiting one 0, one that ended 100. */
function progressOf(j) {
  if (j.status === 'RUNNING') return pct(j);
  return j.status === 'PENDING' ? 0 : 100;
}

/** An archived mail's record (P22.1): when and by whom it was rejected, or on what advice; one
 *  taken by the nightly archive or «Καθαρισμός λίστας» says only that it is archived. */
function archivedText(e) {
  const d = e.dismissed;
  if (!d) return t('mail.archived.badge');
  const at = d.at ? timeIn(d.at, dayKey(new Date())) : '';
  if (d.advised) return t('mail.dismissed.advised', { at, why: d.code ? t(`mail.advice.${d.code}`) : '' });
  // The audit's «name (#3)», «open-mcr 10.0.0.5»: the name alone.
  const who = /^open-mcr\b/.test(d.by || '') ? 'MCR' : String(d.by || 'MCR').replace(/ \(#\d+\)$/, '');
  return t('mail.dismissed.by', { at, who });
}

/** One segment per video: the mail's progress at a glance. */
function segbar(e) {
  const bar = el('span', { class: 'segbar', 'aria-hidden': 'true' });
  for (const j of e.jobs || []) {
    const family = tone(j);
    const seg = el('span', { class: `seg ${family}` });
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
  // Its fold's dot goes at once: the operator's act (P19.2).
  const fold = dayGroups.flatMap((g) => g.folds).find((f) => f.cards.includes(c));
  if (fold) paintFold(fold);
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
  // Its fold («Τελείωσαν», «Χωρίς βίντεο») likewise.
  const fold = day ? day.folds.find((f) => f.cards.includes(c)) : null;
  const foldWasShown = !!fold && foldShown(fold);
  open = null;
  if (subjectWatch) subjectWatch.disconnect();
  // The day showed only for this mail: it stays, remembered, so the next poll does not fold it.
  if (keepDay && dayWasShown && !dayShown(day)) {
    openedDays.add(day.key);
    saveDays();
    applyFolds();
  }
  if (keepDay && foldWasShown && !foldShown(fold)) {
    openedDays.add(fold.key);
    saveDays();
    applyFolds();
  }
  detail = null;
  index = null;
  selected = null;
  overrideOpen.clear();
  removedShown = false;
  archivedShown = false;
  for (const id of [...heldPanels.keys()]) dropPanel(id);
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
  if (d.desk_note) {
    root.append(el('p', { class: 'desk-note' },
      el('span', { class: 'ai-tag', title: t('mail.note.ai_title') }, t('mail.note.ai')), el('span', {}, d.desk_note)));
  }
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

/** The heading shows while the row cuts the subject. */
function syncTitle() {
  const c = open && cards.get(open.id);
  const heading = c && c.inner.querySelector('.mail-title');
  const line = c && c.head.querySelector('.mail-subject');
  if (!heading || !line) return;
  const cut = line.scrollWidth > line.clientWidth;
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
      // «κανόνας…» (P19.4): the rule dialog, one quiet click where it always was; also under the row's «⋯».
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
 *  «Έγινε ingest (n)» while a delivered video waits for it; otherwise
 *  «Απόρριψη». What else there is goes under the row's one menu, «⋯». */
function quickButtons(e) {
  if (e.to_ingest > 0) return [ingestMailButton(e), secondItems(e).length ? moreButton(e) : null].filter(Boolean);
  if (e.kind === 'manual') return [];
  if (e.state === 'archived') return e.mail_archived ? [restoreButton(e.key)] : [];
  if (e.state === 'done') {
    return [el('button', {
      class: 'btn btn-quiet', type: 'button', title: t('mail.archive_done.title'), 'data-act': 'archive-done',
      onClick: (ev) => archiveDoneMail(ev.currentTarget, e.key),
    }, t('mail.archive_done.button'))];
  }
  return [rejectButton(e), moreButton(e)];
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
 *  «Απόρριψη», «⋯», «Έγινε ingest (n)» (one request per press, never two).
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

/** The lines of a mail's «⋯», in order. «Απόρριψη και αγνόηση…» (P19.5b) only under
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
  const copying = copyingOf(e);
  const live = () => cards.get(entryId(e))?.entry || e;
  // Every one of them is being copied to Dalet (P27.1): the same button, off, in its place.
  if (copying && copying >= e.to_ingest) {
    return el('button', { class: 'btn btn-state', type: 'button', disabled: true, 'data-act': 'ingest' }, t('mail.dalet.running', { n: copying }));
  }
  // «Ingest στο Dalet (n)»: the mode it was drawn with goes with the press.
  if (ingestCopy()) {
    return el('button', {
      class: 'btn btn-state', type: 'button', title: t('desk.dalet.title'), 'data-act': 'ingest',
      onClick: (ev) => ingestMail(ev.currentTarget, live(), true),
    }, t('mail.dalet.button', { n: e.to_ingest - copying }));
  }
  return el('button', {
    class: 'btn btn-state', type: 'button', title: t('desk.ingest.title'), 'data-act': 'ingest',
    // The row's entry as it is now: the button outlives refreshes that change only progress (P19.10).
    onClick: (ev) => ingestMail(ev.currentTarget, live()),
  }, t('mail.ingest.button', { n: e.to_ingest }));
}

/** Every delivered video of the entry not yet marked: a mail through its own
 *  route (the server picks the videos), a link added by hand through its
 *  video's. One toast for what was done, one for what was refused, and
 *  «Αναίρεση» for each video that was marked. */
async function ingestMail(button, e, copy = false) {
  const row = actOn(button);
  button.disabled = true;
  slotBusy(button, true);
  // Where the focus was (actOn), before the button went off: for «Άκυρο» of a second copy.
  const addr = actedFocus;
  let jobs = [];
  try {
    if (e.kind === 'manual') {
      for (const j of (e.jobs || []).filter((x) => x.status === 'COMPLETED' && !x.ingested_at && !isCopying(x))) {
        if (copy) {
          jobs.push(await startCopy(j.id));
          continue;
        }
        try {
          const r = await api(`/api/jobs/${j.id}/ingested`, { method: 'POST' });
          jobs.push(r.status === 'pending' ? { id: j.id, kind: 'pending', message: r.message } : { id: j.id, kind: r.kind });
        } catch (err) { jobs.push({ id: j.id, code: err.code, message: err.message }); }
      }
    } else {
      const r = copy
        ? await api('/api/mails/ingested', { method: 'POST', body: { key: e.key, mode: 'copy' } })
        : await api('/api/mails/ingested', { method: 'POST', body: { key: e.key } });
      jobs = (r && r.jobs) || [];
    }
  } catch (err) {
    toast(err.message, 'bad');
    modeChanged(err.code);
    button.disabled = false;
    slotBusy(button, false);
    return;
  }
  markActed(row);
  // «Αναίρεση»: as the press, how many went back, how many lost only the
  // mark, and each one that stayed (its file kept in Ingested, in words).
  // `row`: where it answers; null: in the strip.
  const answer = (words, marked, row) => undoToast(words, async () => {
    let back = 0;
    let cleared = 0;
    let kept = 0;
    const stayed = [];
    for (const id of marked) {
      try {
        const r = await api(`/api/jobs/${id}/uningested`, { method: 'POST' });
        if (r && r.kind === 'moved_back') back += 1;
        else if (r && r.kind === 'left') cleared += 1;
        else stayed.push(`#${id}: ${(r && r.message) || t('desk.ingest.pending')}`);
        if (r && r.copied) kept += 1;
      } catch (err) { stayed.push(`#${id}: ${err.message}`); }
    }
    const done = [
      back ? tn('mail.ingest.undone.back', back) : '',
      cleared ? tn('mail.ingest.undone.cleared', cleared) : '',
      // Their copies in Dalet are not taken back (P27.1).
      kept ? tn('mail.dalet.kept', kept) : '',
    ].filter(Boolean).join(' ');
    if (done) toast(done, 'ok');
    if (stayed.length) toast(stayed.join(' · '), 'warn');
    afterAction();
    // Not one mark taken back: the row is not shown as restored (undo.js, P19.3).
    return back + cleared > 0;
  }, answerAt(row));
  if (copy) {
    // The slot is built again: a press that started nothing leaves the same buttons, on.
    freshSlot(row);
    const nameOf = (id) => {
      const j = index && index.jobById.get(id);
      return j ? deliveredName(j) : `#${id}`;
    };
    // The answer comes when the copies ended: never over a field being typed in meanwhile.
    const typing = () => !!document.activeElement?.matches('input, textarea, select') && !!cards.get(row)?.card.contains(document.activeElement);
    await followCopies(jobs, {
      nameOf, after: afterAction, answer: (words, ids) => answer(words, ids, typing() ? null : row), refocus: () => restoreFocus(listHost(), addr),
    });
    return;
  }
  afterAction();
  for (const j of jobs) modeChanged(j.code);
  const moved = jobs.filter((j) => j.kind === 'moved').length;
  const missing = jobs.filter((j) => j.kind === 'missing').length;
  const refused = jobs.filter((j) => j.code || j.kind === 'pending');
  if (refused.length) toast(refused.map((j) => `#${j.id}: ${j.message}`).join(' · '), refused.some((j) => j.code) ? 'bad' : 'warn');
  const marked = jobs.filter((j) => j.kind === 'moved' || j.kind === 'missing').map((j) => j.id);
  if (!marked.length) return;
  const words = [moved ? tn('mail.ingest.done', moved) : '', missing ? tn('mail.ingest.missing', missing) : ''].filter(Boolean).join(' ');
  answer(words, marked, row);
}

/** An act taken back: the slot of row `id`, switched off when it was pressed, is built again with
 *  the row (its buttons may be the same ones as before the act). */
function freshSlot(id) {
  const c = cards.get(id);
  if (c) { c.sig = ''; c.quickSig = ''; }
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
    freshSlot(row);
    afterAction();
  }, answerAt(row));
}

/** «Επαναφορά» of a mail MCR archived. */
function restoreButton(key) {
  return el('button', {
    class: 'btn btn-quiet', type: 'button', title: t('mail.unarchive.title'), 'data-act': 'restore',
    onClick: (ev) => unarchiveMail(ev.currentTarget, key),
  }, t('action.restore'));
}

/** The mail's «Απόρριψη», in one click with no question: a quiet word, as what it does can be
 *  taken back. Where the desk advises it (P22.1) it is an outline that says so, with the reason in
 *  its title, and the record keeps that it was the desk's advice. */
function rejectButton(e) {
  const advised = !!e.advice;
  return el('button', {
    class: advised ? 'btn btn-advised' : 'btn btn-quiet', type: 'button', 'data-act': 'reject',
    title: advised
      ? t('keys.button_title', { label: t('mail.archive.button'), key: 'E', note: t(`mail.advice.${e.advice.code}`) })
      : keyTitle('mail.archive.button', 'E', 'mail.archive.title'),
    'aria-keyshortcuts': 'E',
    onClick: (ev) => archiveMail(ev.currentTarget, e.key, null, advised),
  }, t(advised ? 'mail.reject.advised' : 'mail.archive.button'));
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
 * the rule back, and says what came of each. `advised` (P22.1): the row's
 * recommended button was pressed. The answer may carry a rule to suggest.
 */
async function archiveMail(button, key, rule = null, advised = false) {
  const row = actOn(button);
  button.disabled = true;
  slotBusy(button, true);
  forgetOwn();
  const waited = waitingNow();
  let r;
  try {
    r = await api('/api/mails/archive', { method: 'POST', body: { key, advised } });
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
  // Its rule was just made, or the sender may be worth one.
  if (!rule) offerTip(r?.suggestion);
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
  undoToast(text, async () => {
    try {
      const hidden = await jobsOfMail(key);
      const back = await unarchiveWhenStopped(key);
      expectOwn(waitsToday(broughtBack(hidden, back)), waited);
    } catch (e) {
      // Still archived, and a rule made with it still holds: both said.
      toast(rule ? `${e.message} ${t('mail.reject.rule_kept')}` : e.message, 'bad');
      afterAction();
      // Still archived: the row is not shown as restored (undo.js, P19.3).
      return false;
    }
    // Each video on its own: one that is still stopping does not keep the others back.
    let failed = null;
    for (const j of live) {
      try { await api(`/api/jobs/${j.id}/retry`, { method: 'POST' }); } catch (e) { failed = failed || e; }
    }
    if (failed) toast(failed.message, 'bad');
    else if (!rule) toast(t(live.length ? 'mail.archive.undone' : 'mail.unarchive.done'), 'ok');
    // The mail is back: now its rule (P19.5b).
    if (rule) await ruleAfterMail(rule);
    // One rejection fewer: the suggestion may no longer stand.
    loadTips();
    freshSlot(row);
    afterAction();
  }, answerAt(row));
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

/** `POST /api/mails/ignore-rule` for the sender of `e`, all its mail or only with `phrase` in the
 *  subject (the server names it). `{ rule: { id, name, who } }` when saved; `{ refused }` (400) or
 *  nothing when not, its reason shown. */
async function saveSenderRule(e, wholeDomain, phrase = null) {
  const { address, domain } = senderOf(e);
  try {
    // `quick`: the server refuses a protected sender (the roster, the station's own) here; the dialog stays the way.
    const r = await api('/api/mails/ignore-rule', { method: 'POST', body: { key: e.key, whole_domain: wholeDomain, subject_phrase: phrase, quick: true } });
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

/** The videos of a mail as the server has them now, for the alarm only (P27.2): none when it does not say. */
async function jobsOfMail(key) {
  try {
    return (await api(`/api/mails/view?${new URLSearchParams({ kind: 'mail', key, parts: 'jobs' })}`)).jobs || [];
  } catch {
    return [];
  }
}

/** Those of `jobs` that the unarchive's answer says it shows again. */
const broughtBack = (jobs, answer) => jobs.filter((j) => (answer?.restored || []).includes(j.id));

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
    const hidden = await jobsOfMail(key);
    const waited = waitingNow();
    const r = await api('/api/mails/unarchive', { method: 'POST', body: { key } });
    const n = waitsToday(broughtBack(hidden, r));
    expectOwn(n, waited + n);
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
 * «Αναίρεση» lists exactly that batch again. `only`: the mails of the
 * «Τελείωσαν» line («Αρχειοθέτηση όλων», P22.2), and none but them: by the
 * server's rule a mail that waits for «Έγινε ingest», or one that made no
 * video, has ended too.
 */
async function cleanList(button, only = null) {
  button.disabled = true;
  try {
    const p = await api('/api/mails/archive-finished', { method: 'POST', body: { preview: true } });
    const keys = (p?.keys || []).filter((key) => !only || only.includes(key));
    if (!keys.length) {
      toast(t('mail.clean.none'), 'ok');
      return;
    }
    const name = t(only ? 'mail.clean.fold' : 'mail.clean.button');
    if (!(await confirmDialog({
      title: name,
      body: [tn('mail.clean.confirm', keys.length), p.kept_open && !only ? tn('mail.clean.kept', p.kept_open) : null],
      confirm: name,
    }))) return;
    const r = await api('/api/mails/archive-finished', { method: 'POST', body: { keys } });
    const archived = r?.keys || [];
    for (const key of archived) markActed(`mail:${key}`);
    afterAction();
    if (archived.length) undoBatch(archived, tn('mail.clean.done', archived.length));
  } catch (e) {
    toast(e.message, 'bad');
  } finally {
    button.disabled = false;
  }
}

/** «Αρχειοθέτηση όλων» of the «Τελείωσαν» line. */
const cleanFold = (f) => cleanList(f.act, foldKeys(f));

/** One receipt for several mails that left the list; its «Αναίρεση» lists exactly them again. */
function undoBatch(keys, text) {
  undoToast(text, async () => {
    try {
      await api('/api/mails/unarchive-batch', { method: 'POST', body: { keys } });
      toast(t('mail.clean.undone'), 'ok');
      loadTips();
    } catch (e) {
      toast(e.message, 'bad');
    }
    afterAction();
  });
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

/** «Αγνόηση και των επόμενων» (since P19.4 «κανόνας…» and the line of the row's «⋯»): a real
 *  mail with a sender address, read. Pure; a row's entry has the same fields. */
export function ignoreOffered(d) {
  return !!d && d.kind !== 'manual' && d.outcome !== 'FAILED' && String(d.from_address || '').includes('@');
}

/**
 * The dialog: the sender is the mail's own (the server takes it from the
 * stored mail, never from here); the subject phrase starts as the server's
 * proposal; a live count of the stored mails the rule matches. `d` is the
 * mail's view: the open mail's, or one a row's menu loaded (P19.4).
 * `phrase`: a suggested rule's own (P22.2), instead of the server's proposal. Answers
 * whether a rule was saved.
 */
async function ignoreNext(d, phrase = null) {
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
  if (phrase !== null) subject.value = phrase;
  preview(phrase === null);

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
  if (!done || !saved) return false;
  toast(t('mail.ignore.done', { name: saved.name || '' }), 'ok');
  return true;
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
  // The preview of a video that is gone from here, or was decided, is let go.
  for (const id of [...heldPanels.keys()]) if (!isHeld(index.jobById.get(id))) dropPanel(id);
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
  keepFocus(rail, () => reconcile(rail, withReceipts(nodes)));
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

/** The buttons and the preview of the opened mail's held videos (approval.js, P28.3), by job id: kept
 *  across redraws while the file is the same, so a video being watched goes on. */
const heldPanels = new Map();

const isHeld = (j) => !!j && j.status === 'AWAITING_APPROVAL' && !j.removed_at && !!j.held;

/** To the review tab, with this video's card in view (mcr.js listens). */
const toApprovalCard = (id) => window.dispatchEvent(new CustomEvent('desk:approval', { detail: { id } }));

function dropPanel(id) {
  const p = heldPanels.get(id);
  if (!p) return;
  p.show(false);
  heldPanels.delete(id);
}

/** The panel of a held video, its preview open while the card is selected (so one at a time); null
 *  for any other video. Another file under the same job gets a panel of its own. */
function heldPart(j, sel) {
  const id = j.id;
  let p = heldPanels.get(id);
  const other = !!p && (!isHeld(j) || p.sha !== j.held.sha256);
  if (other) {
    dropPanel(id);
    p = null;
  }
  if (!isHeld(j)) return null;
  if (!p) {
    p = heldPanel(j, {
      refresh: afterAction,
      toggle: () => select({ job: id }, 'rail'),
      details: () => toApprovalCard(id),
      sent: () => openRoot()?.querySelector(`.jcard[data-job="${id}"] .jc-name`)?.focus({ preventScroll: true }),
    });
    heldPanels.set(id, p);
  }
  // A file that took the place of the one being watched: «Κατέβασμα» asks, it may not have been seen.
  p.show(sel, !other);
  return p;
}

/* A video's card beside the text. Not a button itself (it holds buttons,
 * P12.8): its name is the button that selects it; a click anywhere else on
 * the card does the same, for the mouse. */
function jobCard(j) {
  // The card that holds a held video's panel is kept, and so is its place in the page.
  const kept = heldPanels.get(j.id)?.node.closest('.jcard');
  if (kept) {
    paintJob(kept, j, true);
    return kept;
  }
  const card = el('div', { class: 'jcard', 'data-job': String(j.id) });
  const id = j.id;
  card.addEventListener('mouseenter', () => hover({ job: id }, true));
  card.addEventListener('mouseleave', () => hover({ job: id }, false));
  card.addEventListener('click', (ev) => {
    // A press in its open menu (a separator too), or on its preview, is not a press on the card.
    if (ev.target.closest('button, input, a, summary, details, .menu, .held-view')) return;
    // A one-line card opens out and stays open across polls (P18.17).
    if (card.classList.contains('compact')) expandedJobs.add(id);
    select({ job: id }, 'rail');
  });
  paintJob(card, j, true);
  return card;
}

const jobSig = (j) => JSON.stringify([j.status, j.stage, pct(j), j.speed, j.eta, j.error_code, j.hint, j.file_path,
  j.completed_at, j.slug, j.index_str, j.attempts, j.url, j.place, j.max_videos, waitLine(j), j.status === 'RUNNING' && stepIsLong(j), j.repair,
  j.removed_at, j.done_at, j.done_by, j.removed_kind, j.same_video_as, j.late, j.ingested_at, j.ingested_by,
  j.clip_state, j.clip_in_ms, j.clip_out_ms, j.can_choose_piece, j.has_source, j.link_title, copySig(j), j.held && [j.held.sha256, j.held.why]]);

function paintJob(card, j, force) {
  const sel = !!selected && selected.job === j.id;
  const state = rowState(j);
  const auto = autoDeliveredNode(j, afterAction);
  // Its copy to Dalet failed, or left the original where it is (P27.1): the reason is seen at once.
  const note = copyNote(j);
  // A finished video is one line (P18.17) until it is opened, selected or has
  // something to decide (a pending «Λάθος βίντεο», an open field). A new player's note does not open it (P28.3),
  // unless MCR called the video wrong: whoever comes next must see that.
  const asks = !!auto && (j.repair.by !== 'player' || j.repair.wrong_video);
  const compact = isCompactState(state) && !sel && !asks && !expandedJobs.has(j.id)
    && !overrideOpen.has(j.id) && !renameOpen.has(j.id) && !note;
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
  // A held video's chip, on its next line, says it: its name has the room (P28.3).
  let badge = isHeld(j) ? null : railBadge(j);
  if (j.removed_at) badge = el('span', { class: 'badge' }, t(j.removed_kind === 'archive' ? 'mail.archived.badge' : 'mail.removed.tag'));
  const top = el('div', { class: 'jc-top' },
    statusTag(j, j.index_str),
    // The card's own button (P12.8): selects it, with its history and the link in the text;
    // on a one-line card it opens it out (P18.17).
    el('button', {
      class: 'jc-name', type: 'button', title: name, 'aria-pressed': String(sel), 'aria-expanded': String(isHeld(j) ? sel : !compact), 'data-head': true,
      onClick: () => {
        if (compact) expandedJobs.add(j.id);
        else if (sel) expandedJobs.delete(j.id);
        select({ job: j.id }, 'rail');
      },
    }, name),
    sameVideoNode(j),
    compact ? pieceNote(j) : null,
    compact ? el('span', { class: 'jc-when' }, clock(j.done_at || j.completed_at || j.delivered_at)) : null,
    badge);
  if (compact) {
    // One line, its actions still on it (small; a touch screen has no hover).
    const more = moreNode(j, false, true);
    // Any focused control of the card keeps the focus, not only its name (P19.10).
    keepFocus(card, () => card.replaceChildren(top, ...(more ? [more] : [])));
    return;
  }
  const parts = [top];
  const title = linkTitleNode(j, detail && detail.subject);
  if (title) parts.push(title);
  parts.push(subLine(j));
  if (j.done_at) parts.push(el('div', { class: 'jc-found' }, t('mail.job.done_by', { who: j.done_by || 'MCR', at: clock(j.done_at) })));
  if (j.ingested_at) parts.push(el('div', { class: 'jc-found' }, t('mail.job.ingested_by', { who: j.ingested_by || 'MCR', at: clock(j.ingested_at) })));
  if (j.status === 'RUNNING') {
    parts.push(el('div', { class: 'progress jc-progress' }, el('span', { style: `width:${Math.max(2, pct(j))}%` })));
  }
  const origin = originLine(j);
  if (origin) parts.push(origin);
  const limit = limitNote(j);
  if (limit) parts.push(el('div', { class: 'jc-found' }, limit));
  const piece = pieceNote(j);
  if (piece) parts.push(el('div', { class: 'jc-found' }, piece));
  if (auto) parts.push(auto);
  const held = heldPart(j, sel);
  if (held) {
    const why = heldWhy(j.held);
    if (why) parts.push(el('div', { class: 'jc-hint' }, el('strong', {}, why)));
    parts.push(held.node);
  }
  const more = moreNode(j, sel, false);
  if (more) parts.push(more);
  // Around the held video's panel, never through it: its video goes on.
  keepFocus(card, () => reconcile(card, parts));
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
          toApprovalCard(j.id);
        },
      }, markNode('approval'), STATUS.AWAITING_APPROVAL.label)];
      right = j.held ? fmtDuration(j.held.duration) : '';
      break;
    default:
      left = [el('span', { class: 'st' }, t(j.clip_state === 'wait' ? 'mail.job.waits_choice' : 'mail.job.not_auto'))];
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
 * video has its own (`heldPart`), and its chip leads to its approval card. A one-line card keeps the same groups. */
function moreNode(j, sel, compact) {
  const box = el('div', { class: compact ? 'jc-more jc-compact' : 'jc-more' });
  // A video that waits for MCR says why, in the review tab's sentence: by state as well as code (P12.2).
  if (!j.removed_at && !j.done_at && needsAttention(j)) {
    box.append(el('div', { class: `jc-hint ${j.status === 'FAILED' ? 'bad' : ''}`.trim() },
      el('strong', {}, whyText(j)),
      // A question, not a failure: no code to report (P23.4).
      j.error_code && j.clip_state !== 'wait' ? el('span', { class: 'note mono' }, t('card.code', { code: j.error_code })) : null));
  }
  const note = copyNote(j);
  if (note) box.append(note);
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
    el('div', { class: 'u', title: o.url }, offerUrl(o.url)),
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
  // A held video opened its preview: stay with it, not with its link in the text.
  if (from === 'rail' && !heldPanels.has(selected.job)) {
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
  // Likewise a mail in a fold (P19.2, P22.2).
  const f = g && g.folds.find((x) => x.cards.includes(c));
  if (f) {
    openedDays.add(f.key);
    saveDays();
  }
  if (!open || open.id !== id) toggle(id);
  applyFolds();
  c.card.scrollIntoView({ block: 'start', behavior: smooth() });
}
