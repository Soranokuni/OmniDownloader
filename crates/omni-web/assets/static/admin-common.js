/* Helpers shared by the admin panel's section modules (P13.5). */

import { el, toast } from '/static/app.js?v=11';
import { t, has } from '/static/admin-text.js?v=30';

/** Put `text` on the clipboard; plain HTTP on the LAN has no clipboard API. */
export function copyText(text, button) {
  const done = () => { button.textContent = t('wizard.copied'); setTimeout(() => { button.textContent = t('wizard.copy'); }, 1500); };
  if (navigator.clipboard && window.isSecureContext) {
    navigator.clipboard.writeText(text).then(done, () => toast(t('admin.copy_failed'), 'bad'));
    return;
  }
  const box = el('textarea', { readonly: '', style: 'position:fixed;left:-9999px' }, text);
  document.body.appendChild(box);
  box.select();
  try { document.execCommand('copy'); done(); } catch (e) { toast(t('admin.copy_failed'), 'bad'); }
  box.remove();
}

/** Download our own JSON as a file. */
export function saveJson(filename, data) {
  const blob = new Blob([JSON.stringify(data, null, 2) + '\n'], { type: 'application/json' });
  // Our own JSON as a local blob: a plain anchor, since el() only allows http(s) links.
  const a = document.createElement('a');
  a.href = URL.createObjectURL(blob);
  a.download = filename;
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(a.href), 1000);
}

/** Whether the section `name` is the one on screen (pollers stop when it is not). */
export function sectionShown(name) {
  const s = document.querySelector(`[data-section="${name}"]`);
  return Boolean(s && !s.hidden);
}

/** What a folder probe found, in the page's language: by its code and params, or in the server's
 *  own words for a code this page does not know. `r`: a test's answer, or a refused save's error. */
export function probeText(r) {
  const params = r.params || {};
  const key = r.code === 'MAPPED_DRIVE' && params.full && params.share ? 'admin.probe.MAPPED_DRIVE.full' : `admin.probe.${r.code}`;
  if (!r.code || !has(key)) return r.message || t('admin.probe.unknown');
  const words = t(key, params);
  // A param the server did not send: its own sentence, never a bare {name}.
  return /\{(path|account|letter|share|full|other|secs|detail)\}/.test(words) && r.message ? r.message : words;
}
/** The same for a refused call (api() keeps the whole answer in `body`). */
export const probeError = (e) => probeText({ code: e.code, message: e.message, params: e.body && (e.body.params || (e.body.error && e.body.error.params)) });
