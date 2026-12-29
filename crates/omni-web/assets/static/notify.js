/* "This email is done" on the MCR desk (plan P5.4).
 *
 * Every few seconds, on whichever tab is open, the desk asks which recent
 * emails have all their videos finished (/api/mails/settled). An email that
 * was still in progress at the last answer and is finished now gets:
 *
 *   - a short sound: «delivered» when all went out, «person» when
 *     something needs MCR;
 *   - a toast on the desk, and a browser notification when the browser
 *     allows one (it does only on https or on this machine itself);
 *   - the tab title marked until the desk is looked at again.
 *
 * The status payload (watchStatus) adds the other news: a video that needs a
 * person, one held for approval, one running late, a health check that got
 * worse; and, while something has waited for a person longer than the
 * reminder's minutes, the reminder, again every so many minutes (P12.9).
 * A video that needs a person rings only when it is today's (P19.7).
 * The sounds, their switches and the volume are in sound.js.
 *
 * Only a change seen happening is announced: an email already finished
 * when the desk is opened stays quiet.
 *
 * Every word is in text.el.js (P12.7): `notify.*` and `health.*`.
 */

import { api, el } from '/static/app.js?v=11';
import { toast } from '/static/toast.js?v=29';
import { clearNews } from '/static/toast.js?v=29';
import { t, tn, has } from '/static/text.js?v=27';
import {
  play, unlock, soundPrefs, soundLocked, onSoundChange, openSoundSettings,
} from '/static/sound.js?v=26';

const POLL_MS = 8000;
const BASE_TITLE = document.title;

let previous = null; // Map id -> settled, from the last answer
let unseen = 0;
let button = null;
let onOpen = () => {};

/**
 * Every health check in plain words (P12.6, P12.7), one row per check name of
 * `omni_core::health::checks`: who acts on it, 'mcr' or 'admin'. The texts
 * are in text.el.js under `health.<name>.`:
 *   name             what the desk calls it
 *   degraded / down  what happened (by how bad it is)
 *   means            what it means for the videos   (`means.down` if it differs)
 *   todo             what to do                     (`todo.down` if it differs)
 * The check's own detail (English, for support) goes under «Τεχνικές
 * λεπτομέρειες» in the header's panel, never in the banner.
 */
export const CHECK_WHO = {
  mail: 'admin',
  llm: 'admin',
  tools: 'admin',
  pinned_tools: 'admin',
  encoder: 'admin',
  watchfolder: 'mcr',
  disk: 'admin',
  browser: 'admin',
  selfcheck: 'admin',
  deno: 'admin',
  queue: 'mcr',
  workers: 'admin',
  accounts: 'admin',
  sites: 'mcr',
  cookies: 'admin',
  lockdown: 'admin',
  archive: 'admin',
  maintenance: 'admin',
  database: 'admin',
  config: 'admin',
  tasks: 'admin',
  secrets: 'admin',
  egress: 'admin',
  adblock: 'admin',
};

/** `CHECK_INFO[name].name`: what the desk calls a check, in the current language. */
export const CHECK_INFO = Object.fromEntries(Object.keys(CHECK_WHO).map((name) => [name, {
  get name() { return t(`health.${name}.name`); },
  who: CHECK_WHO[name],
}]));

/** Who does what a line asks, as the badge says it. */
export const WHO = {
  get mcr() { return t('who.mcr'); },
  get admin() { return t('who.admin'); },
};

/** The three texts of a check that is not OK; a check the desk does not know
 *  yet still gets words of its own, never only its English detail. */
export function checkTexts(name, check) {
  const state = check && check.state === 'down' ? 'down' : 'degraded';
  if (!CHECK_WHO[name]) {
    return { name, happened: t('health.unknown.happened'), means: t('health.unknown.means'), todo: t('health.unknown.todo'), who: 'admin' };
  }
  const key = (part) => (has(`health.${name}.${part}.${state}`) ? `health.${name}.${part}.${state}` : `health.${name}.${part}`);
  return {
    name: t(`health.${name}.name`),
    happened: t(`health.${name}.${state}`),
    means: t(key('means')),
    todo: t(key('todo')),
    who: CHECK_WHO[name],
  };
}

/** «14:21», or '' for a missing or unreadable time (never "now"). */
function hhmm(at) {
  const d = at ? new Date(at) : null;
  if (!d || Number.isNaN(d.getTime())) return '';
  return d.toLocaleTimeString(t('locale'), { hour: '2-digit', minute: '2-digit', hour12: false });
}

/** A site that stopped giving video, as one sentence (P12.6), from the status
 *  payload's `sites` row: «Ο ιστότοπος x.gr δεν δίνει βίντεο από τις 14:21 (4 αποτυχίες στη σειρά).» */
export function siteSentence(site) {
  const at = hhmm(site.state_since);
  const n = Number(site.consecutive_fail) || 0;
  return t('site.sentence', {
    domain: site.domain,
    what: t(site.state === 'broken' ? 'site.broken' : 'site.degraded'),
    since: at ? t('site.since', { at }) : '',
    fails: n > 0 ? tn('site.fails', n) : '',
  });
}

/** The checks that are not OK, as `[name, check]`, for the banner and the
 *  header's pill. The LLM is left out: without it the parser still works,
 *  and no video waits on it (its line is in the panel all the same). */
export function healthProblems(checks) {
  return Object.entries(checks || {}).filter(([name, c]) => c && c.state !== 'ok' && name !== 'llm');
}

/** A check that stops videos: any `down` but the mailbox's (today's rule
 *  for the red headline «Η λήψη βίντεο έχει σταματήσει»). */
export function stopsVideos(name, check) {
  return !!check && check.state === 'down' && name !== 'mail';
}

/** Administrator checks whose DEGRADED state already means videos are being
 *  missed now, so MCR sees them too (the who-badge still says who acts):
 *  `mail`, mail that does not arrive brings no video; `browser`, a page's
 *  video is not found. */
export const MISSES_VIDEOS = ['mail', 'browser'];

/** A problem for MCR (P19.11): anything `down`, whoever fixes it (never
 *  hidden from MCR); MCR's own (`CHECK_WHO`); a check the desk does not know;
 *  one of `MISSES_VIDEOS`. Only the administrator's other degraded checks are
 *  left to the pill's muted «· Διαχ. N» and its panel. */
export function forMcr(name, check) {
  if (check && check.state === 'down') return true;
  const who = CHECK_WHO[name];
  return !who || who === 'mcr' || MISSES_VIDEOS.includes(name);
}

/** The header's pill (P12.5, P19.11): MCR's problems in its words and its
 *  colour («Όλα καλά», «1 πρόβλημα»; red when anything is down); the
 *  administrator's as a muted «· Διαχ. N» beside it. `all` / `allTone` count
 *  every problem, as before P19.11: the panel's title and the wall board. */
export function healthSummary(checks) {
  const problems = healthProblems(checks);
  const mine = problems.filter(([name, c]) => forMcr(name, c));
  const count = mine.length;
  const admin = problems.length - count;
  const total = problems.length;
  const out = {
    count,
    admin,
    total,
    all: total ? tn('health.pill.problems', total) : t('health.pill.ok'),
    allTone: !total ? 'ok' : (problems.some(([, c]) => c.state === 'down') ? 'bad' : 'warn'),
    adminText: admin ? t('health.pill.admin', { n: admin }) : '',
    adminShort: admin ? t('health.pill.admin.short', { n: admin }) : '',
    adminTitle: admin ? tn('health.pill.admin.title', admin) : '',
  };
  if (!count) return { ...out, tone: 'ok', text: t('health.pill.ok') };
  const tone = mine.some(([, c]) => c.state === 'down') ? 'bad' : 'warn';
  return { ...out, tone, text: tn('health.pill.problems', count) };
}

const SEVERITY = { ok: 0, degraded: 1, down: 2 };
const SILENT_CHECKS = ['llm', 'accounts', 'sites'];

function sev(check) {
  return check ? (SEVERITY[check.state] ?? 0) : 0;
}

/** Waits for a person to fix or decide: review, file-locker links, failures
 *  (a held video is its own news, with its own reminder). Today's only
 *  (P19.7): made or retried by MCR since the desk's today, on the server's
 *  clock; older ones are counted apart (`waiting_older`) and never ring. An
 *  older server without the field (an upgrade): every day, as before. */
function personCount(q) {
  if (typeof q.waiting_today === 'number') return q.waiting_today;
  return (q.review || 0) + (q.manual || 0) + (q.failed || 0);
}

/** Older ones still waiting, for the quiet second line; 0 from an older server. */
const olderCount = (q) => (q && typeof q.waiting_older === 'number' ? q.waiting_older : 0);

/**
 * Pure: what changed between two /api/system/status payloads. `prev` null
 * (first load) reports nothing, so what was already there is not alarmed.
 * A video held for approval is its own news (`newlyHeld`, P12.9), with its
 * own sound, not part of `needsPerson`.
 */
export function diffStatus(prev, next) {
  const out = { needsPerson: 0, newlyHeld: 0, newlyLate: 0, wentBad: [], recovered: [] };
  if (!prev || !next) return out;
  // The server sends `queue: null` when it could not count; comparing with
  // that would announce the whole backlog as new on the next good answer.
  if (prev.queue && next.queue) {
    out.needsPerson = Math.max(0, personCount(next.queue) - personCount(prev.queue));
    out.newlyHeld = Math.max(0, (next.queue.approval || 0) - (prev.queue.approval || 0));
    // Late videos (P11.3b) are not "needs a person": they are still being tried.
    // Only a rise is news; a field an older server does not send counts nothing.
    if (typeof prev.queue.late === 'number' && typeof next.queue.late === 'number') {
      out.newlyLate = Math.max(0, next.queue.late - prev.queue.late);
    }
  }
  const before = prev.checks || {};
  for (const [name, check] of Object.entries(next.checks || {})) {
    if (SILENT_CHECKS.includes(name)) continue;
    const was = sev(before[name]);
    const now = sev(check);
    if (now > was) out.wentBad.push({ name, state: check.state, detail: check.detail });
    else if (now === 0 && was > 0) out.recovered.push(name);
  }
  return out;
}

let lastStatus = null;

/* The videos this page itself brought back (P27.2): the «Αναίρεση» of a removal, an archive or a
 * mail's «Απόρριψη», and «Επαναφορά». The operator has just done it, so the rise they make is not
 * news. A small allowance covers it: used up by the next rise, and gone after OWN_ANSWERS status
 * answers (the second was certainly asked for after the act) or OWN_MS, whichever is first, so what
 * is left of it never hides another video. When in doubt it is too small, never too large. */
const OWN_MS = 30000;
const OWN_ANSWERS = 2;
let own = { n: 0, until: 0, answers: 0 };

/** How many videos need a person by the last status answer; null when it did not say. */
export function waitingNow() {
  return lastStatus && lastStatus.queue ? personCount(lastStatus.queue) : null;
}

/** Pure: a rise less what `allowance` covers of it at `now`, and what is left of the allowance. */
export function afterOwn(allowance, rise, now) {
  const has = allowance.answers > 0 && now < allowance.until ? allowance.n : 0;
  const covered = Math.min(has, rise);
  return { rise: rise - covered, own: { n: has - covered, until: allowance.until, answers: allowance.answers - 1 } };
}

/**
 * This page has just brought back `n` videos that need a person. `upTo`: the number that waited
 * (`waitingNow()`) before they went, or before a restore plus `n`. Above it a rise is another
 * video's; and nothing is expected when the desk never saw them go, or has seen them back already.
 */
export function expectOwn(n, upTo) {
  const level = waitingNow();
  const more = level === null ? 0 : Math.max(0, Math.min(n, upTo - level));
  if (!more) return;
  const now = Date.now();
  own = { n: afterOwn(own, 0, now).own.n + more, until: now + OWN_MS, answers: OWN_ANSWERS };
}

/** The operator now takes a video away from those that wait (a retry, an archive, …): it may be one
 *  just brought back, and then no rise is coming. What was left of the allowance would hide another. */
export function forgetOwn() {
  own = { n: 0, until: 0, answers: 0 };
}

// The review alert and the settled-mail announcement often report the same
// failed video a few seconds apart, in either order: whichever comes second
// within this window keeps its toast but makes no sound and no title count.
const SAME_NEWS_MS = 15000;
let lastBadNews = 0;
let unseenBad = false;
let onOpenReview = () => {};
let onOpenHealth = () => {};

/** A news line's one action (P19.12): «Προβολή», to where the fact is. */
const view = (run) => ({ label: t('news.view'), run });

function plainNotification(title, tag, onClick = () => onOpenReview()) {
  if (!('Notification' in window) || Notification.permission !== 'granted') return;
  try {
    const n = new Notification(title, { tag, silent: true });
    n.onclick = () => {
      window.focus();
      onClick();
      n.close();
    };
  } catch { /* some browsers allow Notification only from a service worker */ }
}

/** Called with every successful status payload: sounds and says what got worse. */
export function watchStatus(data) {
  const diff = diffStatus(lastStatus, data);
  lastStatus = data;
  const rest = afterOwn(own, diff.needsPerson, Date.now());
  diff.needsPerson = rest.rise;
  own = rest.own;
  if (diff.needsPerson > 0) {
    const n = diff.needsPerson;
    const text = tn('notify.needs', n);
    const covered = Date.now() - lastBadNews <= SAME_NEWS_MS;
    lastBadNews = Date.now();
    if (!covered) play('person');
    // Older ones still waiting: a quiet second line, no sound of their own. News, not an error
    // (P19.12): it leaves after 15 s; the review tab's number and the rows keep the fact.
    const older = olderCount(data.queue);
    toast(text, 'news', { topic: 'review', sub: older > 0 ? t('notify.review.older', { n: older }) : null, action: view(() => onOpenReview()) });
    plainNotification(text, 'omni-review');
    if (!covered) count(n, true);
  }
  if (diff.newlyHeld > 0) {
    const text = tn('notify.held', diff.newlyHeld);
    play('held');
    toast(text, 'warn');
    plainNotification(text, 'omni-approval');
    count(diff.newlyHeld, true);
  }
  if (diff.newlyLate > 0) {
    // The «person» sound, once; no title count and no review alert.
    play('person');
    toast(tn('notify.late', diff.newlyLate), 'warn');
  }
  if (diff.wentBad.length) play('health');
  for (const bad of diff.wentBad) {
    const ct = checkTexts(bad.name, bad);
    const text = t('notify.problem', { name: ct.name, happened: ct.happened, todo: ct.todo });
    // One line, «Προβολή» opens the pill's panel; «Προσοχή» and the pill keep the fact (P19.12).
    toast(t('notify.problem.line', { name: ct.name, happened: ct.happened }), 'news', { topic: `health:${bad.name}`, action: view(() => onOpenHealth()) });
    plainNotification(text, `omni-health-${bad.name}`);
  }
  for (const name of diff.recovered) {
    clearNews(`health:${name}`);
    toast(t('notify.recovered', { name: CHECK_INFO[name]?.name || name }), 'ok');
  }
  remind(data);
}

/* ------------------------------------------------------------------ *
 * The reminder (P12.9): while something has waited for a person longer
 * than `remindMins`, the «remind» sound and a message, again every
 * `remindMins`. «Waited» is from the last change of today's longest waiting
 * video (`queue.oldest_today_at`, P19.7), in the same status answer: no list
 * is fetched. Older videos never make it due; a hidden one is not counted by
 * the server. A held video has a reminder of its own (P12.14, below), so it
 * is not counted here twice.
 * ------------------------------------------------------------------ */

let lastRemind = 0;

/**
 * Pure: whether the reminder is due. `oldestAt` is the time (ms) the longest
 * waiting job last changed, or null; nothing known is never due.
 */
export function remindDue({ now, oldestAt, lastRemind: last, mins }) {
  if (oldestAt === null || !Number.isFinite(oldestAt)) return false;
  const span = mins * 60000;
  return now - oldestAt >= span && (!last || now - last >= span);
}

/** Pure: the time (ms) today's longest wait began, from `q.oldest_today_at`; null when it is
 *  absent, null or unreadable (never taken as "now", nor as long ago). */
export function oldestTodayAt(q) {
  const at = q && typeof q.oldest_today_at === 'string' ? Date.parse(q.oldest_today_at) : NaN;
  return Number.isFinite(at) ? at : null;
}

function remind(data) {
  const p = soundPrefs();
  const q = data && data.queue;
  if (!q) return; // could not count: change nothing
  if (personCount(q) === 0) { lastRemind = 0; return; } // nothing waits today: the next wait starts afresh
  if (!p.on || !p.remind) return;
  if (!remindDue({ now: Date.now(), oldestAt: oldestTodayAt(q), lastRemind, mins: p.remindMins })) return;
  lastRemind = Date.now();
  play('remind');
  // What and where (P19.12): how many wait, how long the oldest has; news of its own topic, so a new
  // reminder replaces the last one. The review tab's number keeps the fact.
  toast(remindText(personCount(q), oldestTodayAt(q), Date.now()), 'news', { topic: 'remind', action: view(() => onOpenReview()) });
}

/** Pure: a wait in the reminder's words, «12′» or «1 ώ 05′»; '' when it is not known (never «NaN»). */
export function waitAge(ms) {
  if (!Number.isFinite(ms) || ms < 0) return '';
  const mins = Math.floor(ms / 60000);
  if (mins < 60) return t('notify.age.mins', { m: mins });
  return t('notify.age.hours', { h: Math.floor(mins / 60), m: String(mins % 60).padStart(2, '0') });
}

/** Pure: «Υπενθύμιση · {n} βίντεο περιμένουν εσάς, το παλαιότερο {age}»; without the age part when it is not known. */
export function remindText(n, oldestAt, now) {
  const age = oldestAt === null ? '' : waitAge(now - oldestAt);
  const ageText = age ? t(n === 1 ? 'notify.remind.age.one' : 'notify.remind.age.other', { age }) : '';
  return tn('notify.remind', n, { age: ageText });
}

/* ------------------------------------------------------------------ *
 * The held videos' reminder (P11.10, P12.14): while a video waits for
 * «Έγκριση → Dalet», a message and the «held video» sound 15 minutes after
 * the oldest was held, then every `remind_every_mins` the server says (30).
 * Read from `/api/held/waiting` once a minute. It follows the sound
 * settings (P12.9): nothing at all with the reminder switched off; no sound
 * with the «held video» sound off. A server without the route (404) gets no
 * reminder and no error.
 * ------------------------------------------------------------------ */

const HELD_CHECK_MS = 60000;
const HELD_FIRST_MINS = 15;
let heldLast = 0;
let heldGone = false;

/**
 * Pure: whether the held reminder is due at `now` (ms). `oldestAt` is when
 * the oldest held video was held (ms), `last` when it last reminded (0:
 * never). Due `firstMins` after `oldestAt`, then every `everyMins`; an
 * unknown time is never due.
 */
export function heldReminderDue({ now, oldestAt, last, firstMins, everyMins }) {
  if (oldestAt === null || !Number.isFinite(oldestAt) || !(everyMins > 0)) return false;
  if (now - oldestAt < firstMins * 60000) return false;
  return !last || now - last >= everyMins * 60000;
}

async function checkHeld() {
  if (heldGone) return;
  let held;
  try {
    held = await api('/api/held/waiting');
  } catch (e) {
    if (e.status === 404) heldGone = true; // an older server: no reminder, and no asking again
    return;
  }
  if (!held || !(held.count > 0)) { heldLast = 0; return; } // none waits: the next wait starts afresh
  const p = soundPrefs();
  if (!p.on || !p.remind) return;
  const oldestAt = held.oldest_held_at ? Date.parse(held.oldest_held_at) : NaN;
  const everyMins = Number(held.remind_every_mins) || 30;
  if (!heldReminderDue({ now: Date.now(), oldestAt, last: heldLast, firstMins: HELD_FIRST_MINS, everyMins })) return;
  heldLast = Date.now();
  play('held');
  toast(tn('notify.held.waiting', held.count), 'warn');
}

/** The service stopped answering: sound once and say so outside the tab too. */
export function serviceDown() {
  play('health');
  plainNotification(t('service.down'), 'omni-offline', () => {});
}

/** The service answers again (same tag, so it replaces the outage notification). */
export function serviceBack() {
  plainNotification(t('service.back'), 'omni-offline', () => {});
}

function describe(s) {
  // «1/1 βίντεο παραδόθηκε», «2/3 … παραδόθηκαν»: the verb follows the delivered count (P19.9).
  return tn(s.ok ? 'notify.mail.all' : 'notify.mail.some', s.delivered, { delivered: s.delivered, total: s.total });
}

const subjectOf = (s) => s.subject || t('mail.no_subject');

function systemNotification(done) {
  if (!('Notification' in window) || Notification.permission !== 'granted') return;
  const first = done[0];
  const allOk = done.every((s) => s.ok);
  const title = done.length === 1
    ? t(first.ok ? 'notify.mail.done' : 'notify.mail.done_check')
    : t(allOk ? 'notify.mails.done' : 'notify.mails.done_check', { n: done.length });
  const body = done.slice(0, 3).map((s) => t('notify.mail.line', { subject: subjectOf(s), what: describe(s) })).join('\n');
  try {
    const n = new Notification(title, { body, tag: `omni-${first.id}`, silent: true });
    n.onclick = () => {
      window.focus();
      onOpen(first.id);
      n.close();
    };
  } catch { /* some browsers allow Notification only from a service worker */ }
}

/** Count news for the title of a hidden tab; nothing while MCR is looking. */
function count(n, bad) {
  if (!document.hidden) return;
  unseen += n;
  unseenBad = unseenBad || bad;
  markTitle();
}

function markTitle() {
  if (!document.hidden || unseen === 0) return;
  document.title = `${unseenBad ? '⚠' : '✔'} (${unseen}) ${BASE_TITLE}`;
}

function announce(done) {
  const allOk = done.every((s) => s.ok);
  let covered = false;
  if (!allOk) {
    covered = Date.now() - lastBadNews <= SAME_NEWS_MS;
    lastBadNews = Date.now();
  }
  if (!covered) play(allOk ? 'delivered' : 'person');
  // Three lines at most, the «Και N ακόμη» one among them: the desk keeps three notes, and a fourth
  // would take the first mail's away the moment it came (P19.12).
  const shown = done.length > 3 ? 2 : done.length;
  for (const s of done.slice(0, shown)) {
    // «Προβολή» opens the mail (P19.12). All delivered: a passing note. Some need a person: news of
    // that mail, which leaves after 15 s; the mail's row and «Θέλουν προσοχή» keep the fact.
    const text = t('notify.mail.toast', { mark: s.ok ? '✔' : '⚠', subject: subjectOf(s), what: describe(s) });
    if (s.ok) toast(text, 'ok', { action: view(() => onOpen(s.id)) });
    else toast(text, 'news', { topic: `mail:${s.id}`, action: view(() => onOpen(s.id)) });
  }
  if (done.length > shown) toast(tn('notify.mails.more', done.length - shown), 'ok');
  systemNotification(done);
  if (!covered) count(done.length, !allOk);
}

async function poll() {
  let data;
  try {
    data = await api('/api/mails/settled');
  } catch {
    return; // the status line already says when the server is gone
  }
  const now = new Map((data.entries || []).map((s) => [s.id, s]));
  if (previous) {
    // «Videos ready» for every mail that settled, as before; «this mail needs you» only for
    // today's (P19.7: `today` false is in its day bar with its number; absent counts as today).
    const done = [...now.values()].filter((s) => s.settled && previous.get(s.id) === false && (s.ok || s.today !== false));
    if (done.length) announce(done);
  }
  previous = new Map([...now.values()].map((s) => [s.id, s.settled]));
}

function paintButton() {
  if (!button) return;
  const on = soundPrefs().on;
  const locked = soundLocked();
  // Short, so the header stays on one line at 1366 px (P12.5); the tooltip says the rest.
  button.textContent = on ? (locked ? t('sound.locked') : t('sound.on')) : t('sound.off');
  button.title = on ? t(locked ? 'sound.locked.title' : 'sound.on.title') : t('sound.off.title');
}

/**
 * Start watching. `host` gets the sound button, which opens the sound's
 * settings (P12.9); `open(id)` shows an entry (`mail:<Message-ID>` or
 * `manual:<job id>`) when a notification is clicked.
 */
export function initNotify(host, open, openReview, openHealth) {
  onOpen = open || onOpen;
  onOpenReview = openReview || onOpenReview;
  onOpenHealth = openHealth || onOpenHealth;
  if (host) {
    button = el('button', {
      class: 'btn',
      type: 'button',
      id: 'chime-btn',
      'aria-haspopup': 'dialog',
      onClick: () => openSoundSettings(),
    });
    host.prepend(button);
  }
  onSoundChange(paintButton);
  // The first click or key anywhere on the desk lets the browser play sound.
  const gesture = () => {
    unlock();
    document.removeEventListener('pointerdown', gesture, true);
    document.removeEventListener('keydown', gesture, true);
  };
  document.addEventListener('pointerdown', gesture, true);
  document.addEventListener('keydown', gesture, true);
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden) {
      unseen = 0;
      unseenBad = false;
      document.title = BASE_TITLE;
    }
  });
  paintButton();
  poll();
  setInterval(poll, POLL_MS);
  setInterval(checkHeld, HELD_CHECK_MS);
}
