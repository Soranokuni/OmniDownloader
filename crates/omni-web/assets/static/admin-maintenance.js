/* Admin panel, «Συντήρηση» (P13.5): toolchain, download engine, database,
 * diagnostics, scheduled tasks, benchmarks, the audit log and the mail log.
 * Loaded when the section is first opened. Words by key from
 * admin-text.*.js (P13.6b); what the server reports in its own words (task
 * descriptions, audit messages, error codes) is shown as it comes.
 */

import { api, el, render, toast, fmtTime } from '/static/app.js?v=10';
import { sectionShown } from '/static/admin-common.js?v=28';
import { confirmDialog, formDialog } from '/static/dialog.js?v=26';
import { t } from '/static/admin-text.js?v=27';

/* ------------------------------------------------------------------ *
 * Dependencies
 * ------------------------------------------------------------------ */

let toolsTimer = null;

const megabytes = (n) => `${Math.round((n || 0) / 1048576)} MB`;

function toolRow(tool, busy) {
  const pin = tool.matches_pin === true ? t('admin.tools.pinned')
    : (tool.installed && tool.matches_pin === false ? t('wizard.tools.not_pinned') : null);
  const label = tool.action === 'install' ? t('wizard.tools.install') : t('wizard.tools.repair');
  const lines = [
    el('div', { class: 'spec-row' },
      el('span', {}, tool.name),
      el('span', { class: tool.installed && tool.action !== 'repair' ? 'badge ok' : 'badge bad' },
        tool.installed ? (tool.version || t('admin.tools.does_not_run')) : t('wizard.tools.missing')),
      pin ? el('span', { class: 'note' }, pin) : null,
      tool.action
        ? el('button', {
            class: 'btn', type: 'button', disabled: busy,
            onclick: () => installTool(tool.name, label),
          }, label)
        : null),
  ];
  if (tool.note) lines.push(el('p', { class: 'note' }, tool.note));
  if (tool.running) {
    const r = tool.running;
    const sized = r.bytes_total > 0 && r.stage === 'downloading'
      ? ` ${t('admin.tools.of', { done: megabytes(r.bytes_done), total: megabytes(r.bytes_total) })}` : '';
    lines.push(el('p', { class: 'note' }, `${r.stage}…${sized}`));
  } else if (tool.last_result) {
    lines.push(el('p', { class: tool.last_result.ok ? 'note ok' : 'note bad' }, tool.last_result.message));
  }
  return el('div', { class: 'stack' }, lines);
}

async function loadTools() {
  clearTimeout(toolsTimer);
  let data;
  try {
    data = await api('/api/admin/tools');
  } catch (e) {
    if (e.code !== 'UNAUTHENTICATED') toast(e.message, 'bad');
    render('dependencies', el('p', { class: 'note' }, t('admin.tools.none')));
    return;
  }
  const tools = data.tools || [];
  const busy = Boolean(data.running_tool);
  render('dependencies', tools.map((tool) => toolRow(tool, busy)));
  // Polled only while an install runs.
  if (busy) toolsTimer = setTimeout(loadTools, 2000);
}

async function installTool(name, label) {
  if (!await confirmDialog(t('admin.tools.ask', { action: label, name }), { okLabel: label })) return;
  try {
    await api(`/api/admin/tools/${encodeURIComponent(name)}/install`, { method: 'POST' });
    toast(t('admin.tools.started', { action: label, name }), 'ok');
  } catch (e) {
    toast(e.message, 'bad');
  }
  loadTools();
}

async function loadDependencies() {
  // The toolchain rows (with Install / Repair) come from /api/admin/tools.
  loadTools();

  let data;
  try {
    data = await api('/api/admin/dependencies');
  } catch (e) {
    if (e.code !== 'UNAUTHENTICATED') toast(e.message, 'bad');
    document.getElementById('ytdl-installed').textContent = t('admin.ytdl.unavailable');
    document.getElementById('ytdl-remote').textContent = t('admin.ytdl.unavailable');
    return;
  }

  document.getElementById('ytdl-installed').textContent = data.ytdl_installed || t('admin.ytdl.unknown');
  document.getElementById('ytdl-remote').textContent = data.ytdl_remote || t('admin.ytdl.unknown');

  const note = document.getElementById('ytdl-note');
  if (data.ytdl_update_available) {
    note.textContent = t('admin.ytdl.newer');
    note.className = 'note ok';
  } else {
    note.textContent = t('admin.ytdl.current');
    note.className = 'note';
  }

}

document.getElementById('ytdl-update').addEventListener('click', async (event) => {
  const button = event.currentTarget;
  button.disabled = true;
  button.textContent = t('admin.ytdl.updating');
  try {
    await api('/api/admin/update-ytdl', { method: 'POST' });
    toast(t('admin.ytdl.updated'), 'ok');
    loadDependencies();
  } catch (e) {
    toast(e.message, 'bad');
  } finally {
    button.disabled = false;
    button.textContent = t('admin.ytdl.update');
  }
});

document.getElementById('ytdl-rollback').addEventListener('click', async () => {
  if (!await confirmDialog(t('admin.ytdl.rollback_ask'), { okLabel: t('admin.ytdl.rollback_ok') })) return;
  try {
    await api('/api/admin/rollback-ytdl', { method: 'POST' });
    toast(t('admin.ytdl.rolled_back'), 'ok');
    loadDependencies();
  } catch (e) { toast(e.message, 'bad'); }
});

/* ------------------------------------------------------------------ *
 * Maintenance
 * ------------------------------------------------------------------ */

document.getElementById('purge-btn').addEventListener('click', async () => {
  const days = Number(document.getElementById('purge-days').value);
  if (!await confirmDialog(t('admin.db.purge_ask', { days }), { okLabel: t('admin.db.purge'), danger: true })) return;
  try {
    const result = await api('/api/admin/purge', {
      method: 'POST',
      body: { older_than_days: days },
    });
    toast(t('admin.db.purged', { n: result.purged_count }), 'ok');
    loadLogs();
  } catch (e) { toast(e.message, 'bad'); }
});

document.getElementById('vacuum-btn').addEventListener('click', async () => {
  try {
    await api('/api/admin/vacuum', { method: 'POST' });
    toast(t('admin.db.compacted'), 'ok');
  } catch (e) { toast(e.message, 'bad'); }
});

/* ------------------------------------------------------------------ *
 * Scheduled maintenance
 * ------------------------------------------------------------------ */

const OUTCOME_CLASS = { ok: 'ok', skipped: '', failed: 'bad' };
// Each outcome's word is `admin.tasks.outcome.<outcome>`.
const outcomeWord = (o) => (o in OUTCOME_CLASS ? t(`admin.tasks.outcome.${o}`) : o);

async function loadMaintenance() {
  let tasks = [];
  try {
    const data = await api('/api/admin/maintenance');
    tasks = data.tasks || [];
  } catch (e) {
    if (e.code !== 'UNAUTHENTICATED') toast(e.message, 'bad');
    return;
  }

  if (tasks.length === 0) {
    render('maintenance-body', el('tr', {},
      el('td', { colspan: '5', class: 'empty' }, t('admin.tasks.none'))));
    return;
  }

  render('maintenance-body', tasks.map((task) => el('tr', {},
    el('td', {},
      el('div', { class: 'strong' }, task.name),
      el('div', { class: 'note' }, task.description || ''),
    ),
    el('td', { class: 'num' }, fmtTime(task.next_run)),
    el('td', { class: 'num' }, fmtTime(task.last_run)),
    el('td', {},
      task.last_outcome
        ? el('span', {
            class: `badge ${OUTCOME_CLASS[task.last_outcome] ?? ''}`,
            // The failure reason belongs on hover: the column stays readable
            // and the detail is one gesture away.
            title: task.last_error || '',
          }, outcomeWord(task.last_outcome))
        : el('span', { class: 'note' }, t('admin.tasks.never')),
    ),
    el('td', { class: 'right' },
      el('button', {
        class: 'btn',
        type: 'button',
        onClick: () => runTask(task.name),
      }, t('admin.sites.run_now')),
    ),
  )));
}

async function runTask(name) {
  try {
    const result = await api(`/api/admin/maintenance/${encodeURIComponent(name)}/run`, {
      method: 'POST',
    });
    toast(result.message || t('admin.tasks.scheduled'), 'ok');
    // The scheduler picks it up on its own tick, so re-read shortly after
    // rather than pretending it has already run.
    setTimeout(loadMaintenance, 2000);
  } catch (e) { toast(e.message, 'bad'); }
}

document.getElementById('maintenance-refresh').addEventListener('click', loadMaintenance);

/* ------------------------------------------------------------------ *
 * Audit log
 * ------------------------------------------------------------------ */

const LEVEL_CLASS = { ERROR: 'bad', WARN: 'warn', INFO: '', DEBUG: '' };

async function loadLogs() {
  let logs = [];
  try {
    const data = await api('/api/system/logs');
    logs = data.logs || [];
  } catch (e) {
    if (e.code !== 'UNAUTHENTICATED') toast(e.message, 'bad');
    return;
  }

  if (logs.length === 0) {
    render('logs-body', el('tr', {},
      el('td', { colspan: '4', class: 'empty' }, t('admin.audit.none'))));
    return;
  }

  render('logs-body', logs.map((entry) => el('tr', {},
    el('td', { class: 'num' }, fmtTime(entry.timestamp)),
    el('td', {}, el('span', { class: `badge ${LEVEL_CLASS[entry.level] ?? ''}` }, entry.level)),
    el('td', {}, entry.category),
    // Audit messages quote job slugs and URLs that arrived by email.
    el('td', { class: 'mono' }, entry.message),
  )));
}

document.getElementById('logs-refresh').addEventListener('click', loadLogs);

/* ------------------------------------------------------------------ *
 * Recent mail and reprocess (plan P4.25)
 * ------------------------------------------------------------------ */

async function loadMail() {
  let mails;
  try {
    mails = (await api('/api/admin/mail')).mails || [];
  } catch (e) {
    if (e.code !== 'UNAUTHENTICATED') toast(e.message, 'bad');
    return;
  }
  render('mail-body', mails.length === 0
    ? el('tr', {}, el('td', { colspan: '6', class: 'empty' }, t('admin.mail_log.none')))
    : mails.map((m) => el('tr', {},
      el('td', { class: 'num' }, fmtTime(m.processed_at)),
      el('td', {}, m.subject || t('admin.mail_log.no_subject')),
      el('td', { class: 'mono' }, m.from_address || ''),
      el('td', {}, el('span', { class: outcomeBadge(m.outcome) }, m.outcome), ' ',
        // Read again once already (P11.11b) and still failed: the system leaves it to a person.
        m.read_again && !m.reprocess_pending
          ? el('span', { class: 'badge warn', title: t('admin.mail_log.person_title') }, t('admin.mail_log.person'))
          : ''),
      el('td', { class: 'num' }, String(m.jobs)),
      el('td', { class: 'right' }, m.reprocess_pending
        ? el('span', { class: 'badge info' }, t('admin.mail_log.next_poll'))
        : el('button', { class: 'btn', type: 'button', onClick: () => reprocessMail(m) }, t('admin.mail_log.reprocess'))),
    )));
}

/** JOBS green, FAILED red, IGNORED (an ignore rule, P18.13) neutral, the rest amber. */
function outcomeBadge(outcome) {
  if (outcome === 'JOBS') return 'badge ok';
  if (outcome === 'FAILED') return 'badge bad';
  if (outcome === 'IGNORED') return 'badge';
  return 'badge warn';
}

async function reprocessMail(m) {
  try {
    await api('/api/admin/mail/reprocess', { method: 'POST', body: { internet_message_id: m.internet_message_id } });
    toast(t('admin.mail_log.queued', { subject: m.subject || t('admin.mail_log.no_subject') }), 'ok');
    loadMail();
  } catch (e) { toast(e.message, 'bad'); }
}

document.getElementById('mail-refresh').addEventListener('click', loadMail);

/* ------------------------------------------------------------------ *
 * Mail ignore rules (P18.13): the four built-ins are only switched; a
 * rule a person made is changed or deleted here. The server validates.
 * ------------------------------------------------------------------ */

const ruleName = (r) => (r.builtin ? t(`admin.mailrules.b.${r.builtin}`) : r.name);

async function loadMailRules() {
  let rules;
  try {
    rules = (await api('/api/admin/mail-rules')).rules || [];
  } catch (e) {
    if (e.code !== 'UNAUTHENTICATED') toast(e.message, 'bad');
    return;
  }
  render('mailrules-body', rules.map((r) => el('tr', {},
    el('td', {}, ruleName(r), r.builtin ? [' ', el('span', { class: 'badge' }, t('admin.mailrules.builtin'))] : null),
    el('td', { class: 'mono' }, r.sender ? `${r.sender_is_domain ? '@' : ''}${r.sender}` : '—'),
    el('td', {}, r.subject_phrase || ''),
    el('td', {}, r.body_phrase || ''),
    el('td', { class: 'num' }, String(r.match_count || 0)),
    el('td', { class: 'num' }, r.last_matched_at ? fmtTime(r.last_matched_at) : t('admin.mailrules.never')),
    el('td', {}, el('input', {
      type: 'checkbox', style: 'width:auto', checked: r.enabled, 'aria-label': `${t('admin.mailrules.col.on')}: ${ruleName(r)}`,
      onChange: (ev) => switchRule(r, ev.currentTarget),
    })),
    el('td', { class: 'right' }, r.builtin ? null : [
      el('button', { class: 'btn', type: 'button', onClick: () => editRule(r) }, t('admin.mailrules.edit')), ' ',
      el('button', { class: 'btn btn-danger', type: 'button', onClick: () => deleteRule(r) }, t('admin.mailrules.delete')),
    ]),
  )));
}

async function switchRule(r, box) {
  box.disabled = true;
  try {
    await api(`/api/admin/mail-rules/${r.id}/enabled`, { method: 'POST', body: { enabled: box.checked } });
  } catch (e) {
    box.checked = !box.checked;
    toast(e.message, 'bad');
  }
  box.disabled = false;
}

/** «Νέος κανόνας» (`r` null) or «Αλλαγή»: the desk's fields plus a typed sender. */
async function editRule(r) {
  const input = (id, value, max) => el('input', { type: 'text', id, value: value || '', autocomplete: 'off', spellcheck: 'false', maxlength: String(max) });
  const sender = input('mr-sender', r?.sender, 254);
  const whole = el('input', { type: 'checkbox', id: 'mr-domain', style: 'width:auto', checked: !!r?.sender_is_domain });
  const subject = input('mr-subject', r?.subject_phrase, 120);
  const body = input('mr-body', r?.body_phrase, 120);
  const name = input('mr-name', r?.name, 80);
  const label = (id, key) => el('label', { for: id }, t(key));
  const done = await formDialog({
    title: t(r ? 'admin.mailrules.edit' : 'admin.mailrules.add'),
    confirm: t('admin.save'),
    content: [
      label('mr-sender', 'admin.mailrules.col.sender'), sender,
      el('label', { class: 'row tight', for: 'mr-domain' }, whole, el('span', {}, t('admin.mailrules.whole_domain'))),
      label('mr-subject', 'admin.mailrules.col.subject'), subject,
      label('mr-body', 'admin.mailrules.col.body'), body,
      label('mr-name', 'admin.mailrules.col.name'), name,
    ],
    onConfirm: async () => {
      const payload = {
        name: name.value, sender: sender.value, sender_is_domain: whole.checked,
        subject_phrase: subject.value, body_phrase: body.value,
      };
      try {
        await api(r ? `/api/admin/mail-rules/${r.id}` : '/api/admin/mail-rules', { method: 'POST', body: payload });
        return '';
      } catch (e) {
        return e.message;
      }
    },
  });
  if (done) loadMailRules();
}

async function deleteRule(r) {
  if (!(await confirmDialog(t('admin.mailrules.delete_ask', { name: r.name }), { okLabel: t('admin.mailrules.delete'), danger: true }))) return;
  try {
    await api(`/api/admin/mail-rules/${r.id}/delete`, { method: 'POST', body: {} });
  } catch (e) { toast(e.message, 'bad'); }
  loadMailRules();
}

document.getElementById('mailrules-add').addEventListener('click', () => editRule(null));

/* ------------------------------------------------------------------ *
 * Assist journal (P18.30): the mails where the rules were not enough.
 * Codes only, shown through the dictionary; the server keeps no text.
 * ------------------------------------------------------------------ */

const ASSIST_TRIGGERS = ['routed_unresolved', 'open_for', 'group', 'keyword_missing', 'keyword_uncertain', 'keyword_polish', 'desk', 'named_phrase', 'link_names'];
const ASSIST_CALLS = ['ok', 'timeout', 'unreachable', 'http_error', 'malformed', 'paused', 'disabled', 'not_called', 'capped'];
const ASSIST_JOURNALIST = ['accepted', 'not_on_roster', 'not_a_candidate', 'sender', 'empty', 'malformed', 'named_unrostered'];

/** The filter options, once; the first option («Όλα») is in the page. */
function fillAssistFilters() {
  const trigger = document.getElementById('assist-trigger');
  if (trigger.options.length > 1) return;
  trigger.append(...ASSIST_TRIGGERS.map((c) => el('option', { value: c }, t(`admin.assist.trigger.${c}`))));
  const outcome = document.getElementById('assist-outcome');
  outcome.append(
    ...ASSIST_CALLS.map((c) => el('option', { value: c }, t(`admin.assist.call.${c}`))),
    ...ASSIST_JOURNALIST.filter((c) => c !== 'malformed').map((c) => el('option', { value: c }, t(`admin.assist.j.${c}`))),
  );
}

/** One "label: n, label: n" line of a count object. */
function assistCountLine(title, counts, key) {
  const parts = Object.entries(counts || {}).sort((a, b) => b[1] - a[1]).map(([code, n]) => `${t(`${key}.${code}`)}: ${n}`);
  return el('div', {}, el('strong', {}, `${title}: `), parts.length ? parts.join(' · ') : t('admin.assist.counts.none'));
}

/** One line of what the assist used (P23.1): calls, tokens, and an estimated cost when the prices are known. */
function assistUsageLine(title, u) {
  const n = (v) => Number(v || 0).toLocaleString();
  const parts = [t('admin.assist.usage.line', {
    calls: n(u.calls), input: n(u.tokens_in), cached: n(u.tokens_cached), written: n(u.tokens_cache_write), output: n(u.tokens_out),
  })];
  if (u.cost_usd !== null && u.cost_usd !== undefined) parts.push(t('admin.assist.usage.cost', { usd: u.cost_usd.toFixed(4) }));
  return el('div', {}, el('strong', {}, `${title}: `), parts.join(' · '));
}

async function loadAssistJournal() {
  fillAssistFilters();
  const params = new URLSearchParams();
  const trigger = document.getElementById('assist-trigger').value;
  const outcome = document.getElementById('assist-outcome').value;
  if (trigger) params.set('trigger', trigger);
  if (outcome) params.set('outcome', outcome);
  let data;
  try {
    data = await api('/api/admin/assist-journal?' + params.toString());
  } catch (e) {
    if (e.code !== 'UNAUTHENTICATED') toast(e.message, 'bad');
    return;
  }
  const c = data.counts || {};
  const words = (c.by_word || []).map((w) => `${w.word}: ${w.n}`);
  const used = data.usage || {};
  render('assist-counts', [
    used.today && assistUsageLine(t('admin.assist.usage.today'), used.today),
    used.last_30_days && assistUsageLine(t('admin.assist.usage.month'), used.last_30_days),
    el('div', { class: 'note' }, t('admin.assist.counts.days', { n: data.days })),
    assistCountLine(t('admin.assist.counts.triggers'), c.by_trigger, 'admin.assist.trigger'),
    assistCountLine(t('admin.assist.counts.calls'), c.by_call, 'admin.assist.call'),
    assistCountLine(t('admin.assist.counts.journalist'), c.by_journalist_outcome, 'admin.assist.j'),
    el('div', {}, el('strong', {}, `${t('admin.assist.counts.words')}: `), words.length ? words.join(' · ') : t('admin.assist.counts.none')),
    el('div', {}, el('strong', {}, `${t('admin.assist.counts.renames')}: `), String(c.renames || 0)),
    el('div', {}, el('strong', {}, `${t('admin.assist.counts.median')}: `),
      c.latency_ms_median == null ? t('admin.assist.counts.none') : `${c.latency_ms_median} ms`),
  ]);
  const rows = data.rows || [];
  render('assist-body', rows.length === 0
    ? el('tr', {}, el('td', { colspan: '8', class: 'empty' }, t('admin.assist.empty')))
    : rows.map((r) => el('tr', {},
      el('td', { class: 'num' }, r.recorded_at ? fmtTime(r.recorded_at) : ''),
      el('td', {}, (r.triggers || []).map((c) => t(`admin.assist.trigger.${c}`)).join(', ')),
      el('td', {}, [r.rules_how || '', r.rules_journalist ? ` ${r.rules_journalist}` : ''].join('')),
      el('td', {}, t(`admin.assist.call.${r.call_outcome}`)),
      el('td', {}, r.journalist_outcome ? t(`admin.assist.j.${r.journalist_outcome}`) : '',
        r.llm_journalist ? ` ${r.llm_journalist}` : ''),
      el('td', { class: 'mono' }, r.for_word || ''),
      el('td', { class: 'num' }, r.latency_ms == null ? '' : String(r.latency_ms)),
      el('td', {}, r.mcr_renames
        ? `${r.mcr_renames}× ${r.mcr_keyword_from || ''} → ${r.mcr_keyword_to || ''}`
        : ''),
    )));
}

document.getElementById('assist-refresh').addEventListener('click', loadAssistJournal);
document.getElementById('assist-trigger').addEventListener('change', loadAssistJournal);
document.getElementById('assist-outcome').addEventListener('change', loadAssistJournal);

/* ------------------------------------------------------------------ *
 * Benchmarks (plan P6.4): the stored 65-link corpus, run on demand
 * ------------------------------------------------------------------ */

// The run whose report is open; the newest one until the admin picks another.
let benchSelected = null;
let benchBusy = false;
let benchTimer = 0;
const BENCH_POLL_MS = 10000;
const benchResult = document.getElementById('bench-result');

function showBench(message, ok) {
  benchResult.textContent = message;
  benchResult.className = ok ? 'note ok' : 'note bad';
}

const benchSecs = (ms) => (ms === null || ms === undefined ? '' : (ms / 1000).toFixed(1));
const benchPct = (v) => (v === null || v === undefined ? '' : `${v.toFixed(1)} %`);
const benchYes = (v) => (v === null || v === undefined ? '' : v ? t('admin.bench.yes') : t('admin.bench.no'));
const benchMode = (mode) => (mode === 'full' ? t('admin.bench.mode.full') : t('admin.bench.mode.extract'));

function benchVerdict(pass) {
  if (pass === true) return el('span', { class: 'badge ok' }, 'PASS');
  if (pass === false) return el('span', { class: 'badge bad' }, 'FAIL');
  return el('span', { class: 'badge' }, 'n/a');
}

function benchList(indices) {
  return indices && indices.length ? indices.map((i) => `#${i}`).join(', ') : t('admin.bench.list_none');
}

function benchTable(head, rows) {
  return el('div', { class: 'card flush' },
    el('table', {},
      el('thead', {}, el('tr', {}, head.map((h) => el('th', {}, h)))),
      el('tbody', {}, rows.map((cells) => el('tr', {}, cells.map((c) => el('td', {}, c)))))));
}

function renderBenchReport(report) {
  const { run, summary, deltas, targets } = report;
  const parts = [
    el('h3', { class: 'card-title', style: 'font-size:0.95rem' },
      `${t('admin.bench.run_title', { id: run.id, mode: benchMode(run.mode) })} `, benchVerdict(summary.pass)),
    el('p', { class: 'note' }, t('admin.bench.run_about', {
      state: run.state, started: fmtTime(run.started_at), finished: fmtTime(run.finished_at),
      run: summary.targets_run, counted: summary.counted,
    })),
    benchTable([t('admin.bench.threshold'), t('admin.bench.limit'), t('admin.bench.measured'), t('admin.bench.result')], summary.checks.map((c) => [
      c.name,
      `${c.op} ${c.limit}${c.unit ? ` ${c.unit}` : ''}`,
      c.value === null || c.value === undefined ? '' : `${c.value.toFixed(1)}${c.unit ? ` ${c.unit}` : ''}`,
      benchVerdict(c.pass),
    ])),
  ];
  const signed = (v, unit) => (v === null || v === undefined ? 'n/a' : `${v > 0 ? '+' : ''}${v.toFixed(1)}${unit}`);
  if (deltas) {
    parts.push(el('p', { class: 'note' }, t('admin.bench.deltas', {
      id: deltas.previous_run_id, mode: benchMode(run.mode),
      extract: signed(deltas.extract_pct, ''), delivery: signed(deltas.delivery_pct, ''),
      mean: signed(deltas.mean_extract_ms === null ? null : deltas.mean_extract_ms / 1000, ' s'),
      fails: deltas.compliance_fails === null ? 'n/a' : (deltas.compliance_fails > 0 ? '+' : '') + deltas.compliance_fails,
      worse: benchList(deltas.regressions), better: benchList(deltas.fixes),
    })));
  } else {
    parts.push(el('p', { class: 'note' }, t('admin.bench.no_earlier', { mode: benchMode(run.mode) })));
  }
  const tm = summary.timings;
  parts.push(
    el('h4', { class: 'note strong' }, t('admin.bench.mean_title')),
    benchTable([t('admin.bench.col.extract'), t('admin.bench.col.download'), t('admin.bench.col.transcode'), t('admin.bench.col.per_target')], [[
      benchSecs(tm.extract_mean_ms), benchSecs(tm.download_mean_ms), benchSecs(tm.transcode_mean_ms), benchSecs(tm.total_mean_ms),
    ]]),
    el('h4', { class: 'note strong' }, t('admin.bench.by_domain')),
    benchTable([t('admin.bench.col.domain'), t('admin.bench.col.targets'), t('admin.bench.col.extracted'), t('admin.bench.col.delivery'), t('admin.bench.col.mean_extract')],
      summary.by_domain.map((d) => [
        d.domain, String(d.targets), String(d.extract_ok), String(d.delivery_ok), benchSecs(d.mean_extract_ms),
      ])),
    summary.skipped && summary.skipped.length
      ? el('p', { class: 'note' }, t('admin.bench.skipped', { list: benchList(summary.skipped) }))
      : null,
    el('h4', { class: 'note strong' }, t('admin.bench.by_target')),
    benchTable(
      ['#', t('admin.bench.col.domain'), t('admin.bench.col.category'), t('admin.bench.col.expected'), t('admin.bench.col.extract'), 's',
        t('admin.bench.col.method'), t('admin.bench.col.streams'), t('admin.bench.col.download'), 's', t('admin.bench.col.transcode_s'),
        t('admin.bench.col.verify'), t('admin.bench.col.total_s'), t('admin.bench.col.error'), t('admin.bench.col.host')],
      targets.map((l) => [
        String(l.idx), l.domain, l.category, l.expected === 'expected_fail' ? t('admin.bench.expected_fail') : t('admin.bench.expected_pass'),
        benchYes(l.extract_ok), benchSecs(l.extract_ms), l.method || '', l.candidates === null || l.candidates === undefined ? '' : String(l.candidates),
        benchYes(l.download_ok), benchSecs(l.download_ms), benchSecs(l.transcode_ms), benchYes(l.verify_ok), benchSecs(l.total_ms),
        l.skipped ? t('admin.bench.too_long') : (l.error_code || ''), l.stream_host || '',
      ])),
  );
  render('bench-report', parts);
}

async function loadBenchReport(id) {
  try {
    renderBenchReport(await api(`/api/admin/benchmarks/runs/${id}`));
    return true;
  } catch (e) {
    if (e.code !== 'UNAUTHENTICATED') showBench(e.message, false);
    return false;
  }
}

// Each run state's word is `admin.bench.state.<state>`.
const BENCH_STATES = ['running', 'done', 'failed', 'abandoned'];
const benchState = (r) => (r.state === 'running' && r.paused ? t('admin.bench.paused')
  : (BENCH_STATES.includes(r.state) ? t(`admin.bench.state.${r.state}`) : r.state));

async function loadBenchmarks() {
  if (benchBusy) return;
  benchBusy = true;
  try {
    let data;
    try {
      data = await api('/api/admin/benchmarks');
    } catch (e) {
      if (e.code !== 'UNAUTHENTICATED') toast(e.message, 'bad');
      return;
    }
    document.getElementById('bench-start').disabled = !data.can_start;
    document.getElementById('bench-parallel').max = String(data.max_parallel);
    const runs = data.runs || [];
    if (runs.length === 0) {
      render('bench-runs', el('tr', {}, el('td', { colspan: '9', class: 'empty' }, t('admin.bench.none'))));
      render('bench-report', []);
      render('bench-progress', []);
      return;
    }
    render('bench-runs', runs.map((r) => {
      const open = el('button', { class: 'btn', type: 'button' }, t('admin.bench.report'));
      open.addEventListener('click', () => { benchSelected = r.id; loadBenchmarks(); });
      return el('tr', {},
        el('td', { class: 'strong' }, String(r.id)),
        el('td', {}, benchMode(r.mode)),
        el('td', {}, el('span', { class: r.state === 'done' ? 'badge ok' : r.state === 'running' ? 'badge' : 'badge bad' }, benchState(r))),
        el('td', {}, fmtTime(r.started_at)),
        el('td', { class: 'right' }, r.targets_run === null || r.targets_run === undefined ? '' : String(r.targets_run)),
        el('td', { class: 'right' }, benchPct(r.extract_pct)),
        el('td', { class: 'right' }, benchPct(r.delivery_pct)),
        el('td', {}, r.state === 'done' ? benchVerdict(r.pass) : ''),
        el('td', {}, open));
    }));
    // Progress of the run that is going: results are stored as each target finishes.
    const going = runs.find((r) => r.state === 'running');
    // P13.5: polled only while a run is going and this section is open, never per
    // server event (the panel used to refetch the whole card on every job change).
    clearTimeout(benchTimer);
    if (going && sectionShown('maintenance')) benchTimer = setTimeout(loadBenchmarks, BENCH_POLL_MS);
    if (going) {
      const of = going.params && going.params.targets ? going.params.targets.length : 0;
      try {
        const current = await api(`/api/admin/benchmarks/runs/${going.id}`);
        render('bench-progress', el('span', {},
          t('admin.bench.progress', { id: going.id, done: current.summary.targets_run, of })
          + (going.paused ? ` ${t('admin.bench.progress_paused')}` : '')));
      } catch { /* the next event tries again */ }
    } else {
      render('bench-progress', []);
    }
    if (benchSelected === null || !runs.some((r) => r.id === benchSelected)) benchSelected = runs[0].id;
    await loadBenchReport(benchSelected);
  } finally {
    benchBusy = false;
  }
}

document.getElementById('bench-refresh').addEventListener('click', loadBenchmarks);
document.getElementById('bench-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const button = document.getElementById('bench-start');
  button.disabled = true;
  try {
    const out = await api('/api/admin/benchmarks/run', {
      method: 'POST',
      body: {
        mode: document.getElementById('bench-mode').value,
        targets: document.getElementById('bench-targets').value.trim(),
        parallel: Number(document.getElementById('bench-parallel').value) || 2,
        force: document.getElementById('bench-force').checked,
      },
    });
    benchSelected = out.run_id;
    showBench(t('admin.bench.started', { id: out.run_id, n: out.targets, parallel: out.parallel }), true);
  } catch (e) {
    // 409 carries the reason (a job is running, or a run is going).
    showBench(e.message, false);
  } finally {
    button.disabled = false;
  }
  loadBenchmarks();
});


let logsTimer = 0;

/** The audit log refreshes every 15 s while this section is open. */
function pollLogs() {
  clearTimeout(logsTimer);
  if (!sectionShown('maintenance')) return;
  loadLogs();
  logsTimer = setTimeout(pollLogs, 15000);
}

/** The section opened (again): load every card; the pollers start. */
export function init() {
  loadDependencies();
  loadMaintenance();
  loadMail();
  loadMailRules();
  loadAssistJournal();
  loadBenchmarks();
  pollLogs();
}

/** The section was opened again: the pollers that stopped start once more. */
export function shown() {
  loadBenchmarks();
  pollLogs();
}
