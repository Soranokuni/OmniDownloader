/* The video window (plan P23.4): watch a job's source, and for a long video
 * choose the piece that goes to Dalet, or all of it.
 *
 *   openPlayer(job, { name, title, note, cut, after, refocus })
 *
 * One window with two faces. Watching: the picture, its controls, the row of
 * frames. Cutting (`cut`): the same, with two handles on the row, the two
 * times, the times the mail gave, and what to send. It lives on `body`, so a
 * list drawn again never touches a video that plays, and closing it lets go
 * of the file: the video's address is taken out and every timer and listener
 * ends with one signal.
 *
 * Times are whole frames (timecode.js). The server is asked every 1.5 s only
 * while it prepares something. What was marked and not sent is kept per job
 * until the page loads again.
 */

import { api, el, icon, render } from '/static/app.js?v=10';
import { t } from '/static/text.js?v=24';
import { toast } from '/static/toast.js?v=26';
import { panelDialog, dialogOpen } from '/static/dialog.js?v=26';
import {
  FPS, dragged, firstPiece, fits, lengthFrames, parseTime, rangeText, refitted, refusal, shortTime, timecode, toFrames, toMs, withIn, withOut,
} from '/static/timecode.js?v=1';

const POLL_MS = 1500;
/** How long the window waits for the first answer, so that it opens complete. */
const FIRST_MS = 250;
const SPEEDS = [1, 1.5, 2];
const MAX_HINTS = 3;
/** The strip the server makes: 24 frames of 160×90 side by side. */
const STRIP = { frames: 24, w: 160, h: 90 };
/** The codes of a preview that could not be made, with words of their own (`pl.error.<code>`). */
const ERRORS = ['UNREADABLE', 'NO_VIDEO', 'LOW_DISK', 'TIMEOUT'];

/** What each job's operator marked and did not send, with the length of the video it was marked on. */
const marks = new Map();
/** Those marks for a video `end` frames long; another video under the same job (its length differs) has none. */
const marked = (id, end) => { const m = marks.get(id); return m && Math.abs(m.of - end) <= FPS ? { in: m.in, out: m.out } : null; };
const sound = { volume: 1, muted: false };
let opening = false;

/** The words for a preview's error code. */
export const errorWords = (code) => t(`pl.error.${ERRORS.includes(code) ? code : 'FAILED'}`);

const wait = (ms) => new Promise((done) => { setTimeout(done, ms); });

/** Open the window for `job`; nothing while another dialog is open. */
export async function openPlayer(job, opts) {
  if (opening || dialogOpen()) return;
  opening = true;
  const asked = api(`/api/jobs/${job.id}/source`).catch((e) => ({ failure: e }));
  const first = await Promise.race([asked, wait(FIRST_MS)]);
  opening = false;
  if (opts.cut && first && first.clip && !first.clip.can_choose_piece) {
    toast(t('pl.decided'), 'warn');
    opts.after();
    return;
  }
  build(job, opts, first || null, asked);
}

function iconButton(name, label, run, cls = '') {
  return el('button', { class: `btn btn-icon ${cls}`.trim(), type: 'button', 'aria-label': label, title: label, onClick: run }, icon(name));
}

function relabel(button, name, label) {
  render(button, icon(name));
  button.setAttribute('aria-label', label);
  button.title = label;
}

function build(job, { name, title = '', note = null, cut = false, after = () => {}, refocus }, first, asked) {
  const ends = new AbortController();
  const on = (node, type, fn, more = {}) => node.addEventListener(type, fn, { signal: ends.signal, ...more });
  const url = `/api/jobs/${job.id}/source`;

  let src = first && !first.failure ? first : null;
  let end = lengthFrames(src ? src.duration_secs : job.source_secs) || lengthFrames(job.source_secs);
  let whole = src ? src.clip.whole_allowed : true;
  let piece = firstPiece(marked(job.id, end), src ? src.clip : { in_ms: job.clip_in_ms, out_ms: job.clip_out_ms }, end);
  let head = cut ? piece.in : 0;

  // ---- the picture -------------------------------------------------- //
  const video = el('video', { class: 'pl-video', playsinline: true, preload: 'auto', tabindex: '-1', 'aria-label': name });
  const words = el('p', { class: 'pl-words', role: 'status' });
  const stage = el('div', { class: 'pl-stage' }, video, words);
  const play = iconButton('play', t('pl.play'), () => togglePlay());
  const clockNow = el('span', {});
  const clockAll = el('span', { class: 'pl-all' });
  const mute = iconButton('volume', t('pl.mute'), () => { video.muted = !video.muted; });
  const volume = el('input', { class: 'pl-vol', type: 'range', min: '0', max: '1', step: '0.05', 'aria-label': t('pl.volume') });
  const speed = el('button', { class: 'btn btn-quiet pl-speed', type: 'button', title: t('pl.speed'), onClick: () => nextSpeed() });
  const full = iconButton('fullscreen', t('pl.fullscreen'), () => toggleScreen());
  const controls = el('div', { class: 'pl-ctl' },
    play, el('span', { class: 'pl-clock' }, clockNow, el('span', { class: 'pl-all' }, ' / '), clockAll),
    el('span', { class: 'grow' }), mute, volume, speed, full);
  const view = el('div', { class: 'pl-view' }, stage, controls);

  // ---- the row of frames --------------------------------------------- //
  const strip = el('canvas', { class: 'pl-strip', 'aria-hidden': 'true' });
  const slider = (cls, label) => el('div', { class: cls, role: 'slider', tabindex: '0', 'aria-label': label, 'aria-valuemin': '0' });
  const cursor = slider('pl-cursor', t('pl.position'));
  const grips = cut ? { in: slider('pl-grip in', t('pl.from')), out: slider('pl-grip out', t('pl.to')) } : null;
  const line = el('div', { class: 'pl-line' },
    strip,
    cut ? [el('div', { class: 'pl-dim before' }), el('div', { class: 'pl-dim after' }), el('div', { class: 'pl-frame' })] : null,
    cursor,
    grips ? [grips.in, grips.out] : null);

  // ---- the piece ------------------------------------------------------ //
  const field = (label) => el('input', {
    class: 'pl-time', type: 'text', autocomplete: 'off', spellcheck: 'false', maxlength: '14', 'aria-label': label, title: t('pl.time_help'),
  });
  const fields = cut ? { in: field(t('pl.from')), out: field(t('pl.to')) } : null;
  const here = (which) => el('button', {
    class: 'btn', type: 'button', title: t(`pl.here_${which}`), 'aria-label': t(`pl.here_${which}`), onClick: () => mark(which),
  }, t('pl.here'));
  const length = el('output', { class: 'pl-length' });
  const playPiece = cut ? el('button', { class: 'btn btn-quiet', type: 'button', onClick: () => playIt() }, icon('play'), t('pl.play_piece')) : null;
  const hints = el('div', { class: 'pl-hints', hidden: true });
  const row = cut ? el('div', { class: 'pl-piece' },
    el('div', { class: 'pl-set' }, el('span', { class: 'pl-label' }, t('pl.from')), fields.in, here('in')),
    el('div', { class: 'pl-set' }, el('span', { class: 'pl-label' }, t('pl.to')), fields.out, here('out')),
    el('div', { class: 'pl-set' }, el('span', { class: 'pl-label' }, t('pl.piece')), length),
    playPiece) : null;

  // ---- what to do with it ---------------------------------------------- //
  const say = el('p', { class: 'pl-say', role: 'alert' });
  const why = el('span', { class: 'visually-hidden', id: `pl-why-${job.id}` });
  const all = cut ? el('button', { class: 'btn', type: 'button', onClick: () => send({ whole: true }) }, t('pl.whole')) : null;
  const go = cut ? el('button', {
    class: 'btn btn-primary pl-go', type: 'button', 'aria-describedby': why.id,
    onClick: () => send({ in_ms: toMs(piece.in), out_ms: toMs(piece.out) }),
  }) : null;
  const actions = cut ? el('div', { class: 'pl-acts' }, say, why,
    el('button', { class: 'btn btn-quiet', type: 'button', onClick: () => close(false) }, t('dialog.cancel')), all, go) : null;

  const about = el('span', { class: 'pl-about' });
  const bigger = iconButton('expand', t('pl.bigger'), () => {
    const big = box.classList.toggle('pl-full');
    bigger.setAttribute('aria-pressed', String(big));
    relabel(bigger, big ? 'shrink' : 'expand', t(big ? 'pl.smaller' : 'pl.bigger'));
  }, 'pl-bigger');
  bigger.setAttribute('aria-pressed', 'false');
  const content = [
    el('div', { class: 'pl-top' },
      el('div', { class: 'pl-title' },
        el('h2', { class: 'pl-name', title: name }, name),
        el('p', { class: 'pl-sub' }, title ? el('span', { class: 'pl-link-title', title }, title) : null, about, note)),
      bigger, iconButton('x', t('page.close'), () => close(false))),
    view, line, row, cut ? el('div', { class: 'pl-foot' }, hints, actions) : null,
    el('p', { class: 'pl-legend', 'aria-hidden': 'true' }, t(cut ? 'pl.legend_cut' : 'pl.legend')),
  ];

  const window_ = panelDialog({
    label: t(cut ? 'pl.window_cut' : 'pl.window', { name }),
    content,
    className: `pl${cut ? ' pl-cut' : ''}`,
    onKey: key,
    mayLeave: () => !cut || !unsent(),
    refocus,
    onClose: ended,
  });
  if (!window_) return;
  const { box, close } = window_;
  // Known from the start to have no picture: a low window instead of a black field.
  if (src && src.state === 'absent') box.classList.add('pl-blind');

  // ---- drawing ---------------------------------------------------------- //
  let problem = '';
  let sending = false;
  const wrong = { in: false, out: false };
  // A time that is being typed is the operator's until they leave the field: no answer writes over it.
  const typing = { in: false, out: false };
  const share = (f) => `${end > 0 ? (100 * f) / end : 0}%`;
  const show = cut ? timecode : shortTime;
  const unsent = () => refusal(piece, end, limit()) !== 'whole' || wrong.in || wrong.out || typing.in || typing.out;
  function limit() { return src ? toFrames(src.clip.max_len_ms) : 0; }

  function setSlider(node, f, low, high) {
    node.setAttribute('aria-valuemin', String(low));
    node.setAttribute('aria-valuemax', String(high));
    node.setAttribute('aria-valuenow', String(f));
    node.setAttribute('aria-valuetext', timecode(f));
  }

  function paintHead() {
    line.style.setProperty('--pl-head', share(head));
    clockNow.textContent = show(head);
    setSlider(cursor, head, 0, end);
  }

  function paint() {
    clockAll.textContent = show(end);
    about.textContent = end > 0 ? shortTime(end) : '';
    paintHead();
    if (!cut) return;
    line.style.setProperty('--pl-in', share(piece.in));
    line.style.setProperty('--pl-out', share(piece.out));
    setSlider(grips.in, piece.in, 0, piece.out - FPS);
    setSlider(grips.out, piece.out, piece.in + FPS, end);
    for (const which of ['in', 'out']) {
      if (!wrong[which] && !typing[which]) fields[which].value = timecode(piece[which]);
      fields[which].setAttribute('aria-invalid', String(wrong[which]));
    }
    length.textContent = shortTime(piece.out - piece.in);
    const no = wrong.in || wrong.out ? 'time' : refusal(piece, end, limit());
    const reason = no ? t(`pl.no.${no}`) : '';
    go.disabled = Boolean(no) || sending;
    go.textContent = no === 'whole' ? t('pl.send') : t('pl.send_length', { length: shortTime(piece.out - piece.in) });
    go.title = reason;
    why.textContent = reason;
    all.hidden = !whole;
    all.disabled = sending;
    // One line, in one place: what went wrong, what must be put right, or what the video allows.
    const bad = problem || (no && no !== 'whole' ? reason : '');
    const text = bad || (whole ? '' : t('pl.piece_only'));
    if (say.textContent !== text) say.textContent = text;
    say.classList.toggle('bad', Boolean(bad));
  }

  function setPiece(next, seekTo = null) {
    piece = next;
    problem = '';
    wrong.in = false;
    wrong.out = false;
    if (refusal(piece, end, 0) === 'whole') marks.delete(job.id); else marks.set(job.id, { ...piece, of: end });
    paint();
    if (seekTo !== null) seek(seekTo);
  }

  function resized() {
    const { width, height } = strip.getBoundingClientRect();
    const dpr = window.devicePixelRatio || 1;
    strip.width = Math.round(width * dpr);
    strip.height = Math.round(height * dpr);
    if (!strip.width || !picture || !picture.naturalWidth) return;
    // As many whole pictures as fit, each the frame of its own place in the video.
    const tiles = Math.max(1, Math.min(STRIP.frames, Math.round(width / (height * (STRIP.w / STRIP.h)))));
    const w = strip.width / tiles;
    const scale = Math.max(w / STRIP.w, strip.height / STRIP.h);
    const [sw, sh] = [w / scale, strip.height / scale];
    const ctx = strip.getContext('2d');
    for (let i = 0; i < tiles; i += 1) {
      const frame = Math.floor(((i + 0.5) / tiles) * STRIP.frames);
      ctx.drawImage(picture, frame * STRIP.w + (STRIP.w - sw) / 2, (STRIP.h - sh) / 2, sw, sh, i * w, 0, w, strip.height);
    }
    strip.classList.add('on');
  }

  // ---- playing ---------------------------------------------------------- //
  let wanted = null;
  let stopAt = null;
  let ticking = 0;
  const ready = () => video.readyState >= 1;

  /** Go to frame `f`. One seek runs at a time; when it ends, only the newest one asked follows. */
  function seek(f) {
    stopAt = null;
    head = Math.max(0, Math.min(end, f));
    wanted = head;
    paintHead();
    pump();
  }
  function pump() {
    if (wanted === null || !ready() || video.seeking) return;
    // The middle of the frame: never the one before it by a rounding.
    video.currentTime = (Math.min(wanted, Math.max(0, end - 1)) + 0.5) / FPS;
    wanted = null;
  }
  function follow() {
    if (wanted !== null || video.seeking) return;
    head = Math.min(end, Math.floor(video.currentTime * FPS));
    if (stopAt !== null && head >= stopAt) {
      seek(stopAt); // the clock runs a little past it; also ends `stopAt`
      video.pause();
      return;
    }
    paintHead();
  }
  function tick() {
    follow();
    ticking = video.paused ? 0 : requestAnimationFrame(tick);
  }
  function togglePlay() {
    if (!ready()) return;
    if (video.paused) video.play().catch(() => {}); else video.pause();
  }
  function playIt() {
    if (!ready()) return;
    seek(piece.in);
    stopAt = piece.out;
    video.play().catch(() => {});
  }
  function nextSpeed() {
    video.playbackRate = SPEEDS[(SPEEDS.indexOf(video.playbackRate) + 1) % SPEEDS.length];
  }
  function toggleScreen() {
    const done = document.fullscreenElement ? document.exitFullscreen() : view.requestFullscreen();
    if (done) done.catch(() => {});
  }
  function mark(which) {
    setPiece(which === 'in' ? withIn(piece, head, end) : withOut(piece, head, end));
  }

  on(video, 'seeked', pump);
  on(video, 'timeupdate', follow); // the clock of a tab in the background
  on(video, 'play', () => { relabel(play, 'pause', t('pl.pause')); if (!ticking) tick(); });
  on(video, 'pause', () => { stopAt = null; relabel(play, 'play', t('pl.play')); });
  on(video, 'ratechange', () => { speed.textContent = `${String(video.playbackRate).replace('.', t('pl.decimal'))}×`; });
  on(video, 'volumechange', () => {
    Object.assign(sound, { volume: video.volume, muted: video.muted });
    const quiet = video.muted || video.volume === 0;
    relabel(mute, quiet ? 'volume-off' : 'volume', t(quiet ? 'pl.unmute' : 'pl.mute'));
    volume.value = String(video.muted ? 0 : video.volume);
  });
  on(volume, 'input', () => { video.volume = Number(volume.value); video.muted = video.volume === 0; });
  on(stage, 'click', togglePlay);
  on(document, 'fullscreenchange', () => {
    const big = document.fullscreenElement === view;
    relabel(full, big ? 'shrink' : 'fullscreen', t(big ? 'pl.leave_fullscreen' : 'pl.fullscreen'));
  });

  // ---- the hand ----------------------------------------------------------- //
  const frameAt = (x) => {
    const { left, width } = line.getBoundingClientRect();
    return width ? Math.round(((x - left) / width) * end) : 0;
  };
  /** `move(x)` for as long as the pointer that pressed `node` stays down. */
  function drag(node, start) {
    let move = null;
    on(node, 'pointerdown', (ev) => {
      if (ev.button !== 0 || end <= 0) return;
      ev.preventDefault();
      ev.stopPropagation();
      node.setPointerCapture(ev.pointerId);
      move = start(ev.clientX);
      line.classList.add('dragging');
    });
    on(node, 'pointermove', (ev) => { if (move) move(ev.clientX); });
    for (const type of ['pointerup', 'pointercancel', 'lostpointercapture']) {
      on(node, type, () => { move = null; line.classList.remove('dragging'); });
    }
  }
  drag(line, (x) => {
    const move = (to) => seek(frameAt(to));
    move(x);
    cursor.focus({ preventScroll: true });
    return move;
  });
  if (cut) {
    for (const which of ['in', 'out']) {
      drag(grips[which], (x) => {
        video.pause();
        grips[which].focus({ preventScroll: true });
        // From where it was gripped: a press alone moves nothing.
        const off = piece[which] - frameAt(x);
        return (to) => {
          const next = dragged(piece, which, frameAt(to) + off, end);
          if (next[which] !== piece[which]) setPiece(next, next[which]);
        };
      });
      on(fields[which], 'focus', () => fields[which].select());
      on(fields[which], 'input', () => { typing[which] = true; });
      on(fields[which], 'change', () => typed(which));
      on(fields[which], 'blur', () => { if (typing[which]) typed(which); });
    }
  }

  /** What was typed becomes the mark; a time that cannot be leaves the old one and says so. */
  function typed(which) {
    typing[which] = false;
    const f = parseTime(fields[which].value);
    problem = '';
    if (f !== null && f === piece[which]) {
      wrong[which] = false;
      paint();
    } else if (fits(which, f, end)) {
      const other = which === 'in' ? 'out' : 'in';
      const kept = wrong[other];
      setPiece(which === 'in' ? withIn(piece, f, end) : withOut(piece, f, end));
      wrong[other] = kept;
      paint();
      seek(piece[which]);
    } else {
      wrong[which] = true;
      paint();
    }
  }

  // ---- the keyboard --------------------------------------------------------- //
  function key(ev) {
    if (ev.ctrlKey || ev.metaKey || ev.altKey) return;
    const target = ev.target;
    if (cut && ev.key === 'Enter' && (target === fields.in || target === fields.out)) {
      ev.preventDefault();
      typed(target === fields.in ? 'in' : 'out');
      return;
    }
    if (target instanceof HTMLInputElement) return;
    if (ev.code === 'Space' && !(target instanceof HTMLButtonElement)) {
      ev.preventDefault();
      if (!ev.repeat) togglePlay();
      return;
    }
    if (cut && (ev.code === 'KeyI' || ev.code === 'KeyO')) {
      ev.preventDefault();
      if (!ev.repeat) mark(ev.code === 'KeyI' ? 'in' : 'out');
      return;
    }
    const step = { ArrowLeft: -1, ArrowDown: -1, ArrowRight: 1, ArrowUp: 1, PageDown: -10 * FPS, PageUp: 10 * FPS }[ev.code];
    const by = step && Math.abs(step) === 1 && ev.shiftKey ? step * FPS : step;
    const edge = { Home: 0, End: end }[ev.code];
    if (!by && edge === undefined) return;
    const sliders = [cursor, ...(cut ? [grips.in, grips.out] : [])];
    // Only ←/→ work from anywhere; the rest belong to a slider that has the focus.
    if (!sliders.includes(target) && ev.code !== 'ArrowLeft' && ev.code !== 'ArrowRight') return;
    ev.preventDefault();
    video.pause();
    const which = cut && target === grips.in ? 'in' : cut && target === grips.out ? 'out' : null;
    if (!which) {
      seek(edge ?? head + by);
      return;
    }
    const next = dragged(piece, which, edge ?? piece[which] + by, end);
    setPiece(next, next[which]);
  }
  // After a click the keys go to the video again; a button reached with Tab keeps its own Space.
  on(box, 'click', (ev) => { if (ev.detail > 0 && ev.target.closest('button')) box.focus({ preventScroll: true }); });
  on(volume, 'pointerup', () => box.focus({ preventScroll: true }));

  // ---- the server's side ------------------------------------------------------ //
  let timer = 0;
  let asks = 0;
  let prepared = false;
  let proxied = false;
  let playing = null;
  let picture = null;
  let hinted = '';

  function tell(text) {
    if (words.textContent !== text) words.textContent = text;
    words.hidden = !text;
    const live = !text;
    video.classList.toggle('on', live);
    for (const b of [play, mute, volume, speed, full, playPiece]) if (b) b.disabled = !live;
  }

  function byHand(text) {
    return cut ? `${text} ${t('pl.by_hand')}` : text;
  }

  function paintHints(list) {
    const said = JSON.stringify(list);
    if (!cut || said === hinted) return;
    hinted = said;
    const chips = list
      .map((h) => ({ text: h.text, in: toFrames(h.in_ms), out: h.out_ms == null ? null : Math.min(end, toFrames(h.out_ms)) }))
      .filter((h) => fits('in', h.in, end) && (h.out === null || h.out - h.in >= FPS))
      .slice(0, MAX_HINTS)
      .map((h) => el('button', {
        class: 'btn pl-hint', type: 'button', title: h.text || null,
        onClick: () => setPiece(h.out === null ? withIn(piece, h.in, end) : { in: h.in, out: h.out }, h.in),
      }, h.out === null ? t('pl.hint_from', { time: shortTime(h.in) }) : rangeText(h.in, h.out)));
    hints.hidden = !chips.length;
    render(hints, el('span', { class: 'pl-label' }, t('pl.hints')), ...chips);
  }

  function loadVideo(kind) {
    if (playing === kind) return;
    playing = kind;
    video.src = `${url}/video?p=${kind}`;
  }

  function loadStrip() {
    if (picture) return;
    picture = new Image();
    on(picture, 'load', resized);
    picture.src = `${url}/strip`;
  }

  /** The browser cannot show what it got: one copy it can show is asked for, once. */
  async function unplayable() {
    if (!playing || !src) return;
    if (playing === 'proxy' || proxied) {
      tell(byHand(errorWords('FAILED')));
      return;
    }
    proxied = true;
    playing = null;
    video.removeAttribute('src');
    video.load();
    tell(t('pl.making'));
    await ask('POST', { proxy: true });
  }

  function applied(s) {
    const late = !src && !marks.has(job.id) && !typing.in && !typing.out;
    src = s;
    whole = s.clip.whole_allowed;
    const now = lengthFrames(s.duration_secs) || end;
    if (late) {
      // The window opened before the server's word: its choice counts, not the one the card had.
      piece = firstPiece(null, s.clip, now);
      end = now;
      head = cut ? piece.in : Math.min(head, end);
    } else if (now !== end) {
      piece = refitted(piece, end, now);
      end = now;
      head = Math.min(head, end);
    }
    paintHints(s.hints || []);
    const stale = proxied && s.state === 'ready' && s.play !== 'proxy';
    if (s.state === 'ready' && s.play && !stale) {
      tell('');
      loadVideo(s.play);
    } else if (s.state === 'making' || (s.busy && s.state !== 'absent')) {
      tell(s.percent > 0 ? t('pl.making_percent', { n: Math.round(s.percent) }) : t('pl.making'));
    } else if (s.state === 'absent') {
      tell(cut ? t('pl.absent_cut') : t('pl.absent'));
    } else if (prepared) {
      tell(byHand(errorWords(s.error)));
    } else {
      tell(t('pl.making'));
    }
    if (s.strip) loadStrip();
    paint();
    const missing = s.state === 'idle' || s.state === 'failed' || (s.state === 'ready' && !s.strip);
    if (!prepared && !s.busy && missing) {
      ask('POST', {});
    } else if (s.busy) {
      later();
    }
  }

  function later() {
    clearTimeout(timer);
    timer = setTimeout(() => ask('GET'), POLL_MS);
  }

  /** One question at a time: an answer to an older one is thrown away. */
  async function ask(method, body) {
    clearTimeout(timer);
    asks += 1;
    const mine = asks;
    if (method === 'POST') prepared = true;
    try {
      const s = await api(method === 'POST' ? `${url}/prepare` : url, method === 'POST' ? { method, body } : {});
      if (!ends.signal.aborted && mine === asks) applied(s);
    } catch (e) {
      if (ends.signal.aborted || mine !== asks) return;
      if (playing === null) tell(byHand(e.message));
      if (method === 'GET') later();
    }
  }

  on(video, 'error', unplayable);
  on(video, 'loadedmetadata', () => {
    if (!video.videoWidth) { unplayable(); return; }
    if (!end) { end = lengthFrames(video.duration); piece = { in: 0, out: end }; paint(); }
    if (head > 0) seek(head); else wanted = null;
  });

  // ---- sending ------------------------------------------------------------- //
  async function send(body) {
    if (sending) return;
    sending = true;
    problem = '';
    paint();
    try {
      await api(`/api/jobs/${job.id}/clip`, { method: 'POST', body });
      marks.delete(job.id);
      close(true);
      toast(t(body.whole ? 'pl.sent_whole' : 'pl.sent'), 'ok');
      after();
    } catch (e) {
      if (e.code === 'NOT_WAITING_FOR_CLIP' || e.code === 'DUPLICATE_LINK') {
        close(false);
        if (e.code === 'DUPLICATE_LINK') toast(e.message, 'bad'); else toast(t('pl.decided'), 'warn');
        after();
      } else {
        problem = e.message;
      }
    } finally {
      sending = false;
      paint();
    }
  }

  // ---- the end -------------------------------------------------------------- //
  const sizes = new ResizeObserver(resized);
  function ended() {
    ends.abort();
    clearTimeout(timer);
    cancelAnimationFrame(ticking);
    sizes.disconnect();
    if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
    // Without this the browser keeps the connection, and the server the file, until it feels like it.
    video.pause();
    video.removeAttribute('src');
    video.load();
  }

  video.volume = sound.volume;
  video.muted = sound.muted;
  volume.value = String(sound.muted ? 0 : sound.volume);
  speed.textContent = '1×';
  sizes.observe(strip);
  tell(t('pl.making'));
  paint();
  if (first && first.failure) {
    tell(byHand(first.failure.message));
    later();
  } else if (first) {
    applied(first);
  } else {
    asks += 1;
    const mine = asks;
    asked.then((s) => {
      if (ends.signal.aborted || mine !== asks) return;
      if (s.failure) { tell(byHand(s.failure.message)); later(); } else applied(s);
    });
  }
}
