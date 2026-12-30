/* The one in-page dialog (plan P12.4), for what cannot be taken back: a video
 * put into the delivery folder, a job closed for good, a wrong video recorded. It replaces
 * the browser's own confirm(), which blocks the page, cannot be styled or
 * read aloud well, and looks different in every browser.
 *
 *   if (!(await confirmDialog({ title, body, confirm: 'Κατέβασμα' }))) return;
 *
 * Focus starts on «Άκυρο», so Enter alone never sends anything on air. Tab
 * stays inside the dialog, the page behind it is inert, Escape or a click
 * outside closes it as «Άκυρο», and the focus goes back to the button that
 * opened it. One dialog at a time: a second call while one is open answers
 * `false`.
 *
 * infoDialog (P12.8) is the same window with one «Κλείσιμο», for something
 * to read, such as the keyboard shortcuts.
 *
 * The admin panel (P13.5) asks the same way, in two shorter forms built on
 * the same window:
 *
 *   if (!(await confirmDialog('Delete X? …', { okLabel: 'Delete', danger: true }))) return;
 *   const value = await promptDialog('New password for X:', { type: 'password', validate });
 *
 * promptDialog resolves the text, or null when cancelled.
 */

import { el } from '/static/app.js?v=11';
import { t } from '/static/text.js?v=28';

let openNow = false;
let seq = 0;

const FOCUSABLE = 'button, [href], input, select, textarea, [tabindex]:not([tabindex="-1"])';

/** Whether a dialog is open (the desk's shortcuts wait while one is). */
export function dialogOpen() {
  return openNow;
}

/**
 * Show `box` in front of an inert page, with the focus kept inside it.
 * `done(answer)` closes it and gives the focus back to whatever had it.
 */
function present(box, onAnswer, { onKey: other = null, mayLeave = () => true, refocus = null } = {}) {
  const opener = document.activeElement;
  const overlay = el('div', { class: 'modal dlg-overlay' }, box);

  // The page behind the dialog takes no focus and no clicks.
  const inerted = [];
  for (const node of document.body.children) {
    if (!node.inert) { node.inert = true; inerted.push(node); }
  }

  let open = true;
  const close = (answer) => {
    if (!open) return;
    open = false;
    document.removeEventListener('keydown', onKey, true);
    overlay.remove();
    for (const node of inerted) node.inert = false;
    openNow = false;
    if (opener && opener.isConnected && typeof opener.focus === 'function') opener.focus();
    if (refocus && (opener === document.body || document.activeElement !== opener)) refocus();
    onAnswer(answer);
  };
  const onKey = (ev) => {
    if (ev.key === 'Escape') {
      // The browser's own Escape: it leaves the full screen, not the window.
      if (document.fullscreenElement) return;
      ev.preventDefault();
      ev.stopPropagation();
      close(false);
    } else if (ev.key === 'Tab') {
      const items = [...box.querySelectorAll(FOCUSABLE)].filter((n) => !n.disabled && n.getClientRects().length);
      if (!items.length) return;
      const first = items[0];
      const last = items[items.length - 1];
      if (ev.shiftKey && (document.activeElement === first || document.activeElement === box || !box.contains(document.activeElement))) {
        ev.preventDefault();
        last.focus();
      } else if (!ev.shiftKey && (document.activeElement === last || !box.contains(document.activeElement))) {
        ev.preventDefault();
        first.focus();
      }
    } else if (other) {
      other(ev);
    }
  };
  // Only a press that began outside closes: not a dragged handle let go there, nor the second click
  // of a double click on the button that opened the window (P27.2).
  let pressed = null;
  overlay.addEventListener('pointerdown', (ev) => { pressed = ev.target; });
  // A press beside the box, as that second click, leaves the focus in it.
  overlay.addEventListener('mousedown', (ev) => { if (ev.target === overlay) ev.preventDefault(); });
  overlay.addEventListener('click', (ev) => { if (ev.target === overlay && pressed === overlay && ev.detail <= 1 && mayLeave()) close(false); });
  document.addEventListener('keydown', onKey, true);
  document.body.append(overlay);
  return close;
}

/**
 * `body` is a string or an array of strings (one paragraph each). `danger`
 * colours the confirm button red. Resolves `true` only for the confirm button.
 *
 * The admin form: `confirmDialog(message, { okLabel, cancelLabel, danger })`,
 * the message as the text and «okLabel?» as the title.
 */
export function confirmDialog(what, options = {}) {
  if (typeof what === 'string') {
    const { okLabel = 'OK', cancelLabel = t('dialog.cancel'), danger = false } = options;
    return confirmBox({ title: `${okLabel}?`, body: what, confirm: okLabel, cancel: cancelLabel, danger });
  }
  return confirmBox(what);
}

function confirmBox({ title, body, confirm, cancel = t('dialog.cancel'), danger = false }) {
  if (openNow) return Promise.resolve(false);
  openNow = true;
  return new Promise((resolve) => {
    const id = ++seq;
    const paragraphs = (Array.isArray(body) ? body : [body]).filter(Boolean);
    const no = el('button', { class: 'btn', type: 'button' }, cancel);
    const yes = el('button', { class: danger ? 'btn btn-danger' : 'btn btn-primary', type: 'button' }, confirm);
    const box = el('div', {
      class: 'modal-body dlg',
      role: 'alertdialog',
      'aria-modal': 'true',
      'aria-labelledby': `dlg-title-${id}`,
      'aria-describedby': `dlg-body-${id}`,
    },
    el('h2', { class: 'dlg-title', id: `dlg-title-${id}` }, title),
    el('div', { id: `dlg-body-${id}` }, paragraphs.map((p) => el('p', { class: 'dlg-text' }, p))),
    el('div', { class: 'row dlg-actions' }, no, yes));
    const close = present(box, resolve);
    no.addEventListener('click', () => close(false));
    yes.addEventListener('click', () => close(true));
    no.focus();
  });
}

/** Something to read: `content` (nodes) under `title`, one «Κλείσιμο». */
export function infoDialog({ title, content }) {
  if (openNow) return Promise.resolve(false);
  openNow = true;
  return new Promise((resolve) => {
    const id = ++seq;
    const done = el('button', { class: 'btn btn-primary', type: 'button' }, t('page.close'));
    const box = el('div', { class: 'modal-body dlg', role: 'dialog', 'aria-modal': 'true', 'aria-labelledby': `dlg-title-${id}` },
      el('h2', { class: 'dlg-title', id: `dlg-title-${id}` }, title),
      content,
      el('div', { class: 'row dlg-actions' }, done));
    const close = present(box, resolve);
    done.addEventListener('click', () => close(true));
    done.focus();
  });
}

/**
 * Ask for one value (the admin panel, P13.5). Resolves the text, or null for
 * «Άκυρο», Escape or a click outside. `validate(value)` returns '' or the
 * reason the value cannot be used; the action stays disabled while it says so.
 */
export function promptDialog(message, { okLabel = 'OK', cancelLabel = t('dialog.cancel'), type = 'text', value = '', placeholder = '', validate = () => '' } = {}) {
  if (openNow) return Promise.resolve(null);
  openNow = true;
  return new Promise((resolve) => {
    const id = ++seq;
    const input = el('input', { type, value, placeholder: placeholder || null, id: `dlg-input-${id}`, autocomplete: type === 'password' ? 'new-password' : 'off' });
    const why = el('p', { class: 'note bad dlg-text' });
    const no = el('button', { class: 'btn', type: 'button' }, cancelLabel);
    const yes = el('button', { class: 'btn btn-primary', type: 'submit' }, okLabel);
    const check = () => { const m = validate(input.value); why.textContent = m || ''; yes.disabled = Boolean(m); };
    const form = el('form', { class: 'stack' },
      el('label', { for: `dlg-input-${id}`, class: 'dlg-text' }, message),
      input, why,
      el('div', { class: 'row dlg-actions' }, no, yes));
    const box = el('div', { class: 'modal-body dlg', role: 'dialog', 'aria-modal': 'true', 'aria-labelledby': `dlg-input-${id}` }, form);
    const close = present(box, (answer) => resolve(answer === false ? null : answer));
    input.addEventListener('input', check);
    no.addEventListener('click', () => close(false));
    form.addEventListener('submit', (ev) => { ev.preventDefault(); if (!yes.disabled) close(input.value); });
    check();
    input.focus();
  });
}

/**
 * A small form (P18.13): `content` (nodes, the fields) under `title`, with
 * «Άκυρο» and `confirm`. `onConfirm()` is awaited: it resolves '' to close
 * the dialog, or the reason it cannot, which the dialog shows and stays open.
 * Resolves true when it closed through `confirm`, false otherwise.
 */
export function formDialog({ title, content, confirm, onConfirm }) {
  if (openNow) return Promise.resolve(false);
  openNow = true;
  return new Promise((resolve) => {
    const id = ++seq;
    const why = el('p', { class: 'note bad dlg-text', role: 'alert' });
    const no = el('button', { class: 'btn', type: 'button' }, t('dialog.cancel'));
    const yes = el('button', { class: 'btn btn-primary', type: 'submit' }, confirm);
    const form = el('form', { class: 'stack' },
      el('h2', { class: 'dlg-title', id: `dlg-title-${id}` }, title),
      content, why,
      el('div', { class: 'row dlg-actions' }, no, yes));
    const box = el('div', { class: 'modal-body dlg', role: 'dialog', 'aria-modal': 'true', 'aria-labelledby': `dlg-title-${id}` }, form);
    const close = present(box, resolve);
    no.addEventListener('click', () => close(false));
    form.addEventListener('submit', async (ev) => {
      ev.preventDefault();
      if (yes.disabled) return;
      yes.disabled = true;
      why.textContent = '';
      let problem = '';
      try {
        problem = (await onConfirm()) || '';
      } catch (e) {
        problem = (e && e.message) || String(e);
      }
      if (problem) {
        why.textContent = problem;
        yes.disabled = false;
      } else {
        close(true);
      }
    });
    const first = box.querySelector('input:not([readonly]), select, textarea');
    (first || no).focus();
  });
}

/**
 * A window with a life of its own (P23.4: the video window): `content` (nodes)
 * under `label`, no buttons added. Returns `{ box, close }`, or null while
 * another dialog is open. `onKey(ev)` gets every key but Escape and Tab;
 * `mayLeave()` false keeps a click outside from closing it; `refocus()` finds
 * a place for the focus when a refresh replaced the button that opened it;
 * `onClose()` runs once, however it closes.
 */
export function panelDialog({ label, content, className = '', onKey, mayLeave, refocus, onClose }) {
  if (openNow) return null;
  openNow = true;
  const box = el('div', { class: `modal-body ${className}`.trim(), role: 'dialog', 'aria-modal': 'true', 'aria-label': label, tabindex: '-1' }, content);
  const close = present(box, onClose, { onKey, mayLeave, refocus });
  box.focus({ preventScroll: true });
  return { box, close };
}
