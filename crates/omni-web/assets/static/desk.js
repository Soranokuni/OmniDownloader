/* What the MCR desk's lists share (plan P7.1, P7.10): the words for a job's
 * step, its file name, the pager, and the actions on a job. The words and
 * colours of a job's status are in status.js (P12.1). Moved out of
 * mcr.js when the Email tab (inbox.js) came to need the same ones; the
 * confirmations and messages are the same wherever a job is acted on.
 * Every word is in text.el.js (P12.7).
 *
 * Nothing here builds HTML from a string: see app.js.
 */

import { api, el, render, safeHref, icon } from '/static/app.js?v=11';
import { toast, clearError } from '/static/toast.js?v=30';
import { STATUS, isPhoto, needsAttention } from '/static/status.js?v=30';
import { waitingNow, expectOwn, forgetOwn } from '/static/notify.js?v=42';
import { undoToast, pressAnswered } from '/static/undo.js?v=31';
import { confirmDialog } from '/static/dialog.js?v=30';
import { openPlayer } from '/static/player.js?v=5';
import { rangeText, toFrames } from '/static/timecode.js?v=1';
import { t, tn, has } from '/static/text.js?v=28';

/** What a job is doing, for a person (`stage.<STAGE>` in text.el.js). */
const STAGES = ['QUEUED', 'EXTRACT', 'DOWNLOAD', 'PROBE', 'TRANSCODE', 'REWRAP', 'VERIFY', 'DELIVER', 'ARCHIVE', 'DONE'];
export const STAGE_TEXT = Object.fromEntries(STAGES.map((s) => [s, undefined]));
for (const s of STAGES) Object.defineProperty(STAGE_TEXT, s, { get: () => t(`stage.${s}`), enumerable: true });
export const STAGE_ORDER = ['EXTRACT', 'DOWNLOAD', 'PROBE', 'TRANSCODE', 'REWRAP', 'VERIFY', 'DELIVER'];

export function stageLine(job) {
  if (job.status === 'PENDING') return STATUS.PENDING.label;
  const text = STAGE_TEXT[job.stage] || STATUS.RUNNING.label;
  const step = STAGE_ORDER.indexOf(job.stage);
  return step >= 0 ? t('desk.step', { n: step + 1, of: STAGE_ORDER.length, text }) : text;
}

/** Apply a live `job` event to a job the desk already shows (P1.10). `true`
 *  when the card can be redrawn in place: the job is waiting or running and
 *  stays so. A finished or otherwise changed job returns `false`, and the
 *  desk reloads the list instead, since a delivered card needs fields the
 *  event does not carry. `null` stage or progress means "unchanged". */
export function applyJobEvent(job, ev) {
  if (!job || !ev || ev.type !== 'job') return false;
  if (job.status !== 'PENDING' && job.status !== 'RUNNING') return false;
  if (ev.status !== 'PENDING' && ev.status !== 'RUNNING') return false;
  job.status = ev.status;
  if (typeof ev.stage === 'string' && ev.stage !== job.stage) {
    job.stage = ev.stage;
    job.stage_started_at = new Date().toISOString();
  }
  if (typeof ev.progress === 'number') job.progress = ev.progress;
  if (typeof ev.speed === 'string') job.speed = ev.speed;
  if (typeof ev.eta === 'string') job.eta = ev.eta;
  return true;
}

/* Time in the step, place in the queue, next retry (plan P7.19). The server
 * sends RFC 3339 UTC; a missing or unreadable time shows nothing. */
const STEP_WARN_MIN = 20;

function msSince(iso, now) {
  const at = iso ? Date.parse(iso) : NaN;
  return Number.isNaN(at) ? null : now - at;
}

const minutes = (ms) => Math.max(0, Math.floor(ms / 60000));

/** What a waiting or running video's sub-line adds to the step text.
 *  PENDING: the retry countdown, the place in the queue, or plain
 *  «Σε αναμονή». RUNNING: «· σε αυτό το βήμα N′», or '' when unknown. */
export function waitLine(job, now = Date.now()) {
  if (job.status === 'PENDING') {
    // A finished video waits for the share, not for a back-off (P11.3b).
    if (job.delivery_wait || job.wait_reason === 'delivery') return t('desk.wait.delivery');
    const since = msSince(job.not_before, now); // negative while the back-off lasts
    if (since !== null && since < 0) {
      const secs = Math.ceil(-since / 1000);
      return secs < 90 ? t('desk.wait.retry_secs', { n: secs }) : t('desk.wait.retry_mins', { n: Math.round(secs / 60) });
    }
    const pos = Number(job.queue_position);
    if (pos > 0) return t('desk.wait.position', { n: pos });
    return STATUS.PENDING.label;
  }
  if (job.status === 'RUNNING') {
    const ms = msSince(job.stage_started_at, now);
    if (ms === null) return '';
    const mins = minutes(ms);
    return t('desk.wait.in_step', { n: mins < 1 ? '<1' : mins });
  }
  return '';
}

/** Why a late video is late, for the strip above the tabs (P11.3b). */
export function lateReason(job, now = Date.now()) {
  switch (job.wait_reason) {
    case 'delivery':
      return t('desk.wait.delivery');
    case 'live': {
      // A stream still live, checked again at its next try (P11.7); no time when none is known.
      const at = job.next_try_at ? clock(job.next_try_at) : '—';
      return at === '—' ? t('desk.late.live') : t('desk.late.live_at', { at });
    }
    case 'retry': {
      const text = t('desk.late.retry_at', { at: clock(job.next_try_at) });
      return job.hint ? `${text} · ${job.hint}` : text;
    }
    case 'running': {
      const ms = msSince(job.stage_started_at, now);
      return ms === null ? STATUS.RUNNING.label : t('desk.late.running', { label: STATUS.RUNNING.label, n: minutes(ms) });
    }
    default:
      return t('desk.late.queue');
  }
}

/** «πριν από 12′»: how long ago the video arrived (or was last restarted); '' when unknown. */
export function arrivedAgo(job, now = Date.now()) {
  const ms = msSince(job.retry_from || job.created_at, now);
  return ms === null ? '' : t('desk.ago', { n: minutes(ms) });
}

/** True when a RUNNING video has been in its step longer than it should. */
export function stepIsLong(job, now = Date.now()) {
  const ms = job.status === 'RUNNING' ? msSince(job.stage_started_at, now) : null;
  return ms !== null && ms > STEP_WARN_MIN * 60000;
}

/** The running video's time in step as a small node (amber when long), or null. */
export function stepTimeNode(job, now = Date.now()) {
  const text = waitLine(job, now);
  if (!text) return null;
  const long = stepIsLong(job, now);
  return el('span', long
    ? { class: 'step-time warn', title: t('desk.step_long') }
    : { class: 'step-time' }, text);
}

/** "Μόνο τα 2 πρώτα βίντεο", when the journalist asked for that. */
export function limitNote(job) {
  const n = Number(job.max_videos) || 0;
  if (!n) return null;
  return el('span', { class: 'badge gap-left', title: t('desk.limit.title') }, tn('desk.limit', n));
}

/** 'smooth', or 'auto' for a person who asked the system for less motion (P12.8). */
const lessMotion = window.matchMedia('(prefers-reduced-motion: reduce)');
export function scrollBehavior() {
  return lessMotion.matches ? 'auto' : 'smooth';
}

export function fileName(job) {
  return `${job.slug}.mxf`;
}

/** The delivered file's name, which differs from the slug when a file of
 *  the same name was already in the watchfolder (`_2`). */
export function deliveredName(job) {
  if (!job.file_path) return fileName(job);
  const parts = String(job.file_path).split(/[\\/]/);
  return parts[parts.length - 1] || fileName(job);
}

/** "Εμφανίζονται 26–50 από 132  ‹ Προηγούμενη  Σελίδα 2 από 6  Επόμενη ›".
 *  Hidden when everything fits on one page. `state` is `{page, perPage}`. */
export function pager(targetId, state, total, onChange) {
  const pageCount = Math.max(1, Math.ceil(total / state.perPage));
  if (state.page > pageCount) state.page = pageCount;
  if (total <= state.perPage) {
    render(targetId);
    return;
  }
  const first = (state.page - 1) * state.perPage + 1;
  const last = Math.min(total, state.page * state.perPage);
  const go = (p) => { state.page = p; onChange(); window.scrollTo({ top: 0, behavior: scrollBehavior() }); };
  const host = document.getElementById(targetId);
  // A pressed «Επόμενη ›» keeps the focus across the redraw (P19.10).
  keepFocus(host, () => render(targetId, el('div', { class: 'section-head card pager' },
    el('span', { class: 'note' }, t('pager.showing', { first, last, total })),
    el('div', { class: 'row tight' },
      el('button', { class: 'btn', type: 'button', disabled: state.page <= 1, onClick: () => go(1) }, t('pager.first')),
      el('button', { class: 'btn', type: 'button', disabled: state.page <= 1, onClick: () => go(state.page - 1) }, t('pager.prev')),
      el('span', { class: 'note pager-page' }, t('pager.page', { page: state.page, count: pageCount })),
      el('button', { class: 'btn', type: 'button', disabled: state.page >= pageCount, onClick: () => go(state.page + 1) }, t('pager.next')),
      el('button', { class: 'btn', type: 'button', disabled: state.page >= pageCount, onClick: () => go(pageCount) }, t('pager.last')),
    ),
  )));
}

/* ------------------------------------------------------------------ *
 * Focus that survives a redraw (P19.10). The lists redraw every few
 * seconds and on server events; a rebuilt node takes the focus with it, and
 * the operator's next key lands on <body>. Before a redraw the focused
 * control is remembered by a stable address: the key of its row (`data-key`,
 * or `data-job` for a video) and the control's own name (`data-act`, else
 * its tag and words). After it, the focus goes back to that control; if the
 * control is gone, to its row's head; if the row is gone, to the next row's
 * head (the previous one's when it was the last). Never when the operator
 * has put the focus somewhere else meanwhile.
 * ------------------------------------------------------------------ */

const ROWS = '[data-key], [data-job]';
const CONTROLS = 'button, a[href], input, select, textarea, summary, [tabindex]';
const rowKey = (n) => n.dataset.key ?? n.dataset.job;
const controlName = (c) => c.dataset.act || `${c.tagName}|${(c.textContent || '').trim()}`;

/** The rows of `container` that are not inside another of its rows. */
function topRows(container) {
  return [...container.querySelectorAll(ROWS)].filter((n) => {
    const up = n.parentElement && n.parentElement.closest(ROWS);
    return !up || up === container || !container.contains(up);
  });
}

/** A row's head: the row itself when the keyboard walks it, else its own head control. */
function headOf(row) {
  if (!row) return null;
  return row.matches('[data-nav]') ? row : row.querySelector('[data-nav], [data-head]');
}

/** Where the focus is in `container`, as an address that outlives its nodes; null when it is elsewhere.
 *  `path`: the keys of the rows around the focus, outermost first (a video in a mail: [mail, video]). */
export function focusAddress(container) {
  const active = document.activeElement;
  if (!container || !active || active === document.body || !container.contains(active)) return null;
  const path = [];
  for (let n = active.closest(ROWS); n && (n === container || container.contains(n)); n = n.parentElement && n.parentElement.closest(ROWS)) {
    path.unshift(rowKey(n));
    if (n === container) break;
  }
  const innermost = active.closest(ROWS);
  return {
    node: active,
    path,
    act: path.length && active === innermost ? null : controlName(active),
    keys: topRows(container).map(rowKey),
  };
}

/** The row with `key` among `within`'s rows (or `within` itself). */
function rowIn(within, key) {
  if (within.matches(ROWS) && rowKey(within) === key) return within;
  return [...within.querySelectorAll(ROWS)].find((n) => rowKey(n) === key) || null;
}

/** Put the focus back at `addr` (from `focusAddress`) after `container` was redrawn. */
export function restoreFocus(container, addr) {
  if (!container || !addr) return;
  const now = document.activeElement;
  // Kept (the node was not rebuilt), or the operator is elsewhere now: leave it.
  if (now === addr.node && now.isConnected) return;
  if (now && now !== document.body && now.isConnected) return;
  const usable = (c) => !c.disabled && c.offsetParent !== null;
  // Only a control the address names alone: two with the same name (two rows'
  // «Τώρα», a line's and a body's button) are refused, never "the first one".
  const named = (scope, own) => {
    if (!addr.act) return null;
    const hits = [...scope.querySelectorAll(CONTROLS)].filter((c) => own(c) && controlName(c) === addr.act);
    return hits.length === 1 && usable(hits[0]) ? hits[0] : null;
  };
  let target = null;
  if (!addr.path.length) {
    // A control of the container itself (a pager button): never one inside a row.
    target = named(container, (c) => !c.closest(ROWS));
  } else {
    // Row by row, by key: never a control of another row with the same words.
    let row = null;
    let whole = true;
    for (const key of addr.path) {
      const next = rowIn(row || container, key);
      if (!next) {
        whole = false;
        break;
      }
      row = next;
    }
    if (row && whole) {
      target = named(row, (c) => c.closest(ROWS) === row) || headOf(row);
    } else if (row) {
      // The inner row is gone (a video left its mail): its mail's head.
      target = headOf(row);
    } else {
      // The row is gone: the next row's head, or the previous one's at the end.
      const rows = new Map(topRows(container).filter((n) => n.offsetParent !== null).map((n) => [rowKey(n), n]));
      const at = addr.keys.indexOf(addr.path[0]);
      const next = addr.keys.slice(at + 1).find((k) => rows.has(k)) ?? addr.keys.slice(0, Math.max(0, at)).reverse().find((k) => rows.has(k));
      if (next !== undefined) target = headOf(rows.get(next));
    }
  }
  if (target && target.isConnected) target.focus({ preventScroll: true });
}

/** Run `redraw()` on `container` and keep the focus where it was (see above). */
export function keepFocus(container, redraw) {
  const addr = focusAddress(container);
  const out = redraw();
  restoreFocus(container, addr);
  return out;
}

/* ------------------------------------------------------------------ *
 * A small menu under a button (P19.4): the mail row's «Απόρριψη ▾» and
 * «⋯»; the video card's «Περισσότερα ▾» (P19.6) is the same one. Its lines
 * are made when it opens, from `items()`, so they show the row as it is
 * then; each line has its words and one line of explanation. The menu is
 * put in the button's `.menu-wrap`, inside the row: a redraw that drops
 * the button drops the menu with it, and the pointer on the menu is still
 * on the list. One menu at a time. Enter, Space or ↓ on the button open it
 * at the first line (↑ at the last); ↑/↓/Home/End move; Enter and Space
 * act; Escape and Tab shut it, back to the button; a press anywhere else
 * shuts it. It opens under the button, right edges aligned, and above it
 * when there is no room below; it never goes under the page's sticky
 * header: a scroll that would take it there turns it, or shuts it.
 * ------------------------------------------------------------------ */

/**
 * The muted «+N παλαιότερα» beside a number that counts today's only (P19.7): the review tab's
 * badge, the «Θέλουν προσοχή» chip. `node` is kept and changed in place (never rebuilt); hidden
 * at 0. `titleKey`: the plural key of its tooltip (`counts.older.title.videos` / `.mails`).
 */
export function showOlder(node, n, titleKey) {
  if (!node) return;
  const m = Number(n) || 0;
  const hide = m <= 0;
  if (node.hidden !== hide) node.hidden = hide;
  if (hide) return;
  const text = t('counts.older', { n: m });
  if (node.textContent !== text) node.textContent = text;
  const title = tn(titleKey, m);
  if (node.title !== title) node.title = title;
}

/** The open menu: { button, menu, rows, onClose }. */
let shownMenu = null;
let menuSeq = 0;

/** The lines the arrows walk: not off, and shown (a `narrow-only` line is not, in a wide rail). */
const menuLines = (menu) => [...menu.querySelectorAll('[role="menuitem"]')].filter((n) => !n.disabled && n.offsetParent !== null);

/**
 * A button that opens a menu. `items()` gives its lines when it opens:
 * `{ act, label, note, title, run(button) }` (`act` names the line for the focus
 * kept across redraws, `note` is its line of explanation, `title` the whole of
 * a label shortened for the line, optional), `'sep'` for a
 * separator, or null. `onClose` is told when the menu shuts. A button with
 * `aria-busy="true"` (its last line still at work) does not open.
 */
export function menuButton(attrs, content, items, { onClose = null } = {}) {
  const button = el('button', { type: 'button', ...attrs, 'aria-haspopup': 'menu', 'aria-expanded': 'false' }, content);
  button.addEventListener('click', () => {
    if (shownMenu && shownMenu.button === button) closeMenu(true);
    else if (button.getAttribute('aria-busy') !== 'true') openMenu(button, items, false, onClose);
  });
  button.addEventListener('keydown', (ev) => {
    const mine = !!shownMenu && shownMenu.button === button;
    // Its menu open with the focus still here (its first line throws work away, P19.6): Escape
    // shuts it, Tab leaves it, ↓/↑ go into it.
    if (mine && ev.key === 'Escape') {
      ev.preventDefault();
      ev.stopPropagation();
      closeMenu(true);
      return;
    }
    if (mine && ev.key === 'Tab') {
      closeMenu(false);
      return;
    }
    if (ev.key !== 'ArrowDown' && ev.key !== 'ArrowUp') return;
    ev.preventDefault();
    if (mine) {
      const all = menuLines(shownMenu.menu);
      const to = ev.key === 'ArrowDown' ? all[0] : safeLines(all).pop() || all[all.length - 1];
      if (to) to.focus({ preventScroll: true });
      return;
    }
    if (button.getAttribute('aria-busy') !== 'true') openMenu(button, items, ev.key === 'ArrowUp', onClose);
  });
  return button;
}

/** The lines that throw nothing away. */
const safeLines = (all) => all.filter((n) => !n.classList.contains('danger'));

/** An open menu shuts after this long with no pointer or key in it or on its button, and when the
 *  window loses the focus (P19.6): its card, held still while it is open, is drawn again. */
export const MENU_IDLE_MS = 30000;
let menuIdle = null;

/** Pointer or key activity in the open menu: its 30 s start again. */
function menuActive() {
  clearTimeout(menuIdle);
  menuIdle = setTimeout(() => {
    if (shownMenu) closeMenu(shownMenu.menu.contains(document.activeElement));
  }, MENU_IDLE_MS);
}
const MENU_ACTIVITY = ['pointermove', 'pointerdown', 'keydown'];

function openMenu(button, items, last, onClose) {
  closeMenu(false);
  const wrap = button.closest('.menu-wrap');
  const lines = (items() || []).filter(Boolean);
  if (!wrap || !lines.some((l) => l !== 'sep' && l !== 'sep-narrow')) return;
  const menu = el('div', {
    class: 'menu menu-notes', role: 'menu', id: `menu-${++menuSeq}`,
    'aria-label': button.getAttribute('aria-label') || button.textContent.trim(),
  });
  for (const line of lines) {
    // `sep-narrow` and a `narrow` line: shown only in a narrow rail (P19.9, app.css `.narrow-only`).
    if (line === 'sep' || line === 'sep-narrow') {
      menu.append(el('div', { class: line === 'sep' ? 'menu-sep' : 'menu-sep narrow-only', role: 'separator' }));
      continue;
    }
    const item = el('button', {
      class: 'menu-item', type: 'button', role: 'menuitem', tabindex: '-1', 'data-act': `menu-${line.act}`, title: line.title,
      onClick: () => {
        closeMenu(true);
        line.run(button);
      },
    }, el('span', { class: 'mi-label' }, line.label), line.note ? el('span', { class: 'mi-note' }, line.note) : null);
    // What throws work away (a video card's «Ακύρωση», «Αφαίρεση», P19.6): red words.
    if (line.danger) item.classList.add('danger');
    if (line.narrow) item.classList.add('narrow-only');
    menu.append(item);
  }
  menu.addEventListener('keydown', menuKeys);
  // The focus taken elsewhere (J/K, a click on a field) shuts it; a window switch does not.
  menu.addEventListener('focusout', (ev) => {
    if (!shownMenu || shownMenu.menu !== menu || !ev.relatedTarget) return;
    if (!menu.contains(ev.relatedTarget) && ev.relatedTarget !== button) closeMenu(false);
  });
  wrap.append(menu);
  // Not one line shown in this layout (the job changed since the card was drawn, and a wide rail
  // hides the `narrow` ones): no empty menu opens (P19.9).
  if (!menuLines(menu).length) {
    menu.remove();
    return;
  }
  // Its row (and any row around it) lets it out of its box while it is open (`.menu-open`).
  const rows = [];
  for (let n = rowOf(wrap); n; n = rowOf(n.parentElement)) rows.push(n);
  for (const r of rows) r.classList.add('menu-open');
  button.setAttribute('aria-expanded', 'true');
  button.setAttribute('aria-controls', menu.id);
  shownMenu = { button, menu, rows, onClose, wrap };
  document.addEventListener('pointerdown', outsideMenu, true);
  window.addEventListener('scroll', placeMenu, { capture: true, passive: true });
  window.addEventListener('resize', placeMenu);
  for (const type of MENU_ACTIVITY) wrap.addEventListener(type, menuActive);
  menuActive();
  placeMenu();
  if (!shownMenu) return;
  // Opening never puts the focus on a line that throws work away, whatever opened it (P19.6): ↓
  // starts at the first line unless that one is red, ↑ at the last that is not; else the focus
  // stays on the button, the menu open, and ↓ goes in.
  const all = menuLines(menu);
  const safe = safeLines(all);
  const first = last ? safe[safe.length - 1] : (all[0] && safe[0] === all[0] ? all[0] : null);
  if (first) first.focus({ preventScroll: true });
  else button.focus({ preventScroll: true });
}

function menuKeys(ev) {
  if (!shownMenu) return;
  const all = menuLines(shownMenu.menu);
  const at = all.indexOf(document.activeElement);
  let to = -1;
  if (ev.key === 'ArrowDown') to = (at + 1) % all.length;
  else if (ev.key === 'ArrowUp') to = (at - 1 + all.length) % all.length;
  else if (ev.key === 'Home') to = 0;
  else if (ev.key === 'End') to = all.length - 1;
  else if (ev.key === 'Escape' || ev.key === 'Tab') {
    // Nothing else hears it: Escape here does not also close the open mail.
    ev.preventDefault();
    ev.stopPropagation();
    closeMenu(true);
    return;
  }
  if (to < 0 || !all[to]) return;
  ev.preventDefault();
  ev.stopPropagation();
  all[to].focus({ preventScroll: true });
}

/** A press outside the menu and its button shuts it (the press then does what it does). */
function outsideMenu(ev) {
  if (!shownMenu) return;
  if (shownMenu.menu.contains(ev.target) || shownMenu.button.contains(ev.target)) return;
  closeMenu(false);
}

/** Under the button, or above it when there is no room below and room above; never under the
 *  sticky header or the sticky tab strip. A button that left the screen (scrolled under the header or away, folded,
 *  redrawn) shuts its menu. */
function placeMenu() {
  if (!shownMenu) return;
  const { button, menu } = shownMenu;
  if (!button.isConnected || button.offsetParent === null) {
    closeMenu(false);
    return;
  }
  const box = button.closest('.menu-wrap').getBoundingClientRect();
  const header = document.querySelector('.topbar');
  // The desk's tab strip sticks under the header (P19.11): a menu never goes under either.
  const strip = document.querySelector('.tabs');
  const top = Math.max(0, header ? header.getBoundingClientRect().bottom : 0, strip ? strip.getBoundingClientRect().bottom : 0);
  const bottom = window.innerHeight;
  if (box.top < top || box.top >= bottom) {
    closeMenu(menu.contains(document.activeElement));
    return;
  }
  const need = menu.offsetHeight + 6;
  const up = need > bottom - box.bottom - 8 && need <= box.top - top - 8;
  menu.classList.toggle('up', up);
}

/** Shut the open menu; `refocus`: the focus goes back to its button. */
export function closeMenu(refocus = false) {
  if (!shownMenu) return;
  const { button, menu, rows, onClose, wrap } = shownMenu;
  shownMenu = null;
  clearTimeout(menuIdle);
  for (const type of MENU_ACTIVITY) wrap.removeEventListener(type, menuActive);
  document.removeEventListener('pointerdown', outsideMenu, true);
  window.removeEventListener('scroll', placeMenu, true);
  window.removeEventListener('resize', placeMenu);
  menu.remove();
  for (const r of rows) r.classList.remove('menu-open');
  button.setAttribute('aria-expanded', 'false');
  button.removeAttribute('aria-controls');
  if (refocus && button.isConnected && button.offsetParent !== null) button.focus({ preventScroll: true });
  if (onClose) onClose();
}

// A page put out of view (another window's tab, a minimised browser) shuts its menu: it is not
// waiting, open and unseen, for the next click when the operator comes back.
document.addEventListener('visibilitychange', () => {
  if (document.hidden) closeMenu(false);
});
// Nor while the operator is in another window (P19.6): the card it holds still is drawn again.
window.addEventListener('blur', () => closeMenu(false));

/** A menu opened from inside `container` is open. */
export function menuOpenIn(container) {
  return !!shownMenu && !!container && container.contains(shownMenu.button);
}

/** Shut the menu opened from inside `container` before a redraw of it. The focus goes back to its
 *  button when it was in the menu, so the redraw's focus keeper carries it on from there. */
export function closeMenuIn(container) {
  if (menuOpenIn(container)) closeMenu(shownMenu.menu.contains(document.activeElement));
}

/** Shut a menu whose button a redraw removed or hid: no menu is left behind its row. */
export function reapMenu() {
  if (shownMenu && (!shownMenu.button.isConnected || shownMenu.button.offsetParent === null)) closeMenu(false);
}

/* ------------------------------------------------------------------ *
 * Actions. What can be taken back acts at once with «Αναίρεση»
 * (undo.js); what sends a video on air or closes a job for good asks in
 * the page's dialog (dialog.js). Each says what happened and calls `after`
 * so the list it came from refreshes. No confirm() or prompt() (P12.4).
 * `anchor`: the card the action was taken on; its «Αναίρεση» answers in
 * the card's place (P19.3).
 * ------------------------------------------------------------------ */

/** The row or card a control belongs to: the anchor of its action's answer (P19.3). */
export function rowOf(node) {
  return node && node.closest ? node.closest(ROWS) : null;
}

export async function retryJob(job, after) {
  forgetOwn();
  try {
    await api(`/api/jobs/${job.id}/retry`, { method: 'POST' });
    toast(t('desk.retry.done', { name: fileName(job) }), 'ok');
    after();
  } catch (e) { toast(e.message, 'bad'); }
}

export async function overrideJob(job, url, after) {
  const trimmed = (url || '').trim();
  if (!trimmed) { toast(t('desk.override.empty'), 'bad'); return false; }
  forgetOwn();
  try {
    await api(`/api/jobs/${job.id}/override`, { method: 'POST', body: { url: trimmed } });
    toast(t('desk.override.done', { name: fileName(job) }), 'ok');
    after();
    return true;
  } catch (e) { toast(e.message, 'bad'); return false; }
}

/** Whether the file name can still change (P7.12): the server refuses
 *  once the file is being made (rewrap onwards) or delivered. */
export function canRename(job) {
  if (['PENDING', 'REQUIRES_REVIEW', 'MANUAL_DOWNLOAD', 'FAILED'].includes(job.status)) return true;
  return job.status === 'RUNNING' && ['QUEUED', 'EXTRACT', 'DOWNLOAD', 'TRANSCODE'].includes(job.stage);
}

/**
 * The file name these fields become (P12.11), from the server's one
 * `omni_core::slug::compose`: `{ slug, keyword }`. `for: 'rename'` reads the
 * keyword as a rename stores it (`slug` null under 2 letters or digits).
 */
export function slugPreview(fields) {
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(fields)) params.set(key, value == null ? '' : String(value));
  return api(`/api/slug-preview?${params}`);
}

/* Rename in place (P12.4): the card shows a field instead of a prompt(),
 * with the file name it will get, as the server makes it, under it. The
 * lists keep a card's field open across their refreshes by this set. */
export const renameOpen = new Set();

/** The inline rename field of a card. `after` refreshes the list once saved;
 *  `rerender` redraws the card when the field closes unsaved. */
export function renameForm(job, after, rerender) {
  const id = `rename-${job.id}`;
  const input = el('input', {
    type: 'text', id, value: job.keyword || '', maxlength: '60', autocomplete: 'off', class: 'mono',
    'aria-describedby': `${id}-preview`,
  });
  const preview = el('p', { class: 'note mono rename-preview', id: `${id}-preview`, 'aria-live': 'polite' },
    t('desk.rename.as', { name: fileName(job) }));
  let timer = null;
  let asked = 0;
  // The page does not guess the Latin form of a Greek word (ELOT 743) or
  // the file-name rule: the server answers with the name it would give (P12.11).
  const update = () => {
    clearTimeout(timer);
    timer = setTimeout(async () => {
      const mine = ++asked;
      try {
        const r = await slugPreview({ index: job.index_str, journalist: job.journalist, keyword: input.value, for: 'rename' });
        if (mine !== asked) return;
        preview.textContent = r.slug ? t('desk.rename.as', { name: `${r.slug}.mxf` }) : t('desk.rename.short');
      } catch { /* the preview is a help; the save says what is wrong */ }
    }, 200);
  };
  const close = () => { renameOpen.delete(job.id); rerender(); };
  const save = async () => {
    const typed = input.value.trim();
    if (!typed || typed === (job.keyword || '')) { close(); return; }
    try {
      const r = await api(`/api/jobs/${job.id}/rename`, { method: 'POST', body: { keyword: typed } });
      renameOpen.delete(job.id);
      toast(t('desk.rename.done', { name: `${r.slug}.mxf` }), 'ok');
      after();
    } catch (e) { toast(e.message, 'bad'); }
  };
  input.addEventListener('input', update);
  input.addEventListener('keydown', (ev) => {
    if (ev.isComposing) return;
    if (ev.key === 'Enter') { ev.preventDefault(); save(); }
    if (ev.key === 'Escape') { ev.preventDefault(); ev.stopPropagation(); close(); }
  });
  // Read once the list has put back what was typed before a refresh.
  update();
  return el('div', { class: 'rename-form' },
    el('label', { for: id }, t('desk.rename.label')),
    el('div', { class: 'row' },
      el('div', { class: 'grow' }, input),
      // On a card: the amber outline of MCR's step, never filled cyan (P19.9).
      el('button', { class: 'btn btn-state warn', type: 'button', onClick: save }, t('desk.rename.save')),
      el('button', { class: 'btn', type: 'button', onClick: close }, t('dialog.cancel'))),
    preview);
}

/** Since when a video is today's (ms, on the server's clock), from every status payload; NaN: not known. */
let todaySince = NaN;
export function setToday(queue) {
  todaySince = queue && typeof queue.today_since === 'string' ? Date.parse(queue.today_since) : NaN;
}

/** How many of `jobs` the desk's alarm counts: they need a person, and were made or retried today
 *  (as the server's `waiting_today`). None when the day is not known. */
export function waitsToday(jobs) {
  return jobs.filter((j) => needsAttention(j) && Date.parse(j.retry_from || j.created_at) >= todaySince).length;
}

/** MCR's «Αφαίρεση» (P18.12): cancel and hide, never a delete. Sent at once,
 *  so a running tool stops now; the job leaves the lists and stays in its
 *  mail behind «Εμφάνιση αφαιρεμένων». «Αναίρεση» brings it back, and runs a
 *  video that was waiting or running again. */
export async function removeJob(job, after, anchor = null) {
  forgetOwn();
  const name = fileName(job);
  const waited = waitingNow();
  let removed;
  try {
    removed = await api(`/api/jobs/${job.id}/remove`, { method: 'POST' });
  } catch (e) { toast(e.message, 'bad'); return; }
  // The server's status before the removal, not this page's (it may be a refresh old).
  const wasLive = removed?.was === 'PENDING' || removed?.was === 'RUNNING';
  after();
  undoToast(t('desk.remove.done', { name }), async () => {
    try {
      await api(`/api/jobs/${job.id}/restore`, { method: 'POST' });
      expectOwn(waitsToday([{ ...job, status: removed?.was }]), waited);
      if (wasLive) {
        await api(`/api/jobs/${job.id}/retry`, { method: 'POST' });
        toast(t('desk.retry.done', { name }), 'ok');
      } else {
        toast(t('desk.restore.done', { name }), 'ok');
      }
    } catch (e) {
      toast(e.message, 'bad');
      after();
      // Failed: the row is not shown as restored (undo.js, P19.3).
      return false;
    }
    after();
  }, { anchor });
}

/** «Επαναφορά» of a removed job (P18.12): it is shown again, with the status it has. */
export async function restoreJob(job, after) {
  const waited = waitingNow();
  try {
    await api(`/api/jobs/${job.id}/restore`, { method: 'POST' });
    const n = waitsToday([job]);
    expectOwn(n, waited + n);
    toast(t('desk.restore.done', { name: fileName(job) }), 'ok');
  } catch (e) { toast(e.message, 'bad'); }
  after();
}

/** MCR cancels a waiting or running video; the row and its history stay (P7.20).
 *  Sent at once, so a running tool stops now; «Αναίρεση» puts it back in the queue. */
export async function cancelJob(job, after, anchor = null) {
  forgetOwn();
  const name = fileName(job);
  try {
    await api(`/api/jobs/${job.id}/cancel`, { method: 'POST' });
  } catch (e) { toast(e.message, 'bad'); return; }
  after();
  undoToast(t('desk.cancel.done', { name }), async () => {
    try {
      await api(`/api/jobs/${job.id}/retry`, { method: 'POST' });
      toast(t('desk.retry.done', { name }), 'ok');
    } catch (e) {
      toast(e.message, 'bad');
      after();
      // Failed: the row is not shown as restored (undo.js, P19.3).
      return false;
    }
    after();
  }, { anchor });
}

/* «Ολοκληρώθηκε» and «Αρχειοθέτηση» (P18.17). One button closes a job two
 * ways, as the server decides by its status: a video that waits for a person
 * is recorded as put into Dalet by hand (no undo, so it asks first); one that
 * waits, runs or was cancelled is closed at once (the system sends no file)
 * with «Αναίρεση». Archive hides a finished video and stops nothing. */

/** What «Ολοκληρώθηκε» does to a job in its status (the server decides; this is for the words). */
const MANUAL_DELIVERY = ['REQUIRES_REVIEW', 'MANUAL_DOWNLOAD', 'FAILED', 'AWAITING_APPROVAL'];
export const finishKind = (job) => (MANUAL_DELIVERY.includes(job.status) ? 'manual_delivery' : 'closed');

const ARCHIVABLE = ['COMPLETED', 'COMPLETED_MANUAL', 'CANCELLED', 'FAILED', 'REQUIRES_REVIEW', 'MANUAL_DOWNLOAD'];
export const canArchive = (job) => !job.removed_at && ARCHIVABLE.includes(job.status);
export const canFinish = (job) => !job.removed_at && !job.done_at
  && job.status !== 'COMPLETED' && job.status !== 'COMPLETED_MANUAL'
  && !(job.status === 'RUNNING' && ['DELIVER', 'ARCHIVE', 'DONE'].includes(job.stage));

/** «Ολοκληρώθηκε». */
export async function finishJob(job, after, anchor = null) {
  forgetOwn();
  const name = fileName(job);
  if (finishKind(job) === 'manual_delivery' && !(await confirmDialog({
    title: t('desk.markdone.title', { name }),
    body: t('desk.markdone.body'),
    confirm: t('action.done'),
  }))) return;
  let r;
  try {
    r = await api(`/api/jobs/${job.id}/done`, { method: 'POST' });
  } catch (e) { toast(e.message, 'bad'); return; }
  after();
  if (r?.kind !== 'closed') {
    toast(t('desk.markdone.done', { name }), 'ok');
    return;
  }
  // The server's status before, not this page's (it may be a refresh old).
  const wasLive = r.was === 'PENDING' || r.was === 'RUNNING';
  undoToast(t('desk.done.done', { name }), async () => {
    try {
      await api(`/api/jobs/${job.id}/undone`, { method: 'POST' });
      if (wasLive) {
        await api(`/api/jobs/${job.id}/retry`, { method: 'POST' });
        toast(t('desk.retry.done', { name }), 'ok');
      } else {
        toast(t('desk.done.undone', { name }), 'ok');
      }
    } catch (e) {
      toast(e.message, 'bad');
      after();
      // Failed: the row is not shown as restored (undo.js, P19.3).
      return false;
    }
    after();
  }, { anchor });
}

/** The «Αναίρεση» on a closed card: the mark goes, the job stays stopped. */
export async function unfinishJob(job, after) {
  try {
    await api(`/api/jobs/${job.id}/undone`, { method: 'POST' });
    toast(t('desk.done.undone', { name: fileName(job) }), 'ok');
  } catch (e) { toast(e.message, 'bad'); }
  after();
}

/** «Αρχειοθέτηση»: hidden at once, nothing stopped or deleted; «Αναίρεση» shows it again. */
export async function archiveJob(job, after, anchor = null) {
  forgetOwn();
  const done = job.status === 'COMPLETED' || job.status === 'COMPLETED_MANUAL';
  const name = done ? deliveredName(job) : fileName(job);
  const waited = waitingNow();
  try {
    await api(`/api/jobs/${job.id}/archive`, { method: 'POST' });
  } catch (e) { toast(e.message, 'bad'); return; }
  after();
  undoToast(t('desk.archive.done', { name }), async () => {
    try {
      await api(`/api/jobs/${job.id}/restore`, { method: 'POST' });
      expectOwn(waitsToday([job]), waited);
      toast(t('desk.restore.done', { name }), 'ok');
    } catch (e) {
      toast(e.message, 'bad');
      after();
      // Failed: the row is not shown as restored (undo.js, P19.3).
      return false;
    }
    after();
  }, { anchor });
}

/* «Έγινε ingest» (P18.28): MCR dragged a delivered video into Dalet by hand;
 * the server moves its file into the sub-folder `Ingested` beside it, so the
 * folder shows only what still waits. Acts at once, with «Αναίρεση» (the file
 * goes back to its old name when that is free). */

/** Only a video the system delivered, not yet marked, and with no copy of it running (P27.1). */
export const canIngest = (job) => job.status === 'COMPLETED' && !!job.file_path && !job.ingested_at && !isCopying(job);

/** The words for what the server did. */
function ingestWords(r, job) {
  const name = (r && r.name) || deliveredName(job);
  return t(r && r.kind === 'missing' ? 'desk.ingest.missing' : 'desk.ingest.moved', { name });
}

/** «Έγινε ingest». */
export async function ingestJob(job, after, anchor = null) {
  let r;
  try {
    r = await api(`/api/jobs/${job.id}/ingested`, { method: 'POST' });
  } catch (e) { toast(e.message, 'bad'); after(); modeChanged(e.code); return; }
  after();
  if (r && r.status === 'pending') {
    toast(r.message || t('desk.ingest.pending'), 'warn');
    return;
  }
  undoToast(ingestWords(r, job), () => uningestJob(job, after), { anchor });
}

/** «Αναίρεση» of «Έγινε ingest»: the server says where the file is now. `false` when it refused. */
export async function uningestJob(job, after) {
  let r;
  try {
    r = await api(`/api/jobs/${job.id}/uningested`, { method: 'POST' });
  } catch (e) { toast(e.message, 'bad'); after(); return false; }
  if (r && r.status === 'pending') toast(r.message || t('desk.ingest.pending'), 'warn');
  // A copy of it that reached Dalet stays there (P27.1), and the answer says so.
  else if (r && r.kind === 'moved_back') toast(t(r.copied ? 'desk.dalet.undone' : 'desk.ingest.undone', { name: r.at || deliveredName(job) }), 'ok');
  else toast([t('desk.ingest.left', { at: (r && r.at) || '' }), r && r.copied ? t('desk.dalet.kept') : ''].filter(Boolean).join(' '), 'warn');
  after();
}

/* «Ingest στο Dalet» (P27.1, experimental): with the administrator's switch on, the press copies
 * the delivered file into the set Dalet folder first, and only then moves the original into
 * `Ingested`. The server answers at once and works on; the desk asks `/api/jobs/ingest-state` until
 * the copies this page started have ended, and tells each press's result as one. With the switch
 * off none of this is reached: ingestJob above, as it always was. */

let copyMode = false;

/** Whether the press copies into Dalet (the status payload's `ingest_copy`). */
export const ingestCopy = () => copyMode;

/** From every status payload; `true` when the mode changed and the lists must be drawn again. */
export function setIngestCopy(on) {
  if (copyMode === on) return false;
  copyMode = on;
  return true;
}

/** The copies this page started and has not heard the end of: busy at once, before a list says so. */
const startedHere = new Set();

/** The copy of a delivered video runs now, whichever desk started it. */
export function isCopying(job) {
  return job.status === 'COMPLETED' && !job.ingested_at && (job.ingest_copy_state === 'running' || startedHere.has(job.id));
}

/** What the last copy of a video left undone: 'failed' (nothing in Dalet), 'move' (in Dalet, the
 *  original not moved), or null. */
export function copyTrouble(job) {
  if (!copyMode || job.status !== 'COMPLETED' || job.ingested_at || isCopying(job)) return null;
  if (job.ingest_copy_state === 'failed') return 'failed';
  return job.ingest_copy_state === 'done' && /^MOVE_/.test(job.ingest_copy_code || '') ? 'move' : null;
}

/** What of all this a card shows, for the signatures that decide a redraw. */
export const copySig = (job) => [copyMode, isCopying(job), job.ingest_copy_state, job.ingest_copy_code];

/** Why a copy failed, or why the original was not moved, and what to do. */
export function copyWhy(code) {
  const key = `desk.dalet.why.${code}`;
  return t(code && has(key) ? key : 'desk.dalet.why.other');
}

/** The reason on a video's card, with its button beside it to try again; null when there is none. */
export function copyNote(job) {
  const trouble = copyTrouble(job);
  if (!trouble || job.removed_at) return null;
  return el('div', { class: trouble === 'failed' ? 'jc-hint bad' : 'jc-hint' }, el('strong', {}, copyWhy(job.ingest_copy_code)));
}

/** A desk whose mode is not the server's: mcr.js loads the status at once. */
export function modeChanged(code) {
  if (code === 'MODE_CHANGED') window.dispatchEvent(new CustomEvent('desk:ingest-mode'));
}

/** One video's copy asked for: its answer in the shape the mail's route gives for each of its own. */
export async function startCopy(id, again = false) {
  try {
    const r = await api(`/api/jobs/${id}/ingested?mode=copy${again ? '&again=1' : ''}`, { method: 'POST' });
    return r && r.status === 'pending' ? { id, kind: 'pending', message: r.message } : { id, kind: 'started', name: r && r.name };
  } catch (e) {
    return { id, code: e.code, message: e.message, name: e.body && e.body.name, at: e.body && e.body.at };
  }
}

/** «Ingest στο Dalet» of one video. */
export async function copyJob(job, after, anchor = null) {
  const list = anchor?.closest('[role="tabpanel"]') || document.body;
  const addr = focusAddress(list);
  await followCopies([await startCopy(job.id)], {
    nameOf: () => deliveredName(job),
    after,
    answer: (words) => undoToast(words, () => uningestJob(job, after), { anchor }),
    refocus: () => restoreFocus(list, addr),
  });
}

/** The red messages about copies still on screen: { node, lines: [{ id, name, why }] }. */
let copyErrors = [];

/** Each video with its reason; those with one reason (no folder: all of a mail) are named together. */
function copyWords(lines) {
  const by = new Map();
  for (const { name, why } of lines) by.set(why, [...(by.get(why) || []), name].filter(Boolean));
  return [...by].map(([why, names]) => (names.length ? `${names.join(', ')}: ${why}` : why)).join(' · ');
}

function copyError(lines) {
  copyErrors.push({ node: toast(copyWords(lines), 'bad'), lines });
}

/** A new press on any of `jobs`: what an earlier one said of them is over. What it said of other
 *  videos stays: the card of one refused at the press shows nothing of it. */
function clearCopyErrors(jobs) {
  const old = copyErrors.filter(({ node }) => node.isConnected);
  copyErrors = [];
  for (const e of old) {
    const rest = e.lines.filter((l) => !jobs.some((j) => j.id === l.id));
    if (rest.length === e.lines.length) { copyErrors.push(e); continue; }
    clearError(e.node);
    if (rest.length) copyError(rest);
  }
}

/**
 * What a press's answers lead to: the refused ones are told now, the started ones when they have
 * all ended, and a second copy of what may be in Dalet already is asked first. `nameOf(id)`: the
 * file's name when the answer has none; `answer(words, ids)`: the «Αναίρεση» of what succeeded;
 * `refocus()`: the focus back to where the press was, after «Άκυρο» (the list was drawn again behind it).
 */
export async function followCopies(jobs, { nameOf, after, answer, refocus = null }, asked = false) {
  clearCopyErrors(jobs);
  const asks = asked ? [] : jobs.filter((j) => j.code === 'ALREADY_COPIED' || j.code === 'CHECK_DALET');
  const refused = jobs.filter((j) => (j.code || j.kind === 'pending') && !asks.includes(j));
  const started = jobs.filter((j) => j.kind === 'started').map((j) => ({ id: j.id, name: j.name || nameOf(j.id) }));
  if (started.length) {
    pressAnswered();
    watchCopies(started, after, (rows) => tellCopies(rows, jobs.length, answer));
  }
  after();
  const stale = refused.find((j) => j.code === 'MODE_CHANGED');
  if (stale) {
    copyError([{ id: stale.id, why: stale.message }]);
    modeChanged(stale.code);
  }
  const told = refused.filter((j) => j.code !== 'MODE_CHANGED');
  if (told.length) {
    const lines = told.map((j) => ({ id: j.id, name: j.name || nameOf(j.id), why: j.message || t('desk.ingest.pending') }));
    if (told.some((j) => j.code)) copyError(lines);
    else toast(copyWords(lines), 'warn');
  }
  if (!asks.length) return;
  const line = (j) => {
    const at = clock(j.at);
    const key = j.code === 'CHECK_DALET' ? 'desk.dalet.again.unknown' : 'desk.dalet.again.copied';
    return t(at === '—' ? key : `${key}_at`, { name: j.name || nameOf(j.id), at });
  };
  if (!(await confirmDialog({
    title: t('desk.dalet.again.title'),
    body: [...asks.map(line), t('desk.dalet.again.look')],
    confirm: t('desk.dalet.again.button'),
  }))) {
    if (refocus) refocus();
    return;
  }
  const answers = [];
  for (const j of asks) {
    const r = await startCopy(j.id, true);
    answers.push({ ...r, name: r.name || j.name });
  }
  await followCopies(answers, { nameOf, after, answer }, true);
}

/** How the copies of one press ended: what succeeded with its «Αναίρεση», and each file that did
 *  not with its reason. `pressed`: how many videos the press was for, so a part is never told as all. */
function tellCopies(rows, pressed, answer) {
  const ok = rows.filter((r) => r.ingested);
  // Taken back meanwhile on another desk: neither a success nor a failure.
  const rest = rows.filter((r) => !r.ingested && r.state !== 'undone');
  if (ok.length) {
    const as = ok[0].copied_as;
    let words = tn('desk.dalet.done', ok.length, { name: ok[0].asked });
    // Its name was taken in Dalet: the one it got, to be found there.
    if (ok.length === 1 && as && as !== ok[0].asked) words = t('desk.dalet.done_as', { as });
    if (ok.length < pressed) words = tn('desk.dalet.done_some', ok.length, { total: pressed });
    answer(words, ok.map((r) => r.id));
  }
  const why = (r) => {
    if (r.state === 'failed') return copyWhy(r.code);
    return r.state === 'done' ? copyWhy(r.code || 'MOVE_FAILED') : t('desk.dalet.unknown');
  };
  if (rest.length) copyError(rest.map((r) => ({ id: r.id, name: r.name, why: why(r) })));
}

/* One watcher per desk, for every copy this page started: the first question soon after the press,
 * then one every two seconds while any runs. A question that got no answer is asked again, quietly. */
const COPY_FIRST_MS = 700;
const COPY_POLL_MS = 2000;
/** The server answers for this many ids at most. */
const COPY_ASK_MAX = 200;
/** A copy that landed and is still without its move or its reason after this many answers is told as not moved. */
const COPY_LANDED_ASKS = 30;
/** The presses still going: { left: id -> { name, landed }, rows, after, onSettled }. */
let copyPresses = [];
let copyTimer = null;
let copyAsking = false;

function watchCopies(jobs, after, onSettled) {
  for (const j of jobs) startedHere.add(j.id);
  copyPresses.push({ left: new Map(jobs.map((j) => [j.id, { name: j.name, landed: 0 }])), rows: [], after, onSettled });
  if (copyAsking) return;
  clearTimeout(copyTimer);
  copyTimer = setTimeout(askCopies, COPY_FIRST_MS);
}

async function askCopies() {
  copyAsking = true;
  const ids = [...new Set(copyPresses.flatMap((p) => [...p.left.keys()]))];
  let told = new Map();
  try {
    for (let i = 0; i < ids.length; i += COPY_ASK_MAX) {
      const r = await api(`/api/jobs/ingest-state?ids=${ids.slice(i, i + COPY_ASK_MAX).join(',')}`);
      for (const row of r.jobs) told.set(row.id, row);
    }
  } catch { told = null; /* the server works on without us */ }
  copyAsking = false;
  const ended = told ? settleCopies(ids, told) : [];
  if (copyPresses.length) copyTimer = setTimeout(askCopies, COPY_POLL_MS);
  for (const tell of ended) tell();
}

/** Take the answers in; returns what there is to tell, one function for each press that ended. */
function settleCopies(ids, told) {
  const redraw = new Set();
  for (const p of copyPresses) {
    for (const [id, was] of [...p.left]) {
      // Started after the question was sent: the next answer has it.
      if (!ids.includes(id)) continue;
      const row = told.get(id);
      if (row && !row.ingested && row.state === 'running') continue;
      if (row && !row.ingested && row.state === 'done' && !row.code && ++was.landed < COPY_LANDED_ASKS) continue;
      p.left.delete(id);
      startedHere.delete(id);
      p.rows.push({ id, state: null, ...row, name: (row && row.name) || was.name, asked: was.name });
      redraw.add(p.after);
    }
  }
  const ended = copyPresses.filter((p) => !p.left.size);
  copyPresses = copyPresses.filter((p) => p.left.size);
  for (const after of redraw) after();
  return ended.map((p) => () => p.onSettled(p.rows));
}

/** «Ίδιο βίντεο με #N» (P18.18): the same video queued before for another
 *  journalist. Information only; null when it is not. */
export function sameVideoNode(job) {
  const n = Number(job && job.same_video_as) || 0;
  if (!n) return null;
  return el('span', { class: 'badge same-video', title: t('desk.same_video.title', { n }) }, t('desk.same_video', { n }));
}

/** «Κομμάτι 12:30 – 15:45» of a job that was cut; null for every other (P23.4). */
export function pieceNote(job) {
  if (!job || job.clip_state !== 'cut' || job.clip_in_ms == null || job.clip_out_ms == null) return null;
  return el('span', { class: 'piece-note' }, t('card.piece', { range: rangeText(toFrames(job.clip_in_ms), toFrames(job.clip_out_ms)) }));
}

/** The link's own title, one dim line under the video's name (P23.4): `link_title` is there only
 *  when it says more than the name; nor is it repeated where the mail's line has the same words. */
export function linkTitleNode(job, subject = job && job.mail_subject) {
  const title = String((job && job.link_title) || '').trim();
  if (!title || title === String(subject || '').trim()) return null;
  return el('div', { class: 'link-title', title }, title);
}

/** Download a delivered video again: it goes on air again, so it is asked. */
export async function redownloadJob(job, after) {
  const name = deliveredName(job);
  if (!(await confirmDialog({
    title: t('desk.redownload.title', { name }),
    body: [t('desk.redownload.body1'), t('desk.redownload.body2')],
    confirm: t('desk.redownload.button'),
  }))) return;
  try {
    await api(`/api/jobs/${job.id}/redownload`, { method: 'POST' });
    toast(t('desk.retry.done', { name }), 'ok');
    after();
  } catch (e) { toast(e.message, 'bad'); }
}

/** «Λάθος βίντεο»: the same dialog wherever it appears (a held video in
 *  approval.js, an automatic delivery here); `what` says what follows. */
export function confirmWrongVideo(name, what) {
  return confirmDialog({
    title: t('desk.wrong.title', { name }),
    body: what,
    confirm: t('desk.wrong.button'),
    danger: true,
  });
}

/** Delivered without approval from a player MCR has not approved yet (P28), not by a trusted recipe. */
const byPlayer = (job) => !!job.repair && job.repair.by === 'player';

/** MCR says a video that was delivered without approval was the wrong one (P10.16a, P28.3): the
 *  trusted recipe loses its trust on that site, or the player's next videos wait for MCR. The file
 *  is in the delivery folder and is never touched. */
export async function wrongVideoJob(job, after) {
  const name = deliveredName(job);
  // Only one MCR marked «Έγινε ingest» is known to be in Dalet.
  const [where, done] = job.ingested_at
    ? [t('desk.wrong.auto.body2_ingested'), t('desk.wrong.auto.done_ingested')]
    : [t('desk.wrong.auto.body2'), t('desk.wrong.auto.done')];
  if (!(await confirmWrongVideo(name, [t(byPlayer(job) ? 'desk.wrong.player.body1' : 'desk.wrong.auto.body1'), where]))) return;
  try {
    await api(`/api/jobs/${job.id}/wrong-video`, { method: 'POST' });
    toast(done, 'ok');
    after();
  } catch (e) { toast(e.message, 'bad'); }
}

/** The words of such a delivery: a new player with its site, or a trusted recipe with its approvals, if any. */
function autoDeliveredText(repair) {
  if (repair.by === 'player') return repair.source_host ? t('desk.auto.player', { host: repair.source_host }) : t('desk.auto.player_unknown');
  const n = Number(repair.recipe_approvals) || 0;
  return n > 0 ? t('desk.auto.note', { n }) : t('desk.auto.note_none');
}

/** The note of a delivery that skipped MCR's approval, with "Λάθος βίντεο" while MCR has not pressed
 *  it; null for other jobs. A new player's note goes once MCR took the video or closed it; one MCR
 *  called wrong says so for good, so that nobody else takes it. */
export function autoDeliveredNode(job, after) {
  const repair = job && job.repair;
  if (!repair || repair.auto_delivered !== true) return null;
  if (byPlayer(job) && !repair.wrong_video && (job.ingested_at || job.done_at)) return null;
  return el('div', { class: 'jc-found auto-delivered' },
    el('span', {}, autoDeliveredText(repair)),
    repair.wrong_video
      ? el('span', { class: 'badge bad gap-left' }, t(byPlayer(job) ? 'desk.auto.player_wrong' : 'desk.auto.revoked'))
      : el('button', {
        class: 'btn btn-danger gap-left', type: 'button',
        title: t('desk.auto.wrong_title'),
        onClick: () => wrongVideoJob(job, after),
      }, t('desk.wrong.button')));
}

/** Queue one of the videos the sniffer found in a job's article. */
export async function queueOffer(jobId, offer, after) {
  try {
    const r = await api(`/api/jobs/${jobId}/offers/queue`, { method: 'POST', body: { url: offer.url } });
    toast(t('desk.offer.done', { index: r.index_str, id: r.job_id }), 'ok');
    after();
  } catch (e) { toast(e.message, 'bad'); }
}

/* ------------------------------------------------------------------ *
 * A video card's actions (P19.6): one card, one order, on every tab (the
 * opened mail, «Σε εξέλιξη», «Θέλουν προσοχή», «Ολοκληρωμένα»). Three
 * groups, always in this order: the next step (one button with weight, an
 * outline in the card's state colour), the helpers (quiet), and at the
 * right edge «Ολοκληρώθηκε» and «Περισσότερα ▾». The menu holds the rest,
 * always in MORE_ORDER, each line with one line of explanation; what throws
 * work away comes last, after a separator, in red. Every button and line
 * acts on the job as the newest data has it (`live()`), its gate checked
 * again at the click: when it no longer applies, nothing is sent and the
 * list is drawn again; otherwise the server's answer decides. While one
 * action runs, the others of the card do nothing (one request per press).
 * ------------------------------------------------------------------ */

/** The lines of «Περισσότερα ▾», in their one order; a separator before the first of DANGER. */
export const MORE_ORDER = ['retry', 'cut', 'rename', 'redownload', 'undo-done', 'undo-ingest', 'history', 'archive', 'cancel', 'remove'];
const DANGER = ['cancel', 'remove'];

const isLive = (job) => job.status === 'PENDING' || job.status === 'RUNNING';
const isDelivered = (job) => job.status === 'COMPLETED' || job.status === 'COMPLETED_MANUAL';
const isGone = (job) => !!job.removed_at;
/** What «Δοκιμή ξανά» is for: a video that needs MCR (a photo is CANCELLED). */
const RETRYABLE = ['REQUIRES_REVIEW', 'FAILED', 'CANCELLED'];
/** A job's link as a person reads it: without our own `#omni-item=K` (P18.29b). */
const shownUrl = (url) => String(url ?? '').replace(/#omni-item=\d{1,2}$/, '');

/** An offered video's address in one line (44 letters, what its narrowest card shows): the site and
 *  the END of the address, where two videos of one site differ (P27.2). */
export function offerUrl(url) {
  const s = shownUrl(url).replace(/^https?:\/\/(www\.)?/i, '');
  if (s.length <= 44) return s;
  const host = s.split(/[/?#]/, 1)[0].slice(0, 22);
  return `${host}…${s.slice(host.length + 1 - 44)}`;
}

/** Not removed or archived, not closed by MCR: a video the opened mail still works on. */
const working = (j) => !isGone(j) && !j.done_at;
/** The server says whether a long video's choice is open (P23.3); the page keeps no rule of its own. */
const choosable = (j) => j.can_choose_piece === true;
/** A source to watch: not a held video's (its approval card has its player), nor one that waits (its button opens it). */
const watchable = (j) => j.has_source === true && j.status !== 'AWAITING_APPROVAL' && j.clip_state !== 'wait';
const never = () => false;
const always = () => true;

/**
 * When each action is offered: action → tab → predicate `(job, opts)`. Checked when the card is
 * drawn and again at the click. Each tab offers exactly what its own buttons offered before P19.6
 * (HEAD 60526b3: inbox.js moreNode, mcr.js activeCard / deliveredCard / reviewCard / completed
 * rows), plus what the brief added for a video that is not removed (open link everywhere; «Έγινε
 * ingest» and «Αρχειοθέτηση» on the queue's delivered card and the completed table). So:
 * - mail: a removed or archived video has «Άνοιγμα συνδέσμου» and «Επαναφορά» only; a closed one
 *   «Αναίρεση ολοκλήρωσης», «Αρχειοθέτηση», «Αφαίρεση».
 * - review: every action of the card whatever `removed_at` / `cleared_at` (the server's retry and
 *   other link bring a removed video back); «Αφαίρεση», or «Επαναφορά» once removed.
 * - queue / completed: «Νέα λήψη…» on every delivered row, an archived one too (the server
 *   re-downloads it and shows it again).
 */
const GATES = {
  retry: {
    mail: (j) => working(j) && RETRYABLE.includes(j.status),
    queue: never,
    review: (j) => RETRYABLE.includes(j.status),
    completed: never,
  },
  cut: {
    mail: (j) => choosable(j),
    queue: (j) => choosable(j),
    review: (j) => choosable(j),
    completed: never,
  },
  preview: {
    mail: (j) => watchable(j),
    queue: (j) => watchable(j),
    review: (j) => watchable(j),
    completed: (j) => watchable(j),
  },
  finish: {
    mail: (j) => canFinish(j) && j.status !== 'AWAITING_APPROVAL',
    queue: (j) => canFinish(j),
    review: always,
    completed: never,
  },
  ingest: {
    mail: (j) => !isGone(j) && canIngest(j),
    queue: (j) => !isGone(j) && canIngest(j),
    review: never,
    completed: (j) => !isGone(j) && canIngest(j),
  },
  'other-link': {
    mail: (j, o) => !!o.otherLink && working(j) && (isPhoto(j) || j.status === 'REQUIRES_REVIEW' || j.status === 'FAILED'),
    queue: never,
    review: (j, o) => !!o.otherLink && j.status !== 'MANUAL_DOWNLOAD',
    completed: never,
  },
  rename: {
    mail: (j, o) => !!o.rename && working(j) && canRename(j),
    queue: (j, o) => !!o.rename && canRename(j),
    review: (j, o) => !!o.rename && canRename(j),
    completed: never,
  },
  redownload: {
    mail: (j) => !isGone(j) && isDelivered(j),
    queue: (j) => isDelivered(j),
    review: never,
    completed: (j) => isDelivered(j),
  },
  'undo-done': {
    mail: (j) => !isGone(j) && !!j.done_at,
    queue: never,
    review: never,
    completed: never,
  },
  'undo-ingest': {
    mail: (j) => !isGone(j) && !!j.ingested_at,
    queue: never,
    review: never,
    completed: never,
  },
  history: {
    mail: never,
    queue: never,
    review: (j, o) => !!o.history,
    completed: never,
  },
  archive: {
    mail: (j) => canArchive(j),
    queue: (j) => canArchive(j),
    review: (j) => canArchive(j),
    completed: (j) => canArchive(j),
  },
  cancel: {
    mail: (j) => working(j) && isLive(j),
    queue: (j) => isLive(j),
    review: never,
    completed: never,
  },
  remove: {
    mail: (j) => !isGone(j) && !isDelivered(j) && j.status !== 'AWAITING_APPROVAL',
    queue: (j) => isLive(j),
    review: (j) => !isGone(j),
    completed: never,
  },
  restore: {
    mail: (j) => isGone(j),
    queue: never,
    review: (j) => isGone(j),
    completed: never,
  },
};

/** Whether `act` is offered for `job` on the card's tab (`opts.ctx`). */
export function offers(act, job, opts) {
  const gate = GATES[act] && GATES[act][opts.ctx];
  return !!gate && gate(job, opts);
}

/**
 * The next step of a job: 'cut' (a long video waits for the choice, P23.4), 'retry' (it needs MCR),
 * 'finish' (a file-locker link, or the review card's «Ολοκληρώθηκε» first), 'ingest' (delivered, not
 * marked), or null (running, waiting, closed,
 * removed in the mail). On the review tab it is its group's primary (worklist.js primaryOf),
 * whatever `removed_at`, as its card had it; 'override' is the card's link field, so no button.
 */
export function nextStep(job, opts) {
  if (job.clip_state === 'wait') return offers('cut', job, opts) ? 'cut' : null;
  if (opts.ctx === 'review') {
    if (job.status === 'MANUAL_DOWNLOAD' || opts.primary === 'markdone') return offers('finish', job, opts) ? 'finish' : null;
    if (opts.primary === 'override') return null;
    return offers('retry', job, opts) ? 'retry' : null;
  }
  if (job.status === 'MANUAL_DOWNLOAD') return offers('finish', job, opts) ? 'finish' : null;
  if (isDelivered(job)) return offers('ingest', job, opts) ? 'ingest' : null;
  return offers('retry', job, opts) ? 'retry' : null;
}

/** The lines of «Περισσότερα ▾» a job has, in MORE_ORDER: the gates, less what the card shows. */
export function moreActs(job, opts) {
  const next = nextStep(job, opts);
  return MORE_ORDER.filter((act) => offers(act, job, opts) && act !== next);
}

/** The words of an action: its label and the line of explanation under it in the menu. */
const ACT_WORDS = {
  retry: () => [t('action.retry'), t('card.note.retry')],
  cut: () => [t('action.cut_again'), t('card.note.cut')],
  rename: () => [t('action.rename'), t('queue.rename.title')],
  redownload: () => [t('action.redownload'), t('card.note.redownload')],
  'undo-done': () => [t('card.undo_done'), t('card.note.undo_done')],
  'undo-ingest': () => [t('card.undo_ingest'), t('card.note.undo_ingest')],
  history: () => [t('action.history'), t('card.note.history')],
  archive: () => [t('action.archive'), t('card.note.archive')],
  // On the queue tab a cancelled video leaves the list; its mail (Email tab) still shows it.
  cancel: (j, o) => [t('action.cancel'), t(o.ctx === 'queue' ? 'card.note.cancel_queue' : 'card.note.cancel')],
  // A video with nothing running has nothing to stop: the line says only what it does.
  remove: (j) => [t('action.remove'), t(isLive(j) ? 'card.note.remove_live' : 'card.note.remove')],
};

/**
 * The actions of a video card: a `.jc-actions` node, or null when the card has none (a held
 * video: its actions are on its approval card). `opts`:
 *   ctx         'mail' | 'queue' | 'review' | 'completed' (the tab; for the styles)
 *   after       the list's refresh, called by every action
 *   live        () => the job as the newest data has it, or null once it left the list
 *   primary     the review card's primaryOf(job), or null
 *   rename      (job) => opens the card's rename field; null where there is none
 *   otherLink   { open, toggle() }: the card's «Άλλος σύνδεσμος…» field; null where there is none
 *   history     () => shows or hides the card's history; null where there is none
 * What each tab offers is GATES's data, never a flag of the caller.
 */
export function jobActions(job, opts) {
  if (job.status === 'AWAITING_APPROVAL' && !isGone(job)) return null;
  const after = opts.after;
  const box = el('div', { class: 'jc-actions', 'data-ctx': opts.ctx });
  const current = () => (opts.live ? opts.live() : job);
  // One request per press: while an action of the card runs, its other controls do nothing and
  // «Περισσότερα ▾» does not open (menuButton reads aria-busy). Never `disabled`: a dialog gives the
  // focus back to the button it was opened from.
  const busy = (on) => {
    if (on) box.setAttribute('aria-busy', 'true'); else box.removeAttribute('aria-busy');
    for (const b of box.querySelectorAll('[aria-haspopup]')) {
      if (on) b.setAttribute('aria-busy', 'true'); else b.removeAttribute('aria-busy');
    }
  };
  /** Act `act` from `node` on the job as it is now; refused (and redrawn) when its gate no longer holds. */
  const perform = async (act, node, fn) => {
    if (box.getAttribute('aria-busy') === 'true') return;
    const now = current();
    if (!now || !offers(act, now, opts)) {
      after();
      return;
    }
    const anchor = rowOf(node);
    busy(true);
    try {
      await fn(now, anchor);
    } finally {
      busy(false);
    }
  };
  /** The video window (P23.4), to watch or to choose a piece. */
  const watch = (j, cut) => openPlayer(j, {
    name: isDelivered(j) ? deliveredName(j) : fileName(j),
    title: j.link_title || '',
    note: cut ? null : pieceNote(j),
    cut,
    after,
    // The list may have been drawn again behind it: the focus goes to the same video's button, or its card.
    refocus: () => {
      const cards = [...document.querySelectorAll(`[data-job="${j.id}"]`)].filter((n) => n.offsetParent !== null);
      const place = cards.map((n) => n.querySelector(`[data-act="${cut ? 'cut' : 'preview'}"], [data-act="more"], .jc-name`)).find(Boolean) || cards[0];
      if (place) place.focus({ preventScroll: true });
    },
  });
  const RUN = {
    retry: (j) => retryJob(j, after),
    cut: (j) => watch(j, true),
    preview: (j) => watch(j, false),
    finish: (j, anchor) => finishJob(j, after, anchor),
    ingest: (j, anchor) => ingestJob(j, after, anchor),
    redownload: (j) => redownloadJob(j, after),
    'undo-done': (j) => unfinishJob(j, after),
    'undo-ingest': (j) => uningestJob(j, after),
    archive: (j, anchor) => archiveJob(j, after, anchor),
    cancel: (j, anchor) => cancelJob(j, after, anchor),
    remove: (j, anchor) => removeJob(j, after, anchor),
    restore: (j) => restoreJob(j, after),
    // On the card only, nothing sent: its own field or panel.
    rename: (j) => opts.rename(j),
    history: () => opts.history(),
  };
  // The mode the card was drawn with (P27.1): what the button says is what it asks for; the server
  // refuses a mode that is no longer its own.
  const copy = ingestCopy();
  if (copy) RUN.ingest = (j, anchor) => copyJob(j, after, anchor);
  const button = (act, cls, label, title = null) => el('button', {
    class: cls, type: 'button', title, 'data-act': act,
    onClick: (ev) => perform(act, ev.currentTarget, RUN[act]),
  }, label);

  // 1. The next step: an outline in the card's state colour (amber: MCR's turn; green: delivered).
  const next = nextStep(job, opts);
  let first = null;
  if (next === 'cut') first = button('cut', 'btn btn-state warn', t('action.cut'), t('card.note.cut'));
  else if (next === 'retry') first = button('retry', 'btn btn-state warn', t('action.retry'));
  else if (next === 'finish') first = button('finish', 'btn btn-state warn', t('action.done'), finishTitle(job));
  else if (next === 'ingest' && copy) first = button('ingest', 'btn btn-state', t('action.ingest_copy'), t(copyTrouble(job) === 'move' ? 'desk.dalet.title_move' : 'desk.dalet.title'));
  else if (next === 'ingest') first = button('ingest', 'btn btn-state', t('action.ingest'), t('desk.ingest.title'));
  // Its copy to Dalet runs (P27.1): the same button, off, in its place.
  else if (opts.ctx !== 'review' && !isGone(job) && isCopying(job)) first = el('button', { class: 'btn btn-state', type: 'button', disabled: true, 'data-act': 'ingest' }, t('desk.dalet.running'));

  // 2. The helpers: quiet text buttons. In the opened mail's rail they are also the first lines of
  // «Περισσότερα ▾» (`narrow`), shown there instead of on the card when the rail is narrow (app.css
  // container `rail`, P19.9): the same acts, so the card keeps two lines at most.
  const helpers = [];
  const narrow = [];
  const inRail = opts.ctx === 'mail';
  if (offers('other-link', job, opts)) {
    helpers.push(el('button', {
      class: 'btn btn-quiet', type: 'button', 'data-act': 'other-link', 'aria-expanded': String(!!opts.otherLink.open),
      onClick: () => opts.otherLink.toggle(),
    }, t('mail.other_link')));
    if (inRail) narrow.push({ act: 'other-link', label: t('mail.other_link'), note: t('mail.other_link.label'), narrow: true, run: () => opts.otherLink.toggle() });
  }
  const href = safeHref(job.url);
  if (href) {
    helpers.push(el('a', {
      class: 'btn btn-quiet', href, target: '_blank', rel: 'noopener noreferrer', title: shownUrl(job.url), 'data-act': 'open-link',
    }, icon('external-link'), t('action.open_link')));
    if (inRail) {
      narrow.push({
        act: 'open-link', label: t('action.open_link'), note: shownUrl(job.url), title: shownUrl(job.url), narrow: true,
        run: () => window.open(href, '_blank', 'noopener,noreferrer'),
      });
    }
  }

  if (offers('preview', job, opts)) {
    helpers.push(button('preview', 'btn btn-quiet', [icon('play'), t('action.preview')], t('card.note.preview')));
    if (inRail) narrow.push({ act: 'preview', label: t('action.preview'), note: t('card.note.preview'), narrow: true, run: (b) => perform('preview', b, RUN.preview) });
  }

  // 3. At the right edge: «Ολοκληρώθηκε» (when it is not the next step), «Επαναφορά», «Περισσότερα ▾».
  /** The menu's lines, made when it opens, from the job as it is then: MORE_ORDER, a separator
   *  before what throws work away (red), so the first line, where the focus starts, never does. */
  const moreItems = (j) => {
    const lines = [];
    for (const act of moreActs(j, opts)) {
      const danger = DANGER.includes(act);
      if (danger && lines.length && !lines.some((l) => l !== 'sep' && l.danger)) lines.push('sep');
      const [label, note] = ACT_WORDS[act](j, opts);
      lines.push({ act, label, note, danger, run: (b) => perform(act, b, RUN[act]) });
      // Its copy in Dalet stays (P27.1).
      if (act === 'undo-ingest' && j.ingest_copy_state === 'done') lines.at(-1).note = t('card.note.undo_ingest_copied');
    }
    // The rail's helpers first, then a line, then the rest; all three only while the rail is narrow.
    return narrow.length ? [...narrow, ...(lines.length ? ['sep-narrow', ...lines] : [])] : lines;
  };
  const end = [];
  if (next !== 'finish' && offers('finish', job, opts)) end.push(button('finish', 'btn', t('action.done'), finishTitle(job)));
  if (offers('restore', job, opts)) end.push(button('restore', 'btn', t('action.restore')));
  if (moreActs(job, opts).length || narrow.length) {
    // With only the helpers in it, the menu is there only while the rail is narrow.
    end.push(el('div', { class: moreActs(job, opts).length ? 'menu-wrap' : 'menu-wrap narrow-only' }, menuButton(
      { class: 'btn btn-more-text', 'aria-label': t('action.more'), title: t('card.more.title'), 'data-act': 'more' },
      [t('action.more'), el('span', { class: 'caret', 'aria-hidden': 'true' }, '▾')],
      () => moreItems(current() || job),
    )));
  }

  const groups = [
    first ? el('div', { class: 'act-next' }, first) : null,
    helpers.length ? el('div', { class: 'act-help' }, helpers) : null,
    end.length ? el('div', { class: 'act-end' }, end) : null,
  ].filter(Boolean);
  if (!groups.length) return null;
  box.append(...groups);
  return box;
}

/** «Ολοκληρώθηκε»'s tooltip: what it does to this job. */
function finishTitle(job) {
  return t(finishKind(job) === 'manual_delivery' ? 'desk.done.title_manual' : 'desk.done.title_closed');
}

/* ------------------------------------------------------------------ *
 * A video's history, in words, with the raw lines underneath (P7.15).
 * Shared by the Email tab's job card and the review card.
 * ------------------------------------------------------------------ */

/** `14:05`, or a dash when there is no usable time. */
export function clock(at) {
  const d = at ? new Date(at) : null;
  if (!d || Number.isNaN(d.getTime())) return '—';
  return d.toLocaleTimeString(t('locale'), { hour: '2-digit', minute: '2-digit', hour12: false });
}

/** Who did it, from the audit's «name (#3)» or «open-mcr 10.0.0.5»: the name alone. */
const actorName = (who) => (/^open-mcr\b/.test(who) ? 'MCR' : who.replace(/ \(#\d+\)$/, ''));

/** One event in words, or null when it is only for engineers. The server's
 *  messages are English; a Greek ERROR line is already for MCR. */
export function eventText(ev) {
  const m = String(ev.message || '');
  let x;
  if (/^Queued as /.test(m)) return t('event.queued');
  if ((x = /^Stage (\w+)$/.exec(m))) return STAGE_TEXT[x[1]] || x[1];
  if (/^Finished as COMPLETED_MANUAL/.test(m)) return t('event.done_manual');
  if (/^Finished as COMPLETED/.test(m)) return t('event.done');
  if (/^Finished as AWAITING_APPROVAL/.test(m)) return t('event.held');
  if (/^Finished as MANUAL_DOWNLOAD/.test(m)) return t('event.manual');
  if (/^Finished as /.test(m)) return t('event.review');
  if ((x = /retrying in (\d+) s/.exec(m))) return t('event.retrying', { n: x[1] });
  if (/^Download again requested/.test(m)) return t('event.redownload');
  if ((x = /^Renamed to (\S+)/.exec(m))) return t('event.renamed', { name: x[1] });
  if (/^Queued by .* from the email/.test(m)) return t('event.added_from_mail');
  if ((x = /^Offered video queued by MCR as (\S+)/.exec(m))) return t('event.offer_queued', { index: x[1] });
  if (/more video\(s\) in this article offered to MCR/.test(m)) return t('event.offers');
  if (/^The page holds \d+ videos/.test(m)) return t('event.many');
  if (/^Direct download failed; sniffing/.test(m)) return t('event.sniffing');
  if (/^Sniffed stream:/.test(m)) return t('event.sniffed');
  if (/^Sniffer found no stream/.test(m)) return t('event.sniff_none');
  if ((x = /^The source has a hole: no picture and no sound for (\d+\.\d) s at (\d+(?::\d\d){1,2})(?: \(and \d+ more\))?$/.exec(m))) return t('event.source_hole', { secs: x[1], at: x[2] });
  if (/^The source has no sound:/.test(m)) return t('event.source_silent');
  // «Έγινε ingest» and the copy to Dalet (P27.1).
  if ((x = /^Copied to Dalet by (.+?): (.+) -> /.exec(m))) return t('event.dalet_copied', { who: actorName(x[1]), name: x[2] });
  if ((x = /^Copy to Dalet failed \((\w+)\)/.exec(m))) return t('event.dalet_failed', { why: copyWhy(x[1]) });
  if ((x = /^Copied to Dalet but not moved \((\w+)\)/.exec(m))) return t('event.dalet_not_moved', { why: copyWhy(x[1]) });
  if ((x = /^Ingest done by (.+?): /.exec(m))) return t('event.ingest_done', { who: actorName(x[1]) });
  if ((x = /^Ingest undone by (.+?): /.exec(m))) return t('event.ingest_undone', { who: actorName(x[1]) });
  if (ev.level === 'ERROR' && [...m].some((c) => c.charCodeAt(0) >= 0x370 && c.charCodeAt(0) <= 0x3ff)) return m;
  return null;
}

export function eventClass(ev) {
  if (/^Finished as COMPLETED/.test(ev.message || '')) return 'ok';
  if (ev.level === 'ERROR') return 'bad';
  if (ev.level === 'WARN') return 'warn';
  return /^Stage /.test(ev.message || '') ? 'run' : '';
}

/**
 * The timeline list plus the raw lines under «Τεχνικές λεπτομέρειες».
 * `techIsOpen` says whether the raw lines start open; `onTechToggle(open)` is
 * told when the person opens or closes them, so a re-render keeps the choice.
 */
export function timelineNode(events, techIsOpen, onTechToggle) {
  const told = events.map((ev) => [ev, eventText(ev)]).filter(([, text]) => text);
  const details = el('details', { class: 'tech' },
    el('summary', {}, t('desk.tech_count', { n: events.length })),
    el('ul', { class: 'tech-log mono' }, events.map((ev) => el('li', {}, `${clock(ev.at)}  ${ev.level}  ${ev.stage || ''}  ${ev.message}`))));
  if (techIsOpen) details.open = true;
  details.addEventListener('toggle', () => onTechToggle(details.open));
  return el('div', { class: 'jc-history' },
    told.length ? el('ul', { class: 'timeline' }, told.map(([ev, text]) => el('li', { class: eventClass(ev) }, el('time', {}, clock(ev.at)), text))) : null,
    details);
}
