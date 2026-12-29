/* Admin panel, «Ρυθμίσεις» (P13.5): setup and restart, watchfolder, mailbox,
 * network and TLS, credentials, the language model, the operation form and
 * the performance card.
 * Loaded when the section is first opened.
 */

import { api, el, render, toast, fmtTime } from '/static/app.js?v=10';
import { runWizard } from '/static/wizard.js?v=40';
import { sectionShown } from '/static/admin-common.js?v=30';
import { confirmDialog } from '/static/dialog.js?v=28';
import { t, has, language } from '/static/admin-text.js?v=29';

const setupState = await api('/api/admin/settings').catch(() => null);
const MODES = ['beginner', 'intermediate', 'it'];

// The Setup card: whether the wizard was finished, and a way to run it again.
// The account step appears only for the first-run session, which never gets here.
{
  const done = setupState && setupState.setup_completed;
  const mode = done && MODES.includes(setupState.setup_mode) ? t(`wizard.mode.${setupState.setup_mode}`) : (done ? setupState.setup_mode : '');
  document.getElementById('setup-state').textContent = done
    ? t('admin.setup.done', { mode })
    : t('admin.setup.unfinished');
  document.getElementById('setup-rerun').addEventListener('click', () => runWizard({ defaultAdmin: false }));

  // A new watchfolder that waits for the videos being made now (P13.2).
  const pending = setupState && setupState.watchfolder_pending;
  const pendingLine = document.getElementById('watchfolder-pending');
  if (pending) {
    pendingLine.hidden = false;
    pendingLine.textContent = t('admin.wf.pending', { path: pending.path, current: setupState.watchfolder_in_use || t('admin.wf.current') });
  }

  // «Επανεκκίνηση υπηρεσίας» (P13.2): asked in the page, then the panel waits
  // for the service to answer again and reloads.
  if (setupState && setupState.restart_available) {
    document.getElementById('restart-box').hidden = false;
    const btn = document.getElementById('restart-btn');
    const warn = document.getElementById('restart-warn');
    const result = document.getElementById('restart-result');
    btn.addEventListener('click', async () => {
      if (warn.hidden) {
        warn.hidden = false;
        btn.textContent = t('admin.restart.now');
        btn.classList.add('btn-danger');
        return;
      }
      btn.disabled = true;
      try {
        await api('/api/admin/restart-service', { method: 'POST', body: {} });
      } catch (e) {
        result.className = 'note bad';
        result.textContent = e.message;
        btn.disabled = false;
        return;
      }
      result.className = 'note';
      result.textContent = t('admin.restart.going');
      const started = Date.now();
      // Down first, then up again; give up after three minutes.
      let wentDown = false;
      const poll = async () => {
        // Any answer, even a red health, means the service is back; only no answer is "down".
        const up = await api('/api/health').then(() => true, (e) => e.code !== 'NETWORK');
        if (!up) wentDown = true;
        if (up && wentDown) { location.reload(); return; }
        if (Date.now() - started > 180000) {
          result.className = 'note bad';
          result.textContent = t('admin.restart.silent');
          return;
        }
        setTimeout(poll, 2000);
      };
      setTimeout(poll, 2000);
    });
  }
}

/* ------------------------------------------------------------------ *
 * Credentials
 * ------------------------------------------------------------------ */

// Each stored secret's name, by its key (`admin.secret.<key with _ for .>`).
const SECRETS = ['graph.client_secret', 'llm.api_key', 'teams.webhook_url', 'web.tls_password'];
const secretLabel = (key) => (SECRETS.includes(key) ? t(`admin.secret.${key.replace('.', '_')}`) : key);

async function loadSecrets() {
  let status = {};
  try {
    const data = await api('/api/secrets');
    status = data.secrets || {};
  } catch (e) {
    if (e.code !== 'UNAUTHENTICATED') toast(e.message, 'bad');
    return;
  }

  // The API reports only whether each secret is set. There is no route that
  // returns a value, so nothing here can display one.
  render('secrets-list', Object.entries(status).map(([key, isSet]) => {
    const input = el('input', {
      type: 'password',
      autocomplete: 'off',
      placeholder: isSet ? `•••••••• (${t('admin.secrets.set')})` : t('admin.secrets.unset'),
    });
    return el('div', { class: 'stack' },
      el('div', { class: 'row', style: 'justify-content:space-between' },
        el('label', { style: 'margin:0' }, secretLabel(key)),
        el('span', { class: isSet ? 'badge ok' : 'badge' }, isSet ? t('admin.secrets.set') : t('admin.secrets.unset')),
      ),
      el('div', { class: 'row' },
        el('div', { class: 'grow' }, input),
        el('button', {
          class: 'btn',
          type: 'button',
          onClick: () => saveSecret(key, input),
        }, t('admin.save')),
        isSet && el('button', {
          class: 'btn btn-danger',
          type: 'button',
          onClick: () => clearSecret(key),
        }, t('admin.secrets.clear')),
      ),
    );
  }));
}

async function saveSecret(key, input) {
  const value = input.value;
  if (!value) { toast(t('admin.secrets.empty'), 'bad'); return; }
  try {
    await api('/api/secrets', { method: 'POST', body: { key, value } });
    input.value = '';
    toast(t('admin.secrets.updated', { name: secretLabel(key) }), 'ok');
    loadSecrets();
  } catch (e) { toast(e.message, 'bad'); }
}

async function clearSecret(key) {
  if (!await confirmDialog(t('admin.secrets.clear_ask', { name: secretLabel(key) }), { okLabel: t('admin.secrets.clear'), danger: true })) return;
  try {
    await api('/api/secrets', { method: 'POST', body: { key, value: '' } });
    toast(t('admin.secrets.cleared'), 'ok');
    loadSecrets();
  } catch (e) { toast(e.message, 'bad'); }
}

/* ------------------------------------------------------------------ *
 * Connection tests
 * ------------------------------------------------------------------ */

const testResult = document.getElementById('test-result');

function showTest(message, ok) {
  testResult.textContent = message;
  testResult.className = ok ? 'note ok' : 'note bad';
}

/* ------------------------------------------------------------------ *
 * LLM assist (plan P4.22)
 * ------------------------------------------------------------------ */

// Presets only fill the base URL, how the key is sent and (Anthropic) the model; every field stays
// editable, and "Custom" is any other OpenAI-compatible server.
const LLM_PRESETS = [
  ['lmstudio', t('admin.llm.preset.lmstudio'), 'http://127.0.0.1:1234/v1', 'none'],
  ['ollama', t('admin.llm.preset.ollama'), 'http://127.0.0.1:11434/v1', 'none'],
  ['geniex', 'Qualcomm GenieX (Snapdragon NPU)', 'http://127.0.0.1:18181/v1', 'none'],
  ['llamacpp', t('admin.llm.preset.llamacpp'), 'http://127.0.0.1:8000/v1', 'none'],
  ['openai', 'OpenAI', 'https://api.openai.com/v1', 'bearer'],
  ['azure', 'Azure OpenAI', 'https://YOUR-RESOURCE.openai.azure.com/openai/v1', 'api_key_header'],
  ['gemini', 'Google Gemini', 'https://generativelanguage.googleapis.com/v1beta/openai', 'bearer'],
  ['anthropic', 'Anthropic Claude', 'https://api.anthropic.com/v1', 'bearer', 'claude-haiku-5-5'],
  ['openrouter', 'OpenRouter', 'https://openrouter.ai/api/v1', 'bearer'],
  ['mistral', 'Mistral', 'https://api.mistral.ai/v1', 'bearer'],
  ['groq', 'Groq', 'https://api.groq.com/openai/v1', 'bearer'],
  ['custom', t('admin.llm.preset.custom'), '', ''],
];

const llm = (id) => document.getElementById(id);
const llmResult = llm('llm-result');

function showLlm(message, ok) {
  llmResult.textContent = message;
  llmResult.className = ok ? 'note ok' : 'note bad';
}

render(llm('llm-provider'), LLM_PRESETS.map(([id, label]) => el('option', { value: id }, label)));

/* Rough client-side check, to show the warning while typing; the server
 * decides with the same rule when it builds the prompt. */
function looksLocal(url) {
  try {
    const host = new URL(url).hostname.replace(/^\[|\]$/g, '').toLowerCase();
    return host === 'localhost' || host.endsWith('.localhost') || host.endsWith('.local')
      || host.endsWith('.lan') || host.endsWith('.internal') || !host.includes('.')
      || /^127\./.test(host) || /^10\./.test(host) || /^192\.168\./.test(host)
      || /^172\.(1[6-9]|2\d|3[01])\./.test(host) || /^169\.254\./.test(host) || host === '::1';
  } catch { return true; }
}

function syncOnline() {
  llm('llm-online').hidden = looksLocal(llm('llm-base').value.trim());
}

llm('llm-base').addEventListener('input', syncOnline);
llm('llm-provider').addEventListener('change', () => {
  const preset = LLM_PRESETS.find(([id]) => id === llm('llm-provider').value);
  if (preset && preset[2]) {
    llm('llm-base').value = preset[2];
    llm('llm-auth').value = preset[3];
    if (preset[4]) llm('llm-model').value = preset[4];
  }
  syncOnline();
});

function llmPayload() {
  return {
    mode: llm('llm-mode').value,
    provider: llm('llm-provider').value,
    base_url: llm('llm-base').value.trim(),
    model: llm('llm-model').value.trim(),
    auth: llm('llm-auth').value,
    api_key: llm('llm-key').value,
    clear_key: llm('llm-clear-key').checked,
    timeout_secs: Number(llm('llm-timeout').value) || 30,
    max_tokens: Number(llm('llm-tokens').value) || 400,
    disable_thinking: llm('llm-no-thinking').checked,
    keyword_polish: llm('llm-polish').checked,
    names_from_links: llm('llm-names-from-links').checked,
    max_calls_per_day: Math.max(0, Math.trunc(Number(llm('llm-max-calls').value) || 0)),
  };
}

async function loadLlm() {
  let s;
  try {
    s = await api('/api/admin/llm');
  } catch (e) {
    if (e.code !== 'UNAUTHENTICATED') toast(e.message, 'bad');
    return;
  }
  llm('llm-mode').value = s.mode === 'off' ? 'off' : 'assist';
  llm('llm-provider').value = LLM_PRESETS.some(([id]) => id === s.provider) ? s.provider : 'custom';
  llm('llm-base').value = s.base_url || '';
  llm('llm-model').value = s.model || '';
  llm('llm-auth').value = s.auth || 'none';
  llm('llm-key').value = '';
  llm('llm-key').placeholder = s.key_set ? `•••••••• (${t('admin.llm.key_kept')})` : t('admin.secrets.unset');
  llm('llm-clear-key').checked = false;
  llm('llm-timeout').value = s.timeout_secs;
  llm('llm-tokens').value = s.max_tokens;
  llm('llm-no-thinking').checked = !!s.disable_thinking;
  llm('llm-polish').checked = !!s.keyword_polish;
  llm('llm-names-from-links').checked = s.names_from_links !== false;
  llm('llm-max-calls').value = s.max_calls_per_day;
  llm('llm-in-use').textContent = t('admin.llm.in_use', { what: s.mode === 'off' ? t('admin.llm.off') : s.in_use });
  syncOnline();
}

async function llmCall(button, path, onOk) {
  button.disabled = true;
  const label = button.textContent;
  button.textContent = t('admin.working');
  showLlm(t('admin.llm.waiting'), true);
  try {
    onOk(await api(path, { method: 'POST', body: llmPayload() }));
  } catch (e) {
    showLlm(e.message, false);
  } finally {
    button.disabled = false;
    button.textContent = label;
    // A key typed for a test is never left in the field.
    llm('llm-key').value = '';
  }
}

llm('llm-load-models').addEventListener('click', (event) => llmCall(event.currentTarget, '/api/admin/llm/models', (r) => {
  const models = r.models || [];
  render('llm-models', models.map((m) => el('option', { value: m })));
  showLlm(models.length
    ? t('admin.llm.models', { n: models.length, list: `${models.slice(0, 12).join(', ')}${models.length > 12 ? ', …' : ''}` })
    : t('admin.llm.no_models'), models.length > 0);
}));

llm('llm-test').addEventListener('click', (event) => llmCall(event.currentTarget, '/api/admin/llm/test', (r) => {
  const slow = r.seconds > Number(llm('llm-timeout').value) * 0.6;
  showLlm(t('admin.llm.answered', { seconds: r.seconds, answer: JSON.stringify(r.answer) }) +
    (slow ? `\n${t('admin.llm.slow')}` : ''), true);
}));

llm('llm-save').addEventListener('click', (event) => llmCall(event.currentTarget, '/api/admin/llm', (r) => {
  showLlm(t('admin.llm.saved', { what: r.in_use }), true);
  loadLlm();
  loadSecrets();
}));

// The mailbox card starts from the saved settings; edit a field to test
// another value, and Save to use it from the next mail check (P11.11c).
function loadMailbox() {
  api('/api/admin/settings')
    .then((state) => {
      if (!state.graph) return;
      document.getElementById('test-mail-tenant').value = state.graph.tenant_id || '';
      document.getElementById('test-mail-client').value = state.graph.client_id || '';
      document.getElementById('test-mail-user').value = state.graph.mailbox || '';
      document.getElementById('test-mail-expires').value = state.graph.client_secret_expires || '';
    })
    .catch(() => { /* the fields stay blank; the server falls back to the saved values */ });
}
loadMailbox();

document.getElementById('save-mail-btn').addEventListener('click', async (event) => {
  const btn = event.currentTarget;
  btn.disabled = true;
  try {
    const res = await api('/api/admin/settings/mail', {
      method: 'POST',
      body: {
        tenant_id: document.getElementById('test-mail-tenant').value.trim(),
        client_id: document.getElementById('test-mail-client').value.trim(),
        mailbox: document.getElementById('test-mail-user').value.trim(),
        client_secret: document.getElementById('test-mail-secret').value,
        client_secret_expires: document.getElementById('test-mail-expires').value,
      },
    });
    showTest(res.restart_required
      ? t('admin.mail.saved_restart')
      : t('admin.mail.saved'), true);
    loadMailbox();
  } catch (e) { showTest(e.message, false); }
  document.getElementById('test-mail-secret').value = '';
  btn.disabled = false;
});

document.getElementById('test-mail-btn').addEventListener('click', async () => {
  showTest(t('admin.testing'), true);
  try {
    const res = await api('/api/system/test-email', {
      method: 'POST',
      body: {
        tenant_id: document.getElementById('test-mail-tenant').value.trim(),
        client_id: document.getElementById('test-mail-client').value.trim(),
        mailbox: document.getElementById('test-mail-user').value.trim(),
        client_secret: document.getElementById('test-mail-secret').value,
      },
    });
    showTest(res.detail || t('admin.mail.readable'), true);
  } catch (e) { showTest(e.message, false); }
  // The secret is never left in the field after a test.
  document.getElementById('test-mail-secret').value = '';
});


/* ------------------------------------------------------------------ *
 * Watchfolder (P13.5): test, then save; used between jobs (P13.2)
 * ------------------------------------------------------------------ */

const wf = (id) => document.getElementById(id);
let wfTested = null;
// The saved path and day-folder switch (P18.3): turning the switch alone saves
// it with the saved path, which the server tests again.
let wfSaved = { path: '', perDay: false };

function showWf(message, ok) {
  wf('wf-result').textContent = message;
  wf('wf-result').className = ok ? 'note ok' : 'note bad';
}

/** Save is open after a passing test, or when only the switch changed. */
function wfSavable() {
  const switchOnly = wf('wf-path').value === wfSaved.path && wf('wf-per-day').checked !== wfSaved.perDay;
  wf('wf-save').disabled = wfTested === null && !switchOnly;
}

wf('wf-path').addEventListener('input', () => { wfTested = null; wfSavable(); });
wf('wf-per-day').addEventListener('change', wfSavable);
wf('wf-test').addEventListener('click', async () => {
  const path = wf('wf-path').value;
  showWf(t('admin.wf.testing'), true);
  try {
    const r = await api('/api/admin/settings/watchfolder/test', { method: 'POST', body: { path, per_journalist_day: wf('wf-per-day').checked } });
    showWf(r.message, r.ok === true);
    wfTested = r.ok === true ? path : null;
  } catch (e) { showWf(e.message, false); wfTested = null; }
  wfSavable();
});
wf('wf-save').addEventListener('click', async () => {
  const path = wfTested ?? wfSaved.path;
  const perDay = wf('wf-per-day').checked;
  try {
    const r = await api('/api/admin/settings/watchfolder', { method: 'POST', body: { path, per_journalist_day: perDay } });
    showWf(r.message || (r.pending ? t('admin.wf.saved_pending') : t('admin.saved_in_use')), true);
    wfSaved = { path: wf('wf-path').value, perDay };
    wfTested = null;
    wf('wf-save').disabled = true;
  } catch (e) { showWf(e.message, false); }
});

/* ------------------------------------------------------------------ *
 * «Ingest στο Dalet» with a copy (P27.1, experimental): test, then save
 * ------------------------------------------------------------------ */

/** What a folder probe found, in the page's language: by its code and params, or in the server's
 *  own words for a code this page does not know. `r`: a test's answer, or a refused save's error. */
function probeText(r) {
  const params = r.params || {};
  const key = r.code === 'MAPPED_DRIVE' && params.full && params.share ? 'admin.probe.MAPPED_DRIVE.full' : `admin.probe.${r.code}`;
  if (!r.code || !has(key)) return r.message || t('admin.probe.unknown');
  const words = t(key, params);
  // A param the server did not send: its own sentence, never a bare {name}.
  return /\{(path|account|letter|share|full|other|secs|detail)\}/.test(words) && r.message ? r.message : words;
}
/** The same for a refused call (api() keeps the whole answer in `body`). */
const probeError = (e) => probeText({ code: e.code, message: e.message, params: e.body && (e.body.params || (e.body.error && e.body.error.params)) });

/** The path a test passed for; another path needs its own. */
let daletTested = null;
let daletSaved = { enabled: false, path: '' };
/** The number of the last test or edit: an older test's answer is dropped. */
let daletAsked = 0;

function showDalet(message, ok) {
  wf('dalet-result').textContent = message;
  wf('dalet-result').className = ok ? 'note ok' : 'note bad';
}

/** Save is open after a passing test of the path as typed, when the switch goes off, or when only
 *  the switch changed and a path is saved (the server tests it again). */
function daletSavable() {
  const path = wf('dalet-path').value;
  const on = wf('dalet-on').checked;
  const goesOff = daletSaved.enabled && !on;
  const switchOnly = !!daletSaved.path && path === daletSaved.path && on !== daletSaved.enabled;
  wf('dalet-save').disabled = !(daletTested !== null && daletTested === path) && !goesOff && !switchOnly;
}

function fillDalet(s) {
  daletSaved = { enabled: !!(s && s.enabled), path: (s && s.path) || '' };
  wf('dalet-on').checked = daletSaved.enabled;
  wf('dalet-path').value = daletSaved.path;
  daletSavable();
}

wf('dalet-path').addEventListener('input', () => {
  daletTested = null;
  daletAsked += 1;
  wf('dalet-result').textContent = '';
  daletSavable();
});
wf('dalet-on').addEventListener('change', daletSavable);
wf('dalet-test').addEventListener('click', async () => {
  const path = wf('dalet-path').value;
  const mine = ++daletAsked;
  daletTested = null;
  daletSavable();
  wf('dalet-result').className = 'note';
  wf('dalet-result').textContent = t('admin.wf.testing');
  try {
    const r = await api('/api/admin/settings/ingest-copy/test', { method: 'POST', body: { path } });
    if (mine !== daletAsked) return;
    showDalet([probeText(r), r.account ? t('admin.dalet.account', { account: r.account }) : ''].filter(Boolean).join('\n'), r.ok === true);
    daletTested = r.ok === true ? path : null;
  } catch (e) {
    if (mine !== daletAsked) return;
    showDalet(probeError(e), false);
  }
  daletSavable();
});
wf('dalet-save').addEventListener('click', async () => {
  const enabled = wf('dalet-on').checked;
  const path = wf('dalet-path').value;
  daletAsked += 1;
  wf('dalet-save').disabled = true;
  try {
    await api('/api/admin/settings/ingest-copy', { method: 'POST', body: { enabled, path } });
    daletSaved = { enabled, path };
    daletTested = null;
    showDalet(t(enabled ? 'admin.dalet.saved_on' : 'admin.dalet.saved_off'), true);
  } catch (e) { showDalet(probeError(e), false); }
  daletSavable();
});

/* ------------------------------------------------------------------ *
 * Network, TLS and archive (P13.5)
 * ------------------------------------------------------------------ */

const lines = (text) => text.split('\n').map((s) => s.trim()).filter(Boolean);

function fillNetwork(s) {
  wf('net-port').value = s.web_port;
  wf('net-open').value = (s.mcr_open_networks || []).join('\n');
  wf('net-cert').value = (s.tls && s.tls.cert_path) || '';
  wf('net-trust').checked = !!s.trust_proxy_header;
  wf('net-proxies').value = (s.trusted_proxies || []).join('\n');
  wf('net-hosts').value = (s.allowed_hosts || []).join('\n');
  wf('net-archive').checked = !!(s.archive && s.archive.enabled);
  wf('net-archive-days').value = s.archive ? s.archive.retention_days : 14;
}

wf('net-save').addEventListener('click', async () => {
  const out = wf('net-result');
  try {
    const r = await api('/api/admin/settings/advanced', { method: 'POST', body: {
      web_port: Number(wf('net-port').value),
      mcr_open_networks: lines(wf('net-open').value),
      tls_cert_path: wf('net-cert').value.trim(),
      tls_password: wf('net-certpw').value,
      trust_proxy_header: wf('net-trust').checked,
      trusted_proxies: lines(wf('net-proxies').value),
      allowed_hosts: lines(wf('net-hosts').value),
      archive_enabled: wf('net-archive').checked,
      archive_retention_days: Number(wf('net-archive-days').value),
    } });
    wf('net-certpw').value = '';
    out.className = 'note ok';
    out.textContent = (r.restart_required ? t('admin.net.saved_restart') : t('admin.saved_in_use'))
      + (r.warnings && r.warnings.length ? `\n${r.warnings.join('\n')}` : '');
  } catch (e) { out.className = 'note bad'; out.textContent = e.message; }
});

/* ------------------------------------------------------------------ *
 * Operation (P13.5): repair mode, concurrency, mail, pacing, retries
 * ------------------------------------------------------------------ */

const OPERATION_FIELDS = [
  ['op-repair', 'repair_mode', 'text'],
  ['op-downloads', 'max_concurrent_downloads', 'number'],
  ['op-poll', 'mail_poll_interval_secs', 'number'],
  ['op-write', 'graph_write_access', 'check'],
  ['op-processed', 'graph_processed_folder', 'text'],
  ['op-failed', 'graph_failed_folder', 'text'],
  ['op-host', 'pacing_per_host_concurrency', 'number'],
  ['op-gap', 'pacing_min_gap_secs', 'number'],
  ['op-age', 'retry_max_age_mins', 'number'],
  ['op-late', 'retry_late_after_mins', 'number'],
  ['op-late-urgent', 'retry_late_after_urgent_mins', 'number'],
  ['op-second', 'retry_second_chance_window_mins', 'number'],
  ['op-clip', 'clip_ask_over_mins', 'number'],
];

function fillOperation(op) {
  for (const [id, key, kind] of OPERATION_FIELDS) {
    if (kind === 'check') wf(id).checked = !!op[key];
    else wf(id).value = op[key] ?? '';
  }
}

wf('op-save').addEventListener('click', async () => {
  const out = wf('op-result');
  const body = {};
  for (const [id, key, kind] of OPERATION_FIELDS) {
    body[key] = kind === 'check' ? wf(id).checked : (kind === 'number' ? Number(wf(id).value) : wf(id).value.trim());
  }
  try {
    const r = await api('/api/admin/settings/operation', { method: 'POST', body });
    fillOperation(r.operation);
    out.className = 'note ok';
    out.textContent = r.restart_required
      ? t('admin.op.saved_restart')
      : t('admin.saved_in_use');
  } catch (e) { out.className = 'note bad'; out.textContent = e.message; }
});

/* ------------------------------------------------------------------ *
 * Performance (P22.6): the encoder's share of this PC, and the speed test.
 * Saved through the operation form's route.
 * ------------------------------------------------------------------ */

const PERF_POLL_MS = 1500;
let perfTimer = null;
let perfTest = null;

/** "16 threads; the limit leaves 12" for the share chosen now. */
function showCpu() {
  const cpu = setupState && setupState.cpu;
  wf('perf-pc').textContent = cpu ? t('admin.perf.pc', { all: cpu.logical, used: cpu.limits[wf('perf-cpu').value] ?? cpu.logical }) : '';
}

function fillPerformance(op) {
  wf('perf-cpu').value = String(op.performance_cpu_percent);
  wf('perf-transcodes').value = op.max_concurrent_transcodes;
  wf('perf-gpu').value = op.performance_gpu_decode;
  wf('perf-low').checked = !!op.performance_low_priority;
  wf('perf-auto').checked = !!op.performance_auto_tune;
  perfShown = Object.fromEntries(PERFORMANCE_FIELDS.map(([key, read]) => [key, read()]));
  showCpu();
}

async function savePerformance(body) {
  const out = wf('perf-result');
  try {
    const r = await api('/api/admin/settings/operation', { method: 'POST', body });
    fillPerformance(r.operation);
    out.className = 'note ok';
    out.textContent = [
      r.restart_required ? t('admin.perf.saved_restart') : t('admin.perf.saved'),
      r.auto_tune_off ? t('admin.perf.auto_went_off') : '',
    ].filter(Boolean).join('\n');
    await loadSpeedTest();
  } catch (e) { out.className = 'note bad'; out.textContent = e.message; }
}

const PERFORMANCE_FIELDS = [
  ['performance_cpu_percent', () => Number(wf('perf-cpu').value)],
  ['max_concurrent_transcodes', () => Number(wf('perf-transcodes').value)],
  ['performance_gpu_decode', () => wf('perf-gpu').value],
  ['performance_low_priority', () => wf('perf-low').checked],
  ['performance_auto_tune', () => wf('perf-auto').checked],
];
// What the card was last filled with. Only what differs from it is sent: a
// page left open overnight must not undo what the speed test set meanwhile.
let perfShown = {};
const changedPerformance = () => Object.fromEntries(
  PERFORMANCE_FIELDS.map(([key, read]) => [key, read()]).filter(([key, value]) => value !== perfShown[key]));

wf('perf-cpu').addEventListener('change', showCpu);
wf('perf-save').addEventListener('click', () => savePerformance({
  // Always sent: a save starts GPU decoding again after it switched itself off.
  performance_gpu_decode: wf('perf-gpu').value,
  ...changedPerformance(),
}));

const oneDecimal = (n) => Number(n).toLocaleString(language() === 'en' ? 'en-GB' : 'el-GR', { maximumFractionDigits: 1, minimumFractionDigits: 1 });

/** "2 videos at once". */
function tuningWords(tuning) {
  return t('admin.perf.tuning', { n: tuning.max_concurrent_transcodes });
}

const sameTuning = (a, b) => a.max_concurrent_transcodes === b.max_concurrent_transcodes;

/** One step's name and what it measured, in words. */
function stepRow(step) {
  let name = t('admin.perf.step.half');
  if (step.kind === 'present') name = t('admin.perf.step.present');
  if (step.kind === 'two') name = t('admin.perf.step.two');
  if (step.kind === 'other_gpu') name = step.gpu ? t('admin.perf.step.gpu') : t('admin.perf.step.no_gpu');
  let value = t('admin.perf.not_measured');
  if (step.gpu_failed) value = t('admin.perf.gpu_failed');
  else if (step.speed) {
    const words = { speed: oneDecimal(step.speed), minutes: oneDecimal(step.minutes_for_ten) };
    value = step.kind === 'two' ? t('admin.perf.speed_two', words) : t('admin.perf.speed', words);
  }
  return el('tr', {}, el('td', {}, name), el('td', {}, value));
}

/** How much faster the graphics card was, in words; null when not measured. */
function gpuGain(steps) {
  const speed = (gpu) => (steps.find((s) => (s.kind === 'present' || s.kind === 'other_gpu') && s.gpu === gpu && !s.gpu_failed) || {}).speed;
  const [on, off] = [speed(true), speed(false)];
  if (!on || !off) return null;
  const percent = Math.round((on / off - 1) * 100);
  return el('p', { class: 'note' }, percent > 0 ? t('admin.perf.gpu_gain', { percent }) : t('admin.perf.gpu_no_gain'));
}

function showSpeedTest(doc) {
  const p = doc.progress || { running: false };
  const { last, applied } = doc;
  wf('perf-test').hidden = p.running;
  wf('perf-test').disabled = !doc.available;
  wf('perf-cancel').hidden = !p.running;
  wf('perf-by-hand').hidden = !(doc.auto_tune && doc.encodes_by_hand);
  wf('perf-gpu-off').hidden = !doc.gpu_off_by_itself;
  wf('perf-apply').hidden = p.running || (doc.auto_tune && !doc.encodes_by_hand) || !last || sameTuning(last.recommended, doc.current);

  let state = '';
  if (p.running) state = p.step ? t('admin.perf.running', { step: p.step, steps: p.steps }) : t('admin.perf.preparing');
  else if (p.ended === 'cancelled') state = t('admin.perf.ended.cancelled');
  else if (p.ended === 'job_arrived') state = t('admin.perf.ended.job');
  else if (p.ended === 'timed_out') state = t('admin.perf.ended.time');
  else if (p.ended) state = t('admin.perf.ended.failed');
  else if (!last) state = t('admin.perf.never');
  wf('perf-state').textContent = state;

  const lines = [];
  if (last) {
    lines.push(el('p', { class: 'note' }, t('admin.perf.last', { when: fmtTime(last.at) })));
    lines.push(el('table', {}, el('tbody', {}, ...last.steps.map(stepRow))));
    if (last.gpu_skipped) lines.push(el('p', { class: 'note' }, t('admin.perf.gpu_skipped')));
    lines.push(gpuGain(last.steps));
    if (last.frames_identical === false) lines.push(el('p', { class: 'note bad' }, t('admin.perf.gpu_differs')));
    lines.push(el('p', { class: 'note' }, t('admin.perf.recommended', { tuning: tuningWords(last.recommended) })));
  }
  if (applied) {
    const words = { when: fmtTime(applied.at), to: tuningWords(applied.to), from: tuningWords(applied.from) };
    let text = t('admin.perf.applied', words);
    if (sameTuning(applied.from, applied.to)) text = t('admin.perf.applied_same', words);
    lines.push(el('p', { class: 'note ok' }, text));
  }
  render('perf-numbers', ...lines);
}

/** The test's state; asked again while it runs and the section is open. */
async function loadSpeedTest() {
  clearTimeout(perfTimer);
  const wasRunning = Boolean(perfTest && perfTest.progress && perfTest.progress.running);
  try {
    perfTest = await api('/api/admin/performance/test');
  } catch (e) {
    wf('perf-state').textContent = e.message;
    return;
  }
  showSpeedTest(perfTest);
  const running = Boolean(perfTest.progress && perfTest.progress.running);
  if (wasRunning && !running) {
    // Its result may have changed the number.
    const { max_concurrent_transcodes: encodes } = perfTest.current;
    wf('perf-transcodes').value = encodes;
    Object.assign(perfShown, { max_concurrent_transcodes: encodes });
  }
  if (running && sectionShown('settings')) perfTimer = setTimeout(loadSpeedTest, PERF_POLL_MS);
}

wf('perf-test').addEventListener('click', async () => {
  try {
    await api('/api/admin/performance/test', { method: 'POST', body: {} });
    await loadSpeedTest();
  } catch (e) {
    let text = e.message;
    if (e.code === 'JOBS_RUNNING') text = t('admin.perf.refused.jobs');
    if (e.code === 'ALREADY_RUNNING') text = t('admin.perf.refused.running');
    if (e.code === 'TOOLS_BUSY') text = t('admin.perf.refused.tools');
    wf('perf-state').textContent = text;
  }
});
wf('perf-cancel').addEventListener('click', async () => {
  try {
    await api('/api/admin/performance/test/cancel', { method: 'POST', body: {} });
    await loadSpeedTest();
  } catch (e) { toast(e.message, 'bad'); }
});
wf('perf-apply').addEventListener('click', () => savePerformance({
  max_concurrent_transcodes: perfTest.last.recommended.max_concurrent_transcodes,
}));

/** The section opened: every card from the saved settings. */
export function init() {
  loadSecrets();
  loadLlm();
  loadSpeedTest();
  if (setupState) {
    wf('wf-path').value = setupState.watchfolder_path || '';
    wf('wf-per-day').checked = !!setupState.watchfolder_per_journalist_day;
    wfSaved = { path: wf('wf-path').value, perDay: wf('wf-per-day').checked };
    wf('wf-in-use').textContent = setupState.watchfolder_in_use ? t('admin.wf.in_use', { path: setupState.watchfolder_in_use }) : '';
    fillDalet(setupState.ingest_copy);
    fillNetwork(setupState);
    if (setupState.operation) {
      fillOperation(setupState.operation);
      fillPerformance(setupState.operation);
    }
  }
}
