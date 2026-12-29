/* The checks of player_browser_tests.rs (P23.4), run by a real browser on the
 * shipped modules. Only the video, the requests and the clock's cost are
 * faked: what a frame shows is the browser's business, when it is asked for
 * is ours. Each check is `[name, async () => …]`; a throw is a failure. */

import * as tc from '/static/timecode.js?v=1';
import { openPlayer } from '/static/player.js?v=4';
import { eventText, eventClass } from '/static/desk.js?v=46';
import { dialogOpen } from '/static/dialog.js?v=29';
import { t } from '/static/text.js?v=27';

const same = (got, want, what = '') => {
  const [a, b] = [JSON.stringify(got), JSON.stringify(want)];
  if (a !== b) throw new Error(`${what}: got ${a}, want ${b}`);
};
const ok = (yes, what) => { if (!yes) throw new Error(what); };
const sleep = (ms) => new Promise((r) => { setTimeout(r, ms); });
const $ = (sel) => document.querySelector(sel);

// ---- a video that answers like one -------------------------------------- //
const media = { seeks: [], loads: [], released: 0, width: 320, live: null };
const proto = HTMLMediaElement.prototype;
const state = new WeakMap();
const of = (v) => { if (!state.has(v)) state.set(v, { time: 0, seeking: false, paused: true, ready: 0, src: null, clock: 0 }); return state.get(v); };
const say = (v, type) => v.dispatchEvent(new Event(type));
Object.defineProperties(proto, {
  src: { set(url) {
    media.live = this; media.loads.push(url); of(this).src = url;
    setTimeout(() => { if (of(this).src === url) { of(this).ready = 4; say(this, 'loadedmetadata'); } }, 20);
  } },
  readyState: { get() { return of(this).ready; } },
  seeking: { get() { return of(this).seeking; } },
  paused: { get() { return of(this).paused; } },
  currentTime: {
    get() { return of(this).time; },
    set(x) {
      const s = of(this);
      s.time = x; s.seeking = true; media.seeks.push(Math.floor(x * 25));
      setTimeout(() => { s.seeking = false; say(this, 'seeked'); }, 30);
    },
  },
});
Object.defineProperty(HTMLVideoElement.prototype, 'videoWidth', { get() { return media.width; } });
proto.load = function load() { if (of(this).src === null) media.released += 1; };
proto.play = function play() {
  const s = of(this);
  s.paused = false; say(this, 'play');
  s.clock = setInterval(() => { if (!s.seeking) { s.time += 0.04; say(this, 'timeupdate'); } }, 40);
  return Promise.resolve();
};
proto.pause = function pause() {
  const s = of(this);
  clearInterval(s.clock);
  if (!s.paused) { s.paused = true; say(this, 'pause'); }
};
const removeAttribute = Element.prototype.removeAttribute;
HTMLVideoElement.prototype.removeAttribute = function remove(name) { if (name === 'src') of(this).src = null; removeAttribute.call(this, name); };
Element.prototype.setPointerCapture = () => {};

// ---- the server ----------------------------------------------------------- //
let calls = [];
let answer = {};
const source = (more = {}, clip = {}) => ({
  state: 'ready', duration_secs: 600, play: 'direct', percent: 100, strip: true, busy: false, error: null, hints: [],
  clip: { state: 'wait', in_ms: null, out_ms: null, whole_allowed: true, max_len_ms: 10_800_000, can_choose_piece: true, ...clip }, ...more,
});
window.fetch = async (path, init) => {
  const method = init.method;
  calls.push({ method, path, body: init.body ? JSON.parse(init.body) : null });
  const key = path.endsWith('/clip') ? 'clip' : method === 'POST' ? 'prepare' : 'get';
  let r = answer[key];
  if (typeof r === 'function') r = await r(calls[calls.length - 1]);
  if (r === undefined) r = answer.get;
  const failed = r && r.fail;
  return new Response(JSON.stringify(failed ? { error: { code: r.fail, message: r.message || 'x' } } : r), { status: failed ? r.status : 200 });
};
const asked = (what) => calls.filter((c) => `${c.method} ${c.path}`.includes(what));

// ---- the operator ----------------------------------------------------------- //
const opener = document.getElementById('opener');
const JOB = { id: 7, source_secs: 600, clip_state: 'wait' };
let after = 0;
async function open(more = {}, job = JOB) {
  calls = []; after = 0;
  Object.assign(media, { seeks: [], loads: [], width: 320 });
  opener.focus();
  await openPlayer(job, { name: '1_SEED_LONG.mxf', cut: true, after: () => { after += 1; }, ...more });
  await sleep(120);
}
const press = (code, key = code, more = {}, target = document.activeElement) => {
  const ev = new KeyboardEvent('keydown', { code, key, bubbles: true, cancelable: true, ...more });
  target.dispatchEvent(ev);
  return ev;
};
const close = async () => { press('Escape', 'Escape'); await sleep(20); ok(!dialogOpen() && !$('.pl'), 'Escape does not close'); };
const fields = () => [...document.querySelectorAll('.pl-time')].map((n) => n.value);
const type = (n, text) => { const f = document.querySelectorAll('.pl-time')[n]; f.focus(); f.value = text; press('Enter', 'Enter', {}, f); return f; };
const pointer = (node, kind, frame) => {
  const { left, width } = $('.pl-line').getBoundingClientRect();
  node.dispatchEvent(new PointerEvent(kind, { clientX: left + (width * frame) / 15000, bubbles: true, cancelable: true, button: 0, pointerId: 1 }));
};
const go = () => $('.pl-go');
const words = () => $('.pl-words').textContent;
/** A press and its click on what is behind the window (P27.2: a click alone closes nothing). */
const outside = () => { $('.dlg-overlay').dispatchEvent(new PointerEvent('pointerdown', { bubbles: true })); $('.dlg-overlay').click(); };

export const checks = [
  ['times are read and printed in whole frames', () => {
    for (const [text, frames] of [
      ['1:02:03:04', 93079], ['12:30', 18750], ['750', 18750], ['90:00', 135000], [' 0:05 ', 125], ['1:02:03', 93075],
      ['', null], ['abc', null], ['1:60', null], ['0:00:01:25', null], ['-5', null], ['1:2:3:4:5', null], ['12.5', null], ['1::2', null],
    ]) same(tc.parseTime(text), frames, text);
    same(tc.timecode(93079), '01:02:03:04');
    same([tc.shortTime(18750), tc.shortTime(4360 * 25)], ['12:30', '1:12:40']);
    for (const f of [0, 1, 24, 25, 93079, 810000]) same(tc.parseTime(tc.timecode(f)), f, `round trip ${f}`);
    same([tc.lengthFrames(2820.5), tc.lengthFrames(null), tc.lengthFrames(0.03)], [70512, 0, 0]);
    same(tc.toMs(93079), 3723160);
  }],
  ['the marks never cross and never leave a piece under one second', () => {
    const p = { in: 1000, out: 2000 };
    same(tc.dragged(p, 'in', 5000, 9000), { in: 1975, out: 2000 });
    same(tc.dragged(p, 'out', 10, 9000), { in: 1000, out: 1025 });
    same(tc.dragged(p, 'out', 99999, 9000), { in: 1000, out: 9000 });
    same(tc.withIn(p, 2500, 9000), { in: 2500, out: 9000 });
    same(tc.withOut(p, 500, 9000), { in: 0, out: 500 });
    same(tc.withIn(p, 9000, 9000), { in: 8975, out: 9000 });
    same([tc.fits('out', 9025, 9000), tc.fits('out', 9026, 9000), tc.fits('in', 8976, 9000), tc.fits('in', null, 9000)], [true, false, false, false]);
    same([tc.refusal({ in: 0, out: 9000 }, 9000, 0), tc.refusal({ in: 0, out: 20 }, 9000, 0), tc.refusal({ in: 1, out: 9000 }, 9000, 500), tc.refusal(p, 9000, 5000)], ['whole', 'short', 'long', '']);
    same(tc.firstPiece(null, { in_ms: 40_000, out_ms: 999_000 }, 9000), { in: 0, out: 9000 }, 'old marks past the end');
    same(tc.refitted({ in: 0, out: 9000 }, 9000, 8000), { in: 0, out: 8000 });
  }],
  ['a piece is marked from a Greek keyboard, sent once, and the window ends', async () => {
    answer = { get: source(), clip: { status: 'ok' } };
    await open();
    ok($('.pl').contains(document.activeElement), 'the focus is not in the window');
    ok(go().disabled && go().title === t('pl.no.whole'), 'the whole can be sent as a piece');
    same(asked('prepare').length, 0, 'a ready preview is prepared again');
    pointer($('.pl-line'), 'pointerdown', 5000); pointer($('.pl-line'), 'pointerup', 5000);
    press('KeyI', 'ι'); press('KeyO', 'ο', { repeat: true });
    same(fields(), ['00:03:20:00', '00:10:00:00']);
    press('ArrowRight', 'ArrowRight', { shiftKey: true }); press('ArrowRight', 'ArrowRight');
    press('KeyO', 'ο');
    same(fields(), ['00:03:20:00', '00:03:21:01']);
    ok(!go().disabled, 'a good piece cannot be sent');
    go().click(); go().click();
    await sleep(30);
    same(asked('/clip').map((c) => c.body), [{ in_ms: 200_000, out_ms: 201_040 }]);
    ok(!dialogOpen() && after === 1 && document.activeElement === opener, 'it did not close, refresh and give the focus back');
  }],
  ['typing is typing, and a wrong time keeps the old one', async () => {
    answer = { get: source() };
    await open();
    const f = document.querySelectorAll('.pl-time')[0];
    f.focus();
    for (const code of ['KeyI', 'KeyO', 'Space', 'ArrowLeft']) ok(!press(code).defaultPrevented, `${code} is taken from the field`);
    same(fields(), ['00:00:00:00', '00:10:00:00']);
    ok(media.live.paused, 'Space in a field plays the video');
    type(0, '1:00');
    same(fields()[0], '00:01:00:00');
    type(0, 'abc');
    ok(f.getAttribute('aria-invalid') === 'true' && go().disabled && $('.pl-say').textContent === t('pl.no.time'), 'a wrong time is not told');
    same($('.pl-line').style.getPropertyValue('--pl-in'), '10%', 'the mark moved');
    type(0, '1:00');
    ok(f.getAttribute('aria-invalid') === 'false' && !go().disabled, 'a corrected time is still wrong');
    await close();
  }],
  ['a dragged handle seeks one frame at a time and stops before the other', async () => {
    answer = { get: source() };
    await open({}, { ...JOB, id: 8 });
    media.seeks = [];
    const [grip] = document.querySelectorAll('.pl-grip');
    pointer(grip, 'pointerdown', 0);
    for (let f = 100; f <= 4000; f += 100) pointer(grip, 'pointermove', f);
    same(media.seeks, [100], 'more than one seek at once');
    await sleep(100);
    same(media.seeks, [100, 4000], 'the newest place did not win');
    pointer(grip, 'pointermove', 99999); pointer(grip, 'pointerup', 0); pointer(grip, 'pointermove', 50);
    same(fields(), ['00:09:59:00', '00:10:00:00']);
    grip.focus();
    press('ArrowRight');
    same(fields()[0], '00:09:59:00', 'the arrows cross the handles');
    press('ArrowLeft');
    same(grip.getAttribute('aria-valuetext'), '00:09:58:24');
    await close();
  }],
  ['what was marked is kept, and a click outside does not lose it', async () => {
    answer = { get: source() };
    await open({}, { ...JOB, id: 9 });
    outside();
    ok(!dialogOpen(), 'with nothing marked a click outside closes');
    await open({}, { ...JOB, id: 9 });
    type(0, '2:00');
    outside();
    ok(dialogOpen(), 'a click outside threw the piece away');
    await close();
    await open({}, { ...JOB, id: 9 });
    same(fields()[0], '00:02:00:00');
    await close();
    await open({}, { ...JOB, id: 10, clip_state: 'cut' });
    await close();
    answer = { get: source({}, { state: 'cut', in_ms: 60_000, out_ms: 120_000 }) };
    await open({}, { ...JOB, id: 10, clip_state: 'cut' });
    same(fields(), ['00:01:00:00', '00:02:00:00'], 'the earlier choice');
    await close();
  }],
  ['closing frees the video and stops every question, ten times over', async () => {
    const making = source({ state: 'making', play: null, strip: false, busy: true, percent: 40 });
    answer = { get: making };
    const nodes = document.querySelectorAll('*').length;
    for (let i = 0; i < 10; i += 1) { await open({ cut: false }); await close(); }
    same(document.querySelectorAll('*').length, nodes, 'something is left on the page');
    calls = [];
    await sleep(5000);
    same(calls.length, 0, 'a closed window still asks the server');
    answer = { get: source() };
    await open();
    press('Space', ' ');
    ok(!media.live.paused, 'Space does not play');
    const video = media.live;
    const freed = media.released;
    await close();
    ok(video.paused && of(video).src === null && media.released === freed + 1, 'the file is still held');
    video.dispatchEvent(new Event('error'));
    await sleep(50);
    same(asked('prepare').length, 0, 'a closed video still acts');
  }],
  ['a time being typed is not written over by an answer, and is what is sent', async () => {
    const making = source({ state: 'making', play: null, strip: false, busy: true, percent: 40 });
    answer = { get: making, clip: { status: 'ok' } };
    await open();
    type(0, '1:00');
    const f = document.querySelectorAll('.pl-time')[1];
    f.focus();
    f.value = '2:0';
    f.dispatchEvent(new Event('input', { bubbles: true }));
    const polls = asked('GET').length;
    await sleep(1700);
    ok(asked('GET').length > polls, 'no answer came while it was typed');
    same(fields(), ['00:01:00:00', '2:0'], 'an answer wrote over the typed time');
    f.value = '2:00';
    f.dispatchEvent(new Event('input', { bubbles: true }));
    go().focus(); // a script's value fires no change of its own: leaving the field is enough
    same(fields(), ['00:01:00:00', '00:02:00:00']);
    go().click();
    await sleep(50);
    same(asked('/clip').map((c) => c.body), [{ in_ms: 60_000, out_ms: 120_000 }]);
  }],
  ['marks belong to the video they were made on, and a late answer brings the servers choice', async () => {
    answer = { get: source() };
    await open();
    type(0, '1:00');
    await close();
    answer = { get: source({ duration_secs: 900 }) };
    await open({}, { ...JOB, source_secs: 900 });
    same(fields(), ['00:00:00:00', '00:15:00:00'], 'the marks of another video');
    await close();
    answer = { get: async () => { await sleep(400); return source({}, { in_ms: 60_000, out_ms: 120_000 }); } };
    await open({}, { ...JOB, id: 81, clip_in_ms: 5_000, clip_out_ms: 9_000 });
    await sleep(400);
    same(fields(), ['00:01:00:00', '00:02:00:00'], 'an old card won over the server');
    await close();
  }],
  ['a preview is asked for once, followed, and shown without a jump', async () => {
    const making = source({ state: 'making', play: null, strip: false, busy: true, percent: 40 });
    let now = making;
    answer = { get: () => (asked('prepare').length ? now : { ...making, state: 'idle', busy: false, percent: 0 }), prepare: () => now };
    await open();
    same(asked('prepare').map((c) => c.body), [{}]);
    ok(words().includes('40%'), words());
    ok(document.querySelectorAll('.pl-time')[0].disabled === false && $('.pl-ctl .btn').disabled, 'the fields wait, or the player does not');
    type(0, '1:00');
    ok(!go().disabled, 'no piece without a picture');
    const places = () => ['.pl-stage', '.pl-line', '.pl-piece', '.pl-acts'].map((s) => { const r = $(s).getBoundingClientRect(); return [r.top, r.height]; });
    const before = places();
    now = source({ strip: false, busy: true });
    await sleep(1700);
    ok(words() === '' && media.loads.length === 1, 'the video did not come');
    now = source();
    await sleep(1700);
    ok($('.pl-strip.on'), 'the frames did not come');
    same(places(), before, 'the window jumped');
    calls = [];
    await sleep(4000);
    same(calls.length, 0, 'it still asks with nothing to wait for');
    await close();
  }],
  ['a video the browser cannot show is asked for once in another form', async () => {
    const proxy = source({ play: 'proxy' });
    answer = { get: source(), prepare: proxy };
    media.width = 0;
    await open({}, { ...JOB, id: 11 });
    media.live.dispatchEvent(new Event('error'));
    await sleep(60);
    same(asked('prepare').map((c) => c.body), [{ proxy: true }]);
    same(media.loads.map((u) => u.split('?')[1]), ['p=direct', 'p=proxy']);
    media.live.dispatchEvent(new Event('error'));
    await sleep(60);
    same(asked('prepare').length, 1, 'it asks again and again');
    ok(words().startsWith(t('pl.error.FAILED')) && words().endsWith(t('pl.by_hand')), words());
    await close();
  }],
  ['no file, no picture and no answer are said in words', async () => {
    answer = { get: source({ state: 'absent', play: null, strip: false }) };
    await open({}, { ...JOB, id: 12 });
    same(words(), t('pl.absent_cut'));
    same(asked('prepare').length, 0);
    type(0, '1:00');
    ok(!go().disabled, 'no piece without the file');
    await close();
    await open({ cut: false });
    ok(words() === t('pl.absent') && !$('.pl-grip') && !$('.pl-acts'), 'the preview has the piece in it');
    await close();
    for (const [error, key] of [['NO_VIDEO', 'NO_VIDEO'], ['NEW_CODE', 'FAILED'], [null, 'FAILED']]) {
      answer = { get: source({ state: 'failed', play: null, strip: false, error }) };
      await open({ cut: false });
      same(words(), t(`pl.error.${key}`));
      same(asked('prepare').length, 1, 'a failure is tried once more per window');
      await close();
    }
    answer = { get: { fail: 'INTERNAL', message: 'δεν γίνεται', status: 500 } };
    await open({ cut: false });
    ok(words().includes('δεν γίνεται'), words());
    await close();
  }],
  ['a refusal keeps the marks; somebody else deciding closes', async () => {
    answer = { get: source(), clip: { fail: 'STILL_STOPPING', message: 'σταματά ακόμη', status: 409 } };
    await open({}, { ...JOB, id: 13 });
    type(0, '1:00');
    go().click();
    await sleep(30);
    ok(dialogOpen() && $('.pl-say').textContent === 'σταματά ακόμη' && !go().disabled && after === 0, 'the refusal is not in the window');
    same(fields()[0], '00:01:00:00');
    answer.clip = { fail: 'NOT_WAITING_FOR_CLIP', message: 'x', status: 409 };
    go().click();
    await sleep(30);
    ok(!dialogOpen() && after === 1, 'it stays open on a video already decided');
    answer = { get: source({}, { can_choose_piece: false }) };
    await open({}, { ...JOB, id: 13 });
    ok(!dialogOpen() && after === 1, 'it opens for a video already decided');
  }],
  ['over three hours only a piece goes, and not over three hours of it', async () => {
    const long = 9 * 3600;
    answer = { get: source({ duration_secs: long }, { whole_allowed: false }), clip: { status: 'ok' } };
    await open({}, { ...JOB, id: 14, source_secs: long });
    const whole = [...document.querySelectorAll('.pl-acts .btn')].find((b) => b.textContent === t('pl.whole'));
    ok(whole.hidden && $('.pl-say').textContent === t('pl.piece_only'), 'the whole is offered');
    type(0, '1:00:00');
    ok(go().disabled && $('.pl-say').textContent === t('pl.no.long'), 'eight hours can be sent');
    type(1, '2:00:00');
    ok(!go().disabled, 'an hour cannot');
    await close();
  }],
  ['the piece alone is played, to its end', async () => {
    answer = { get: source() };
    await open({}, { ...JOB, id: 15 });
    type(0, '1:00'); type(1, '1:01');
    await sleep(80);
    $('.pl-piece > .btn').click();
    await sleep(200);
    ok(!media.live.paused, 'it does not play');
    await sleep(1800);
    ok(media.live.paused, 'it plays past the end of the piece');
    same($('.pl-cursor').getAttribute('aria-valuetext'), '00:01:01:00');
    await close();
  }],
  ['the times of the mail are offered, never applied; others’ words are text', async () => {
    const evil = '<img src=x onerror=alert(1)>';
    answer = { get: source({ hints: [
      { in_ms: 750_000, out_ms: null, text: 'past the end' }, { in_ms: 60_000, out_ms: 90_000, text: evil }, { in_ms: 120_000, out_ms: null, text: 'b' },
    ] }) };
    await open({ title: evil }, { ...JOB, id: 16 });
    const chips = [...document.querySelectorAll('.pl-hint')];
    same(chips.map((c) => c.textContent), ['01:00 – 01:30', t('pl.hint_from', { time: '02:00' })]);
    same([$('.pl-link-title').textContent, document.querySelectorAll('.pl img').length], [evil, 0]);
    ok(go().disabled, 'a time was applied by itself');
    chips[0].click();
    same(fields(), ['00:01:00:00', '00:01:30:00']);
    chips[1].click();
    same(fields(), ['00:02:00:00', '00:10:00:00']);
    await close();
  }],
  ['Tab stays in the window and passes by what is hidden', async () => {
    answer = { get: source() };
    await open({}, { ...JOB, id: 17 });
    press('Tab', 'Tab', { shiftKey: true });
    const last = document.activeElement;
    ok(last.textContent === t('pl.whole'), `the last stop is ${last.outerHTML}`); // «Στείλτε» is disabled
    press('Tab', 'Tab');
    ok(document.activeElement.classList.contains('pl-bigger'), 'Tab leaves the window');
    document.activeElement.click();
    ok($('.pl.pl-full') && $('.pl-bigger').getAttribute('aria-pressed') === 'true', 'it does not grow');
    await close();
  }],
  ['a hole in the source is told in Greek, as a warning (P25.9)', async () => {
    const said = (message) => eventText({ level: 'WARN', message });
    const hole = 'The source has a hole: no picture and no sound for';
    same(said(`${hole} 6.0 s at 0:24`), 'Προσοχή: η πηγή έχει κενό 6.0 δευτ. στο 0:24 (χωρίς εικόνα και ήχο)');
    same(said(`${hole} 12.3 s at 1:02:03 (and 2 more)`), 'Προσοχή: η πηγή έχει κενό 12.3 δευτ. στο 1:02:03 (χωρίς εικόνα και ήχο)');
    same(said(`${hole} ages`), null);
    same(eventClass({ level: 'WARN', message: `${hole} 6.0 s at 0:24` }), 'warn');
  }],
  ['a source without sound is told in Greek, as a warning (P26.3)', async () => {
    const silent = { level: 'WARN', message: 'The source has no sound: the file is delivered silent' };
    same(eventText(silent), 'Προσοχή: η πηγή δεν έχει ήχο· το αρχείο βγαίνει χωρίς ήχο');
    same(eventClass(silent), 'warn');
  }],
];

export async function run() {
  const failed = [];
  for (const [name, check] of checks) {
    try { await check(); } catch (e) {
      failed.push(`${name}: ${e.message}`);
      if (dialogOpen()) press('Escape', 'Escape');
    }
  }
  return failed;
}
