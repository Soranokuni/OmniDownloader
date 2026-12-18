/* The desk's messages (plan P12.6, P19.12).
 *
 * An error stays until the operator closes it («✕»), and is announced at
 * once by a screen reader (an assertive live region); at most three are on
 * screen, the oldest going first, and the same text twice moves to the end
 * instead of stacking. An error is only for something the operator's own
 * action failed at, or the server's answer to their click.
 *
 * News (P19.12, `toast(text, 'news', { topic, action, sub, stay })`) is what
 * the desk tells by itself: a video that needs a person, a health problem, a
 * mail that settled with failures, the reminder, a list that did not load.
 * It is announced politely, has an amber edge, a «✕» and at most one action
 * («Προβολή»), and leaves after 15 s, paused while pointed at, focused, or
 * while the page is hidden (`stay`: until the desk takes it away). A newer
 * news line of the same topic changes the older one in place (no new line,
 * no new announcement when the words did not change). At most two are on
 * screen: a third waits until the oldest has been on screen 5 s, so a line
 * is never taken away before it could be read. News never touches the
 * errors: it neither counts toward their three nor takes one's place.
 *
 * Any other message (a note) is announced politely and leaves after 6
 * seconds; on the desk, at most three, paused like news.
 *
 * app.js's toast() (admin pages) still fades everything; the desk's modules
 * and /user use this one. Nothing here builds HTML from a string.
 */

import { el } from '/static/app.js?v=8';
import { t } from '/static/text.js?v=21';

export const MAX_ERRORS = 3;
const PASSING_MS = 6000;
export const NEWS_MS = 15000;
export const MAX_NEWS = 2;
/** How long the oldest news line is on screen before a newer topic may take its place. */
export const NEWS_SEEN_MS = 5000;
export const MAX_NOTES = 3;
/** The desk's notes pause and are three at most; /user keeps its notes as before. */
const DESK = document.body.classList.contains('desk-page');

let host = null;
let errors = null;
let news = null;
let notes = null;
/** News waiting for a place: { text, opts }. */
const waiting = [];
/** Lines that leave by themselves, for the page's visibility. */
const timed = new Set();

/** The live regions exist before the first message, or a screen reader may
 *  not announce what is put into a region that has just appeared. */
function regions() {
  if (host && host.isConnected) return;
  errors = el('div', { class: 'toast-stack', role: 'alert', 'aria-live': 'assertive' });
  news = el('div', { class: 'toast-stack', role: 'status', 'aria-live': 'polite' });
  notes = el('div', { class: 'toast-stack', role: 'status', 'aria-live': 'polite' });
  // Errors first: above the news, whatever comes.
  host = el('div', { class: 'toast-host desk-toasts' }, errors, news, notes);
  document.body.append(host);
}
regions();

/** A line is about to be drawn: the page that places the messages (the desk) measures their place
 *  again first, in the same frame (P19.12). A page that does not listen loses nothing. */
function placeLine() {
  window.dispatchEvent(new Event('toast:line'));
}

/** A line goes: its timer with it, and a news line's place to the next one waiting. */
function drop(node) {
  if (node.leave) node.leave.hold();
  timed.delete(node);
  const wasNews = node.parentNode === news;
  const hadFocus = node.contains(document.activeElement);
  node.remove();
  // Its «✕» or «Προβολή» had the focus (closed, or a check recovered meanwhile): to the open tab, never <body>.
  if (hadFocus) document.querySelector('.tab[aria-selected="true"]')?.focus({ preventScroll: true });
  if (wasNews) showWaiting();
}

/** `node` leaves after `ms`, paused while pointed at, focused, or while the page is hidden. */
function leaveAfter(node, ms) {
  let left = ms;
  let started = 0;
  let timer = null;
  const held = () => document.hidden || node.matches(':hover') || node.contains(document.activeElement);
  const hold = () => {
    if (!timer) return;
    clearTimeout(timer);
    timer = null;
    left = Math.max(0, left - (Date.now() - started));
  };
  const run = () => {
    if (timer || !node.isConnected || held()) return;
    started = Date.now();
    timer = setTimeout(() => { timer = null; drop(node); }, left);
  };
  node.leave = { hold, run, restart: () => { hold(); left = ms; run(); } };
  node.addEventListener('pointerenter', hold);
  node.addEventListener('focusin', hold);
  node.addEventListener('pointerleave', () => { if (!node.contains(document.activeElement)) run(); });
  node.addEventListener('focusout', (ev) => { if (!node.contains(ev.relatedTarget) && !node.matches(':hover')) run(); });
  timed.add(node);
  run();
}

document.addEventListener('visibilitychange', () => {
  for (const node of timed) {
    if (document.hidden) node.leave.hold();
    else node.leave.run();
  }
});

/** The «✕» of a line. */
function closeButton(node) {
  const close = el('button', { class: 'toast-close', type: 'button', 'aria-label': t('toast.close') }, '✕');
  close.addEventListener('click', () => drop(node));
  return close;
}

/** A news line's words (its text and quiet second line) and its one action. */
function newsBody(node, text, opts) {
  // The button runs the line's latest action (`node.act`): a line changed in place keeps its button.
  node.act = opts.action ? opts.action.run : null;
  const action = opts.action ? actionButton(node, opts.action.label) : null;
  return [textOf(text, opts), action];
}

function textOf(text, opts) {
  return el('span', { class: 'toast-text' }, text, opts.sub ? el('span', { class: 'toast-sub' }, String(opts.sub)) : null);
}

function actionButton(node, label) {
  return el('button', {
    class: 'btn toast-act', type: 'button',
    onClick: () => {
      const run = node.act;
      // The action takes the focus where it goes: the line leaves without sending it to a tab first.
      node.act = null;
      node.remove();
      timed.delete(node);
      if (node.leave) node.leave.hold();
      if (run) run();
      showWaiting();
    },
  }, label);
}

/** A news line, or its topic's line changed in place. */
function showNews(text, opts) {
  const topic = opts.topic || text;
  const same = [...news.children].find((n) => n.dataset.topic === topic);
  if (same) {
    const words = `${text}\n${opts.sub || ''}`;
    // The same words: nothing changes on screen, nothing is announced again.
    if (same.dataset.words === words) return;
    same.dataset.words = words;
    // Only the words change; the «Προβολή» a keyboard may be on stays, and runs the new action.
    same.querySelector('.toast-text').replaceWith(textOf(text, opts));
    const old = same.querySelector('.toast-act');
    same.act = opts.action ? opts.action.run : null;
    if (old && opts.action) {
      if (old.textContent !== opts.action.label) old.textContent = opts.action.label;
    } else if (old) {
      if (old.contains(document.activeElement)) same.querySelector('.toast-close').focus({ preventScroll: true });
      old.remove();
    } else if (opts.action) {
      same.querySelector('.toast-close').before(actionButton(same, opts.action.label));
    }
    // A new fact: its 15 s start again.
    if (same.leave) same.leave.restart();
    return;
  }
  if (news.children.length >= MAX_NEWS) {
    // The oldest that may go: not one that stays, not one pointed at or focused, seen 5 s at least.
    const now = Date.now();
    const goes = [...news.children].find((n) => !n.dataset.stay
      && !n.matches(':hover') && !n.contains(document.activeElement)
      && now - Number(n.dataset.shown) >= NEWS_SEEN_MS);
    if (!goes) {
      const queued = waiting.findIndex((w) => (w.opts.topic || w.text) === topic);
      if (queued >= 0) waiting.splice(queued, 1);
      waiting.push({ text, opts });
      setTimeout(showWaiting, NEWS_SEEN_MS);
      return;
    }
    drop(goes);
    // drop() may have shown a waiting line in the freed place: look again.
    if (news.children.length >= MAX_NEWS) {
      waiting.push({ text, opts });
      return;
    }
  }
  const node = el('div', {
    class: 'toast news', 'data-topic': topic, 'data-shown': String(Date.now()), 'data-stay': opts.stay ? '1' : null,
  });
  node.dataset.words = `${text}\n${opts.sub || ''}`;
  node.append(...newsBody(node, text, opts).filter(Boolean), closeButton(node));
  placeLine();
  news.append(node);
  if (!opts.stay) leaveAfter(node, NEWS_MS);
}

/** The next news waiting, when there is a place for it (or the oldest has been seen long enough). */
function showWaiting() {
  if (!waiting.length) return;
  const next = waiting.shift();
  showNews(next.text, next.opts);
}

/** Take a topic's news line away (the fact is over: a check recovered, a list loaded again). */
export function clearNews(topic) {
  regions();
  const i = waiting.findIndex((w) => (w.opts.topic || w.text) === topic);
  if (i >= 0) waiting.splice(i, 1);
  const node = [...news.children].find((n) => n.dataset.topic === topic);
  if (node) drop(node);
}

/**
 * A message. `kind` is 'ok' | 'warn' | 'bad' | 'news' | ''; `sub`: a quiet second line (P19.7),
 * or null. News takes its options as the third argument: `{ topic, action: { label, run }, sub, stay }`.
 */
export function toast(message, kind = '', sub = null) {
  regions();
  const text = String(message);
  const opts = sub && typeof sub === 'object' ? sub : { sub };
  if (kind === 'news') {
    showNews(text, opts);
    return;
  }
  const second = opts.sub ? el('span', { class: 'toast-sub' }, String(opts.sub)) : null;
  if (kind === 'bad') {
    const same = [...errors.children].find((n) => n.dataset.text === text);
    if (same) same.remove();
    const close = el('button', { class: 'toast-close', type: 'button', 'aria-label': t('toast.close') }, '✕');
    const node = el('div', { class: 'toast bad sticky', 'data-text': text }, el('span', { class: 'toast-text' }, text, second), close);
    close.addEventListener('click', () => node.remove());
    placeLine();
    errors.append(node);
    while (errors.children.length > MAX_ERRORS) errors.firstElementChild.remove();
    return;
  }
  // A note may carry one action too (an email all delivered: «Προβολή»).
  const node = el('div', { class: `toast ${kind}${opts.action ? ' with-act' : ''}`.trim() });
  if (opts.action) node.append(...newsBody(node, text, opts).filter(Boolean));
  else node.append(text, ...(second ? [second] : []));
  placeLine();
  notes.append(node);
  if (!DESK) {
    setTimeout(() => node.remove(), PASSING_MS);
    return;
  }
  while (notes.children.length > MAX_NOTES) drop(notes.firstElementChild);
  leaveAfter(node, PASSING_MS);
}
