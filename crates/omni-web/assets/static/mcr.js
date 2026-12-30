/* MCR panel behaviour (plan P2.3, P2.5, P7.1).
 *
 * Every value rendered here -- slug, url, error_message, journalist -- can
 * originate in an email sent to the ingest address. Nothing in this file
 * builds HTML from a string; `el()` creates nodes and text goes through
 * `textContent`, so a job whose URL is `"><img src=x onerror=...>` renders as
 * that exact text in the operator's browser and nothing else happens.
 *
 * The desk is written for operators who are not technical and for people on
 * their first shift, in Greek: every list says what it holds, every button
 * says what it does, and anything that cannot be undone asks first, in plain
 * words.
 */

import {
  api, el, render, fmtTime, fmtDuration, logout, safeHref, icon,
} from '/static/app.js?v=11';
import { toast } from '/static/toast.js?v=30';
import { clearNews } from '/static/toast.js?v=30';
import {
  stageLine, waitLine, stepTimeNode, limitNote, fileName, deliveredName, pager,
  retryJob as deskRetry, overrideJob as deskOverride,
  applyJobEvent, finishJob as deskFinish, queueOffer as deskQueueOffer,
  canRename, renameForm, renameOpen, timelineNode, autoDeliveredNode, lateReason, arrivedAgo, slugPreview,
  sameVideoNode, keepFocus, focusAddress, restoreFocus, closeMenu, menuOpenIn, reapMenu, showOlder, jobActions,
  pieceNote, linkTitleNode, setIngestCopy, copySig, copyNote, offerUrl, setToday,
} from '/static/desk.js?v=47';
import { deferAction, visible, withReceipts } from '/static/undo.js?v=31';
import { infoDialog } from '/static/dialog.js?v=30';
import { STATUS, statusBadge, rowState, rowClass } from '/static/status.js?v=30';
import { inGroupOrder, groupOf, groupLabel, primaryOf, whyText } from '/static/worklist.js?v=29';
import { initInbox, loadInbox, openMail } from '/static/inbox.js?v=56';
import {
  initNotify, watchStatus, serviceDown, serviceBack, CHECK_INFO, healthSummary, healthProblems,
  checkTexts, siteSentence, WHO, forMcr, stopsVideos, forgetOwn,
} from '/static/notify.js?v=42';
import { syncApproval, approvalIds, focusApproval } from '/static/approval.js?v=42';
import { t, tn, applyText } from '/static/text.js?v=28';
import { initKeys, navCard, showShortcuts } from '/static/keys.js?v=28';

// The page's fixed words (header, tabs, the broadcast specification) come
// from the same dictionary as everything else (P12.7).
applyText();

let journalists = [];

/** A job's link as a person reads it: without our own `#omni-item=K` (P18.29b). */
const shownUrl = (url) => String(url ?? '').replace(/#omni-item=\d{1,2}$/, '');

/* ------------------------------------------------------------------ *
 * Tabs
 * ------------------------------------------------------------------ */

// Only the desk's work (P12.10): adding a link is a side panel, the
// journalists are edited on the administration page.
const TABS = ['email', 'queue', 'review', 'completed'];

/* The Email tab is where the desk opens (plan P7.10); `/mcr#review` and the
 * like open another one, so a bookmark or a second screen can keep its own.
 * An old `#journalists` or `#manual` bookmark opens the Email tab. */
function tabFromHash() {
  const name = location.hash.replace('#', '');
  return TABS.includes(name) ? name : 'email';
}

let currentTab = tabFromHash();

function switchTab(name) {
  // A row's menu (P19.4) does not stay open in a tab put out of view, by click or by keyboard.
  closeMenu(false);
  currentTab = name;
  for (const tab of TABS) {
    const button = document.querySelector(`.tab[data-tab="${tab}"]`);
    const section = document.getElementById(`tab-${tab}`);
    if (button) {
      button.setAttribute('aria-selected', String(tab === name));
      button.tabIndex = tab === name ? 0 : -1;
    }
    if (section) section.hidden = tab !== name;
  }
  // A held video keeps playing behind a hidden tab otherwise: on its approval card, and in the opened mail (P28.3).
  for (const [tab, place] of [['review', '#approval-section'], ['email', '#inbox-list']]) {
    if (name === tab) continue;
    for (const m of document.querySelectorAll(`${place} video, ${place} audio`)) m.pause();
  }
  if (location.hash !== `#${name}`) history.replaceState(null, '', `#${name}`);
  refresh();
}

// The keyboard (P12.8): J/K walk the list of the open tab, `/` goes to its search.
const NAV_LIST = { email: 'inbox-list', review: 'tab-review', queue: 'queue-cards' };
const SEARCH = { email: 'inbox-search', review: 'review-search', completed: 'completed-search' };
initKeys({
  listOf: () => document.getElementById(NAV_LIST[currentTab] || ''),
  searchFieldOf: () => document.getElementById(SEARCH[currentTab] || ''),
});

for (const button of document.querySelectorAll('.tab[data-tab]')) {
  button.addEventListener('click', () => switchTab(button.dataset.tab));
  // Arrow keys, Home and End move to a tab and open it (WAI-ARIA tabs pattern).
  button.addEventListener('keydown', (ev) => {
    const at = TABS.indexOf(button.dataset.tab);
    let to = -1;
    if (ev.key === 'ArrowRight') to = (at + 1) % TABS.length;
    else if (ev.key === 'ArrowLeft') to = (at - 1 + TABS.length) % TABS.length;
    else if (ev.key === 'Home') to = 0;
    else if (ev.key === 'End') to = TABS.length - 1;
    if (to < 0) return;
    ev.preventDefault();
    switchTab(TABS[to]);
    document.getElementById(`tabbtn-${TABS[to]}`)?.focus();
  });
}

/* The tab strip sticks under the header (P19.11). Their heights are measured
 * here, at the start and whenever either changes size (a wrapped header or
 * strip, a resized window): `--header-h` is where the strip sticks,
 * `--sticky-top` (header + strip) where a focused card or the opened mail's
 * rail stops (P19.9). A strip that is stuck gets a faint shadow under it. */
const topbar = document.querySelector('.topbar');
const tabStrip = document.querySelector('.tabs');
let stickyNow = '';
function measureSticky() {
  const header = Math.ceil(topbar ? topbar.getBoundingClientRect().height : 61);
  const strip = Math.ceil(tabStrip ? tabStrip.getBoundingClientRect().height : 0);
  const now = `${header}/${strip}`;
  if (now === stickyNow) return;
  stickyNow = now;
  document.documentElement.style.setProperty('--header-h', `${header}px`);
  document.documentElement.style.setProperty('--sticky-top', `${header + strip}px`);
}
function markStuck() {
  if (!tabStrip || !topbar) return;
  const stuck = window.scrollY > 0 && tabStrip.getBoundingClientRect().top <= topbar.getBoundingClientRect().bottom + 1;
  if (tabStrip.classList.contains('stuck') !== stuck) tabStrip.classList.toggle('stuck', stuck);
}
measureSticky();
if (typeof ResizeObserver === 'function') {
  const watch = new ResizeObserver(() => { measureSticky(); markStuck(); });
  for (const node of [topbar, tabStrip, ...['offline-banner', 'health-banner', 'selfheal-lines', 'late-strip'].map((id) => document.getElementById(id))]) {
    if (node) watch.observe(node);
  }
}
window.addEventListener('resize', measureSticky);
window.addEventListener('scroll', markStuck, { passive: true });

// The Email tab's «Για έγκριση» chip: open the review tab at that card.
window.addEventListener('desk:approval', (ev) => {
  switchTab('review');
  focusApproval(ev.detail.id);
});

// A link or back/forward that changes only the hash. switchTab's replaceState
// does not fire this, so there is no loop.
window.addEventListener('hashchange', () => {
  const name = tabFromHash();
  if (name !== currentTab) switchTab(name);
});

/* ------------------------------------------------------------------ *
 * Status bar
 * ------------------------------------------------------------------ */

/** Health state -> dot colour. */
const DOT = { ok: 'ok', degraded: 'warn', down: 'bad' };

// One status request at a time (P7.14): the 5 s tick and an SSE event can
// overlap, and a slow answer landing after a newer one made the review count
// go 15 -> 14 -> 15 and sound the alert twice.
let statusBusy = false;
let statusAgain = false;
async function loadStatus() {
  if (statusBusy) { statusAgain = true; return; }
  statusBusy = true;
  try {
    do {
      statusAgain = false;
      await loadStatusOnce();
    } while (statusAgain);
  } finally {
    statusBusy = false;
  }
}

// The server refused a press made in the other ingest mode (P27.1): the desk learns the mode at once.
window.addEventListener('desk:ingest-mode', loadStatus);

// Consecutive status loads that failed because the service is not answering
// (no connection, or a 5xx). Two in a row (~10 s) raise the banner.
const OUTAGE_AFTER = 2;
let outageFails = 0;
let outageSince = null;
let outageShown = false;

function pad2(n) { return String(n).padStart(2, '0'); }

function showOutage() {
  const at = `${pad2(outageSince.getHours())}:${pad2(outageSince.getMinutes())}`;
  // Shown before it is filled: a live region that is display:none while its
  // text arrives may not be announced by a screen reader.
  const banner = document.getElementById('offline-banner');
  banner.hidden = false;
  render(banner, el('div', { class: 'card attention' },
    el('strong', {}, t('service.down')),
    t('outage.since', { at }),
    el('div', { class: 'banner-line' }, t('outage.text')),
  ));
}

function noteStatusFailure(e) {
  if (e.code !== 'NETWORK' && !(e.status >= 500)) return;
  outageFails += 1;
  if (outageFails === 1) outageSince = new Date();
  if (outageFails >= OUTAGE_AFTER && !outageShown) {
    outageShown = true;
    showOutage();
    serviceDown();
  }
}

function noteStatusSuccess() {
  outageFails = 0;
  outageSince = null;
  if (!outageShown) return;
  outageShown = false;
  document.getElementById('offline-banner').hidden = true;
  toast(t('outage.back'), 'ok');
  serviceBack();
  refresh();
}

// A service that accepts the connection but never answers (frozen) would
// keep this request, and the single-flight lock, pending forever: the banner
// would never rise. Past the deadline it counts as not answering.
const STATUS_DEADLINE_MS = 15000;
function statusWithDeadline() {
  let timer;
  const late = new Promise((_, reject) => {
    timer = setTimeout(() => reject(Object.assign(new Error(t('service.down')), { code: 'NETWORK' })), STATUS_DEADLINE_MS);
  });
  return Promise.race([api('/api/system/status'), late]).finally(() => clearTimeout(timer));
}

async function loadStatusOnce() {
  let data;
  try {
    data = await statusWithDeadline();
  } catch (e) {
    noteStatusFailure(e);
    if (outageShown) paintHealth(null);
    return;
  }
  noteStatusSuccess();
  // «Ingest στο Dalet» switched on or off (P27.1): the open list is drawn with the other buttons.
  if (setIngestCopy(data.ingest_copy === true)) refresh();

  paintHealth(data);
  // A problem for MCR also gets «Προσοχή» above the tabs, so it is not one
  // click away while it stops videos (P19.11: one line each).
  paintAttention(data);
  renderSelfheal(data.selfheal);
  setToday(data.queue);
  watchStatus(data);
}

/* ------------------------------------------------------------------ *
 * «Προσοχή» (P19.11): one line per problem for MCR (notify.js `forMcr`:
 * MCR's own, any that stops videos, a check the desk does not know); an
 * administrator's problem is only in the pill's panel. Each line: a dot and
 * a mark, the check's name, what happened, who acts, and «Τι κάνετε ▸» for
 * the two lines under it, all from `healthTextNodes` (one source with the
 * panel). MCR may fold the whole of it to one thin line; the fold is
 * remembered in this browser by the signature of the listed problems (their
 * names and states, sorted: never a text or a time, so a poll does not
 * change it), and it opens again by itself when a problem is new or worse.
 * A problem that stops videos is never folded: it shows in full under the
 * red headline, whatever was remembered.
 * ------------------------------------------------------------------ */

const ATTN_KEY = 'omni.mcr.attention.fold';
/** The fold when storage is blocked: this page's memory only. */
let attnMemory = null;
/** The lines whose «Τι κάνετε» MCR opened: open across the redraws. */
const attnTodoOpen = new Set();
/** The last status payload drawn, for a fold clicked between two polls. */
let attnData = null;

/** The listed problems as `name:state`, sorted by name: the same list gives the same text on every
 *  poll. The sites check adds each failing site as `site/<domain>:<state>` (the payload's `sites`:
 *  names and states only, never a count or a time), so a site that breaks besides another is new. */
function attnSignature(listed, sites) {
  const parts = listed.map(([name, c]) => `${name}:${c.state}`);
  if (listed.some(([name]) => name === 'sites') && Array.isArray(sites)) {
    for (const site of sites) {
      if (site && site.domain) parts.push(`site/${site.domain}:${site.state === 'broken' ? 'down' : 'degraded'}`);
    }
  }
  return [...new Set(parts)].sort().join(',');
}

const attnSeverity = (state) => (state === 'down' ? 2 : 1);

/**
 * Pure: whether the fold remembered as `saved` still covers the problems of `sig` (both from
 * `attnSignature`): every problem now was there when MCR folded, and none is worse. A new
 * problem or a worse state opens «Προσοχή» again; one that went away or got better does not.
 */
function foldCovers(saved, sig) {
  if (typeof saved !== 'string' || !saved || !sig) return false;
  const was = new Map(saved.split(',').map((p) => {
    const at = p.lastIndexOf(':');
    return [p.slice(0, at), p.slice(at + 1)];
  }));
  return sig.split(',').every((p) => {
    const at = p.lastIndexOf(':');
    const name = p.slice(0, at);
    return was.has(name) && attnSeverity(p.slice(at + 1)) <= attnSeverity(was.get(name));
  });
}

function readFold() {
  try {
    return localStorage.getItem(ATTN_KEY);
  } catch {
    return attnMemory; // storage blocked
  }
}

function writeFold(sig) {
  attnMemory = sig;
  try {
    if (sig === null) localStorage.removeItem(ATTN_KEY);
    else localStorage.setItem(ATTN_KEY, sig);
  } catch { /* ignore: the page's memory keeps it */ }
}

/** One problem's line: its words from `healthTextNodes`, «Τι κάνετε ▸» for the two under it. */
function attnLine(name, c, data) {
  const [nameNode, happened, means, todo] = healthTextNodes(name, c, data);
  // The who-badge is the line's (the same node, moved out of «Τι κάνετε: …»).
  const who = todo.querySelector('.badge.who');
  const stop = stopsVideos(name, c);
  const open = stop || attnTodoOpen.has(name);
  const more = el('div', { class: 'attn-more', id: `attn-more-${name}`, hidden: !open }, means, todo);
  let toggle = null;
  if (!stop) {
    const chev = el('span', { class: 'attn-chev', 'aria-hidden': 'true' }, open ? '▾' : '▸');
    toggle = el('button', {
      class: 'btn attn-todo', type: 'button', 'aria-expanded': String(open), 'aria-controls': more.id,
      'data-act': `attn-todo-${name}`,
      onClick: (ev) => {
        const show = more.hidden;
        more.hidden = !show;
        ev.currentTarget.setAttribute('aria-expanded', String(show));
        chev.textContent = show ? '▾' : '▸';
        if (show) attnTodoOpen.add(name); else attnTodoOpen.delete(name);
      },
    }, t('health.attn.todo'), chev);
  }
  const down = c.state === 'down';
  return el('li', { class: `attn-line ${down ? 'bad' : 'warn'}`, 'data-key': `attn-${name}` },
    el('div', { class: 'attn-row' },
      el('span', { class: `dot ${down ? 'bad' : 'warn'}`, 'aria-hidden': 'true' }),
      el('span', { class: 'attn-mark', 'aria-hidden': 'true' }, down ? '✕' : '!'),
      el('span', { class: 'visually-hidden' }, stateWord(c.state)),
      el('div', { class: 'attn-text' }, nameNode, happened, who),
      toggle),
    more);
}

/** «Προσοχή» from a status payload. */
function paintAttention(data) {
  attnData = data;
  const banner = document.getElementById('health-banner');
  const listed = healthProblems(data.checks || {}).filter(([name, c]) => forMcr(name, c));
  if (!listed.length) {
    if (!banner.hidden) banner.hidden = true;
    banner.dataset.sig = '';
    // Nothing left to fold: a problem that comes back is new.
    if (readFold() !== null) writeFold(null);
    return;
  }
  const sig = attnSignature(listed, data.sites);
  const stopping = listed.some(([name, c]) => stopsVideos(name, c));
  let folded = false;
  const saved = readFold();
  if (saved !== null && !stopping) {
    if (foldCovers(saved, sig)) {
      folded = true;
      // What went away or got better is forgotten: if it comes back, it is new. Not while the
      // server could not list the sites (`sites: null`): they would all look new on the next poll.
      if (saved !== sig && (Array.isArray(data.sites) || !listed.some(([name]) => name === 'sites'))) writeFold(sig);
    } else {
      writeFold(null); // new or worse: open again
    }
  }
  if (banner.hidden) banner.hidden = false;
  // Redrawn only on a change (P17.35b): a selection in it survives the 5 s poll; the focus too (P19.10).
  const draw = JSON.stringify([folded, stopping, listed, data.sites || null]);
  if (banner.dataset.sig === draw) return;
  banner.dataset.sig = draw;
  const n = listed.length;
  const lines = el('ul', { class: 'attn-lines', id: 'attn-lines', hidden: folded },
    listed.map(([name, c]) => attnLine(name, c, data)));
  // A problem that stops videos cannot be folded: no fold button then.
  const fold = stopping ? null : el('button', {
    class: 'btn attn-fold', type: 'button', 'aria-expanded': String(!folded), 'aria-controls': lines.id,
    'data-act': 'attn-fold', title: t(folded ? 'health.attn.unfold.title' : 'health.attn.fold.title'),
    onClick: () => {
      writeFold(folded ? null : sig);
      // Drawn again at once; the focus stays on this button (the same `data-act`).
      paintAttention(attnData);
    },
  }, folded ? tn('health.attn.folded', n) : t('health.attn.open', { n }),
  el('span', { class: 'attn-chev', 'aria-hidden': 'true' }, folded ? '▸' : '▾'));
  // In plain Greek only (P12.6): the tool's own detail is in the header's panel.
  keepFocus(banner, () => render(banner, el('div', {
    class: `attn${stopping ? ' stopped' : ''}${folded ? ' folded' : ''}`, role: 'region', 'aria-label': t('health.banner.attention'),
  },
  el('div', { class: 'attn-body' }, stopping ? el('strong', { class: 'attn-stop' }, t('health.banner.stopped')) : null, lines),
  fold)));
}

/* ------------------------------------------------------------------ *
 * The health pill and its panel (P12.5): one word in the header, every
 * line one click away. The old status bar (mail, LLM, queue, free space)
 * lives in the panel.
 * ------------------------------------------------------------------ */

const healthPill = document.getElementById('health-pill');
const healthPanel = document.getElementById('health-panel');

/** A check's state in a word (`health.state.<state>`). */
const stateWord = (state) => (['ok', 'degraded', 'down'].includes(state) ? t(`health.state.${state}`) : t('health.state.unknown'));
const gb = (v) => (v === undefined || v === null
  ? t('health.state.unknown')
  : t('health.free_gb', { n: Number(v).toLocaleString(t('locale'), { maximumFractionDigits: 1, minimumFractionDigits: 1 }) }));

const panelTechOpen = new Set();
const SITES_SHOWN = 3;

/**
 * A check that is not OK, in plain Greek (P12.6): what happened, what it
 * means for the videos, what to do and who does it. A site line names the
 * sites from the payload's `sites`, one sentence each. `withName` puts the
 * check's name first (the banner; the panel has it in its own column).
 */
function healthTextNodes(name, check, data, withName = true) {
  const ct = checkTexts(name, check);
  let happened = [ct.happened];
  if (name === 'sites' && Array.isArray(data.sites) && data.sites.length) {
    happened = data.sites.slice(0, SITES_SHOWN).map(siteSentence);
    const more = data.sites.length - SITES_SHOWN;
    if (more > 0) happened.push(tn('site.more', more));
  }
  return [
    withName ? el('strong', { class: 'hl-name' }, ct.name) : null,
    el('p', { class: 'hl-happened' }, happened.join(' ')),
    el('p', { class: 'hl-means' }, el('span', { class: 'hl-label' }, t('health.label.means')), ct.means),
    el('p', { class: 'hl-todo' }, el('span', { class: 'hl-label' }, t('health.label.todo')), ct.todo, ' ',
      el('span', { class: `badge who ${ct.who}` }, WHO[ct.who] || WHO.admin)),
  ];
}

/** The pill and the panel from a status payload; `null` while the service does not answer. */
function paintHealth(data) {
  const s = data ? healthSummary(data.checks || {}) : { tone: 'bad', text: t('health.pill.down') };
  document.getElementById('health-dot').className = `dot ${s.tone}`;
  document.getElementById('health-text').textContent = s.text;
  // The administrator's problems (P19.11): a muted «· Διαχ. N» beside MCR's, its tooltip in words.
  const admin = document.getElementById('health-admin');
  const adminText = s.adminText || '';
  if (admin.textContent !== adminText) admin.textContent = adminText;
  if (admin.title !== (s.adminTitle || '')) admin.title = s.adminTitle || '';
  // A narrow window shows «· +N» (status.css): the header stays one line; the words stay in the title.
  if (admin.dataset.short !== (s.adminShort || '')) admin.dataset.short = s.adminShort || '';
  if (admin.hidden !== !adminText) admin.hidden = !adminText;
  healthPill.dataset.tone = s.tone;
  if (!data) {
    if (healthPanel.dataset.sig === 'down') return;
    healthPanel.dataset.sig = 'down';
    render(healthPanel, el('p', { class: 'hp-line' }, t('health.panel.down')));
    return;
  }
  const checks = data.checks || {};
  const q = data.queue;
  // Redrawn only on a change (P17.35b): focus and a selection in the panel survive the 5 s poll.
  const sig = JSON.stringify([s.all, s.total, checks, data.sites || null, data.disk?.watchfolder?.free_gb ?? null,
    data.disk?.temp?.free_gb ?? null, q ? [q.pending, q.running, q.approval] : null]);
  if (healthPanel.dataset.sig === sig) return;
  healthPanel.dataset.sig = sig;
  const lines = Object.entries(checks).map(([name, c]) => {
    const bad = c.state !== 'ok';
    let tech = null;
    if (c.detail) {
      // The check's own words, for support; open stays open across the 5 s refresh.
      tech = el('details', { class: 'tech hp-tech' }, el('summary', {}, t('card.tech')),
        el('span', { class: 'hp-detail mono' }, c.detail));
      if (panelTechOpen.has(name)) tech.open = true;
      tech.addEventListener('toggle', () => { if (tech.open) panelTechOpen.add(name); else panelTechOpen.delete(name); });
    }
    return el('li', { class: `hp-check ${bad ? 'bad' : ''}`.trim() },
      el('span', { class: `dot ${DOT[c.state] || ''}`.trim(), 'aria-hidden': 'true' }),
      el('span', { class: 'hp-name' }, CHECK_INFO[name] ? CHECK_INFO[name].name : name),
      el('span', { class: 'hp-state' }, stateWord(c.state)),
      bad ? el('div', { class: 'hp-texts' }, healthTextNodes(name, c, data, false)) : null,
      tech);
  });
  // The panel still lists every check, the administrator's too: its title counts them all.
  render(healthPanel,
    el('h2', { class: 'hp-title' }, s.all),
    el('ul', { class: 'hp-checks' }, lines),
    el('dl', { class: 'hp-facts' },
      el('dt', {}, t('health.fact.watchfolder')), el('dd', {}, gb(data.disk?.watchfolder?.free_gb)),
      el('dt', {}, t('health.fact.temp')), el('dd', {}, gb(data.disk?.temp?.free_gb)),
      el('dt', {}, t('health.fact.queue')), el('dd', {}, q
        ? `${q.pending} ${STATUS.PENDING.phrase} · ${q.running} ${STATUS.RUNNING.phrase}${q.approval > 0 ? ` · ${q.approval} ${STATUS.AWAITING_APPROVAL.phrase}` : ''}`
        : '—')),
    el('p', { class: 'note hp-note' },
      t(s.total ? 'health.panel.note_problems' : 'health.panel.note_ok')));
}

function setHealthOpen(open) {
  healthPanel.hidden = !open;
  healthPill.setAttribute('aria-expanded', String(open));
}
healthPill.addEventListener('click', () => setHealthOpen(healthPanel.hidden));
document.addEventListener('keydown', (ev) => {
  if (ev.key === 'Escape' && !healthPanel.hidden) {
    setHealthOpen(false);
    healthPill.focus();
  }
});
document.addEventListener('pointerdown', (ev) => {
  if (healthPanel.hidden) return;
  if (healthPanel.contains(ev.target) || healthPill.contains(ev.target)) return;
  setHealthOpen(false);
});

// One line per site the overnight self-heal found a new way for in the last 24 h
// (P10.14). A line only: a broken site is the banner's, never a chime. The
// video it finds still waits for MCR's approval.
function renderSelfheal(list) {
  const box = document.getElementById('selfheal-lines');
  const found = new Set((Array.isArray(list) ? list : []).filter((r) => r.outcome === 'found').map((r) => r.domain));
  if (found.size === 0) {
    box.hidden = true;
    render(box);
    return;
  }
  box.hidden = false;
  render(box, el('div', { class: 'card' },
    ...[...found].map((domain) => el('div', {}, t('selfheal.found', { domain }))),
  ));
}

/* ------------------------------------------------------------------ *
 * Paging
 * ------------------------------------------------------------------ */

/** Page state per list. */
const pages = {
  live: { page: 1, perPage: 15 },
  // The work list is grouped within a page (P12.2): one page holds a normal day's work.
  review: { page: 1, perPage: 100 },
  approval: { page: 1, perPage: 100 },
  completed: { page: 1, perPage: 25 },
};

async function fetchPage(view, extra = {}) {
  const state = pages[view];
  const params = new URLSearchParams({ view, page: String(state.page), per_page: String(state.perPage), ...extra });
  return api(`/api/jobs?${params}`);
}

function showCounts(counts) {
  if (!counts) return;
  // (Also called by the Email tab, with the same counts.)
  const set = (id, n) => {
    const b = document.getElementById(id);
    b.hidden = !n;
    b.textContent = String(n || 0);
  };
  set('queue-count', counts.active);
  // Held videos wait for a person too, so they count on the same tab. The big number is today's
  // (P19.7); the older ones beside it, muted. An older server: every day, as before.
  const split = typeof counts.review_today === 'number';
  set('review-count', split ? counts.review_today : (counts.review || 0) + (counts.approval || 0));
  showOlder(document.getElementById('review-older'), split ? counts.review_older : 0, 'counts.older.title.videos');
  // A narrow window shows «+N» only (status.css), so the strip stays one row; the words stay in it for a reader.
  const older = document.getElementById('review-older');
  const olderShort = split && counts.review_older > 0 ? t('counts.older.short', { n: counts.review_older }) : '';
  if (older.dataset.short !== olderShort) older.dataset.short = olderShort;
  // The Completed badge is today's deliveries; the total is in the tooltip.
  set('completed-count', counts.completed_today);
  document.getElementById('completed-count').title = t('counts.completed.title', { n: counts.completed || 0 });
  showHiddenCount(counts.review_hidden || 0);
  const clear = document.getElementById('clear-finished');
  clear.disabled = !counts.finished;
  clear.textContent = counts.finished
    ? t('queue.clear.count', { n: counts.finished })
    : t('queue.clear');
  clear.dataset.count = String(counts.finished || 0);
}

/** Refresh what is on screen: the open list, and the tab counts. */
let refreshing = false;
let refreshAgain = false;
async function refresh() {
  // A hidden desk tab fetches no list (P17.32); it refreshes when shown
  // again (the visibilitychange listener). Status, the late strip and the
  // chimes go on while hidden.
  if (document.hidden) return;
  // One at a time; a request that arrives meanwhile (a tab click during the
  // five-second refresh) runs as soon as the current one ends, instead of
  // being dropped and leaving the new tab's placeholder on screen.
  if (refreshing) { refreshAgain = true; return; }
  refreshing = true;
  try {
    do {
      refreshAgain = false;
      const failures = listFailures;
      if (currentTab === 'email') await loadInbox();
      else if (currentTab === 'review') await loadReview();
      else if (currentTab === 'completed') await loadCompleted();
      // The live queue keeps the tab counts current.
      else await loadQueue();
      if (listFailures === failures) pollAnswered('list');
    } while (refreshAgain);
  } finally {
    refreshing = false;
  }
}

/* A list that did not load (P19.12) is not an error of MCR's: one news line,
 * «Η λίστα δεν ανανεώθηκε· γίνεται νέα προσπάθεια.», raised by the first
 * failure after a success, the same line (same words: not announced again)
 * while failures go on, taken away when every list that failed loads again.
 * An unreachable service is the outage banner's to say (within ~10 s), and
 * the actions MCR clicks report their own errors. */
let listFailures = 0;
const pollFailing = new Set();
let pollRaised = false;

function failed(e, source = 'list') {
  if (e.code === 'UNAUTHENTICATED') return;
  if (e.code === 'NETWORK') return;
  if (source === 'list') listFailures += 1;
  pollFailing.add(source);
  if (pollRaised) return;
  pollRaised = true;
  toast(t('poll.failed'), 'news', { topic: 'poll', stay: true });
}

/** `source` ('list', 'late') loaded: the line goes when no list fails any more. */
function pollAnswered(source) {
  if (!pollFailing.delete(source) || pollFailing.size) return;
  pollRaised = false;
  clearNews('poll');
}

/* «Email: …»: from a video to the mail it came from, opened in the Email
 * tab with its text and its other videos (plan P7.11). A link added by hand
 * opens as its own entry. */
function mailLink(job) {
  const fromMail = !!job.email_message_id;
  const kind = fromMail ? 'mail' : 'manual';
  const key = fromMail ? job.email_message_id : String(job.parent_job_id || job.id);
  const label = fromMail
    ? t('maillink.mail', { subject: job.mail_subject || t('mail.no_subject') })
    : t('maillink.manual');
  return el('button', {
    class: 'mail-link',
    type: 'button',
    title: t('maillink.title'),
    onClick: () => {
      switchTab('email');
      openMail(kind, key);
    },
  }, icon('mail'), el('span', {}, label));
}

/* ------------------------------------------------------------------ *
 * Other videos found in an article
 * ------------------------------------------------------------------ */

/* Videos the sniffer found in a submitted article and left for MCR to
 * decide (raw page streams, platform posts beyond the automatic limit, and
 * the ones past a journalist's "first N"). Platform posts within the limit
 * were already queued as 1B, 1C, … */
function offersOf(job) {
  if (!job.candidates_json) return [];
  try {
    const list = JSON.parse(job.candidates_json);
    return Array.isArray(list) ? list.filter((o) => o && o.url && !o.queued_job_id) : [];
  } catch (_) {
    return [];
  }
}

/** The offers opened by the operator, by tab: kept as long as the page is (P27.2). */
const offersOpen = new Set();

/** One line with their number, above a list that is the tab's work: the offers open under it. */
function renderOffers(targetId, jobs) {
  const withOffers = jobs.filter((j) => offersOf(j).length > 0);
  const target = document.getElementById(targetId);
  if (!target) return;
  // Redrawn only on a change (P17.35b): focus on an offer's button survives the poll.
  const sig = withOffers.length === 0
    ? ''
    : JSON.stringify(withOffers.map((j) => [j.id, fileName(j), offersOf(j), j.offer_slugs || null]));
  if (target.dataset.sig === sig) return;
  target.dataset.sig = sig;
  if (withOffers.length === 0) {
    render(target);
    return;
  }
  const n = withOffers.reduce((sum, j) => sum + offersOf(j).length, 0);
  const body = el('div', { class: 'stack offers-body', id: `${targetId}-body`, hidden: !offersOpen.has(targetId) },
    el('p', { class: 'note flat' }, t('offers.note')),
    ...withOffers.flatMap((job) => offersOf(job).map((offer) => {
      const href = safeHref(offer.url);
      return el('div', { class: 'job-head offer-row' },
        el('div', {},
          el('p', { class: 'job-meta' },
            // The name the server's compose gives it (P12.11), sent with the job.
            t('offers.from', { id: job.id, name: fileName(job), becomes: `${(job.offer_slugs || {})[offer.index_str] || offer.index_str}.mxf` })),
          el('p', { class: 'job-url', title: offer.url }, offerUrl(offer.url)),
        ),
        el('div', { class: 'row tight' },
          href ? el('a', { class: 'btn', href, target: '_blank', rel: 'noopener noreferrer' }, t('mail.open')) : null,
          el('button', {
            class: 'btn btn-warn',
            type: 'button',
            onClick: () => queueOffer(job.id, offer),
          }, t('offers.add', { index: offer.index_str })),
        ),
      );
    })),
  );
  // The desk's fold line (P22.2), in the colour of what asks for a look.
  const bar = el('button', {
    class: 'day-bar fold-bar offers-bar', type: 'button', 'data-act': 'offers',
    'aria-expanded': String(!body.hidden), 'aria-controls': body.id,
    onClick: () => {
      body.hidden = !body.hidden;
      bar.setAttribute('aria-expanded', String(!body.hidden));
      if (body.hidden) offersOpen.delete(targetId); else offersOpen.add(targetId);
    },
  }, el('span', { class: 'db-chev', 'aria-hidden': 'true' }, '▸'), el('span', {}, t('offers.title', { n })));
  keepFocus(target, () => render(target, el('div', { class: 'card flush attention' }, el('div', { class: 'fold-line' }, bar), body)));
}

const queueOffer = (id, offer) => deskQueueOffer(id, offer, refresh);

/* ------------------------------------------------------------------ *
 * Live queue
 * ------------------------------------------------------------------ */

/** The waiting and running cards on screen, by job id: a live `job` event
 *  redraws just its card (P1.10). Rebuilt by every loadQueue. */
const liveCards = new Map();

async function loadQueue() {
  let data;
  try {
    data = await fetchPage('live');
  } catch (e) { failed(e); return; }
  showCounts(data.counts);
  // What waits for its «Αναίρεση» to run out is already gone from the list.
  const jobs = visible('live', data.jobs || []);
  jobsNow.live = new Map(jobs.map((j) => [j.id, j]));
  renderOffers('article-offers', jobs);
  if (jobs.length === 0) {
    liveCards.clear();
    queueList.cards.clear();
    render('queue-cards', el('div', { class: 'card center' }, t('queue.empty')));
  } else {
    syncKeyedList(queueList, document.getElementById('queue-cards'), jobs, {
      build: (j) => {
        if (!isActive(j)) {
          liveCards.delete(j.id);
          return deliveredCard(j);
        }
        const node = activeCard(j);
        liveCards.set(j.id, { job: j, node });
        return node;
      },
      sig: queueSig,
    });
    // A card that left the page (or finished) is no longer a live card.
    for (const id of [...liveCards.keys()]) if (!queueList.cards.has(id)) liveCards.delete(id);
  }
  pager('queue-pager', pages.live, data.total || 0, loadQueue);
}

const isActive = (job) => job.status === 'PENDING' || job.status === 'RUNNING';

/** A queue card's signature: the job, plus the one thing a card shows that
 *  changes with the clock (the countdown / minutes-in-step text and its warning
 *  colour), so a ticking card is redrawn and a still one is left alone. */
function queueSig(job) {
  if (!isActive(job)) return JSON.stringify([job, copySig(job)]);
  const step = job.status === 'RUNNING' ? stepTimeNode(job) : null;
  const wait = job.status === 'PENDING' ? waitLine(job) : '';
  return JSON.stringify([job, wait, step ? step.className : '', step ? step.textContent : '', groupGen, renameOpen.has(job.id)]);
}

/** The job's number, muted at the end of its card's first line: operators quote it to the
 *  administrator, but it is never the first thing read (P19.6). */
function jobNumber(job) {
  return el('span', { class: 'job-num', title: t('card.id.title') }, `#${job.id}`);
}

/** «Επείγον», as on the late strip: only for a job whose priority says so. */
function urgentBadge(job) {
  return Number(job.priority) >= URGENT_PRIORITY ? el('span', { class: 'badge warn' }, t('mail.urgent')) : null;
}

/** The jobs each list drew last, by id: a card's action reads its job from here at the click (P19.6). */
const jobsNow = { live: new Map(), review: new Map(), completed: new Map() };
const liveJob = (view, id) => () => jobsNow[view].get(id) || null;

function activeCard(job) {
  const progress = Number(job.progress) || 0;
  const running = job.status === 'RUNNING';
  // J/K reach it (P12.8); its actions are desk.js's, as on every tab (P19.6): «Άνοιγμα συνδέσμου»,
  // «Ολοκληρώθηκε» (P18.17: closed, the system sends no file), and «Περισσότερα ▾» with
  // «Μετονομασία…», «Ακύρωση» and «Αφαίρεση» (P18.12: cancel and hide). The tint of its state (P18.17).
  // `data-job`: its address for the focus kept across redraws (P19.10).
  return navCard(el('div', { class: `card stack ${rowClass(rowState(job))}`, 'data-job': String(job.id) },
    el('div', { class: 'job-head' },
      el('div', { class: 'head-main' },
        el('h3', { class: 'job-name' }, fileName(job), jobNumber(job)),
        linkTitleNode(job),
        el('p', { class: 'job-url', title: shownUrl(job.url) }, shownUrl(job.url)),
        mailLink(job),
        sameVideoNode(job),
      ),
      el('div', { class: 'row tight' },
        urgentBadge(job),
        statusBadge(job),
      ),
    ),
    canRename(job) ? renameFormFor(job) : null,
    el('div', {},
      el('div', { class: 'job-meta' },
        el('span', {},
          running ? stageLine(job) : waitLine(job),
          running && job.speed && job.stage === 'DOWNLOAD' ? ` @ ${job.speed}` : '',
          running ? stepTimeNode(job) : null),
        el('span', {}, running ? `${progress.toFixed(0)}%` : ''),
      ),
      running
        ? el('div', { class: 'progress' },
            el('span', { style: `width:${Math.max(0, Math.min(100, progress))}%` }))
        : null,
      el('div', { class: 'job-meta' },
        el('span', {}, t('card.journalist', { name: job.journalist }),
          job.group_code ? el('span', { class: 'badge info gap-left', title: groupName(job.group_code) }, job.group_code) : null,
          limitNote(job), pieceNote(job)),
        el('span', {}, running && job.eta && job.eta !== '--:--' ? t('queue.eta', { eta: job.eta }) : ''),
      ),
    ),
    jobActions(job, { ctx: 'queue', after: refresh, live: liveJob('live', job.id), rename: renameJob }),
  ));
}

/** A delivered video still on «Σε εξέλιξη»: «Έγινε ingest» its next step, «Νέα λήψη…» and
 *  «Αρχειοθέτηση» under «Περισσότερα ▾» (P19.6). */
function deliveredCard(job) {
  return navCard(el('div', { class: `card stack ${rowClass(rowState(job))}`, 'data-job': String(job.id) },
    el('div', { class: 'job-head' },
      el('div', { class: 'head-main' },
        el('h3', { class: 'job-name' }, deliveredName(job), jobNumber(job)),
        linkTitleNode(job),
        el('p', { class: 'job-meta under-name' },
          t('queue.delivered_line', { at: fmtTime(job.completed_at || job.updated_at), length: fmtDuration(job.duration_secs), name: job.journalist }),
          limitNote(job), pieceNote(job)),
        mailLink(job),
        sameVideoNode(job),
      ),
      el('div', { class: 'row tight' },
        statusBadge(job),
      ),
    ),
    autoDeliveredNode(job, refresh),
    copyNote(job),
    jobActions(job, { ctx: 'queue', after: refresh, live: liveJob('live', job.id) }),
  ));
}

// Nothing is deleted: the delivered videos stay in «Ολοκληρωμένα». They leave
// the list at once and the request goes when the «Αναίρεση» runs out (P12.4).
const isDelivered = (job) => job.status === 'COMPLETED' || job.status === 'COMPLETED_MANUAL';
document.getElementById('clear-finished').addEventListener('click', (event) => {
  const n = Number(event.currentTarget.dataset.count || 0);
  if (!n) return;
  pages.live.page = 1;
  deferAction({
    text: tn('queue.cleared', n),
    hides: (view, job) => view === 'live' && isDelivered(job),
    run: () => api('/api/jobs/clear-finished', { method: 'POST' }),
    after: refresh,
  });
});

/* ------------------------------------------------------------------ *
 * Needs attention
 * ------------------------------------------------------------------ */

/* The review tab's own filters and tidy-up (P7.21); its groups are worklist.js's (P12.2). */
const reviewJournalist = document.getElementById('review-journalist');
const reviewSearch = document.getElementById('review-search');
const reviewShowHidden = document.getElementById('review-show-hidden');
const restartReview = () => { pages.review.page = 1; loadReview(); };
reviewJournalist.addEventListener('change', restartReview);
reviewShowHidden.addEventListener('change', restartReview);
let reviewSearchTimer = null;
reviewSearch.addEventListener('input', () => {
  clearTimeout(reviewSearchTimer);
  reviewSearchTimer = setTimeout(restartReview, 300);
});

function showHiddenCount(n) {
  const label = document.getElementById('review-hidden-label');
  // Keep the box visible while it is ticked, so it can be unticked.
  label.hidden = !n && !reviewShowHidden.checked;
  document.getElementById('review-hidden-text').textContent = t('review.show_hidden', { n });
}

const HIDE_OLD_HOURS = 72;
document.getElementById('hide-old-review').addEventListener('click', async () => {
  let hidden;
  const cutoff = Date.now() - HIDE_OLD_HOURS * 3600 * 1000;
  const isOld = (j) => !j.cleared_at && !!j.updated_at && Date.parse(j.updated_at) < cutoff;
  try {
    // Count first so the message can say how many.
    const data = await api('/api/jobs?view=review&page=1&per_page=100');
    const jobs = data.jobs || [];
    hidden = jobs.filter(isOld).length;
    if (data.total > jobs.length) hidden = null; // more than one page: the exact number is unknown
  } catch (e) { toast(e.message, 'bad'); return; }
  if (hidden === 0) { toast(t('review.hide_old.none'), 'ok'); return; }
  pages.review.page = 1;
  // Nothing is deleted; they show again with «Εμφάνιση κρυμμένων».
  deferAction({
    text: hidden === null ? t('review.hide_old.some') : tn('review.hide_old.done', hidden),
    hides: (view, job) => view === 'review' && isOld(job),
    run: () => api('/api/jobs/review/hide-old', { method: 'POST', body: { hours: HIDE_OLD_HOURS } }).finally(forgetOwn),
    after: refresh,
  });
});

/* Keyed lists (P12.3). The lists refresh every 5 s; rebuilding every card
 * threw away what an operator was typing, the focus and the open panels. Each
 * list keeps `cards` (job id -> { node, sig }) and `days` (heading key -> node).
 * A card whose signature is unchanged is not touched; a changed one is built
 * again and takes over the typed values and the focus of the old one. The
 * signature is the whole job (everything a card reads is in it), so no field
 * can be forgotten. */
const reviewList = { cards: new Map(), days: new Map() };
const queueList = { cards: new Map(), days: new Map() };
const completedList = { cards: new Map(), days: new Map() };

const CONTROLS = 'input, textarea, select';

/* A press (pointerdown … pointerup) on a card that is replaced in between is
 * lost: the click never fires. So a card under a pressed pointer is not
 * rebuilt; the next refresh draws it (P19.10). */
let pressed = null;
let pressedAt = 0;
document.addEventListener('pointerdown', (ev) => { pressed = ev.target; pressedAt = Date.now(); }, true);
const unpress = () => setTimeout(() => { pressed = null; }, 0);
document.addEventListener('pointerup', unpress, true);
document.addEventListener('pointercancel', unpress, true);
window.addEventListener('blur', unpress);
// A press released outside the window sends no pointerup: it counts for 10 s at most.
const underPress = (node) => !!pressed && Date.now() - pressedAt < 10000 && node.contains(pressed);

/** True when the operator changed the control after it was built. */
function controlEdited(c) {
  if (c.tagName === 'SELECT') return [...c.options].some((o) => o.selected !== o.defaultSelected);
  if (c.type === 'checkbox' || c.type === 'radio') return c.checked !== c.defaultChecked;
  return c.value !== c.defaultValue;
}

/** Copy what the operator typed (and the focus) from `oldNode`'s controls to
 *  the matching ones of `newNode`. Returns a function to run once `newNode` is
 *  on the page, which gives back the focus and the selection. */
function carryControls(oldNode, newNode) {
  const fresh = [...newNode.querySelectorAll(CONTROLS)];
  const active = document.activeElement;
  const restores = [];
  [...oldNode.querySelectorAll(CONTROLS)].forEach((old, i) => {
    const next = old.id ? fresh.find((c) => c.id === old.id) : fresh[i];
    if (!next || next.tagName !== old.tagName) return;
    if (controlEdited(old)) {
      if (old.type === 'checkbox' || old.type === 'radio') next.checked = old.checked;
      else next.value = old.value;
    }
    if (old !== active) return;
    let start = null;
    let end = null;
    let dir = 'none';
    try { start = old.selectionStart; end = old.selectionEnd; dir = old.selectionDirection || 'none'; } catch { /* no selection on this type */ }
    restores.push(() => {
      if (!next.isConnected) return;
      next.focus({ preventScroll: true });
      if (start === null || end === null) return;
      try { next.setSelectionRange(start, end, dir); } catch { /* not a text control */ }
    });
  });
  return restores;
}

/** Put `wanted` in `host` in that order, moving only what is out of place and
 *  removing the rest: a node that is not moved keeps its focus and scroll. */
function reconcileChildren(host, wanted) {
  const keep = new Set(wanted);
  let cur = host.firstChild;
  for (const node of wanted) {
    // Stale nodes (replaced, gone, placeholders) go first, in place, so the
    // kept nodes after them are not moved: a moved node loses focus and caret.
    while (cur && !keep.has(cur)) {
      const stale = cur.nextSibling;
      cur.remove();
      cur = stale;
    }
    if (node === cur) {
      cur = cur.nextSibling;
      continue;
    }
    host.insertBefore(node, cur);
  }
  while (cur) {
    const next = cur.nextSibling;
    cur.remove();
    cur = next;
  }
}

/** Show `jobs` in `host`, one keyed node each (`build(job)`), reusing the node
 *  of every job whose `sig(job)` is unchanged. With `heading(job)` (a label,
 *  or null), a small heading precedes the first job of each run of one label;
 *  `headingText(label, n)` words it, with `n` the jobs under it. */
function syncKeyedList(list, host, jobs, { build, sig, heading = null, headingText = (label) => label, afterHeading = null }) {
  if (!host) return;
  // A focused button keeps the focus across the rebuild; a card that left
  // (after the operator's action) hands it to the next card (P19.10).
  const focused = focusAddress(host);
  const wanted = [];
  const restores = [];
  const seen = new Set();
  const days = new Map();
  const dayCount = new Map();
  const runs = new Map();
  if (heading) {
    let prev;
    let key;
    for (const job of jobs) {
      const label = heading(job);
      if (label && label !== prev) {
        key = `${label}#${(runs.get(`${label}#`) || 0)}`;
        runs.set(`${label}#`, (runs.get(`${label}#`) || 0) + 1);
      }
      if (label) runs.set(key, (runs.get(key) || 0) + 1);
      prev = label;
    }
  }
  let day;
  for (const job of jobs) {
    if (heading) {
      const label = heading(job);
      if (label && label !== day) {
        // Counted, so a label that comes back later in the list gets its own node.
        const n = dayCount.get(label) || 0;
        dayCount.set(label, n + 1);
        const key = `${label}#${n}`;
        const node = list.days.get(key) || el('h2', { class: 'wl-group' });
        const text = headingText(label, runs.get(key) || 0);
        if (node.textContent !== text) node.textContent = text;
        days.set(key, node);
        wanted.push(node);
        // A group's own block under its heading (the cookie sites, P12.14), the first time only.
        const extra = afterHeading && n === 0 ? afterHeading(label) : null;
        if (extra) wanted.push(extra);
      }
      day = label;
    }
    const s = sig(job);
    const prev = list.cards.get(job.id);
    let node;
    if (prev && prev.node.parentNode === host && ((prev.sig === s || underPress(prev.node)) || menuOpenIn(prev.node))) {
      // Unchanged, under a pressed pointer, or holding its open «Περισσότερα ▾» (P19.6): its old
      // signature stays, so the next refresh redraws it. A line of that menu reads the job anew.
      node = prev.node;
    } else {
      node = build(job);
      if (prev && prev.node.parentNode === host) restores.push(...carryControls(prev.node, node));
      list.cards.set(job.id, { node, sig: s });
    }
    seen.add(job.id);
    wanted.push(node);
  }
  list.days = days;
  for (const id of [...list.cards.keys()]) if (!seen.has(id)) list.cards.delete(id);
  // A card answering an action in its place (P19.3) keeps its receipt, though the job left the list.
  reconcileChildren(host, withReceipts(wanted, host));
  for (const restore of restores) restore();
  restoreFocus(host, focused);
  // A card that left the list took its open menu with it: no menu is left behind (P19.6).
  reapMenu();
  if (focusAfterSync) {
    const target = document.getElementById(focusAfterSync);
    if (target && host.contains(target)) {
      focusAfterSync = null;
      target.focus();
    }
  }
}

/* The held videos (P10.7): fetched with every review refresh, but their cards
 * are reconciled by job id (approval.js), never rebuilt. A failed fetch leaves
 * the cards as they are. */
async function loadApproval() {
  try {
    const data = await fetchPage('approval', { counts: '0' });
    syncApproval(document.getElementById('approval-section'), data.jobs || [], {
      mailLink, historyPanel, finish: (job) => deskFinish(job, refresh), refresh,
    });
  } catch (e) { failed(e); }
}

async function loadReview() {
  await loadApproval();
  let data;
  try {
    const extra = {};
    const q = reviewSearch.value.trim();
    if (q) extra.q = q;
    if (reviewJournalist.value) extra.journalist = reviewJournalist.value;
    if (reviewShowHidden.checked) extra.hidden = '1';
    data = await fetchPage('review', extra);
  } catch (e) { failed(e); return; }
  showCounts(data.counts);
  // Grouped by what the operator has to do (P12.2); a job that will retry by
  // itself is not in this list.
  const jobs = inGroupOrder(visible('review', data.jobs || []));
  jobsNow.review = new Map(jobs.map((j) => [j.id, j]));
  // Forget the history and the open panels of jobs that left the page; keep the rest.
  const here = new Set([...jobs.map((j) => j.id), ...approvalIds()]);
  for (const id of [...historyState.keys(), ...historyBox.keys(), ...historyOpen, ...historyTech, ...overrideShown, ...techOpen]) {
    if (here.has(id)) continue;
    historyState.delete(id); historyBox.delete(id); historyOpen.delete(id); historyTech.delete(id);
    overrideShown.delete(id); techOpen.delete(id);
  }
  if (jobs.length === 0) {
    const filtered = reviewSearch.value.trim() || reviewJournalist.value;
    reviewList.cards.clear();
    reviewList.days.clear();
    render('review-cards', el('div', { class: 'card center' },
      t(filtered ? 'review.no_match' : 'review.empty')));
  } else {
    await loadCookieWaits();
    syncKeyedList(reviewList, document.getElementById('review-cards'), jobs, {
      build: reviewCard,
      sig: (job) => JSON.stringify([job, renameOpen.has(job.id), overrideShown.has(job.id)]),
      heading: (job) => groupLabel(groupOf(job)) || null,
      headingText: (label, n) => `${label} · ${n}`,
      afterHeading: (label) => (label === groupLabel('cookies') && cookieWaits.childElementCount ? cookieWaits : null),
    });
    for (const id of historyOpen) restoreHistoryScroll(id);
  }
  pager('review-pager', pages.review, data.total || 0, loadReview);
}

/* The sites whose login holds videos back (P11.12, P12.14): one card per
 * site at the top of «Χρειάζεται σύνδεση (cookies)», from
 * `/api/cookies/waiting`. It says how many videos wait, why (the site's
 * cookie jar is missing, expired or failed its test) and that the
 * administrator renews it in Διαχείριση → Cookies; the videos stay listed
 * under it, and go again by themselves once the jar works (P11.5). A server
 * without the route (404) shows no card; another failure keeps the last one. */
const cookieWaits = el('div', { class: 'cookie-waits stack' });
const JAR_REASON = {
  missing: 'cookies.wait.missing',
  expired: 'cookies.wait.expired',
  failed: 'cookies.wait.failed',
};

/** The cards for an answer of `/api/cookies/waiting` (pure: nodes only). */
function cookieWaitCards(data) {
  return (data && Array.isArray(data.sites) ? data.sites : []).filter((s) => s && s.site && s.count > 0).map((s) => {
    const newest = s.newest_slug
      ? t('cookies.wait.newest', { name: `${s.newest_slug}.mxf`, at: fmtTime(s.newest_at) })
      : '';
    return el('div', { class: 'card attention cookie-wait', 'data-site': s.site },
      el('h3', { class: 'job-name' }, tn('cookies.wait.title', s.count, { site: s.site })),
      el('p', { class: 'wl-why' }, t(JAR_REASON[s.jar] || 'cookies.wait.failed', { site: s.site })),
      el('p', { class: 'note' }, t('cookies.wait.todo', { site: s.site })),
      newest ? el('p', { class: 'note' }, newest) : null);
  });
}

async function loadCookieWaits() {
  let data;
  try {
    data = await api('/api/cookies/waiting');
  } catch (e) {
    // An older server has no such route: no card. Anything else keeps what is shown.
    if (e.status === 404) { cookieWaits.replaceChildren(); cookieWaits.dataset.sig = ''; }
    return;
  }
  const sig = JSON.stringify(data && data.sites);
  if (cookieWaits.dataset.sig === sig) return;
  cookieWaits.dataset.sig = sig;
  cookieWaits.replaceChildren(...cookieWaitCards(data));
}

/* A review card's history (P7.15). The cards are rebuilt every 5 s, so what is
 * open and what was fetched lives here, by job id. The events are fetched
 * again only when the job has changed since (`updated_at`). */
const historyOpen = new Set();
const historyTech = new Set();
const historyState = new Map(); // id -> { at, events, failed, loading }
const historyBox = new Map();   // id -> the panel currently on screen

/** A detached list cannot scroll, and the rebuilt card is put on the page
 *  only after paintHistory (render): loadReview calls this again once it is
 *  attached. Not requestAnimationFrame, which never runs in a hidden tab. */
function restoreHistoryScroll(id) {
  const st = historyState.get(id);
  const log = st?.node?.querySelector('.tech-log');
  if (log && st.scroll && log.isConnected) log.scrollTop = st.scroll;
}

function paintHistory(id) {
  const box = historyBox.get(id);
  const st = historyState.get(id);
  if (!box || !st) return;
  if (st.events) {
    // The built node is kept, so the 5 s rebuild of the cards re-attaches the
    // same list (and its scroll position) until new events arrive.
    // Every fetch stores a new array, so identity says "new events" even when
    // the newest 80 end with the same message as last time.
    if (!st.node || st.nodeEvents !== st.events) {
      st.node = timelineNode(st.events, historyTech.has(id), (open) => {
        if (open) historyTech.add(id); else historyTech.delete(id);
      });
      st.nodeEvents = st.events;
      st.scroll = 0;
      const log = st.node.querySelector('.tech-log');
      if (log) log.addEventListener('scroll', () => { st.scroll = log.scrollTop; });
    }
    box.replaceChildren(st.node);
    restoreHistoryScroll(id);
  } else if (st.failed) {
    box.replaceChildren(el('p', { class: 'note' }, t('history.failed'),
      el('button', { class: 'btn', type: 'button', onClick: () => loadHistory(id, st.at) }, t('history.again'))));
  } else {
    box.replaceChildren(el('p', { class: 'note' }, t('loading')));
  }
}

async function loadHistory(id, at) {
  const prev = historyState.get(id);
  const st = { at, events: prev ? prev.events : null, node: prev ? prev.node : null, nodeSig: prev ? prev.nodeSig : '', scroll: prev ? prev.scroll : 0, failed: false, loading: true };
  historyState.set(id, st);
  paintHistory(id);
  try {
    const r = await api(`/api/jobs/${id}`);
    st.events = r.events || [];
  } catch {
    // A failed re-fetch must not blank a history that already loaded.
    if (!st.events) st.failed = true;
  }
  st.loading = false;
  paintHistory(id);
}

/** A job's history panel and what shows or hides it (`toggle(button)`: the button, if any, says so). */
function historyParts(job) {
  const box = el('div', { class: 'jc-history-panel' });
  box.hidden = !historyOpen.has(job.id);
  historyBox.set(job.id, box);
  const toggle = (button = null) => {
    const open = !historyOpen.has(job.id);
    if (open) historyOpen.add(job.id); else historyOpen.delete(job.id);
    if (button) button.setAttribute('aria-expanded', String(open));
    box.hidden = !open;
    const st = historyState.get(job.id);
    if (open && (!st || (st.at !== job.updated_at && !st.loading))) loadHistory(job.id, job.updated_at);
  };
  if (historyOpen.has(job.id)) {
    const st = historyState.get(job.id);
    if (!st || (st.at !== job.updated_at && !st.loading)) loadHistory(job.id, job.updated_at);
    else paintHistory(job.id);
  }
  return { box, toggle };
}

/** «Ιστορικό» as a button and its panel: the held video's card (approval.js). */
function historyPanel(job) {
  const { box, toggle } = historyParts(job);
  const button = el('button', {
    class: 'btn', type: 'button', 'aria-expanded': String(historyOpen.has(job.id)),
    onClick: () => toggle(button),
  }, t('action.history'));
  return [button, box];
}

/* The «Άλλος σύνδεσμος…» fields and «Τεχνικές λεπτομέρειες» panels a person
 * opened, by job id: a card rebuilt by the 5 s refresh opens them again (P12.3). */
const overrideShown = new Set();
const techOpen = new Set();

/** A `<details>` whose open state lives in `set` under the job's id. */
function keptDetails(set, id, cls, summary, ...body) {
  const node = el('details', { class: cls }, el('summary', {}, summary), ...body);
  if (set.has(id)) node.open = true;
  node.addEventListener('toggle', () => { if (node.open) set.add(id); else set.delete(id); });
  return node;
}

/**
 * A card of the work list (P12.2): why it waits, in one sentence; its
 * actions as on every tab (P19.6, desk.js jobActions): the primary of its
 * group is the next step, the rest under «Περισσότερα ▾»; the code and the
 * tool's own (English) words under «Τεχνικές λεπτομέρειες».
 */
function reviewCard(job) {
  const locker = job.status === 'MANUAL_DOWNLOAD';
  const primary = primaryOf(job);
  const history = historyParts(job);

  // Another link for the same video: the primary action of the cookies and
  // no-video groups (its field on the card), otherwise «Άλλος σύνδεσμος…»
  // opens it. A file-locker link has none.
  const overrideForm = () => {
    const input = el('input', { type: 'url', class: 'mono', id: `override-${job.id}`, value: job.url });
    // Enter in the field does what the button beside it does.
    input.addEventListener('keydown', (event) => {
      if (event.key !== 'Enter' || event.isComposing) return;
      event.preventDefault();
      overrideJob(job, input.value);
    });
    return el('div', { class: 'wl-override' },
      el('label', { for: `override-${job.id}` },
        t('review.override.label')),
      el('div', { class: 'row' },
        el('div', { class: 'grow' }, input),
        el('button', {
          // An outline in the card's amber, never filled (filled cyan is only «+ Προσθήκη
          // συνδέσμου»), the same as the opened mail's «Χρήση» for the same act (P19.9).
          class: 'btn btn-state warn',
          type: 'button',
          onClick: () => overrideJob(job, input.value),
        }, t('review.override.use'))));
  };
  const fieldFirst = primary === 'override' && !locker;
  // The next step is its group's primary (worklist.js): «Δοκιμή ξανά», or «Ολοκληρώθηκε» (a file to
  // put into Dalet by hand, an unconfirmed delivery: never a retry first). «Ολοκληρώθηκε» puts a
  // video into Dalet by hand: it asks first (P18.17).
  const actions = jobActions(job, {
    ctx: 'review',
    after: refresh,
    live: liveJob('review', job.id),
    primary,
    rename: renameJob,
    otherLink: fieldFirst ? null : { open: overrideShown.has(job.id), toggle: () => toggleOverride(job) },
    history: () => history.toggle(),
  });

  const tech = job.error_code || (job.error_message && job.error_message !== job.error_code)
    ? keptDetails(techOpen, job.id, 'tech', t('card.tech'),
      job.error_code ? el('p', { class: 'mono' }, t('card.code', { code: job.error_code })) : null,
      job.error_message && job.error_message !== job.error_code
        ? el('p', { class: 'mono wl-cause' }, t('card.cause', { text: job.error_message }))
        : null)
    : null;

  const card = el('div', { class: `card attention stack ${rowClass(rowState(job))}`, 'data-job': String(job.id) },
    el('div', { class: 'job-head' },
      el('div', { class: 'head-main' },
        el('h3', { class: 'job-name' }, fileName(job), jobNumber(job)),
        linkTitleNode(job),
        el('p', { class: 'job-url', title: shownUrl(job.url) }, shownUrl(job.url)),
        el('p', { class: 'job-meta under-name' },
          t('card.journalist_since', { name: job.journalist, at: fmtTime(job.updated_at) }), pieceNote(job)),
        mailLink(job),
        sameVideoNode(job),
      ),
      el('div', { class: 'row tight' },
        job.cleared_at ? el('span', { class: 'badge', title: t('card.hidden.title') }, t('card.hidden')) : null,
        statusBadge(job),
      ),
    ),
    el('p', { class: 'wl-why' }, whyText(job)),
    fieldFirst ? overrideForm() : null,
    actions,
    canRename(job) ? renameFormFor(job) : null,
    !fieldFirst && !locker && overrideShown.has(job.id) ? overrideForm() : null,
    history.box,
    tech,
  );
  // J/K reach the card; Enter opens «Περισσότερα ▾»; R retries (not a file-locker link, nor a video that waits for a choice) (P12.8).
  return navCard(card, {
    open: () => card.querySelector('[data-act="more"]')?.click(),
    retry: locker || job.clip_state === 'wait' ? null : () => retryJob(job),
  });
}

/** «Άλλος σύνδεσμος…» of a review card: its field opens (focused) or shuts; the refresh redraws the card. */
function toggleOverride(job) {
  if (overrideShown.has(job.id)) {
    overrideShown.delete(job.id);
  } else {
    overrideShown.add(job.id);
    focusAfterSync = `override-${job.id}`;
  }
  refresh();
}

const retryJob = (job) => deskRetry(job, refresh);
const overrideJob = (job, url) => deskOverride(job, url, refresh);
/** «Μετονομασία…»: open (or close) the card's own field (P12.4); the
 *  refresh redraws the card with it, and the field takes the focus. */
let focusAfterSync = null;
const renameJob = (job) => {
  if (renameOpen.has(job.id)) {
    renameOpen.delete(job.id);
  } else {
    renameOpen.add(job.id);
    focusAfterSync = `rename-${job.id}`;
  }
  refresh();
};
const renameFormFor = (job) => (renameOpen.has(job.id) ? renameForm(job, refresh, refresh) : null);

/* ------------------------------------------------------------------ *
 * Completed
 * ------------------------------------------------------------------ */

const filterSelect = document.getElementById('journalist-filter');
const groupSelect = document.getElementById('group-filter');
const searchInput = document.getElementById('completed-search');
const restartCompleted = () => { pages.completed.page = 1; loadCompleted(); };
filterSelect.addEventListener('change', restartCompleted);
groupSelect.addEventListener('change', restartCompleted);
let searchTimer = null;
searchInput.addEventListener('input', () => {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(restartCompleted, 300);
});

/* Group labels (plan P4.20): code → name, for titles and the filter. */
let groupNames = new Map();
// Bumped whenever groupNames is replaced: cards that show a group's name are
// kept between refreshes, so their signatures carry it.
let groupGen = 0;
function groupName(code) {
  return groupNames.get(code) || code;
}

async function loadFilters() {
  try {
    const [g, j] = await Promise.all([api('/api/groups'), api('/api/journalists')]);
    groupNames = new Map((g.groups || []).map((x) => [x.code, x.name]));
    groupGen += 1;
    journalists = j.journalists || [];
  } catch { /* the lists show codes and the filter stays at "all" */ }
  const surnames = journalists.map((x) => x.surname).filter(Boolean).sort();
  render(filterSelect,
    el('option', { value: '' }, t('filter.all_journalists')),
    surnames.map((name) => el('option', { value: name }, name)),
  );
  render(reviewJournalist,
    el('option', { value: '' }, t('filter.all_journalists')),
    surnames.map((name) => el('option', { value: name }, name)),
  );
  render(groupSelect,
    el('option', { value: '' }, t('filter.all_groups')),
    el('option', { value: '-' }, t('filter.no_group')),
    [...groupNames.keys()].sort().map((code) => el('option', { value: code }, `${code} — ${groupName(code)}`)),
  );
  render('m-journalists', journalists
    .filter((x) => x.surname && x.surname !== 'MCR')
    .map((x) => el('option', { value: x.surname }, x.full_name || x.surname)));
}

async function loadCompleted() {
  let data;
  try {
    data = await fetchPage('completed', {
      q: searchInput.value.trim(),
      journalist: filterSelect.value,
      group: groupSelect.value,
    });
  } catch (e) { failed(e); return; }
  showCounts(data.counts);
  const jobs = visible('completed', data.jobs || []);
  jobsNow.completed = new Map(jobs.map((j) => [j.id, j]));
  renderOffers('completed-offers', jobs);
  if (jobs.length === 0) {
    const filtered = searchInput.value.trim() || filterSelect.value || groupSelect.value;
    completedList.cards.clear();
    render('completed-body', el('tr', {},
      el('td', { colspan: '6', class: 'empty' }, t(filtered ? 'completed.no_match' : 'completed.empty'))));
  } else {
    syncKeyedList(completedList, document.getElementById('completed-body'), jobs, {
      build: completedRow,
      sig: (job) => JSON.stringify([job, groupGen, copySig(job)]),
    });
  }
  pager('completed-pager', pages.completed, data.total || 0, loadCompleted);
}

/** A delivered video's row: its actions as on every tab (P19.6): «Έγινε ingest» its next step,
 *  «Άνοιγμα συνδέσμου», and «Νέα λήψη…» (asked first) and «Αρχειοθέτηση» under «Περισσότερα ▾». */
function completedRow(job) {
  return el('tr', { 'data-job': String(job.id) },
    el('td', {},
      el('div', { class: 'strong' }, deliveredName(job), limitNote(job),
        // No file was made here: the name is the slug, not a file in the watchfolder (P7.16).
        job.status === 'COMPLETED_MANUAL'
          ? el('span', { class: 'badge gap-left', title: t('completed.manual.title') }, t('completed.manual'))
          : null),
      el('div', { class: 'note mono url-cell', title: shownUrl(job.url) }, shownUrl(job.url)),
      mailLink(job),
      pieceNote(job),
      autoDeliveredNode(job, refresh),
      copyNote(job),
    ),
    el('td', {}, el('span', { class: 'badge info' }, job.journalist)),
    el('td', { title: job.group_code ? groupName(job.group_code) : '' }, job.group_code || '—'),
    // Timestamps are Option on the wire: a missing one renders blank, never
    // as "now" (which is what the old archive showed for every job).
    el('td', { class: 'num' }, fmtTime(job.completed_at || job.delivered_at)),
    el('td', {}, fmtDuration(job.duration_secs)),
    el('td', { class: 'right' },
      jobActions(job, { ctx: 'completed', after: refresh, live: liveJob('completed', job.id) }),
    ),
  );
}

/* ------------------------------------------------------------------ *
 * Add a link: a side panel opened by «+ Προσθήκη συνδέσμου» (P12.10).
 * Not modal: the list being worked on stays usable beside it. Escape
 * inside it or «✕» closes it and gives the focus back to the button.
 * ------------------------------------------------------------------ */

const addPanel = document.getElementById('add-panel');
const addButton = document.getElementById('add-btn');

function openAdd() {
  addPanel.hidden = false;
  addButton.setAttribute('aria-expanded', 'true');
  document.getElementById('m-url').focus();
}

function closeAdd() {
  const hadFocus = addPanel.contains(document.activeElement);
  addPanel.hidden = true;
  addButton.setAttribute('aria-expanded', 'false');
  if (hadFocus) addButton.focus();
}

addButton.addEventListener('click', () => (addPanel.hidden ? openAdd() : closeAdd()));
document.getElementById('add-close').addEventListener('click', closeAdd);
addPanel.addEventListener('keydown', (ev) => {
  if (ev.key !== 'Escape') return;
  ev.preventDefault();
  closeAdd();
});

const manualFields = ['m-index', 'm-journalist', 'm-keyword'].map((id) => document.getElementById(id));
// The file name as the server will make it (P12.11: ELOT 743 and the slug
// rule live there only), asked 250 ms after the typing stops; an answer to
// older fields is dropped.
let manualTimer = null;
let manualAsked = 0;
function showManualPreview() {
  const [index, journalist, keyword] = manualFields.map((f) => f.value.trim());
  const preview = document.getElementById('m-preview');
  clearTimeout(manualTimer);
  if (!(index && journalist && keyword)) { manualAsked += 1; preview.textContent = ''; return; }
  manualTimer = setTimeout(async () => {
    const mine = ++manualAsked;
    try {
      const r = await slugPreview({ index, journalist, keyword });
      if (mine === manualAsked) preview.textContent = t('manual.preview', { name: `${r.slug}.mxf` });
    } catch { /* the preview is a help; the add says what is wrong */ }
  }, 250);
}
for (const f of manualFields) f.addEventListener('input', showManualPreview);

document.getElementById('manual-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const max = Number(document.getElementById('m-max').value) || null;
  try {
    const result = await api('/api/jobs', {
      method: 'POST',
      body: {
        url: document.getElementById('m-url').value.trim(),
        journalist: document.getElementById('m-journalist').value.trim(),
        keyword: document.getElementById('m-keyword').value.trim(),
        index_str: document.getElementById('m-index').value.trim(),
        priority: document.getElementById('m-priority').checked ? 10 : 0,
        max_videos: max,
      },
    });
    toast(t('manual.added', { name: `${result.slug}.mxf` }), 'ok');
    event.target.reset();
    document.getElementById('m-index').value = '1';
    showManualPreview();
    closeAdd();
    switchTab('queue');
  } catch (e) { toast(e.message, 'bad'); }
});

/* ------------------------------------------------------------------ *
 * «Βοήθεια» (P12.10): the broadcast specification and the keyboard
 * shortcuts, out of the tab row. A menu button: Enter, Space or ↓ opens it
 * at the first item, ↑/↓/Home/End move, Escape closes it back to the
 * button, Tab or a click elsewhere closes it.
 * ------------------------------------------------------------------ */

const helpButton = document.getElementById('help-btn');
const helpMenu = document.getElementById('help-menu');
const helpItems = [...helpMenu.querySelectorAll('[role="menuitem"]')];

function openHelp(at = 0) {
  helpMenu.hidden = false;
  helpButton.setAttribute('aria-expanded', 'true');
  helpItems[at].focus();
}

function closeHelp(toButton) {
  if (helpMenu.hidden) return;
  helpMenu.hidden = true;
  helpButton.setAttribute('aria-expanded', 'false');
  if (toButton) helpButton.focus();
}

helpButton.addEventListener('click', () => (helpMenu.hidden ? openHelp() : closeHelp(true)));
helpButton.addEventListener('keydown', (ev) => {
  if (ev.key !== 'ArrowDown' && ev.key !== 'ArrowUp') return;
  ev.preventDefault();
  openHelp(ev.key === 'ArrowUp' ? helpItems.length - 1 : 0);
});
helpMenu.addEventListener('keydown', (ev) => {
  const at = helpItems.indexOf(document.activeElement);
  let to = -1;
  if (ev.key === 'ArrowDown') to = (at + 1) % helpItems.length;
  else if (ev.key === 'ArrowUp') to = (at - 1 + helpItems.length) % helpItems.length;
  else if (ev.key === 'Home') to = 0;
  else if (ev.key === 'End') to = helpItems.length - 1;
  else if (ev.key === 'Escape') { ev.preventDefault(); ev.stopPropagation(); closeHelp(true); return; }
  else if (ev.key === 'Tab') { closeHelp(false); return; }
  if (to < 0) return;
  ev.preventDefault();
  helpItems[to].focus();
});
document.addEventListener('click', (ev) => {
  if (!helpMenu.hidden && !ev.target.closest('.menu-wrap')) closeHelp(false);
});

/** What every delivered file is: the on-air format, word for word (`spec.*`). */
const SPEC_ROWS = ['video', 'bitrate', 'size', 'scan', 'chroma', 'audio_layout', 'audio', 'channels', 'wrap'];
function showSpecs() {
  infoDialog({
    title: t('spec.title'),
    content: el('div', { class: 'spec-list' },
      SPEC_ROWS.map((row) => el('div', { class: 'spec-row' }, el('span', {}, t(`spec.${row}`)), el('span', {}, t(`spec.${row}.value`))))),
  });
}

document.getElementById('help-specs').addEventListener('click', () => { closeHelp(true); showSpecs(); });
document.getElementById('help-keys').addEventListener('click', () => { closeHelp(true); showShortcuts(); });
/* «?» in every tab's toolbar (P19.11): the tab's sentence, once always on
 * screen, in a small box under the button; on the Email tab with the
 * keyboard's shortcuts (P19.8: the same window as «Βοήθεια»). A click on «?»,
 * Escape anywhere on the page, or a press elsewhere shuts it; the focus goes
 * back to «?» only from inside the box. It floats (a box in the flow would
 * move the list under a press) and stays 16 px inside the window. */
const HELP_EDGE = 16;
function helpBox(button) {
  const box = document.getElementById(button.getAttribute('aria-controls'));
  if (!box) return;
  const shut = (refocus) => {
    if (box.hidden) return;
    box.hidden = true;
    button.setAttribute('aria-expanded', 'false');
    if (refocus) button.focus();
  };
  button.addEventListener('click', () => {
    if (!box.hidden) { shut(false); return; }
    box.style.setProperty('--pop-shift', '0px');
    box.hidden = false;
    button.setAttribute('aria-expanded', 'true');
    // Under the button, from its left edge, moved left or right as far as it takes to stay inside.
    const r = box.getBoundingClientRect();
    const width = document.documentElement.clientWidth;
    const left = Math.max(HELP_EDGE, Math.min(r.left, width - HELP_EDGE - r.width));
    box.style.setProperty('--pop-shift', `${Math.round(left - r.left)}px`);
  });
  // Escape anywhere (Escape is not also the open mail's or the list's then).
  document.addEventListener('keydown', (ev) => {
    if (ev.key !== 'Escape' || box.hidden) return;
    ev.preventDefault();
    ev.stopImmediatePropagation();
    shut(box.contains(document.activeElement));
  });
  document.addEventListener('pointerdown', (ev) => {
    if (!box.hidden && !box.contains(ev.target) && !button.contains(ev.target)) shut(false);
  }, true);
  // Its shortcuts' button (the Email tab's): the box shuts, the sheet gives the focus back to «?».
  box.querySelector('#inbox-keys')?.addEventListener('click', () => { shut(true); showShortcuts(); });
}
for (const button of document.querySelectorAll('.help-q')) helpBox(button);
// The board opens in a tab of its own; the menu closes behind it.
document.getElementById('help-board').addEventListener('click', () => closeHelp(false));

document.getElementById('logout-btn').addEventListener('click', logout);

initInbox({ onCounts: showCounts, refresh: () => refresh(), groupName, onLoadError: failed });
// Jingle and notification when every video of an email has finished (P5.4).
// «Προβολή» on a message (P19.12) and a click on a browser notification: the mail (its folded day
// opens, P19.1), the review tab, the pill's panel; the focus goes there with it.
initNotify(document.getElementById('sound-slot'), async (id) => {
  const cut = id.indexOf(':');
  switchTab('email');
  await openMail(id.slice(0, cut), id.slice(cut + 1));
  document.querySelector(`#inbox-list .mail[data-key="${CSS.escape(id)}"] .mail-head`)?.focus({ preventScroll: true });
}, () => {
  switchTab('review');
  document.getElementById('tabbtn-review')?.focus();
}, () => {
  setHealthOpen(true);
  healthPill.focus();
});
loadFilters();
switchTab(currentTab);

/* ------------------------------------------------------------------ *
 * Videos that are late (P11.3b)
 * ------------------------------------------------------------------ */

/* A strip above the tabs, on every tab: one row per video that is waiting or
 * running longer than the late limit, with the reason, and «Τώρα» for a video
 * that only waits out a retry's back-off. Fetched with every refresh and
 * reconciled by job id (syncKeyedList), never rebuilt. */
const LATE_ROWS = 5;
const URGENT_PRIORITY = 10; // omni_core::models::URGENT_PRIORITY_BOOST
const lateStrip = document.getElementById('late-strip');
const lateList = { cards: new Map(), days: new Map() };
const lateRows = el('div', { class: 'late-rows' });
const lateMore = el('p', { class: 'late-more', hidden: true });
if (lateStrip) lateStrip.append(el('p', { class: 'late-title' }, t('late.title')), lateRows, lateMore);

/** «Τώρα»: the next free worker takes the video at once. The server says no
 *  (409) when it started meanwhile; either way the strip is refreshed. */
async function runNow(job, button) {
  button.disabled = true;
  try {
    await api(`/api/jobs/${job.id}/now`, { method: 'POST' });
  } catch (e) {
    toast(e.message, 'bad');
    button.disabled = false; // the row may stay as it is: let the operator try again
  }
  reloadAll();
}

function lateRow(job) {
  // `data-job`: the row's focus address, so a refresh never hands its focus to another late row (P19.10).
  return el('div', { class: 'late-row', 'data-id': String(job.id), 'data-job': String(job.id) },
    el('span', { class: 'late-name' }, fileName(job)),
    Number(job.priority) >= URGENT_PRIORITY ? el('span', { class: 'badge warn' }, t('mail.urgent')) : null,
    el('span', { class: 'late-reason' }, lateReason(job)),
    el('span', { class: 'late-age' }, arrivedAgo(job)),
    // A back-off, or a stream still live waiting for its next check (P11.7).
    job.wait_reason === 'retry' || job.wait_reason === 'live'
      ? el('button', {
          class: 'btn btn-warn',
          type: 'button',
          title: t('late.now.title'),
          onClick: (ev) => runNow(job, ev.currentTarget),
        }, t('late.now'))
      : null,
  );
}

/** A row's signature: what it shows, minute counters included, so a still row is left alone. */
const lateSig = (job) => JSON.stringify([job.id, fileName(job), job.priority, job.wait_reason, lateReason(job), arrivedAgo(job)]);

let lateBusy = false;
async function loadLate() {
  if (!lateStrip || lateBusy) return;
  lateBusy = true;
  try {
    let data;
    try {
      // Twice the strip, so a row hidden by a pending «Αναίρεση» leaves no gap; no badges (P17.31).
      data = await api(`/api/jobs?view=late&per_page=${LATE_ROWS * 2}&counts=0`);
    } catch (e) { failed(e, 'late'); return; }
    pollAnswered('late');
    const jobs = visible('late', data.jobs || []);
    const shown = jobs.slice(0, LATE_ROWS);
    const extra = Math.max(0, (Number(data.total) || jobs.length) - shown.length);
    // A button the operator tabbed to keeps its focus when its row is rebuilt.
    const focused = document.activeElement && lateStrip.contains(document.activeElement)
      ? document.activeElement.closest('.late-row')?.dataset.id : null;
    syncKeyedList(lateList, lateRows, shown, { build: lateRow, sig: lateSig });
    if (focused && !lateStrip.contains(document.activeElement)) {
      lateRows.querySelector(`.late-row[data-id="${CSS.escape(focused)}"] button`)?.focus({ preventScroll: true });
    }
    const more = extra > 0 ? tn('late.more', extra) : '';
    if (lateMore.textContent !== more) lateMore.textContent = more;
    if (lateMore.hidden !== (extra === 0)) lateMore.hidden = extra === 0;
    if (lateStrip.hidden !== (shown.length === 0)) lateStrip.hidden = shown.length === 0;
  } finally {
    lateBusy = false;
  }
}

/* Live updates (P1.10). The server streams one JSON event per change; a job
 * event redraws that job's card, anything else (or anything unreadable)
 * reloads the open list, at most once a second. The 5 s poll stays underneath,
 * always. */
const reloadAll = () => { refresh(); loadStatus(); loadLate(); };
let reloadTimer = null;
function reloadSoon() {
  if (reloadTimer) return;
  reloadTimer = setTimeout(() => { reloadTimer = null; reloadAll(); }, 1000);
}

function onLiveMessage(message) {
  let ev = null;
  try { ev = JSON.parse(message.data); } catch { /* not JSON: reload */ }
  if (!ev || ev.type !== 'job' || typeof ev.id !== 'number') { reloadSoon(); return; }
  const entry = currentTab === 'queue' ? liveCards.get(ev.id) : null;
  const knownStage = entry ? entry.job.stage : seenStage.get(ev.id);
  if (typeof ev.stage === 'string' && ev.status === 'RUNNING') seenStage.set(ev.id, ev.stage);
  else seenStage.delete(ev.id);
  if (entry && entry.node.isConnected && applyJobEvent(entry.job, ev)) {
    // Not under a pressed pointer (the click would be lost); the poll draws it next.
    if (underPress(entry.node)) return;
    // Nor under its open «Περισσότερα ▾» (P19.6): a progress tick would shut it.
    if (menuOpenIn(entry.node)) return;
    const node = activeCard(entry.job);
    // A focused button of the card keeps the focus (P19.10).
    keepFocus(entry.node.parentNode, () => entry.node.replaceWith(node));
    entry.node = node;
    // Keep the reconciler's record of this card in step with what is on screen.
    queueList.cards.set(entry.job.id, { node, sig: queueSig(entry.job) });
    return;
  }
  // A progress tick for a card that is not on screen: the 5 s poll covers it.
  if (ev.status === 'RUNNING' && typeof ev.stage === 'string' && ev.stage === knownStage) return;
  reloadSoon();
}

// The stage each running job was last seen in, to tell a progress tick from a stage change.
const seenStage = new Map();

let liveSource = null;
let liveRetryMs = 5000;
let liveRetryTimer = null;
// `desk=1`: this is an MCR desk (P11.10). The server counts the desks that
// are open, and a held video's approval clock runs only while one is. Only
// the desk says so: the admin panel and the wall board open no such stream.
// A stream the server closed (a restart, a 503, a 403) is opened again after
// 5 s, then at most every 30 s; the approval clock of held videos runs only
// while one is open.
function openLive() {
  liveRetryTimer = null;
  try {
    liveSource = new EventSource('/api/events?desk=1');
  } catch {
    liveSource = null;
    scheduleLive();
    return;
  }
  liveSource.onopen = () => { liveRetryMs = 5000; };
  liveSource.onmessage = onLiveMessage;
  // Any error: close this one and open a new one on our own back-off, so
  // there is one stream at a time and no browser retry to race.
  liveSource.onerror = () => { liveSource.close(); liveSource = null; scheduleLive(); };
}
function scheduleLive() {
  if (liveRetryTimer) return;
  liveRetryTimer = setTimeout(openLive, liveRetryMs);
  liveRetryMs = Math.min(liveRetryMs * 2, 30000);
}
openLive();
// Events are an accelerator; the poll stays the source of truth (new, requeued
// and reaped jobs and health changes send none), so it never depends on the stream.
// A hidden tab skips the lists (refresh); shown again, it catches up at once.
document.addEventListener('visibilitychange', () => { if (!document.hidden) refresh(); });
setInterval(reloadAll, 5000);
reloadAll();
