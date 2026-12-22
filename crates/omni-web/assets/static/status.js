/* Every job status in one place (plan P12.1): its words, its colour family
 * and the mark that goes with the colour. The desk, the Email tab's rail and
 * summary line, the approval cards and the journalist's /user page all read
 * this table, so a status says the same thing and has the same colour
 * wherever it appears.
 *
 * Colour never stands alone: every badge carries its word, and every small
 * coloured tag carries its mark, for an operator who cannot tell amber from
 * violet on a control-room monitor.
 *
 * The colours themselves are in status.css, one rule per tone; the words are
 * in text.el.js (`status.<STATUS>.label|short|phrase|user`, `tone.<tone>`).
 */

import { el } from '/static/app.js?v=10';
import { t } from '/static/text.js?v=24';

/** The colour families and their marks (a text glyph: no sprite needed, so a
 *  tag keeps it at any size). The badge classes are the tone names. */
export const TONES = {
  ok: { mark: '✓' },
  run: { mark: '↻' },
  wait: { mark: '◷' },
  approval: { mark: '◉' },
  warn: { mark: '!' },
  bad: { mark: '✕' },
  off: { mark: '⊘' },
  photo: { mark: '▣' },
  ingested: { mark: '⇲' },
};

/** The tone of every status the server sends (`JobStatus::as_str`). */
export const STATUS_TONE = {
  PENDING: 'wait',
  RUNNING: 'run',
  COMPLETED: 'ok',
  COMPLETED_MANUAL: 'ok',
  AWAITING_APPROVAL: 'approval',
  REQUIRES_REVIEW: 'warn',
  MANUAL_DOWNLOAD: 'warn',
  FAILED: 'bad',
  CANCELLED: 'off',
};

/**
 * A status's row, read in the current language each time:
 *   label   the badge, on the desk
 *   short   the narrow rail beside a mail's text
 *   phrase  inside a sentence («2 σε αναμονή · 1 για έγκριση»)
 *   user    what the journalist who sent it reads on /user
 *   tone    the colour family above
 */
function row(status, tone) {
  return {
    get label() { return t(`status.${status}.label`); },
    get short() { return t(`status.${status}.short`); },
    get phrase() { return t(`status.${status}.phrase`); },
    get user() { return t(`status.${status}.user`); },
    tone,
  };
}

export const STATUS = Object.fromEntries(Object.entries(STATUS_TONE).map(([s, tone]) => [s, row(s, tone)]));

/** A status the page does not know yet (a newer server): treat it as
 *  needing a look rather than hide it. */
const UNKNOWN = row('UNKNOWN', 'warn');

/** A link that turned out to be a photo (P15.5): the worker closed it as
 *  CANCELLED with IS_PHOTO. Not a status of its own on the server, but its
 *  own words and its own calm colour here, and never something to look at. */
const PHOTO = row('PHOTO', 'photo');

/** MCR's «Ολοκληρώθηκε» (P18.17): the job is CANCELLED on the server with
 *  `done_at` set, and the system sends no file. Its own words, the done colour. */
const DONE = row('DONE', 'ok');

/** MCR's «Έγινε ingest» (P18.28): COMPLETED on the server with `ingested_at`
 *  set; its file was moved into `Ingested`. Its own words and the blue tone. */
const INGESTED = row('INGESTED', 'ingested');

/** Whether a job is a photo link the worker closed. */
export function isPhoto(job) {
  return !!job && job.status === 'CANCELLED' && job.error_code === 'IS_PHOTO';
}

/** Whether MCR closed the job with «Ολοκληρώθηκε». */
export function isDone(job) {
  return !!job && !!job.done_at;
}

/** The row for a status string. */
export function statusInfo(status) {
  return STATUS[status] || UNKNOWN;
}

/** The row for a job: its status's, MCR's «Ολοκληρώθηκε», or the photo's.
 *  Every badge, tag and colour of a job goes through here, so the overrides
 *  are in one place. */
export function jobInfo(job) {
  if (job && job.ingested_at) return INGESTED;
  if (isDone(job)) return DONE;
  return isPhoto(job) ? PHOTO : statusInfo(job && job.status);
}

/* The state of a whole row (P18.17), for its tint and whether it folds to
 * one line: one function for every list. Colour is never the only signal:
 * the row keeps its status badge, with its mark and its word. */
export const ROW_STATES = ['done', 'ingested', 'failed', 'mcr', 'work', 'off'];

/** Most urgent first: a mail takes the first state any of its videos has. A
 *  delivered video still to be taken into Dalet comes before an ingested one. */
const ROW_ORDER = ['failed', 'mcr', 'work', 'done', 'ingested', 'off'];

/**
 * A job row's state: 'done' (delivered, put into Dalet by hand, or closed by
 * MCR), 'ingested' (delivered and marked «Έγινε ingest», P18.28), 'failed',
 * 'mcr' (waits for a person: review, manual download, approval, late), 'work'
 * (queued, running, waiting to retry or for the watchfolder) or 'off'
 * (cancelled, a photo, removed or archived).
 */
export function rowState(job) {
  if (!job) return 'mcr';
  if (job.removed_at) return 'off';
  if (job.ingested_at) return 'ingested';
  if (isDone(job) || job.status === 'COMPLETED' || job.status === 'COMPLETED_MANUAL') return 'done';
  if (job.status === 'CANCELLED') return 'off';
  if (job.status === 'FAILED') return 'failed';
  if (job.status === 'PENDING' || job.status === 'RUNNING') return job.late ? 'mcr' : 'work';
  // Review, manual download, approval, and a status this page does not know yet.
  return 'mcr';
}

/** The most urgent of some row states; 'off' when there are none. */
export function mostUrgent(states) {
  return ROW_ORDER.find((s) => states.includes(s)) || 'off';
}

/** The class of a row in `state`: `row-done`, `row-failed`, … */
export function rowClass(state) {
  return `row-${state}`;
}

/** Whether a row in `state` folds to one line until it is opened. */
export function isCompactState(state) {
  return state === 'done' || state === 'ingested' || state === 'off';
}

/** The colour family of a job's state. */
export function tone(job) {
  return jobInfo(job).tone;
}

/** The glyph of a tone, aria-hidden: the word beside it is what is read. */
export function markNode(name) {
  return el('span', { class: 'mark', 'aria-hidden': 'true' }, (TONES[name] || TONES.warn).mark);
}

/**
 * The status badge: mark and word in the tone's colour. `form` picks the
 * text: 'label' (the desk), 'short' (the rail) or 'user' (/user).
 */
export function statusBadge(job, form = 'label') {
  const info = jobInfo(job);
  return el('span', { class: `badge ${info.tone}` }, markNode(info.tone), info[form] || info.label);
}

/** A small coloured tag, such as a file's «1B» beside its link, with its
 *  mark, and the status word as its tooltip and accessible name. */
export function statusTag(job, text, title) {
  const info = jobInfo(job);
  const name = title || `${text}: ${info.label}`;
  return el('span', { class: `tag ${info.tone}`, title: name, 'aria-label': name }, markNode(info.tone), text);
}

/** The key of the Email tab's colours (behind «Υπόμνημα», P19.9): one entry per tone, plus the
 *  dashed «δεν κατέβηκε» of a link that became no file. Asked for, so read out: only the glyphs are hidden. */
export function legendNode() {
  const item = (name) => el('span', {}, el('i', { class: name, 'aria-hidden': 'true' }, name === 'skip' ? '' : TONES[name].mark), t(`tone.${name}`));
  return el('span', { class: 'legend' },
    ...Object.keys(TONES).map(item),
    item('skip'));
}

/** Needs a person: review, a file-locker download, a failure. */
export function needsAttention(job) {
  return job.status === 'REQUIRES_REVIEW' || job.status === 'MANUAL_DOWNLOAD' || job.status === 'FAILED';
}
