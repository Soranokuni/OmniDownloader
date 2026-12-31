/* «Αναίρεση» instead of «Are you sure?» (plan P12.4), answered where the
 * click was (P19.3).
 *
 * A reversible action acts at once and offers «Αναίρεση» for 8 seconds. Two kinds:
 *
 *   deferAction: the change is not sent yet. What it hides disappears from
 *     the lists now (`hides(view, job)`), and the request goes out when the
 *     8 seconds are over. «Αναίρεση» drops it; nothing ever reached the server.
 *     Used where the server has no way back: removing a job, hiding old ones,
 *     clearing delivered ones, a journalist's own cancel.
 *
 *   undoToast: the change was already sent (a desk cancel must stop a running
 *     tool now, not in 8 s); «Αναίρεση» runs `undo`, which sends it back.
 *
 * Where the answer shows. Given an anchor (the row or card the action was
 * taken on) that is on screen, the row becomes a one-line receipt in its own
 * place: ✓, the words, «Αναίρεση», and a bar that shrinks over the 8 s. The
 * receipt stands for the row by the row's key (`data-key` / `data-job`): the
 * lists keep it across their refreshes (`withReceipts`, `keptInPlace`), even
 * when the server no longer lists that row. When the time ends it folds away
 * and the list shows its real state; «Αναίρεση» puts the row back at once with
 * the focus on its head. Without an anchor (a batch), or once the receipt can
 * no longer be seen (another filter, page or tab, a folded day, a closed mail),
 * the answer is the strip: bottom centre, placed right after the tab strip so
 * that Tab reaches it early. It stacks the newest three lines; older ones keep
 * their own 8 s hidden and take a place when one ends. Only its own time (or HOLD_MAX_MS of pause for a request
 * not sent yet) or its «Αναίρεση» ends an answer.
 *
 * The 8 s clock stops while the pointer or the focus is on the answer and while
 * the browser tab is hidden. A page left within the time sends what is still
 * waiting at once, best effort. Nothing here builds HTML from a string.
 */

import { el } from '/static/app.js?v=11';
import { toast } from '/static/toast.js?v=30';
import { t } from '/static/text.js?v=28';

export const UNDO_MS = 8000;
/** A receipt whose time ended folds this long (app.css `.rc-fold`). */
const FOLD_MS = 180;
/** After «Αναίρεση» the row keeps its place this long for the list's next load. */
const RESTORE_MS = 6000;
/** How often a live answer checks that it can still be seen, and counts its seconds. */
const TICK_MS = 250;
/** A deferred request (not sent yet) is held by a pause this long in all at most; an
 *  answer whose request was already sent may stay as long as it is pointed at or focused. */
export const HOLD_MAX_MS = 30000;
/** The strip shows this many live lines at most, stacked; more run on hidden. */
export const STRIP_LINES = 3;
/** A failed «Αναίρεση» leaves the receipt (without the button) this long, then the real state shows. */
const FAILED_MS = 4000;
/** A click counts as the action's start for this long (the request may be slow). */
const PRESS_MS = 60000;

const ROWS = '[data-key], [data-job]';
const keyOf = (n) => (n && n.dataset ? (n.dataset.key ?? n.dataset.job ?? null) : null);
/** What kind of row a node is: a video's card in the open mail and its line in the late strip
 *  share a key, and a receipt stands only for a row of its own kind. */
const kindOf = (n) => `${n.tagName}.${n.classList[0] || ''}`;
const lessMotion = window.matchMedia('(prefers-reduced-motion: reduce)');
const setText = (node, text) => { if (node.textContent !== text) node.textContent = text; };

/** A row's head: the row itself when the keyboard walks it, else its own head control (as desk.js). */
function headOf(row) {
  if (!row) return null;
  return row.matches('[data-nav]') ? row : row.querySelector('[data-nav], [data-head]');
}

let host = null;
function strip() {
  if (!host || !host.isConnected) {
    host = el('div', { class: 'undo-host', role: 'status', 'aria-live': 'polite' });
    // Right after the tab strip, so that Tab reaches it early; it shows at the bottom centre.
    const tabs = document.querySelector('.tabs');
    if (tabs) tabs.after(host);
    else document.body.append(host);
  }
  return host;
}
// The live region exists before its first line, or a screen reader may not announce it.
strip();

/** The live answers, oldest first. */
const lines = [];
/** Rows whose «Αναίρεση» is bringing them back: key -> { until (ms; Infinity while it runs), kind }. */
const restoring = new Map();
const restoringNow = (key) => {
  const r = restoring.get(String(key));
  return r && r.until > Date.now() ? r : null;
};

/** The last click: on which row, and whether from the keyboard (Enter or Space on a button: `detail` 0). */
let lastPress = null;
document.addEventListener('click', (ev) => {
  const row = ev.target instanceof Element ? ev.target.closest(ROWS) : null;
  lastPress = { key: keyOf(row), keys: ev.detail === 0, at: Date.now() };
}, true);

/** The press was answered (work goes on in the background, P27.1): a receipt that comes later does
 *  not pull the focus to itself, unless the focus is still in its row. */
export function pressAnswered() {
  if (lastPress) lastPress.late = true;
}

/** Receipts whose «Αναίρεση» failed: shown without the button for FAILED_MS, then folded. */
const failedLines = new Set();

/** The line whose receipt stands for row `key`: a live one, or one whose «Αναίρεση» failed. */
function receiptLine(key) {
  if (key == null) return null;
  const k = String(key);
  return lines.find((l) => l.mode === 'receipt' && l.key === k) || [...failedLines].find((l) => l.key === k) || null;
}

/** The receipt standing in for row `key`, or null. */
export function receiptFor(key) {
  const line = receiptLine(key);
  return line ? line.node : null;
}

/** Row `key` keeps its place in its list though the server may no longer list
 *  it: while its receipt shows, and while its «Αναίρεση» brings it back. */
export function keptInPlace(key) {
  if (key == null) return false;
  return !!receiptLine(key) || !!restoringNow(key);
}

/**
 * `nodes` (what a list is about to show) with each row that has a live
 * receipt swapped for its receipt: the list moves the receipt, never rebuilds
 * or drops it. With `host`, a kept row or receipt already in `host` whose row
 * the list no longer offers stays after the node it followed (or before the
 * one it preceded); when neither is offered any more (another page, another
 * filter) it is not kept here, and its «Αναίρεση» goes on in the strip.
 */
export function withReceipts(nodes, host = null) {
  const out = nodes.map((n) => {
    const line = receiptLine(keyOf(n));
    if (!line || line.node === n || line.kind !== kindOf(n)) return n;
    // The list's newest drawing of the row: what the receipt gives back when its time ends.
    line.row = n;
    return line.node;
  });
  if (!host) return out;
  const at = (n) => out.findIndex((x) => x === n || (keyOf(n) != null && keyOf(x) === keyOf(n)));
  // Only the receipt itself, or the row its «Αναίρεση» put back: never another list's row with the same key.
  const keptHere = (n, key) => receiptLine(key)?.node === n || restoringNow(key)?.kind === kindOf(n);
  let before = null;
  for (const n of [...host.children]) {
    const key = keyOf(n);
    if (key != null && at(n) < 0 && keptHere(n, key)) {
      let i = before ? at(before) + 1 : -1;
      if (!before) {
        let next = n.nextElementSibling;
        while (next && at(next) < 0) next = next.nextElementSibling;
        i = next ? at(next) : -1;
      }
      if (i < 0) continue;
      out.splice(i, 0, n);
      const line = receiptLine(key);
      if (line && line.node === n) line.row = null;
      before = n;
      continue;
    }
    if (at(n) >= 0) before = n;
  }
  return out;
}

/** The row `anchor` names, on the page now: itself, or (redrawn while the
 *  request was on its way) the row with the same key, on screen. */
function findRow(anchor) {
  if (!anchor) return null;
  if (anchor.isConnected) return anchor;
  const key = keyOf(anchor);
  if (key == null) return null;
  return [...document.querySelectorAll(ROWS)].find((n) => keyOf(n) === key && kindOf(n) === kindOf(anchor)
    && n.offsetParent !== null) || null;
}

function onScreen(row) {
  if (row.offsetParent === null) return false;
  const r = row.getBoundingClientRect();
  return r.bottom > 0 && r.top < window.innerHeight;
}

/** Shortened with an ellipsis: a subject or a file name in the one line. */
function shorten(text) {
  const s = String(text).trim();
  return s.length > 48 ? `${s.slice(0, 47)}…` : s;
}

/** One answer with its «Αναίρεση». `onUndo` runs once if pressed in time (it
 *  answers `false` when it failed); `onExpire` once when the time ended (for a
 *  `deferred` request also after HOLD_MAX_MS of pause). Nothing else ends it. */
function undoLine({ text, name = null, anchor = null, onUndo, onExpire, deferred = false }) {
  const words = name ? t('undo.named', { name: shorten(name), text }) : text;
  const line = {
    words, onUndo, onExpire, deferred, heldMs: 0, heldAt: null,
    button: el('button', { class: 'btn', type: 'button', 'data-act': 'undo' }, t('undo.button')),
    secs: el('span', { class: 'rc-secs', 'aria-hidden': 'true' }),
    fill: el('i'),
    bar: null, node: null, mode: null, key: null, kind: null, anchor: null, row: null,
    settled: false, left: UNDO_MS, since: 0, timer: null, holds: new Set(),
  };
  line.bar = el('span', { class: 'rc-bar', 'aria-hidden': 'true' }, line.fill);
  line.button.addEventListener('click', () => undo(line));
  lines.push(line);
  const row = findRow(anchor);
  if (row && onScreen(row)) toReceipt(line, row);
  else toStrip(line);
  if (document.hidden) pause(line, 'hidden');
  start(line);
  tick();
  return line;
}

/** The pause: the pointer over the answer, the focus inside it. */
function watchHolds(line, node) {
  node.addEventListener('pointerenter', () => pause(line, 'pointer'));
  node.addEventListener('pointerleave', () => resume(line, 'pointer'));
  node.addEventListener('focusin', () => pause(line, 'focus'));
  node.addEventListener('focusout', (ev) => { if (!node.contains(ev.relatedTarget)) resume(line, 'focus'); });
}

/** The row becomes the receipt, in its own place. */
function toReceipt(line, row) {
  const key = keyOf(row);
  // From the keyboard: the acted control was in this row and pressed with Enter or Space.
  const fromKeys = !!lastPress && lastPress.keys && lastPress.key === key && Date.now() - lastPress.at < PRESS_MS
    && (!lastPress.late || row.contains(document.activeElement));
  // The row's own kind of key, so the lists and the focus helper (desk.js) find it at the row's address.
  const node = el('div', { class: 'row-receipt', role: 'status', [row.dataset.key != null ? 'data-key' : 'data-job']: key },
    el('span', { class: 'rc-mark', 'aria-hidden': 'true' }, '✓'),
    el('span', { class: 'rc-text', title: line.words }, line.words),
    line.button, line.secs, line.bar);
  watchHolds(line, node);
  Object.assign(line, { mode: 'receipt', node, key, kind: kindOf(row), anchor: row, row });
  row.replaceWith(node);
  if (fromKeys) line.button.focus({ preventScroll: true });
}

/** The answer in the strip, stacked with the others there (see showNewest).
 *  Nothing here ends another line. */
function toStrip(line) {
  const node = el('div', { class: 'toast undo' },
    el('span', { class: 'rc-text' }, line.words), line.button, line.secs, line.bar);
  watchHolds(line, node);
  if (line.node) line.node.remove();
  line.holds.delete('pointer');
  line.holds.delete('focus');
  line.mode = 'strip';
  line.node = node;
  strip().append(node);
  showNewest();
}

/** The newest STRIP_LINES live strip lines show, stacked, the newest nearest the
 *  bottom edge; older ones run on hidden and take a place when one ends. */
function showNewest() {
  const shown = lines.filter((l) => l.mode === 'strip');
  // In the order the actions were taken (a receipt moved later may be older); a line in place is not moved.
  let at = null;
  for (const l of shown) {
    if (at && at.nextElementSibling !== l.node) at.after(l.node);
    at = l.node;
  }
  shown.forEach((l, i) => {
    const hide = i < shown.length - STRIP_LINES;
    if (l.node.hidden === hide) return;
    l.node.hidden = hide;
    // Shown again: its bar from what it has left.
    if (!hide) paint(l);
  });
}

/* The clock: what is left, kept while paused. The bar shrinks by itself in
 * CSS from `--p` (the share left) over `--p` × 8 s; a pause stops it there. */

function remaining(line) {
  return line.timer ? Math.max(0, line.left - (Date.now() - line.since)) : line.left;
}

function start(line) {
  if (!line.settled && !line.timer && !line.holds.size) {
    if (line.heldAt !== null) line.heldMs += Date.now() - line.heldAt;
    line.heldAt = null;
    line.since = Date.now();
    line.timer = setTimeout(() => expire(line), line.left);
  }
  paint(line);
}

/** How long the line has been held in all. */
function heldFor(line) {
  return line.heldMs + (line.heldAt !== null ? Date.now() - line.heldAt : 0);
}

function pause(line, why) {
  line.holds.add(why);
  if (line.heldAt === null) line.heldAt = Date.now();
  if (!line.timer) return;
  line.left = remaining(line);
  clearTimeout(line.timer);
  line.timer = null;
  paint(line);
}

function resume(line, why) {
  if (!line.holds.delete(why)) return;
  start(line);
}

function paint(line) {
  const left = remaining(line);
  setText(line.secs, t('undo.seconds', { n: Math.max(1, Math.ceil(left / 1000)) }));
  line.bar.classList.remove('rc-run');
  line.fill.style.setProperty('--p', String(left / UNDO_MS));
  if (!line.timer || line.settled) return;
  void line.bar.offsetWidth; // the shrink starts from where the bar is now
  line.bar.classList.add('rc-run');
}

/** Ends a line once. False when it had already ended: «Αναίρεση» pressed as
 *  the time runs out does one of the two, never both. */
function settle(line) {
  if (line.settled) return false;
  line.settled = true;
  clearTimeout(line.timer);
  line.timer = null;
  const i = lines.indexOf(line);
  if (i >= 0) lines.splice(i, 1);
  // The next newest strip line still live shows, with the time it has left.
  showNewest();
  return true;
}

/** Tell the lists that row `key`'s answer ended, so they draw it as it is now. */
function tellLists(key, how) {
  if (key != null) window.dispatchEvent(new CustomEvent('undo:place', { detail: { key, how } }));
}

/** The rows around `node`, to hand the focus to when it goes: the ones beside it; in the Email
 *  list, whose rows stand in several boxes (P22.2), all of the list's, nearest first. */
function around(node) {
  const next = [];
  const prev = [];
  const list = node.matches('[data-job]') ? null : node.closest('.ib-list');
  if (list) {
    for (const n of list.querySelectorAll('[data-key].mail, [data-key].row-receipt')) {
      const side = node.compareDocumentPosition(n);
      if (n !== node && !(side & Node.DOCUMENT_POSITION_CONTAINED_BY)) (side & Node.DOCUMENT_POSITION_FOLLOWING ? next : prev).push(n);
    }
    return [...next, ...prev.reverse()];
  }
  for (let n = node.nextElementSibling; n; n = n.nextElementSibling) if (n.matches(ROWS)) next.push(n);
  for (let n = node.previousElementSibling; n; n = n.previousElementSibling) if (n.matches(ROWS)) prev.push(n);
  return [...next, ...prev];
}

/** The focus to the first head of `rows` still on screen, unless it is somewhere already. */
function focusNear(rows) {
  const now = document.activeElement;
  if (now && now !== document.body && now.isConnected) return;
  for (const row of rows) {
    if (!row || !row.isConnected || row.offsetParent === null) continue;
    const head = headOf(row);
    if (head) {
      head.focus({ preventScroll: true });
      return;
    }
  }
}

/** The time ended (or a newer strip line came): the receipt folds away and the
 *  list shows its real state; a waiting request is sent. */
function expire(line) {
  if (!settle(line)) return;
  foldAway(line);
  if (line.onExpire) line.onExpire();
}

/** The receipt folds away (the strip line goes) and the list shows its real state. */
function foldAway(line) {
  const node = line.node;
  const done = () => {
    const hadFocus = node.contains(document.activeElement);
    const near = node.isConnected ? around(node) : [];
    if (node.isConnected) {
      if (line.mode === 'receipt' && line.row && !line.row.isConnected) node.replaceWith(line.row);
      else node.remove();
    }
    if (line.mode === 'receipt') tellLists(line.key, 'expired');
    if (hadFocus) focusNear([line.row, ...near]);
  };
  if (line.mode === 'receipt' && node.isConnected && !lessMotion.matches) {
    node.classList.add('rc-fold');
    setTimeout(done, FOLD_MS);
  } else {
    done();
  }
}

/** «Αναίρεση»: the same undo calls as always; the row back in its place at once, the focus on its head. */
function undo(line) {
  if (!settle(line)) return false;
  const { node, key, kind } = line;
  const inPlace = line.mode === 'receipt' && node.isConnected;
  if (inPlace) restoring.set(key, { until: Infinity, kind });
  let running = null;
  try {
    running = line.onUndo();
  } catch (e) {
    toast(e.message, 'bad');
  }
  if (inPlace) {
    // The list's next load (after the undo calls) lists the row again; until then it keeps its place.
    // An undo that failed (it answers `false`, having said why) does not show the row as restored.
    const end = (ok) => {
      if (ok === false) {
        undoFailed(line);
        return;
      }
      restoring.set(key, { until: Date.now() + RESTORE_MS, kind });
      setTimeout(() => { if (!restoringNow(key)) restoring.delete(key); }, RESTORE_MS + 50);
    };
    Promise.resolve(running).then(end, (e) => {
      toast(e && e.message ? e.message : String(e), 'bad');
      end(false);
    });
    node.replaceWith(line.anchor);
  } else {
    node.remove();
  }
  tellLists(key, 'undone');
  if (inPlace) {
    const head = headOf(line.anchor);
    if (head && line.anchor.isConnected) head.focus({ preventScroll: true });
  }
  return true;
}

/** «Αναίρεση» failed (the server refused; its message is already shown): the row
 *  is not shown as restored. The receipt comes back in its place, without the
 *  button, and folds after FAILED_MS; then the list shows its real state. */
function undoFailed(line) {
  const { node, anchor, key } = line;
  restoring.delete(key);
  line.button.remove();
  line.secs.remove();
  line.bar.remove();
  node.classList.add('rc-done');
  line.row = null;
  failedLines.add(line);
  if (anchor.isConnected) {
    const hadFocus = anchor.contains(document.activeElement);
    anchor.replaceWith(node);
    if (hadFocus) focusNear(around(node));
  }
  tellLists(key, 'failed');
  setTimeout(() => {
    failedLines.delete(line);
    foldAway(line);
  }, FAILED_MS);
}

/** «Αναίρεση» of the newest live answer (in a row or in the strip); false when there is none. */
export function undoLast() {
  const line = lines[lines.length - 1];
  return line ? undo(line) : false;
}

/** A receipt that can no longer be seen goes on in the strip, with the time it has left. */
function move(line) {
  toStrip(line);
  start(line);
  tellLists(line.key, 'moved');
}

let ticker = null;
function tick() {
  if (!lines.length) {
    clearInterval(ticker);
    ticker = null;
    return;
  }
  if (!ticker) ticker = setInterval(tick, TICK_MS);
  for (const line of [...lines]) {
    // A request not sent yet waits at most this long on a pause: then it goes, as if the time ended.
    if (line.deferred && !line.timer && heldFor(line) >= HOLD_MAX_MS) {
      expire(line);
      continue;
    }
    // A node moved or removed under the pointer or the focus sends no leave: checked here.
    if (line.holds.has('pointer') && !line.node.matches(':hover')) resume(line, 'pointer');
    if (line.holds.has('focus') && !line.node.contains(document.activeElement)) resume(line, 'focus');
    if (line.mode === 'receipt' && !document.hidden && (!line.node.isConnected || line.node.offsetParent === null)) move(line);
    // The seconds (shown instead of the bar when less motion is asked); hidden from screen readers.
    setText(line.secs, t('undo.seconds', { n: Math.max(1, Math.ceil(remaining(line) / 1000)) }));
  }
}

// A hidden browser tab stops every clock; shown again, each goes on with what it had left.
document.addEventListener('visibilitychange', () => {
  for (const line of [...lines]) {
    if (document.hidden) pause(line, 'hidden');
    else resume(line, 'hidden');
  }
});

/** Actions waiting for their 8 seconds: token -> { hides, send } */
const waiting = new Map();
let nextToken = 1;

/** Whether a waiting action hides `job` from the list `view`
 *  ('live', 'review', 'completed', 'email', 'late', 'user'). */
export function hiddenNow(view, job) {
  for (const w of waiting.values()) {
    if (w.hides(view, job)) return true;
  }
  return false;
}

/** `jobs` without the ones a waiting action hides from `view`. */
export function visible(view, jobs) {
  return waiting.size ? jobs.filter((j) => !hiddenNow(view, j)) : jobs;
}

/**
 * Act now on screen, send in 8 s (paused as the answer is). `run()` makes the
 * request; `after()` redraws the lists (called at once, on undo, and when the
 * request ended). `done` is the message once it is sent (optional); `anchor`
 * the row it acts on (optional; a batch has none).
 */
export function deferAction({ text, hides, run, after, done, anchor = null }) {
  const token = nextToken++;
  const send = async () => {
    try {
      const result = await run();
      if (done) toast(typeof done === 'function' ? done(result) : done, 'ok');
    } catch (e) {
      toast(e.message, 'bad');
    } finally {
      waiting.delete(token);
      after();
    }
  };
  const line = undoLine({
    text, anchor,
    onUndo: () => {
      waiting.delete(token);
      after();
    },
    onExpire: send,
    deferred: true,
  });
  waiting.set(token, {
    hides,
    send: () => {
      if (!settle(line)) return;
      line.node.remove();
      send();
    },
  });
  after();
}

/** The change was made; «Αναίρεση» runs `undo()` (which reports its own failure).
 *  `anchor`: the row or card it was made on; `name`: a subject or file name to show. */
export function undoToast(text, undo, { anchor = null, name = null } = {}) {
  undoLine({ text, name, anchor, onUndo: undo, onExpire: null });
}

// Leaving the page sends what is still waiting, so an action the person saw
// happen is not silently dropped. Best effort: a browser may cut it short.
window.addEventListener('pagehide', () => {
  for (const w of [...waiting.values()]) w.send();
});
