/* The checks of player_browser_tests.rs for the desk's, the panel's and the
 * journalist's page (P27.2), run by a real browser on the shipped pages and
 * modules. The server is faked (`server`, below), also for the pages opened in
 * a frame. Each check is `[name, async () => …]`; a throw is a failure. */

import * as desk from '/static/desk.js?v=47';
import * as notify from '/static/notify.js?v=42';
import { syncApproval } from '/static/approval.js?v=42';
import { confirmDialog, dialogOpen } from '/static/dialog.js?v=30';
import { clearNews, toast } from '/static/toast.js?v=30';
import { t, tn } from '/static/text.js?v=28';

const same = (got, want, what = '') => {
  const [a, b] = [JSON.stringify(got), JSON.stringify(want)];
  if (a !== b) throw new Error(`${what}: got ${a}, want ${b}`);
};
const ok = (yes, what) => { if (!yes) throw new Error(what); };
const sleep = (ms) => new Promise((r) => { setTimeout(r, ms); });
const until = async (test, what) => {
  for (let i = 0; i < 100; i += 1) { if (test()) return; await sleep(50); }
  throw new Error(`never: ${what}`);
};

// ---- the server ----------------------------------------------------------- //
/** `METHOD /path` (no query) -> the answer, or a function of the request; anything else is a 404. */
let server = {};
window.fakeFetch = async (path, init = {}) => {
  const at = new URL(path, location.origin);
  let r = server[`${init.method || 'GET'} ${at.pathname}`];
  if (typeof r === 'function') r = await r({ query: at.searchParams, body: init.body ? JSON.parse(init.body) : null });
  if (r === undefined) r = { status: 404, error: { code: 'NOT_FOUND', message: 'none' } };
  return new Response(JSON.stringify(r), { status: r.error ? r.status : 200 });
};
window.fetch = window.fakeFetch;

// ---- a page in a frame ------------------------------------------------------ //
/** The shipped page in a frame of that size; `still`: without its module. */
async function page(name, { width = 1366, height = 768, hash = '', still = false } = {}) {
  const frame = document.createElement('iframe');
  frame.style.cssText = `position:absolute;left:0;top:0;border:0;width:${width}px;height:${height}px`;
  frame.src = `/page/${name}${still ? '?still=1' : ''}${hash}`;
  const loaded = new Promise((r) => { frame.addEventListener('load', r, { once: true }); });
  document.body.append(frame);
  await loaded;
  return { doc: frame.contentDocument, win: frame.contentWindow, $: (s) => frame.contentDocument.querySelector(s), close: () => frame.remove() };
}
const box = (n) => n.getBoundingClientRect();

// ---- jobs ---------------------------------------------------------------------- //
const SINCE = '2026-12-29T00:00:00.000Z';
const job = (id, more = {}) => ({
  id, url: `https://news.example/video/${id}`, slug: `${id}_PAPADOPOULOS_THEMA`, journalist: 'PAPADOPOULOS', index_str: String(id),
  status: 'REQUIRES_REVIEW', stage: 'EXTRACT', progress: 0, created_at: '2026-12-29T08:00:00.000Z', updated_at: '2026-12-29T08:10:00.000Z', ...more,
});
/** A delivered video; `mailOf`: a mail of today with these videos. */
const delivered = (id, more = {}) => job(id, { status: 'COMPLETED', stage: 'DONE', file_path: `D:\\watch\\${id}_THEMA.mxf`, ...more });
const mailOf = (jobs, more = {}) => ({
  kind: 'mail', key: '<m1@news.example>', at: new Date().toISOString(), subject: 'THEMATA', from_name: 'N. Papadopoulos', from_address: 'n@news.example',
  journalist: 'PAPADOPOULOS', how: null, outcome: 'JOBS', preview: '', attachments: 0, jobs, removed: 0, archived_jobs: 0, mail_archived: false,
  ingested: 0, open_links: 0, other_links: 0, advice: null, dismissed: null, today: true, ...more,
});
const status = (n, more = {}) => ({ checks: {}, queue: { waiting_today: n, waiting_older: 0, oldest_today_at: null, today_since: SINCE, ...more } });
/** A video that waits for approval, in its mail: `held` is its file. */
const heldFile = (sha256, more = {}) => ({ sha256, bytes: 1, duration: 60, created_at: SINCE, expires_at: null, preview: { video: true, contact: true }, ...more });
const heldJob = (id, more = {}) => job(id, { status: 'AWAITING_APPROVAL', stage: 'DONE', held: heldFile('a1'), repair: null, place: { link: null, parent: null, shared: false }, ...more });
/** The desk with one mail opened, whose videos are `jobsOf()`; `mailsOf()`: how many mails the list has. */
async function heldMail(jobsOf, mailsOf = () => 1) {
  const mails = [mailOf([]), mailOf([], { key: '<m2@news.example>', at: new Date(Date.now() + 60000).toISOString(), urgent: true })].map((m) => ({ ...m, state: 'approval', section: 'needs' }));
  server = {
    'GET /api/system/status': status(0),
    'GET /api/mails': () => ({ entries: mails.slice(0, mailsOf()).reverse().map((m) => ({ ...m, jobs: jobsOf() })), counts: { all: 1 }, total: 1, page: 1, pages: 1, per_page: 25 }),
    'GET /api/mails/view': () => ({ ...mails[0], links: [], attachments: [], offers: [], notes: [], text: [], next_index: '9', received_at: SINCE, jobs: jobsOf() }),
    'GET /api/jobs': ({ query }) => ({ jobs: query.get('view') === 'approval' ? jobsOf() : [], total: 0, counts: {} }),
  };
  for (const j of jobsOf()) server[`GET /api/jobs/${j.id}`] = { job: j, events: [] };
  const p = await page('mcr.html', { hash: '#email' });
  await until(() => p.$('.mail-head'), 'the mail');
  p.$('.mail-head').click();
  await until(() => p.$('.rail .jcard'), 'its videos');
  p.card = (id) => p.$(`.rail .jcard[data-job="${id}"]`);
  p.act = (id, act) => p.card(id).querySelector(`[data-act="${act}"]`);
  return p;
}
/** What the desk said of videos that need a person, since it was last asked. */
const told = () => {
  const said = [...document.querySelectorAll('.toast.news .toast-text')].map((n) => n.firstChild.textContent);
  clearNews('review');
  return said;
};
/** The status answer with `n` waiting; what the desk says of it. */
const polled = (n) => { notify.watchStatus(status(n)); return told(); };
const rang = (n) => [tn('notify.needs', n)];

const pointer = (node, detail) => {
  node.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, detail }));
  node.dispatchEvent(new PointerEvent('pointerup', { bubbles: true, detail }));
  node.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, detail }));
};
const overlay = () => document.querySelector('.dlg-overlay');
const escape = () => document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));

export const checks = [
  // 1.
  ['the header stays on screen however far the page scrolls', async () => {
    for (const name of ['mcr.html', 'user.html', 'admin.html']) {
      const p = await page(name, { still: true });
      const long = p.doc.createElement('div');
      long.style.height = '6000px';
      (p.$('#inbox-list') || p.$('[data-section="settings"]') || p.$('main')).append(long);
      const section = p.$('[data-section="settings"]');
      if (section) section.hidden = false;
      p.win.scrollTo(0, 3500);
      ok(p.win.scrollY === 3500, `${name} does not scroll`);
      same(Math.round(box(p.$('.topbar')).top), 0, `${name}: the header`);
      const under = box(p.$('.topbar')).bottom;
      if (name === 'mcr.html') same(Math.round(box(p.$('.tabs')).top), Math.round(under), 'the tabs');
      if (name === 'admin.html') ok(box(p.$('.admin-nav')).top >= under, 'the header covers the sidebar');
      // The focus goes back to a button up there when a dialog closes: the page stays where it was.
      for (const b of p.doc.querySelectorAll('.topbar :is(a, button), .desk-page .tabs :is(a, button)')) {
        b.focus();
        same(p.win.scrollY, 3500, `${name}: the focus on #${b.id} moved the page`);
      }
      p.close();
    }
  }],
  ['a short page still fills the window', async () => {
    for (const name of ['login.html', 'board.html', 'mcr.html', 'user.html', 'admin.html']) {
      const p = await page(name, { still: true });
      ok(box(p.doc.body).height >= 768, `${name}: the body is ${box(p.doc.body).height} px`);
      if (name === 'login.html') {
        const card = box(p.$('.auth-card'));
        ok(Math.abs((card.top + card.bottom) / 2 - 384) < 30, 'the sign-in card is not in the middle');
      }
      p.close();
    }
  }],
  // 2.
  ['the second click of a double click does not close the question it opened', async () => {
    const answer = confirmDialog({ title: 'x', body: 'y', confirm: 'z' });
    // The first press was on the button: nothing of it reached the window behind the box.
    overlay().dispatchEvent(new MouseEvent('click', { bubbles: true, detail: 1 }));
    ok(dialogOpen(), 'a press that began elsewhere closed it');
    pointer(overlay(), 2);
    ok(!overlay().dispatchEvent(new MouseEvent('mousedown', { bubbles: true, cancelable: true, detail: 2 })), 'it takes the focus out of the box');
    ok(dialogOpen(), 'the second click closed it');
    pointer(overlay(), 1);
    ok(!dialogOpen(), 'a click outside does not close it');
    same(await answer, false);
  }],
  // 3.
  ['two offers of one site do not look the same', async () => {
    const base = 'https://www.news.example/politiki/ellada/2026/12/29/enas-poly-makrys-titlos-arthrou-gia-to-idio-thema';
    const a = desk.offerUrl(`${base}/video-1`);
    const b = desk.offerUrl(`${base}/play?id=2`);
    ok(a.startsWith('news.example…') && a.endsWith('/video-1') && b.endsWith('/play?id=2'), `${a} · ${b}`);
    ok(a.length <= 44 && b.length <= 44, 'longer than its line');
    same(desk.offerUrl('https://news.example/v/1#omni-item=3'), 'news.example/v/1');
    const host = desk.offerUrl(`https://${'a'.repeat(70)}.example/${'b'.repeat(70)}/7`);
    ok(host.length <= 44 && host.endsWith('b/7'), `a long host hides the end: ${host}`);
  }],
  // 4.
  ['a one-line card keeps a readable name', async () => {
    for (const width of [330, 378, 520, 1100]) {
      const card = document.createElement('div');
      card.className = 'jcard compact row-done';
      card.style.width = `${width}px`;
      const bit = (cls, text, tag = 'span') => { const n = document.createElement(tag); n.className = cls; n.textContent = text; return n; };
      const top = bit('jc-top', '', 'div');
      const name = bit('jc-name', '01_PAPADOPOULOS_ENA_MAKRY_THEMA_ME_POLLES_LEXEIS.mxf', 'button');
      top.append(bit('tag ok', '✓ 1'), name, bit('badge same-video', 'ίδιο βίντεο'), bit('piece-note', 'κομμάτι 0:30–12:45'), bit('jc-when', '14:05'), bit('badge ok', '✓ Παραδόθηκε'));
      const more = bit('jc-more jc-compact', '', 'div');
      more.append(desk.jobActions(job(1, { status: 'COMPLETED', file_path: 'x' }), { ctx: 'mail', after() {}, otherLink: { open: false, toggle() {} }, rename() {} }));
      card.append(top, more);
      document.body.append(card);
      const probe = bit('jc-name', '', 'span');
      probe.style.cssText = 'position:absolute;width:16ch';
      document.body.append(probe);
      ok(box(name).width >= box(probe).width - 1, `at ${width} px the name is ${Math.round(box(name).width)} px wide`);
      for (const n of [...top.children, more]) ok(box(n).right <= box(card).right + 1, `at ${width} px «${n.textContent.slice(0, 20)}» leaves the card`);
      if (width === 1100) ok(box(more).top < box(top).bottom, 'with room, the actions left the line');
      card.remove();
      probe.remove();
    }
  }],
  // 5. (and 3. on the page)
  ['the offers are one line until asked for, and stay as the operator left them', async () => {
    const link = (n) => ({ url: `https://news.example/politiki/ellada/2026/12/29/enas-poly-makrys-titlos-arthrou/video-${n}`, index_str: `1${n}` });
    let offers = [link('B'), link('C')];
    const live = () => ({ jobs: [job(1, { status: 'PENDING', stage: 'QUEUED', candidates_json: JSON.stringify(offers) })], total: 1, counts: {} });
    server = { 'GET /api/jobs': ({ query }) => (query.get('view') === 'late' ? { jobs: [], total: 0 } : live()), 'GET /api/system/status': status(0) };
    const p = await page('mcr.html', { hash: '#queue' });
    await until(() => p.$('#article-offers button'), 'the offers');
    const bar = () => p.$('#article-offers button[aria-expanded]');
    ok(bar(), 'no line that opens them');
    const rows = () => [...p.doc.querySelectorAll('#article-offers .offer-row')].filter((n) => n.offsetParent);
    ok(bar().getAttribute('aria-expanded') === 'false' && rows().length === 0, 'they are open at the start');
    ok(bar().textContent.includes(t('offers.title', { n: 2 })), `no count: ${bar().textContent}`);
    ok(box(p.$('#article-offers')).height < 60, 'the shut list is more than a line');
    bar().focus();
    bar().click();
    ok(bar().getAttribute('aria-expanded') === 'true' && rows().length === 2, 'they do not open');
    ok(p.doc.activeElement === bar(), 'the focus left the line');
    const urls = rows().map((r) => r.querySelector('.job-url'));
    ok(urls[0].textContent.endsWith('video-B') && urls[1].textContent.endsWith('video-C') && urls[0].scrollWidth <= urls[0].clientWidth, `they look the same: ${urls.map((u) => u.textContent)}`);
    same(urls[0].title, offers[0].url, 'the whole address');
    const before = bar();
    await sleep(5500);
    ok(bar() === before, 'an unchanged poll draws them again');
    offers = [...offers, link('D')];
    await until(() => rows().length === 3, 'the new offer');
    ok(bar().getAttribute('aria-expanded') === 'true' && p.doc.activeElement === bar(), 'a new offer shut the list, or took the focus');
    bar().click();
    ok(rows().length === 0, 'they do not shut');
    p.close();
  }],
  // 6. and 9.
  ['the panel never scrolls sideways, and its folder test speaks Greek', async () => {
    server = {
      'GET /api/admin/settings': { setup_completed: true, setup_mode: 'it', watchfolder_path: 'D:\\old', web_port: 8080 },
      'POST /api/admin/settings/watchfolder/test': ({ body }) => (body.path === 'D:\\ok'
        ? { ok: true, code: 'OK', params: {}, account: 'STATION\\ingest', message: 'OK: this service can create files there.' }
        : { ok: false, code: 'NO_FOLDER', params: { path: body.path }, account: 'STATION\\ingest', message: 'The folder does not exist.' }),
      'POST /api/admin/settings/watchfolder': { status: 400, error: { code: 'DENIED', message: 'Access denied', params: { path: 'D:\\ok', account: 'STATION\\ingest' } } },
    };
    const p = await page('admin.html', { hash: '#settings' });
    await until(() => p.$('#wf-test'), 'the settings');
    await sleep(500);
    const [path, test, result] = ['#wf-path', '#wf-test', '#wf-result'].map(p.$);
    const greek = await p.win.eval("import('/static/admin-text.js?v=31')");
    const type = (text) => { path.value = text; path.dispatchEvent(new p.win.Event('input', { bubbles: true })); };
    type('D:\\none');
    test.click();
    await sleep(50);
    same(result.textContent.split('\n')[0], greek.t('admin.probe.NO_FOLDER', { path: 'D:\\none' }), 'a refused test');
    type('D:\\ok');
    same(result.textContent, '', 'the old error stays while typing');
    test.click();
    await sleep(50);
    same(result.textContent.split('\n')[0], greek.t('admin.probe.OK'), 'a passed test');
    p.$('#wf-save').click();
    await sleep(50);
    same(result.textContent, greek.t('admin.probe.DENIED', { path: 'D:\\ok', account: 'STATION\\ingest' }), 'a refused save');

    for (const name of ['overview', 'settings', 'people', 'sites', 'maintenance']) {
      p.win.location.hash = `#${name}`;
      await sleep(500);
      const section = p.$(`[data-section="${name}"]`);
      ok(!section.hidden, `${name} did not open`);
      const cards = [...section.querySelectorAll('.card.flush')];
      for (const body of section.querySelectorAll('.card.flush tbody')) {
        const row = p.doc.createElement('tr');
        const cell = p.doc.createElement('td');
        cell.innerText = 'x';
        cell.style.cssText = 'min-width:1400px';
        row.append(cell);
        body.append(row);
      }
      await sleep(100);
      same(p.doc.documentElement.scrollWidth, p.doc.documentElement.clientWidth, `${name}: the page's width`);
      for (const card of cards.filter((c) => c.querySelector('tbody'))) {
        ok(card.scrollWidth > card.clientWidth && ['auto', 'scroll'].includes(p.win.getComputedStyle(card).overflowX), `${name}: a table cut off`);
        same(card.tabIndex, 0, `${name}: a scrolling table out of the keyboard's reach`);
      }
    }
    p.close();
  }],
  // 7a.
  ['the last row can be scrolled clear of the messages', async () => {
    const p = await page('mcr.html', { still: true });
    ok(parseFloat(p.win.getComputedStyle(p.$('main')).paddingBottom) >= 300, 'no room under the list');
    p.close();
  }],
  // 7b.
  ['the videos this page brought back make no alarm, any other does', async () => {
    polled(5);
    same(polled(6), rang(1), 'without an act of its own');
    // Rejected (3 fewer), then taken back.
    let before = notify.waitingNow();
    polled(3);
    notify.expectOwn(3, before);
    same(polled(6), [], 'its own');
    same(polled(7), rang(1), 'the next one');
    // Another video came with them.
    before = notify.waitingNow();
    polled(4);
    notify.expectOwn(3, before);
    same(polled(9), rang(2), 'more than its own');
    // Taken back before the desk ever saw them go: no rise is coming, so nothing is expected.
    notify.expectOwn(3, notify.waitingNow());
    same(polled(10), rang(1), 'an undo between two polls swallowed another video');
    // Expected, but the rise was hidden by other videos leaving: not kept for later ones.
    before = notify.waitingNow();
    polled(8);
    notify.expectOwn(2, before);
    polled(8);
    polled(8);
    same(polled(9), rang(1), 'a left-over allowance swallowed another video');
  }],
  ['the allowance is used up, and dropped after its time', () => {
    const own = { n: 3, until: 1000, answers: 2 };
    same(notify.afterOwn(own, 2, 500), { rise: 0, own: { n: 1, until: 1000, answers: 1 } });
    same(notify.afterOwn(own, 5, 500).rise, 2);
    same(notify.afterOwn(own, 0, 500).own.n, 3);
    same(notify.afterOwn(own, 2, 1000), { rise: 2, own: { n: 0, until: 1000, answers: 1 } }, 'too late');
    same(notify.afterOwn({ ...own, answers: 0 }, 2, 500).rise, 2, 'too many answers');
  }],
  ['only today\'s videos that need a person are expected back', async () => {
    desk.setToday(status(0).queue);
    const old = { created_at: '2026-12-27T08:00:00.000Z' };
    same(desk.waitsToday([job(1), job(2, { status: 'FAILED' }), job(3, { status: 'CANCELLED' }), job(4, { status: 'AWAITING_APPROVAL' }), job(5, old), job(6, { ...old, retry_from: '2026-12-29T09:00:00.000Z' })]), 3);
    desk.setToday(null);
    same(desk.waitsToday([job(1)]), 0, 'an older server');
    desk.setToday(status(0).queue);
    // A removal and its «Αναίρεση», through the page's own act.
    server = { 'POST /api/jobs/1/remove': { was: 'REQUIRES_REVIEW' }, 'POST /api/jobs/1/restore': {} };
    polled(4);
    await desk.removeJob(job(1), () => {});
    polled(3);
    [...document.querySelectorAll('[data-act="undo"]')].pop().click();
    await sleep(50);
    same(polled(4), [], 'its own removal taken back');
    same(polled(5), rang(1), 'the next video');
    // A video shown again from the removed ones.
    await desk.restoreJob(job(1), () => {});
    same(polled(7), rang(1), 'restored with another');
    // Restored and tried again before the desk saw it wait: no rise of it comes, and the next one is news.
    server['POST /api/jobs/1/retry'] = {};
    await desk.restoreJob(job(1), () => {});
    await desk.retryJob(job(1), () => {});
    same(polled(8), rang(1), 'a video tried again left its allowance to another');
  }],
  // 8.
  ['a cancelled approval gives the focus back to its button', async () => {
    const root = document.createElement('div');
    const list = document.createElement('div');
    list.className = 'ap-list';
    root.append(list);
    document.body.append(root);
    const held = { sha256: 'a', duration: 60, preview: {}, expires_at: null };
    const make = (tag) => document.createElement(tag);
    syncApproval(root, [job(9, { status: 'AWAITING_APPROVAL', slug: `9_${'MAKRYONOMA'.repeat(20)}`, held })], {
      mailLink: () => null, historyPanel: () => [make('button'), make('div')], finish: async () => {}, refresh() {},
    });
    const approve = [...root.querySelectorAll('button')].find((b) => b.textContent === t('approval.approve'));
    for (const how of ['escape', 'no']) {
      approve.focus();
      approve.click();
      await sleep(50);
      ok(dialogOpen(), 'it does not ask');
      const dlg = document.querySelector('.dlg');
      ok(dlg.scrollWidth <= dlg.clientWidth, `the name leaves the window: ${dlg.scrollWidth} > ${dlg.clientWidth}`);
      if (how === 'escape') escape(); else dlg.querySelector('.dlg-actions button').click();
      await sleep(50);
      ok(!dialogOpen() && !approve.disabled, 'it did not close');
      ok(document.activeElement === approve, `after ${how} the focus is on ${document.activeElement.tagName}`);
    }
    root.remove();
  }],
  // 10.
  ['only a video that waits or runs has a stage', async () => {
    server = { 'GET /api/jobs/mine': { jobs: [job(1, { status: 'CANCELLED', stage: 'QUEUED' }), job(2, { status: 'PENDING', stage: 'QUEUED' }), job(3, { status: 'RUNNING', stage: 'DOWNLOAD' }), job(4)] } };
    const p = await page('user.html');
    await until(() => p.doc.querySelectorAll('#my-jobs .job-name').length === 4, 'the list');
    const stages = [...p.doc.querySelectorAll('#my-jobs > .card')].map((c) => c.textContent.includes(t('user.stage', { text: '' }).trim()));
    same(stages, [false, true, true, false]);
    p.close();
  }],
  // P27.3, «Ingest στο Dalet».
  ['a press takes away the red message of its own videos, and says the name Dalet got', async () => {
    const red = () => [...document.querySelectorAll('.toast.bad .toast-text')].map((n) => n.textContent);
    const press = (id) => desk.copyJob(delivered(id), () => {});
    const refused = { status: 409, error: { code: 'BUSY', message: 'busy' } };
    let end = { state: 'failed', code: 'NO_SPACE', ingested: false };
    const starts = (id) => ({ status: 'started', kind: 'started', name: `${id}_THEMA.mxf` });
    server = {
      'POST /api/jobs/21/ingested': starts(21),
      'POST /api/jobs/22/ingested': starts(22),
      'GET /api/jobs/ingest-state': ({ query }) => ({ jobs: query.get('ids').split(',').map((id) => ({ id: Number(id), name: `${id}_THEMA.mxf`, copied_as: null, ...end })) }),
    };
    desk.setIngestCopy(true);
    toast('another', 'bad');
    await press(21);
    await press(22);
    const why = (id) => `${id}_THEMA.mxf: ${desk.copyWhy('NO_SPACE')}`;
    await until(() => red().length === 3, 'both failures');
    same(red().sort(), [why(21), why(22), 'another'].sort());
    end = { state: 'done', code: null, ingested: true, copied_as: '21_THEMA_2.mxf' };
    await press(21);
    same(red().sort(), [why(22), 'another'].sort(), 'as the new press starts');
    const said = () => [...document.querySelectorAll('.undo .rc-text')].map((n) => n.textContent);
    await until(() => said().includes(t('desk.dalet.done_as', { as: '21_THEMA_2.mxf' })), 'the name in Dalet');
    same(red().sort(), [why(22), 'another'].sort(), 'after it succeeded');
    // Two of a mail refused in one message: a press on one leaves what was said of the other.
    const no = (id, message = 'gone') => ({ id, code: 'MISSING', name: `${id}.mxf`, message });
    await desk.followCopies([no(21), no(24, 'other'), no(23)], { nameOf: String, after() {}, answer() {} });
    ok(red().includes('21.mxf, 23.mxf: gone · 24.mxf: other'), `each is told, one reason once: ${red()}`);
    await press(21);
    same(red().sort(), [why(22), '24.mxf: other · 23.mxf: gone', 'another'].sort(), 'the others of the mail');
    server['POST /api/jobs/22/ingested'] = refused;
    await press(22);
    same(red(), ['another', '24.mxf: other · 23.mxf: gone', `${desk.deliveredName(delivered(22))}: busy`], 'a refused press');
    for (const close of document.querySelectorAll('.toast.bad .toast-close')) close.click();
    desk.setIngestCopy(false);
  }],
  ['the button after a copy that did not move says that it only moves', () => {
    const title = (more) => desk.jobActions(delivered(23, more), { ctx: 'completed', after() {} }).querySelector('[data-act="ingest"]').title;
    desk.setIngestCopy(true);
    same(title({ ingest_copy_state: 'done', ingest_copy_code: 'MOVE_IN_USE' }), t('desk.dalet.title_move'));
    same(title({ ingest_copy_state: 'failed', ingest_copy_code: 'SIZE' }), t('desk.dalet.title'));
    desk.setIngestCopy(false);
    same(title({ ingest_copy_state: 'done', ingest_copy_code: 'MOVE_IN_USE' }), t('desk.ingest.title'), 'switched off');
  }],
  ['after «Άκυρο» the focus is on the same button of the card, or of the mail, drawn again', async () => {
    const asks = { code: 'ALREADY_COPIED', message: 'x', name: '31_THEMA.mxf', at: '2026-12-29T08:00:00.000Z' };
    let draws = 0;
    const mail = mailOf([delivered(31)], { state: 'done', section: 'ready', to_ingest: 1 });
    server = {
      'GET /api/system/status': { ...status(0), ingest_copy: true },
      'GET /api/jobs': () => { draws += 1; return { jobs: [delivered(31, { updated_at: new Date(1.8e12 + draws).toISOString() })], total: 1, counts: {} }; },
      'GET /api/mails': () => ({ entries: [mail], counts: { all: 1 }, total: 1, page: 1, pages: 1, per_page: 25 }),
      'POST /api/jobs/31/ingested': { status: 409, error: { code: asks.code, message: asks.message }, name: asks.name, at: asks.at },
      'POST /api/mails/ingested': { status: 'ok', jobs: [{ id: 31, ...asks }] },
    };
    for (const [hash, row] of [['#completed', '#completed-body [data-job="31"]'], ['#email', '#inbox-list .mail']]) {
      const p = await page('mcr.html', { hash });
      const button = () => p.$(`${row} [data-act="ingest"]`);
      const label = hash === '#email' ? t('mail.dalet.button', { n: 1 }) : t('action.ingest_copy');
      await until(() => button() && button().textContent === label, `${hash}: the button`);
      const old = button();
      old.focus();
      old.click();
      await until(() => p.$('.dlg'), `${hash}: the question`);
      await until(() => button() !== old, `${hash}: the list drawn again behind it`);
      p.$('.dlg-actions button').click();
      await sleep(50);
      ok(!p.$('.dlg') && !button().disabled, `${hash}: it did not close`);
      ok(p.doc.activeElement === button(), `${hash}: the focus is on ${p.doc.activeElement.outerHTML.slice(0, 80)}`);
      p.close();
    }
  }],
  ['a video on its way to Dalet is counted once in its mail\'s status', async () => {
    const copies = [41, 42, 43].map((id) => delivered(id, { ingest_copy_state: 'running' }));
    const done = [44, 45].map((id) => delivered(id));
    const sum = (key, n) => tn(key, n);
    for (const [name, jobs, more, want] of [
      ['needs MCR', [...copies, ...done, job(46, { status: 'FAILED' })], { state: 'attention', section: 'needs', to_ingest: 5 }, [sum('mail.dalet.sum.running', 3), sum('mail.sum.done', 2)]],
      ['needs MCR, all on their way', [...copies, job(46, { status: 'FAILED' })], { state: 'attention', section: 'needs', to_ingest: 3 }, [sum('mail.dalet.sum.running', 3)]],
      ['active', [...copies, ...done, job(46, { status: 'PENDING', stage: 'QUEUED' })], { state: 'active', section: 'active', to_ingest: 5 }, [sum('mail.dalet.sum.running', 3), sum('mail.sum.done', 2)]],
      ['ready', [...copies, ...done, delivered(46, { status: 'COMPLETED_MANUAL' })], { state: 'done', section: 'ready', to_ingest: 5 }, [sum('mail.dalet.sum.running', 3), sum('mail.sum.settled', 1)]],
    ]) {
      server = {
        'GET /api/system/status': { ...status(0), ingest_copy: true },
        'GET /api/mails': { entries: [mailOf(jobs, more)], counts: { all: 1 }, total: 1, page: 1, pages: 1, per_page: 25 },
      };
      const p = await page('mcr.html', { hash: '#email' });
      await until(() => p.$('#inbox-list .mail .mail-more'), `${name}: the row`);
      same([...p.doc.querySelectorAll('#inbox-list .mail .mail-more .sum-part')].map((n) => n.lastChild.textContent), want, name);
      if (name === 'ready') ok(p.$('#inbox-list .mail .mail-sum').textContent.includes(t('mail.sum.ready', { n: 2, total: 6 })), 'the ready ones');
      p.close();
    }
  }],
  // P28.3, a held video in the opened mail.
  ['a held video opens its preview in the mail, one at a time, and nothing is loaded before', async () => {
    const jobs = [heldJob(51, { held: heldFile('a1', { why: 'no_sound' }) }), heldJob(52, { held: heldFile('b1', { why: 'not_known_here' }) })];
    const p = await heldMail(() => jobs);
    const loads = () => p.win.performance.getEntriesByType('resource').filter((r) => r.name.includes('/preview/')).length;
    ok(!p.$('.rail video, .rail audio, .rail img') && loads() === 0, 'a closed card loads its preview');
    ok(p.card(51).textContent.includes(t('approval.why.no_sound')), 'the card does not say why');
    ok(!p.card(52).textContent.includes('approval.why') && !p.card(52).querySelector('.jc-hint'), 'an unknown reason is a line');
    same([...p.card(51).querySelectorAll('.held-panel button')].map((b) => b.textContent), [t('action.preview'), t('approval.approve'), t('desk.wrong.button')], 'the buttons');
    p.act(51, 'held-preview').click();
    const [video, sheet] = ['video', '.ap-sheet'].map((s) => p.card(51).querySelector(s));
    ok(video.getAttribute('src') === '/api/jobs/51/preview/video' && sheet.getAttribute('src') === '/api/jobs/51/preview/contact', 'not its preview');
    ok(box(sheet).top >= box(video).bottom && box(video).width > 200, 'the sheet is not under the video');
    same(p.act(51, 'held-preview').getAttribute('aria-expanded'), 'true');
    video.muted = true;
    await video.play();
    // The other card, by its name: the first one stops and lets go of its file.
    p.card(52).querySelector('.jc-name').click();
    ok(video.paused && !video.isConnected && !video.hasAttribute('src'), 'the first preview goes on');
    same(p.doc.querySelectorAll('.rail video').length, 1, 'previews open');
    const other = p.card(52).querySelector('video');
    other.muted = true;
    await other.play();
    p.$('.tab[data-tab="queue"]').click();
    ok(other.paused, 'it plays behind another tab');
    p.$('.tab[data-tab="email"]').click();
    await other.play();
  p.$('.mail-head').click();
    ok(other.paused && !other.hasAttribute('src'), 'it plays in a closed mail');
    p.close();
  }],
  ['a redraw leaves a video that plays alone; another file takes its place', async () => {
    const mine = heldJob(51, { place: { link: null, parent: null, shared: false } });
    let jobs = [mine];
    let mails = 1;
    const p = await heldMail(() => jobs, () => mails);
    p.act(51, 'held-preview').click();
    const video = p.card(51).querySelector('video');
    let pauses = 0;
    video.addEventListener('pause', () => { pauses += 1; });
    // Out of the page, even for a moment: a full screen would end and the focus on it would go.
    let taken = 0;
    new p.win.MutationObserver((all) => { taken += all.flatMap((m) => [...m.removedNodes]).filter((n) => n.contains(video)).length; })
      .observe(p.$('#inbox-list'), { childList: true, subtree: true });
    video.muted = true;
    await video.play();
    video.currentTime = 20;
    await until(() => !video.seeking && video.currentTime >= 20, 'the seek');
    const goesOn = (what) => {
      ok(p.card(51).querySelector('video') === video, `${what}: another video`);
      ok(!video.paused && pauses === 0, `${what}: it stopped`);
      same(taken, 0, `${what}: taken out of the page`);
      ok(video.currentTime >= 20, `${what}: it jumped to ${video.currentTime}`);
    };
    // Its own card is drawn again, a video is added before it, and a newer mail comes above; the operator is elsewhere.
    p.doc.activeElement.blur();
    mails = 2;
    jobs = [heldJob(50), { ...mine, slug: '51_ALLO_ONOMA' }, job(53, { status: 'RUNNING', stage: 'DOWNLOAD', progress: 10, place: mine.place })];
    await sleep(5500);
    await until(() => p.card(53) && p.card(51).textContent.includes('ALLO_ONOMA') && p.doc.querySelectorAll('.mail').length === 2, 'the new data');
    goesOn('new data');
    // The focus on one of its buttons stays there.
    p.act(51, 'approve').focus();
    jobs = [{ ...jobs[1], slug: '51_TRITO_ONOMA' }, jobs[2]];
    await sleep(5500);
    await until(() => !p.card(50) && p.card(51).textContent.includes('TRITO_ONOMA'), 'the next data');
    goesOn('the next data');
    ok(p.doc.activeElement === p.act(51, 'approve'), 'the focus moved');
    // The repair made another file: the old one is not what «Κατέβασμα» would send, nor what was seen.
    jobs = [{ ...jobs[0], held: heldFile('a2') }, jobs[1]];
    await sleep(5500);
    await until(() => p.card(51).querySelector('video') !== video, 'the new file');
    ok(p.card(51).querySelector('video') && !video.hasAttribute('src'), 'the new file is not shown, or the old one is kept');
    p.act(51, 'approve').click();
    await until(() => p.$('.dlg'), 'the question about a file that took the place of the one seen');
    p.close();
  }],
  ['«Κατέβασμα» in the mail sends the file\'s sha once, asks only with the preview shut, and a 409 is told', async () => {
    const sent = [];
    let answer = () => ({});
    let jobs = [heldJob(51)];
    const p = await heldMail(() => jobs);
    server['POST /api/jobs/51/approve'] = async ({ body }) => { sent.push(body); await sleep(100); return answer(); };
    const approve = () => p.act(51, 'approve');
    approve().click();
    await sleep(50);
    ok(p.$('.dlg') && sent.length === 0, 'with the preview shut it does not ask');
    ok(!p.$('.dlg').textContent.includes('Dalet'), 'the question speaks of Dalet');
    p.$('.dlg-actions button').click();
    await sleep(50);
    ok(p.doc.activeElement === approve() && !approve().disabled && sent.length === 0, 'after «Άκυρο»');
    p.act(51, 'held-preview').click();
    answer = () => ({ status: 409, error: { code: 'CONFLICT', message: 'x' } });
    approve().click();
    approve().click();
    ok(!p.$('.dlg') && approve().disabled, 'with the preview open it asks, or takes a second press');
    await until(() => [...p.doc.querySelectorAll('.toast.bad .toast-text')].some((n) => n.textContent === t('approval.changed')), 'the 409');
    await until(() => !approve().disabled, 'the button back on');
    same(sent, [{ sha256: 'a1' }], 'the first press');
    answer = () => { jobs = [{ ...jobs[0], status: 'RUNNING', stage: 'DELIVER', held: null }]; return {}; };
    approve().click();
    await until(() => p.card(51) && !p.card(51).querySelector('.held-panel'), 'the panel gone');
    same(sent, [{ sha256: 'a1' }, { sha256: 'a1' }], 'the second press');
    ok(!p.card(51).querySelector('video'), 'a video that was sent is still shown');
    ok(p.doc.activeElement === p.card(51).querySelector('.jc-name'), `the focus is on ${p.doc.activeElement.outerHTML.slice(0, 80)}`);
    p.close();
  }],
  ['the chip and «Όλα τα στοιχεία» lead to the approval card, which says why too', async () => {
    for (const from of ['.badge.approval[type="button"]', '[data-act="details"]']) {
      const jobs = [heldJob(51, { held: heldFile('a1', { why: 'picture_only' }) })];
      const p = await heldMail(() => jobs);
      if (from.includes('details')) p.act(51, 'held-preview').click();
      p.card(51).querySelector(from).click();
      await until(() => p.$('#approval-section .ap-card') && p.doc.activeElement === p.$('#approval-section .ap-card'), `${from}: the card`);
      ok(p.$('.ap-card .ap-why').textContent === t('approval.why.picture_only'), 'the approval card does not say why');
      p.close();
    }
  }],
  ['a video from a new player says so where it is opened, and never forces its card open', async () => {
    const auto = (more, repair) => delivered(61, { repair: { auto_delivered: true, by: 'player', source_host: 'player.example', recipe_approvals: 0, wrong_video: false, ...repair }, ...more });
    const words = (j) => { const n = desk.autoDeliveredNode(j, () => {}); return n && n.firstChild.textContent; };
    same(words(auto()), t('desk.auto.player', { host: 'player.example' }));
    same([words(auto({ ingested_at: SINCE })), words(auto({ done_at: SINCE }))], [null, null], 'after ingest or done');
    const wrong = desk.autoDeliveredNode(auto({ done_at: SINCE }, { wrong_video: true }), () => {});
    ok(wrong && wrong.querySelector('.badge.bad').textContent === t('desk.auto.player_wrong') && !wrong.querySelector('button'), 'a wrong video does not say so');
    same(words(auto({}, { by: 'recipe' })), t('desk.auto.note_none'), 'no approvals');
    same(words(auto({}, { by: 'recipe', recipe_approvals: 5 })), t('desk.auto.note', { n: 5 }));
    same(words(auto({}, { by: undefined, recipe_approvals: 5, wrong_video: true })), t('desk.auto.note', { n: 5 }), 'an older server');
    let jobs = [{ ...auto(), place: heldJob(1).place }];
    let presses = 0;
    const p = await heldMail(() => jobs);
    server['POST /api/jobs/61/wrong-video'] = () => { presses += 1; jobs = [{ ...jobs[0], repair: { ...jobs[0].repair, wrong_video: true } }]; return {}; };
    ok(p.card(61).classList.contains('compact') && !p.card(61).querySelector('.auto-delivered'), 'it is not one line');
    p.card(61).querySelector('.jc-name').click();
    const note = p.card(61).querySelector('.auto-delivered');
    ok(note && [...note.children].every((n) => box(n).right <= box(note).right + 1), 'the open card has no note, or cuts it');
    note.querySelector('button').click();
    await until(() => p.$('.dlg'), 'the question');
    ok(p.$('.dlg').textContent.includes(t('desk.wrong.player.body1')) && !p.$('.dlg').textContent.includes('Dalet'), p.$('.dlg').textContent);
    p.$('.dlg .btn-danger').click();
    await until(() => p.card(61).querySelector('.auto-delivered .badge.bad') && !p.card(61).querySelector('.auto-delivered button'), 'the note says it is wrong');
    same(presses, 1);
    p.close();
  }],
];

export async function run() {
  const failed = [];
  for (const [name, check] of checks) {
    try { await check(); } catch (e) { failed.push(`${name}: ${e.message}`); }
    if (dialogOpen()) escape();
  }
  return failed;
}
