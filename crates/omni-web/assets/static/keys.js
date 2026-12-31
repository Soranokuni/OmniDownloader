/* The desk's keyboard (plan P12.8).
 *
 *   J / ↓   next card of the list on screen       K / ↑   previous card
 *   Enter   open the card (its «Περισσότερα», or the held video's history)
 *   R       «Δοκιμή ξανά» on the card             A       «Κατέβασμα» of a held video (asks first)
 *   E       «Απόρριψη» of the focused mail (P19.8; «Έγινε ingest» has no key: it moves files)
 *   Z       «Αναίρεση» of the newest live action, on any tab; again: the one before
 *   /       the search of the tab                 ?       this list, in a window
 *
 * Nothing happens while a person types in a field, holds Ctrl/Alt/⌘, or a
 * dialog is open; E and Z also not with a menu open nor on a held key's
 * repeat. Letters go by their place, so a Greek layout works the same. The
 * arrows move between cards only when a card already has the focus, so they
 * still scroll the page everywhere else.
 *
 * A list registers its cards: `navCard(node, { open, retry, approve, reject })`
 * makes the node focusable and keeps its actions; mcr.js tells which list is
 * on screen and where its search field is.
 */

import { el } from '/static/app.js?v=11';
import { t } from '/static/text.js?v=28';
import { infoDialog, dialogOpen } from '/static/dialog.js?v=30';
import { undoLast } from '/static/undo.js?v=31';

const actions = new WeakMap();
let scope = () => null;
let searchOf = () => null;

/** Make `node` a card the keyboard can reach; `acts` are its shortcuts. */
export function navCard(node, acts = {}) {
  // A card is focusable by script only (Tab still goes through its buttons);
  // a button (a mail's head) already is, and stays in the Tab order.
  if (node.tagName !== 'BUTTON') node.setAttribute('tabindex', '-1');
  node.dataset.nav = '1';
  actions.set(node, acts);
  return node;
}

/** `listOf()` gives the element whose cards J/K walk; `searchFieldOf()` the field `/` focuses. */
export function initKeys({ listOf, searchFieldOf }) {
  scope = listOf;
  searchOf = searchFieldOf;
  document.addEventListener('keydown', onKey);
}

function typing(target) {
  if (!(target instanceof Element)) return false;
  return target.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(target.tagName);
}

function cards() {
  const root = scope();
  return root ? [...root.querySelectorAll('[data-nav]')].filter((n) => n.offsetParent !== null) : [];
}

function move(step) {
  const all = cards();
  if (!all.length) return;
  const at = all.indexOf(document.activeElement.closest && document.activeElement.closest('[data-nav]'));
  const next = at < 0 ? (step > 0 ? 0 : all.length - 1) : Math.min(all.length - 1, Math.max(0, at + step));
  all[next].focus();
  all[next].scrollIntoView({ block: 'nearest', behavior: 'auto' });
}

function current() {
  const node = document.activeElement && document.activeElement.closest ? document.activeElement.closest('[data-nav]') : null;
  return node ? { node, acts: actions.get(node) || {} } : null;
}

/** The key pressed, a letter by its place on the keyboard (`event.code`), in lower case: J, K, R,
 *  A, E and Z work the same with the Greek layout on (there `event.key` is «ξ», «κ», «ρ», «α»,
 *  «ε», «ζ»). Every other key by its name. */
function keyName(ev) {
  const letter = /^Key([A-Z])$/.exec(ev.code || '');
  if (letter) return letter[1].toLowerCase();
  return ev.key && ev.key.length === 1 ? ev.key.toLowerCase() : ev.key;
}

/** A menu is open (a row's «⋯», a card's «Περισσότερα ▾», «Βοήθεια»): it has the keys. */
function menuOpen() {
  return !!document.querySelector('[role="menu"]:not([hidden])');
}

function onKey(ev) {
  if (ev.defaultPrevented || ev.ctrlKey || ev.metaKey || ev.altKey || dialogOpen() || typing(ev.target)) return;
  const key = keyName(ev);
  const here = current();
  if (key === 'j' || (key === 'ArrowDown' && here)) { ev.preventDefault(); move(1); return; }
  if (key === 'k' || (key === 'ArrowUp' && here)) { ev.preventDefault(); move(-1); return; }
  if (key === '/') {
    const field = searchOf();
    if (field) { ev.preventDefault(); field.focus(); field.select(); }
    return;
  }
  if (key === '?') { ev.preventDefault(); showShortcuts(); return; }
  // E, Z (P19.8): one act per press, never the repeat of a held key, never past an open menu.
  if (key === 'e' || key === 'z') {
    if (ev.repeat || menuOpen()) return;
    // Z: the newest «Αναίρεση» still live, on any tab (again: the one before); none, nothing.
    if (key === 'z') { if (undoLast()) ev.preventDefault(); return; }
  }
  if (!here || ev.target !== here.node) return; // the rest act on a focused card itself
  if (key === 'Enter' && here.acts.open) { ev.preventDefault(); here.acts.open(); return; }
  if (key === 'r' && here.acts.retry) { ev.preventDefault(); here.acts.retry(); return; }
  if (key === 'a' && here.acts.approve) { ev.preventDefault(); here.acts.approve(); return; }
  // A mail's head (inbox.js): «Απόρριψη» of its slot, when the slot offers it. No key for «Έγινε
  // ingest»: it moves delivered files, so it stays a deliberate click (P19.8 review).
  if (key === 'e' && here.acts.reject) { ev.preventDefault(); here.acts.reject(); }
}

/** The shortcut sheet («?»). */
export const SHORTCUTS = [
  ['J / ↓', 'keys.next'],
  ['K / ↑', 'keys.prev'],
  ['Enter', 'keys.open'],
  ['R', 'keys.retry'],
  ['A', 'keys.approve'],
  ['E', 'keys.reject'],
  ['Z', 'keys.undo'],
  ['/', 'keys.search'],
  ['?', 'keys.sheet'],
  ['Esc', 'keys.escape'],
];

/** The video window's own keys (player.js, P23.4): the second part of the sheet. */
export const PLAYER_SHORTCUTS = [
  ['keys.player.space', 'keys.player.play'],
  ['I / O', 'keys.player.marks'],
  ['← / →', 'keys.player.frame'],
  ['Shift + ← / →', 'keys.player.second'],
];

/** The rows of the sheet: a key (a word's own name from the dictionary) and what it does. */
const rowsOf = (list) => list.flatMap(([key, what]) => [el('dt', {}, el('kbd', {}, t(key))), el('dd', {}, t(what))]);

/** The shortcut sheet in a window; also «Βοήθεια» → «Συντομεύσεις πληκτρολογίου» (P12.10). */
export function showShortcuts() {
  infoDialog({
    title: t('keys.title'),
    content: [
      el('dl', { class: 'keys-sheet' }, rowsOf(SHORTCUTS)),
      el('h3', { class: 'keys-part' }, t('keys.player')),
      el('dl', { class: 'keys-sheet' }, rowsOf(PLAYER_SHORTCUTS)),
    ],
  });
}
