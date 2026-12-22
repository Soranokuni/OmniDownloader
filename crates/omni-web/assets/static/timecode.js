/* Times of a video in whole frames (plan P23.4). The on-air format has 25
 * frames a second, so a piece starts and ends on a multiple of 40 ms: the
 * page works in frames from the start and the server's rounding never moves
 * what the operator chose.
 *
 * Pure: no DOM, no requests, no words. player.js, worklist.js and desk.js use
 * it; tests/player_browser_tests.rs runs it in a browser.
 */

export const FPS = 25;
export const FRAME_MS = 1000 / FPS;
/** The shortest piece the server takes: one second. */
export const MIN_PIECE = FPS;

const clamp = (n, lo, hi) => Math.max(lo, Math.min(hi, n));
const two = (n) => String(n).padStart(2, '0');

export const toFrames = (ms) => Math.round(Number(ms) / FRAME_MS);
export const toMs = (frames) => frames * FRAME_MS;

/** The whole frames in `secs` seconds; 0 when the length is not known. */
export function lengthFrames(secs) {
  const ms = Math.round(Number(secs) * 1000);
  return Number.isFinite(ms) && ms > 0 ? Math.floor(ms / FRAME_MS) : 0;
}

/** `01:02:03:04`: hours, minutes, seconds, frames. */
export function timecode(frames) {
  const f = Math.max(0, Math.round(frames));
  const s = Math.floor(f / FPS);
  return [Math.floor(s / 3600), Math.floor(s / 60) % 60, s % 60, f % FPS].map(two).join(':');
}

/** `12:30`, or `1:12:40` from an hour up. */
export function shortTime(frames) {
  const s = Math.floor(Math.max(0, frames) / FPS);
  const rest = `${two(Math.floor(s / 60) % 60)}:${two(s % 60)}`;
  return s >= 3600 ? `${Math.floor(s / 3600)}:${rest}` : rest;
}

/** `12:30 – 15:45`. */
export const rangeText = (from, to) => `${shortTime(from)} – ${shortTime(to)}`;

/**
 * What a person typed, in frames: `1:02:03:04` (with frames), `1:02:03`,
 * `12:30` (minutes and seconds) or `750` (seconds). `null` for anything else.
 */
export function parseTime(text) {
  const parts = String(text ?? '').trim().split(':').map((p) => p.trim());
  if (parts.length > 4 || !parts.every((p) => /^\d{1,6}$/.test(p))) return null;
  const n = parts.map(Number);
  const frames = n.length === 4 ? n.pop() : 0;
  // Only the first number may pass 59 (`90:00` is an hour and a half).
  if (frames >= FPS || n.slice(1).some((x) => x > 59)) return null;
  return n.reduce((sum, x) => sum * 60 + x, 0) * FPS + frames;
}

/* A piece is { in, out } in frames, `out` not part of it. */

/** The start put at `f` by hand. An end it would pass moves out of the way, to the video's end. */
export function withIn(piece, f, end) {
  const start = clamp(f, 0, Math.max(0, end - MIN_PIECE));
  return { in: start, out: piece.out - start >= MIN_PIECE ? piece.out : end };
}

/** The end put at `f` by hand. A start it would pass goes back to the video's start. */
export function withOut(piece, f, end) {
  const stop = clamp(f, Math.min(MIN_PIECE, end), end);
  return { in: stop - piece.in >= MIN_PIECE ? piece.in : 0, out: stop };
}

/** A handle dragged to `f`: it stops one second before the other one. */
export function dragged(piece, which, f, end) {
  return which === 'in'
    ? { in: clamp(f, 0, Math.max(0, piece.out - MIN_PIECE)), out: piece.out }
    : { in: piece.in, out: clamp(f, Math.min(piece.in + MIN_PIECE, end), end) };
}

/** Whether a typed time can be the piece's `which` in a video of `end` frames
 *  (up to a second past the end is the end, as on the server). */
export function fits(which, f, end) {
  if (f === null) return false;
  return which === 'in' ? f <= end - MIN_PIECE : f >= MIN_PIECE && f <= end + FPS;
}

/** Why the piece cannot be sent: '' (it can), 'whole' (nothing chosen yet), 'short' or 'long'. */
export function refusal(piece, end, max) {
  if (piece.in <= 0 && piece.out >= end) return 'whole';
  if (piece.out - piece.in < MIN_PIECE) return 'short';
  return max > 0 && piece.out - piece.in > max ? 'long' : '';
}

/** The piece the window opens with: this page's own marks, else the earlier
 *  choice, else all of it. Marks past the end were for another video. */
export function firstPiece(remembered, clip, end) {
  const chosen = clip && clip.in_ms != null && clip.out_ms != null
    ? { in: toFrames(clip.in_ms), out: toFrames(clip.out_ms) }
    : null;
  const usable = (p) => !!p && p.in >= 0 && p.out <= end && p.out - p.in >= MIN_PIECE;
  return { ...([remembered, chosen].find(usable) || { in: 0, out: end }) };
}

/** The video turned out `end` frames long, not `before`: what stood at the end stays there. */
export function refitted(piece, before, end) {
  const out = piece.out >= before ? end : Math.min(piece.out, end);
  return { in: clamp(piece.in, 0, Math.max(0, out - MIN_PIECE)), out };
}
