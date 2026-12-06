// T7 acceptance trial for explicit browser-recording wait checkpoints.
//
// Run it inside a private Xvfb with a temporary Chromium profile and a loopback
// CDP port; it never touches the desktop in use:
//
//   AAD_TEST_CHROME=/usr/bin/chromium OMEM_ARTIFACTS=<dir> \
//     xvfb-run -a --server-args='-screen 0 1280x800x24 -nolisten tcp' \
//     node tests/browser/record-checkpoint-trial.mjs --aad target/debug/aad
//
// It records the same business flow the discovery used (click 开始校验, wait for
// 校验完成, mark with --wait-name, click 继续), then replays the saved workflow
// on pages that become ready at 0, 2 and 4 seconds, on two pages that never
// become ready and on one that becomes ready after the budget. The same
// recording with the generated wait dropped is the "before" control: on the
// slow pages it clicks 继续 before the status appears, like the discovery.
// Page-side events, the recording JSONL, the walkthrough, the saved recording,
// the workflow, the journal and `aad review` are all written to
// $OMEM_ARTIFACTS for independent comparison.
import assert from 'node:assert/strict';
import {execFile} from 'node:child_process';
import {createHash} from 'node:crypto';
import {appendFile, chmod, copyFile, mkdir, mkdtemp, readFile, rm, stat, writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join, resolve} from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';

const here = new URL('.', import.meta.url);
const {fixture, connect} = await import(new URL('./fixture.mjs', here));

const arg = (name, fallback) => {
  const index = process.argv.indexOf(`--${name}`);
  return index >= 0 ? process.argv[index + 1] : fallback;
};
const aad = resolve(arg('aad', process.env.AAD_TEST_CLI || 'target/debug/aad'));
const chrome = arg('chrome', process.env.AAD_TEST_CHROME || '/usr/bin/chromium');
process.env.AAD_TEST_CHROME = chrome;
const artifacts = resolve(arg('out', process.env.OMEM_ARTIFACTS || join(tmpdir(), 'aad-checkpoint-trial')));
assert(process.env.DISPLAY, 'run this trial inside its own Xvfb (DISPLAY is not set)');
assert(process.env.XAUTHORITY, 'run this trial inside its own Xvfb (XAUTHORITY is not set)');

await mkdir(artifacts, {recursive: true});
const temp = await mkdtemp(join(tmpdir(), 'aad-checkpoint-trial-'));
const store = join(temp, 'store');
await mkdir(store);
// Each recorder wants a new directory whose parent already exists.
await mkdir(join(temp, 'recordings'), {recursive: true});
await mkdir(join(temp, 'leases'), {recursive: true});
// The control lease directory must be private to this user (0700); mkdir's
// mode is filtered by the umask, so set it explicitly.
await chmod(join(temp, 'leases'), 0o700);
const cliEnv = {
  ...process.env,
  AAD_RECORDINGS_DIR: store,
  AAD_RUN_STORE: join(temp, 'runs.sqlite3'),
  AAD_CONTROL_LEASE_DIR: join(temp, 'leases'),
};
// A private loopback fixture must not inherit an operator's request gate: it
// would route the CDP requests to an endpoint this trial cannot rely on.
for (const name of ['OMEM_URL', 'OMEM_TOKEN', 'AAD_REQUEST_GATE_URL', 'AAD_REQUEST_GATE_TOKEN']) {
  delete cliEnv[name];
}

function command(executable, args, env = cliEnv) {
  return new Promise(resolve => {
    const started = new Date().toISOString();
    execFile(executable, args, {env, timeout: 60_000, maxBuffer: 16 * 1024 * 1024}, async (error, stdout, stderr) => {
      const result = {
        started, ended: new Date().toISOString(), executable, args,
        exit_code: error ? error.code ?? null : 0, signal: error?.signal ?? null, stdout, stderr,
      };
      await appendFile(join(artifacts, 'commands.ndjson'), JSON.stringify(result) + '\n');
      resolve(result);
    });
  });
}

async function ok(args) {
  const result = await command(aad, args);
  assert.equal(result.exit_code, 0, JSON.stringify(result));
  return JSON.parse(result.stdout);
}

async function failed(args) {
  const result = await command(aad, args);
  assert.notEqual(result.exit_code, 0, `expected a failure: ${JSON.stringify(result)}`);
  return {result, json: JSON.parse(result.stdout || '{}')};
}

async function until(description, fn, maxMs = 15_000) {
  const deadline = performance.now() + maxMs;
  while (performance.now() < deadline) {
    const result = await fn();
    if (result) return result;
    await delay(30);
  }
  throw new Error(`timed out: ${description}`);
}

async function jsonl(path) {
  let raw;
  try {
    raw = await readFile(path, 'utf8');
  } catch (error) {
    if (error.code === 'ENOENT') return [];
    throw error;
  }
  return raw.split('\n').filter(Boolean).map(line => JSON.parse(line));
}

async function exists(path) {
  try {
    await stat(path);
    return true;
  } catch {
    return false;
  }
}

async function writeJson(name, value) {
  await writeFile(join(artifacts, name), JSON.stringify(value, null, 2) + '\n');
}

// One fixture page. The ready label is an ARIA status so --wait-role status can
// tell it apart from the duplicate note used by the ambiguity case.
const page = String.raw`<!doctype html>
<meta charset="UTF-8">
<title>AAD 校验回放试验</title>
<h1>AAD 校验回放试验</h1>
<button id="start" type="button">开始校验</button>
<button id="continue" type="button">继续</button>
<p id="ready" role="status" hidden>校验完成</p>
<button id="ready-alt" type="button" hidden>校验完成</button>
<p id="receipt" hidden></p>
<script>
  const config = __CONFIG__;
  const state = { ...config, events: [] };
  window.trialState = state;
  const ready = document.getElementById('ready');
  const readyAlt = document.getElementById('ready-alt');
  const receipt = document.getElementById('receipt');
  let started = 0;
  let clicks = 0;
  let receipts = 0;
  function log(event, fields = {}) {
    state.events.push({event, ms: performance.now(), epoch_ms: performance.timeOrigin + performance.now(), ...fields});
  }
  document.getElementById('start').addEventListener('click', event => {
    started += 1;
    log('start_clicked', {count: started, trusted: event.isTrusted});
    const showReady = () => {
      ready.hidden = false;
      if (config.duplicate) readyAlt.hidden = false;
      log('ready_visible', {text: ready.textContent, duplicate: !!config.duplicate});
    };
    if (config.delay_ms === 0) showReady();
    else setTimeout(showReady, config.delay_ms);
  });
  document.getElementById('continue').addEventListener('click', event => {
    clicks += 1;
    log('continue_clicked', {count: clicks, early: ready.hidden, trusted: event.isTrusted});
    if (ready.hidden) return;
    receipts += 1;
    receipt.textContent = '回执 ' + config.instance + '-' + receipts;
    receipt.hidden = false;
    log('receipt_rendered', {count: receipts, text: receipt.textContent});
  });
  log('page_loaded');
</script>`;

let config = {scenario: 'startup', delay_ms: 0, duplicate: false, instance: 0};
let nextInstance = 0;
let browser;
let browserCdp;
let targetCdp;
let currentTarget;
let stopRecording = false;
let recorder;

async function targets() {
  return (await fetch(`http://127.0.0.1:${browser.port}/json/list`)).json();
}

async function newPage(scenario) {
  nextInstance += 1;
  config = {...config, scenario, instance: nextInstance};
  const created = await browserCdp.call('Target.createTarget', {url: browser.url});
  const targetId = created.targetId;
  const found = await until('fresh page target', async () =>
    (await targets()).find(item => item.id === targetId && item.url === browser.url));
  if (currentTarget && currentTarget !== targetId) {
    await browserCdp.call('Target.closeTarget', {targetId: currentTarget}).catch(() => {});
  }
  targetCdp?.close();
  currentTarget = targetId;
  targetCdp = await connect(found.webSocketDebuggerUrl);
  const instance = await until('fresh page reset', () => targetCdp.eval(`(() => {
    const state = window.trialState;
    const button = document.getElementById('continue');
    return document.readyState === 'complete' && state?.scenario === ${JSON.stringify(scenario)}
      && state.events.length === 1 && document.getElementById('ready').hidden && button.checkVisibility()
      && !button.disabled && button.textContent === '继续' && state.instance;
  })()`));
  assert.equal(instance, nextInstance);
  return {targetId, instance};
}

async function savePageLog(label) {
  const state = await targetCdp.eval(`({...window.trialState,
    ready_visible: !document.getElementById('ready').hidden,
    ready_alt_visible: !document.getElementById('ready-alt').hidden,
    receipt_visible: !document.getElementById('receipt').hidden})`);
  await writeJson(`${label}.page.json`, state);
  return state;
}

function countEvents(state, name) {
  return state.events.filter(event => event.event === name).length;
}

const sha256 = bytes => createHash('sha256').update(bytes).digest('hex');

async function appId() {
  const apps = await ok(['apps', '--title', 'AAD 校验回放试验']);
  const matches = apps.apps.filter(app => app.provider === 'browser.cdp' && app.metadata.url === browser.url);
  assert.equal(matches.length, 1, JSON.stringify(apps));
  return matches[0].resource_id;
}

async function click(id, label) {
  const match = await ok(['find', id, '--role', 'button', '--name', label]);
  assert.notEqual(match.found, false, JSON.stringify(match));
  await ok(['do', 'click', id, '--role', 'button', '--name', label, '--fx', '0.5', '--fy', '0.5']);
}

function markArgs(out, mark) {
  const args = ['browser', 'record', 'mark', '--out', out];
  if (mark.note !== undefined) args.push('--note', mark.note);
  if (mark.name !== undefined) args.push('--wait-name', mark.name);
  if (mark.role !== undefined) args.push('--wait-role', mark.role);
  if (mark.within !== undefined) args.push('--within-ms', String(mark.within));
  return args;
}

async function mark(out, spec) {
  const result = await command(aad, markArgs(out, spec));
  let json;
  try {
    json = JSON.parse(result.stdout || '{}');
  } catch {
    json = {};
  }
  return {result, json};
}

async function recordFlow(label, pageConfig, steps) {
  config = {...config, ...pageConfig};
  const fresh = await newPage(pageConfig.scenario);
  const out = join(temp, 'recordings', label);
  recorder = command(aad, ['browser', 'record', 'start', '--cdp-port', String(browser.port),
    '--page', fresh.targetId, '--out', out, '--seconds', '120', '--redact-network']);
  stopRecording = true;
  await until('recording captured the page controls', async () => {
    const manifest = JSON.parse(await readFile(join(out, 'manifest.json'), 'utf8').catch(() => '{}'));
    const ui = await readFile(join(out, 'evidence', 'ui.jsonl'), 'utf8').catch(() => '');
    return manifest.status === 'recording' && ui.includes('开始校验') && ui.includes('继续');
  });
  const id = await appId();
  await click(id, '开始校验');
  if (steps.waitReady) {
    await until('ready label became visible', () => targetCdp.eval(
      "document.getElementById('ready').checkVisibility() && document.getElementById('ready').textContent === '校验完成'"
    ));
    if (pageConfig.duplicate) {
      await until('duplicate label became visible', () => targetCdp.eval(
        "document.getElementById('ready-alt').checkVisibility() && document.getElementById('ready-alt').textContent === '校验完成'"
      ));
    }
  }
  const marks = [];
  for (const spec of steps.marks ?? []) marks.push(await mark(out, spec));
  if (steps.continue) await click(id, '继续');
  await delay(500);
  await ok(['browser', 'record', 'stop', '--out', out]);
  assert.equal((await recorder).exit_code, 0);
  stopRecording = false;
  const pageState = await savePageLog(label);
  for (const file of ['manifest.json', 'steps.jsonl', 'walkthrough.md']) {
    if (await exists(join(out, file))) await copyFile(join(out, file), join(artifacts, `${label}.${file}`));
  }
  const manifest = JSON.parse(await readFile(join(out, 'manifest.json'), 'utf8'));
  assert.equal(manifest.status, 'complete');
  assert.equal(manifest.gaps, 0);
  return {out, marks, pageState, manifest};
}

function checkpointSequence(rows) {
  return rows
    .filter(row => row.kind === 'checkpoint' || row.action?.kind === 'click')
    .map(row => (row.kind === 'checkpoint' ? {kind: 'checkpoint', row} : {kind: 'click', label: row.action.label, row}));
}

async function replay(label, workflow, pageConfig, extraMs) {
  config = {...config, ...pageConfig};
  const fresh = await newPage(pageConfig.scenario);
  const journal = join(artifacts, `${label}.journal.ndjson`);
  const run = await command(aad, ['run', workflow, '--permission', 'desktop.input',
    '--permission', 'desktop.observe', '--journal', journal]);
  await writeFile(join(artifacts, `${label}.aad.json`), run.stdout || '{}\n');
  const result = runResult(run);
  const review = await reviewJournal(label, journal, result.status);
  const events = await jsonl(journal);
  if (extraMs > 0) await delay(extraMs);
  const state = await savePageLog(label);
  return {run, state, journal, review, events, instance: fresh.instance};
}

function runResult(run) {
  try {
    return JSON.parse(run.stdout || '{}');
  } catch {
    return {};
  }
}

async function journalFailure(journal) {
  const events = await jsonl(journal);
  const failed = events.find(event => event.type === 'action.failed');
  return {events, failed: failed?.payload};
}

function stepEvents(events, id) {
  const of = (type) => events.filter(event => event.type === type && event.payload?.id === id);
  return {
    started: of('action.started').length,
    finished: of('action.finished').length,
    failed: of('action.failed').length,
    step_finished: of('step.finished').filter(event => event.payload?.status === 'succeeded').length,
  };
}

// `aad review` reads the journal back through the public entry point. It must
// agree with the run result: the same terminal status, the same failed step and
// no unconfirmed action.
async function reviewJournal(label, journal, expectedStatus) {
  const reviewed = await ok(['review', journal]);
  await writeJson(`${label}.review.json`, reviewed);
  assert.equal(reviewed.status, expectedStatus, `${label}: ${JSON.stringify(reviewed)}`);
  assert.equal(reviewed.unconfirmed_action, null, `${label}: ${JSON.stringify(reviewed)}`);
  return reviewed;
}

try {
  const versions = {};
  for (const [key, tool, args] of [
    ['commit', 'git', ['rev-parse', 'HEAD']],
    ['aad', aad, ['--version']],
    ['browser', chrome, ['--version']],
  ]) {
    const result = await command(tool, args);
    assert.equal(result.exit_code, 0, JSON.stringify(result));
    versions[key] = result.stdout.trim();
  }
  await writeJson('environment.json', {
    ...versions, display: process.env.DISPLAY, node: process.versions.node,
    temporary_storage: true, artifacts,
  });

  browser = await fixture((req, res) => {
    if (req.url !== '/') {
      res.writeHead(204).end();
      return;
    }
    res.writeHead(200, {'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-store'});
    res.end(page.replace('__CONFIG__', JSON.stringify(config)));
  }, [
    '--window-size=1024,768', '--disable-background-networking', '--disable-component-update',
    '--disable-sync', '--no-proxy-server', '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1',
  ], {headed: true});
  // `aad apps`, `find`, `do` and `run` reach this fixture's page only through
  // the loopback CDP port the control session reads from the environment.
  cliEnv.AAD_CDP_PORT = String(browser.port);
  browserCdp = await connect((await (await fetch(`http://127.0.0.1:${browser.port}/json/version`)).json()).webSocketDebuggerUrl);
  currentTarget = browser.target.id;
  targetCdp = browser.cdp;
  await writeJson('environment.json', {
    ...versions, display: process.env.DISPLAY, node: process.versions.node,
    target_url: browser.url, cdp_port: browser.port, browser_headed: true, temporary_storage: true, artifacts,
  });

  // 1. The main recording: a bound checkpoint between the two clicks.
  const main = await recordFlow('validation-checkpoint', {scenario: 'record-main', delay_ms: 1000, duplicate: false}, {
    waitReady: true,
    marks: [{name: '校验完成', role: 'status', within: 8000, note: '等到校验完成才继续'}],
    continue: true,
  });
  assert.equal(main.marks[0].result.exit_code, 0, JSON.stringify(main.marks[0].result));
  assert.equal(main.marks[0].json.checkpoint, 'bound');
  assert.equal(main.marks[0].json.within_ms, 8000);
  assert.deepEqual(main.marks[0].json.locator, {role: 'status', name: '校验完成'});

  const mainRows = await jsonl(join(main.out, 'steps.jsonl'));
  const sequence = checkpointSequence(mainRows);
  assert.deepEqual(sequence.map(item => (item.kind === 'checkpoint' ? 'checkpoint' : item.label)),
    ['开始校验', 'checkpoint', '继续']);
  const checkpoint = sequence[1].row;
  assert.equal(checkpoint.action.state, 'bound');
  assert.equal(checkpoint.action.url, browser.url);
  assert.deepEqual(checkpoint.action.locator, {role: 'status', name: '校验完成'});
  assert.equal(checkpoint.action.within_ms, 8000);
  assert.equal(checkpoint.action.note, '等到校验完成才继续');
  assert.equal(mainRows.filter(row => row.kind === 'checkpoint').length, 1);

  await ok(['browser', 'record', 'export', '--out', main.out]);
  const walkthrough = await readFile(join(main.out, 'walkthrough.md'), 'utf8');
  assert(walkthrough.includes('校验完成'), walkthrough);
  assert(walkthrough.includes('8000'), walkthrough);
  assert(walkthrough.includes('等到校验完成才继续'), walkthrough);

  const saved = await ok(['browser', 'record', 'steps', '--out', main.out, '--save', 'validation-checkpoint']);
  await writeJson('export.json', saved);
  assert.equal(saved.count, 3);
  assert.equal(saved.skipped.length, 0);
  const waitStep = saved.steps[1];
  assert.equal(waitStep.id, `wait${checkpoint.id}`);
  assert.equal(waitStep.within_ms, 8000);
  assert.deepEqual(waitStep.read[0].locator, {role: 'status', name: '校验完成'});
  assert.equal(waitStep.read[0].property, 'present');
  assert.deepEqual(waitStep.expect, {[`${waitStep.id}_present`]: true});
  assert.equal(waitStep.note, '等到校验完成才继续');
  assert.equal(saved.steps.filter(step => step.read).length, 1);

  const mainWorkflow = saved.saved.workflow_path;
  assert(await exists(mainWorkflow));
  const workflow = JSON.parse(await readFile(mainWorkflow, 'utf8'));
  assert.equal(workflow.steps.length, 3);
  assert.equal(workflow.steps[1].uses, 'control.session.read@1');
  assert.equal(workflow.steps[1].with.step.within_ms, 8000);
  assert.equal(workflow.steps[1].with.step.read[0].property, 'present');
  assert.equal(workflow.steps[1].with.step.expect[`${waitStep.id}_present`], true);
  assert.deepEqual(workflow.outputs, {[`${waitStep.id}_present`]: {value: `\${{ steps['${waitStep.id}'].output.values['${waitStep.id}_present'] }}`}});
  const validated = await ok(['validate', mainWorkflow]);
  assert.equal(validated.status, 'valid');
  assert.equal(validated.steps, 3);
  await copyFile(mainWorkflow, join(artifacts, 'validation-checkpoint.workflow.json'));
  await copyFile(saved.saved.recording_path, join(artifacts, 'validation-checkpoint.recording.json'));
  const mainWorkflowBytes = await readFile(mainWorkflow);
  const mainWorkflowHash = createHash('sha256').update(mainWorkflowBytes).digest('hex');

  // 2. A recording whose wait budget is two seconds, for the timeout samples.
  const timeout = await recordFlow('validation-timeout', {scenario: 'record-timeout', delay_ms: 1000, duplicate: false}, {
    waitReady: true,
    marks: [{name: '校验完成', role: 'status', within: 2000, note: '两秒预算'}],
    continue: true,
  });
  assert.equal(timeout.marks[0].result.exit_code, 0, JSON.stringify(timeout.marks[0].result));
  const timeoutSaved = await ok(['browser', 'record', 'steps', '--out', timeout.out, '--save', 'validation-timeout']);
  assert.equal(timeoutSaved.count, 3);
  assert.equal(timeoutSaved.steps[1].within_ms, 2000);
  const timeoutWorkflow = timeoutSaved.saved.workflow_path;
  assert.equal((await ok(['validate', timeoutWorkflow])).status, 'valid');
  await copyFile(timeoutWorkflow, join(artifacts, 'validation-timeout.workflow.json'));
  await copyFile(timeoutSaved.saved.recording_path, join(artifacts, 'validation-timeout.recording.json'));

  // 3. A plain note must keep the old two-click output.
  const note = await recordFlow('plain-note', {scenario: 'record-note', delay_ms: 1000, duplicate: false}, {
    waitReady: true,
    marks: [{note: '普通备注，不是等待'}],
    continue: true,
  });
  assert.equal(note.marks[0].result.exit_code, 0);
  const noteSteps = await ok(['browser', 'record', 'steps', '--out', note.out]);
  await writeJson('plain-note.export.json', noteSteps);
  assert.equal(noteSteps.count, 2);
  assert(noteSteps.steps.every(step => !step.read), JSON.stringify(noteSteps));

  // 4. A wrong name is recorded as unbound, then a later bound mark before the
  //    next action supersedes it and the recording still converts.
  const rebind = await recordFlow('checkpoint-rebind', {scenario: 'record-rebind', delay_ms: 1000, duplicate: false}, {
    waitReady: true,
    marks: [
      {name: '不存在的状态', role: 'status'},
      {name: '校验完成', role: 'status', within: 8000},
    ],
    continue: true,
  });
  assert.notEqual(rebind.marks[0].result.exit_code, 0);
  assert.equal(rebind.marks[0].json.error.code, 'RECORDING.CHECKPOINT_UNBOUND');
  assert.equal(rebind.marks[0].json.error.reason.code, 'CONTROL.NOT_FOUND');
  assert.equal(rebind.marks[1].result.exit_code, 0, JSON.stringify(rebind.marks[1].result));
  const rebindRows = await jsonl(join(rebind.out, 'steps.jsonl'));
  assert.equal(rebindRows.filter(row => row.kind === 'checkpoint').length, 2);
  const rebindSteps = await ok(['browser', 'record', 'steps', '--out', rebind.out]);
  await writeJson('checkpoint-rebind.export.json', rebindSteps);
  assert.equal(rebindSteps.count, 3);
  assert(rebindSteps.skipped.some(item => item.reason === 'checkpoint_superseded'
    && item.source_row === rebind.marks[0].json.error.source_row), JSON.stringify(rebindSteps.skipped));
  assert.equal(rebindSteps.steps.filter(step => step.read).length, 1);

  // 5. An unbound declaration still in force at the end blocks conversion, and
  //    --overwrite must leave the earlier named products byte-identical.
  const unbound = await recordFlow('checkpoint-unbound', {scenario: 'record-unbound', delay_ms: 1000, duplicate: false}, {
    waitReady: true,
    marks: [{name: '不存在的状态', role: 'status'}],
    continue: false,
  });
  assert.notEqual(unbound.marks[0].result.exit_code, 0);
  assert.equal(unbound.marks[0].json.error.code, 'RECORDING.CHECKPOINT_UNBOUND');
  const beforeWorkflow = await readFile(mainWorkflow);
  const beforeRecording = await readFile(join(store, 'validation-checkpoint.recording.json'));
  const zeroOverwrite = {
    workflow_sha256_before: sha256(beforeWorkflow),
    recording_sha256_before: sha256(beforeRecording),
  };
  const blocked = await failed(['browser', 'record', 'steps', '--out', unbound.out,
    '--save', 'validation-checkpoint', '--overwrite']);
  assert.equal(blocked.json.error.code, 'RECORDING.CHECKPOINT_INVALID');
  assert.equal(blocked.json.error.checkpoints[0].source_row, unbound.marks[0].json.error.source_row);
  const afterWorkflow = await readFile(mainWorkflow);
  const afterRecording = await readFile(join(store, 'validation-checkpoint.recording.json'));
  assert.deepEqual(afterWorkflow, beforeWorkflow);
  assert.deepEqual(afterRecording, beforeRecording);
  Object.assign(zeroOverwrite, {
    workflow_sha256_after: sha256(afterWorkflow),
    recording_sha256_after: sha256(afterRecording),
    unchanged: sha256(afterWorkflow) === zeroOverwrite.workflow_sha256_before
      && sha256(afterRecording) === zeroOverwrite.recording_sha256_before,
  });
  assert.equal(zeroOverwrite.unchanged, true);
  assert.equal(await exists(join(store, 'checkpoint-unbound.recording.json')), false);
  assert.equal(await exists(join(store, 'checkpoint-unbound.workflow.json')), false);

  // 6. Two elements share the name: no role is ambiguous, and adding the role
  //    binds the status one. A later bound mark supersedes the ambiguous one.
  const ambiguous = await recordFlow('checkpoint-ambiguous', {scenario: 'record-ambiguous', delay_ms: 1000, duplicate: true}, {
    waitReady: true,
    marks: [
      {name: '校验完成'},
      {name: '校验完成', role: 'status', within: 8000},
    ],
    continue: true,
  });
  assert.notEqual(ambiguous.marks[0].result.exit_code, 0);
  assert.equal(ambiguous.marks[0].json.error.code, 'RECORDING.CHECKPOINT_UNBOUND');
  assert.equal(ambiguous.marks[0].json.error.reason.code, 'CONTROL.AMBIGUOUS');
  assert.equal(ambiguous.marks[1].result.exit_code, 0, JSON.stringify(ambiguous.marks[1].result));
  const ambiguousSteps = await ok(['browser', 'record', 'steps', '--out', ambiguous.out]);
  await writeJson('checkpoint-ambiguous.export.json', ambiguousSteps);
  assert.equal(ambiguousSteps.count, 3);
  assert(ambiguousSteps.skipped.some(item => item.reason === 'checkpoint_superseded'
    && item.source_row === ambiguous.marks[0].json.error.source_row), JSON.stringify(ambiguousSteps.skipped));
  assert.equal(ambiguousSteps.steps.filter(step => step.read).length, 1);

  // 7. An old recording without the capability refuses the declaration before
  //    touching the browser or writing a command.
  const legacy = join(temp, 'legacy-recording');
  await mkdir(legacy);
  await writeFile(join(legacy, 'manifest.json'), JSON.stringify({
    kind: 'BrowserRecording', version: 1, session_id: 'legacy', status: 'recording',
    started_ms: 0, updated_ms: 0, options: {port: browser.port, page: currentTarget},
    pid: 1, steps: 0, bytes: 0, gaps: 0, filtered_requests: {},
  }));
  const legacyMark = await failed(['browser', 'record', 'mark', '--out', legacy,
    '--wait-name', '校验完成', '--wait-role', 'status']);
  assert.equal(legacyMark.json.error.code, 'RECORDING.CHECKPOINT_UNSUPPORTED');
  assert.equal(await exists(join(legacy, 'commands.jsonl')), false);

  // 8. An old action-only recording converts exactly as before: two steps, no
  //    wait and no skipped entries.
  const legacySteps = join(temp, 'legacy-steps');
  await mkdir(legacySteps);
  await writeFile(join(legacySteps, 'manifest.json'), JSON.stringify({
    kind: 'BrowserRecording', version: 1, session_id: 'legacy-steps', status: 'complete',
    started_ms: 0, updated_ms: 0, options: {}, pid: 1, steps: 3, bytes: 0, gaps: 0, filtered_requests: {},
  }));
  await writeFile(join(legacySteps, 'steps.jsonl'), [
    {id: 0, at_ms: 0, page_id: 'page', frame_id: '', kind: 'baseline',
      action: {url: browser.url, title: 'AAD 校验回放试验'}, changes: [], screenshots: [], network: [], omitted_changes: 0},
    {id: 1, at_ms: 1, page_id: 'page', frame_id: '', kind: 'action',
      action: {kind: 'click', label: '开始校验', url: browser.url, at_ms: 1, control: {role: 'button', name: '开始校验'}},
      changes: [], screenshots: [], network: [], omitted_changes: 0},
    {id: 2, at_ms: 2, page_id: 'page', frame_id: '', kind: 'action',
      action: {kind: 'click', label: '继续', url: browser.url, at_ms: 2, control: {role: 'button', name: '继续'}},
      changes: [], screenshots: [], network: [], omitted_changes: 0},
  ].map(row => JSON.stringify(row)).join('\n') + '\n');
  const legacyConverted = await ok(['browser', 'record', 'steps', '--out', legacySteps]);
  assert.equal(legacyConverted.count, 2);
  assert.deepEqual(legacyConverted.steps.map(step => step.id), ['rec1', 'rec2']);
  assert.deepEqual(legacyConverted.skipped, []);
  assert(legacyConverted.steps.every(step => !step.read));

  // 9. Replay: the status must appear before 继续, and 继续 must happen once.
  const replays = [];
  for (const [label, delayMs] of [['replay-0s', 0], ['replay-2s', 2000], ['replay-4s', 4000]]) {
    const outcome = await replay(label, mainWorkflow,
      {scenario: label, delay_ms: delayMs, duplicate: false}, delayMs + 300);
    const result = runResult(outcome.run);
    assert.equal(outcome.run.exit_code, 0, JSON.stringify(outcome.run));
    assert.equal(result.status, 'succeeded');
    const state = outcome.state;
    assert.equal(countEvents(state, 'start_clicked'), 1, label);
    assert.equal(countEvents(state, 'ready_visible'), 1, label);
    assert.equal(countEvents(state, 'continue_clicked'), 1, label);
    assert.equal(countEvents(state, 'receipt_rendered'), 1, label);
    const started = state.events.find(event => event.event === 'start_clicked');
    const ready = state.events.find(event => event.event === 'ready_visible');
    const continued = state.events.find(event => event.event === 'continue_clicked');
    assert.equal(continued.early, false, label);
    assert(continued.ms >= ready.ms, label);
    // The page itself was slow: the status appeared about `delayMs` after the
    // 开始校验 click, and the click only landed after that.
    assert(Math.abs((ready.ms - started.ms) - delayMs) < 500, `${label}: ready after ${ready.ms - started.ms}ms`);
    // The checkpoint is one read step with one assertion: it is dispatched and
    // finishes exactly once, and each recorded click is dispatched once.
    assert.deepEqual(stepEvents(outcome.events, waitStep.id),
      {started: 1, finished: 1, failed: 0, step_finished: 1}, label);
    for (const click of ['rec1', 'rec2']) {
      assert.deepEqual(stepEvents(outcome.events, click),
        {started: 1, finished: 1, failed: 0, step_finished: 1}, `${label}:${click}`);
    }
    assert.equal(outcome.review.status, 'succeeded', label);
    assert.equal(outcome.review.last_action_error, null, label);
    replays.push({
      label, instance: outcome.instance, aad_exit: outcome.run.exit_code, aad_status: result.status,
      review_status: outcome.review.status,
      ready_after_start_ms: Number((ready.ms - started.ms).toFixed(1)),
      ready_ms: Number(ready.ms.toFixed(1)), continue_ms: Number(continued.ms.toFixed(1)),
      starts: countEvents(state, 'start_clicked'), continues: countEvents(state, 'continue_clicked'),
      receipts: countEvents(state, 'receipt_rendered'), early_clicks: 0,
      wait_step_events: stepEvents(outcome.events, waitStep.id),
    });
  }

  // 9b. Control for the "before" result: the same real recording with only the
  //     generated wait step dropped, which is what the old converter produced.
  //     On a slow page it clicks 继续 before the status appears and renders no
  //     receipt, reproducing the discovery on the same fixture.
  const controlWorkflow = JSON.parse(await readFile(mainWorkflow, 'utf8'));
  controlWorkflow.steps = controlWorkflow.steps.filter(step => step.uses !== 'control.session.read@1');
  delete controlWorkflow.outputs[`${waitStep.id}_present`];
  const beforePath = join(temp, 'before-checkpoint.workflow.json');
  await writeFile(beforePath, JSON.stringify(controlWorkflow, null, 2) + '\n');
  await copyFile(beforePath, join(artifacts, 'before-checkpoint.workflow.json'));
  assert.equal((await ok(['validate', beforePath])).status, 'valid');
  const beforeReplays = [];
  for (const [label, delayMs] of [['before-2s', 2000], ['before-4s', 4000]]) {
    const outcome = await replay(label, beforePath,
      {scenario: label, delay_ms: delayMs, duplicate: false}, delayMs + 300);
    const result = runResult(outcome.run);
    assert.equal(outcome.run.exit_code, 0, label);
    assert.equal(result.status, 'succeeded', label);
    assert.equal(countEvents(outcome.state, 'start_clicked'), 1, label);
    assert.equal(countEvents(outcome.state, 'ready_visible'), 1, label);
    assert.equal(countEvents(outcome.state, 'continue_clicked'), 1, label);
    assert.equal(countEvents(outcome.state, 'receipt_rendered'), 0, label);
    const started = outcome.state.events.find(event => event.event === 'start_clicked');
    const continued = outcome.state.events.find(event => event.event === 'continue_clicked');
    assert.equal(continued.early, true, label);
    beforeReplays.push({
      label, aad_exit: outcome.run.exit_code, aad_status: result.status,
      continue_after_start_ms: Number((continued.ms - started.ms).toFixed(1)),
      starts: countEvents(outcome.state, 'start_clicked'),
      continues: countEvents(outcome.state, 'continue_clicked'),
      receipts: countEvents(outcome.state, 'receipt_rendered'),
      early: continued.early,
    });
  }

  // 10. Timeout, twice: the page never becomes ready inside the two-second
  //     budget, so the wait fails with STEP.CHECK_FAILED and 继续 never happens.
  const timeouts = [];
  for (const [label, delayMs] of [['timeout-never', 60_000], ['timeout-never-2', 90_000]]) {
    const outcome = await replay(label, timeoutWorkflow,
      {scenario: label, delay_ms: delayMs, duplicate: false}, 0);
    const result = runResult(outcome.run);
    assert.notEqual(outcome.run.exit_code, 0, label);
    assert.equal(result.status, 'failed', label);
    assert.equal(result.error.code, 'STEP.CHECK_FAILED', label);
    assert.equal(countEvents(outcome.state, 'start_clicked'), 1, label);
    assert.equal(countEvents(outcome.state, 'ready_visible'), 0, label);
    assert.equal(countEvents(outcome.state, 'continue_clicked'), 0, label);
    assert.equal(countEvents(outcome.state, 'receipt_rendered'), 0, label);
    assert.equal(outcome.state.ready_visible, false, label);
    const journal = await journalFailure(outcome.journal);
    assert.equal(journal.failed.error.code, 'STEP.CHECK_FAILED', label);
    assert.equal(journal.failed.id, waitStep.id, label);
    // The read assertion ran once and failed; 继续 (rec2) never started.
    assert.deepEqual(stepEvents(outcome.events, waitStep.id),
      {started: 1, finished: 0, failed: 1, step_finished: 0}, label);
    assert.deepEqual(stepEvents(outcome.events, 'rec1'),
      {started: 1, finished: 1, failed: 0, step_finished: 1}, label);
    assert.deepEqual(stepEvents(outcome.events, 'rec2'),
      {started: 0, finished: 0, failed: 0, step_finished: 0}, label);
    assert.equal(outcome.review.status, 'failed', label);
    assert.equal(outcome.review.last_action_error.step, waitStep.id, label);
    assert.equal(outcome.review.last_action_error.code, 'STEP.CHECK_FAILED', label);
    timeouts.push({
      label, aad_exit: outcome.run.exit_code, aad_status: result.status,
      error: result.error.code, review_status: outcome.review.status,
      review_last_error: outcome.review.last_action_error,
      starts: countEvents(outcome.state, 'start_clicked'),
      ready: countEvents(outcome.state, 'ready_visible'),
      continues: countEvents(outcome.state, 'continue_clicked'),
      receipts: countEvents(outcome.state, 'receipt_rendered'),
      wait_step_events: stepEvents(outcome.events, waitStep.id),
    });
  }

  // 11. Late: the status arrives six seconds after the two-second budget, so
  //     the run has already failed and 继续 stays at zero.
  const late = await replay('timeout-late-6s', timeoutWorkflow,
    {scenario: 'timeout-late-6s', delay_ms: 6000, duplicate: false}, 6500);
  const lateResult = runResult(late.run);
  assert.notEqual(late.run.exit_code, 0);
  assert.equal(lateResult.status, 'failed');
  assert.equal(lateResult.error.code, 'STEP.CHECK_FAILED');
  assert.equal(countEvents(late.state, 'start_clicked'), 1);
  assert.equal(countEvents(late.state, 'ready_visible'), 1);
  assert.equal(countEvents(late.state, 'continue_clicked'), 0);
  assert.equal(countEvents(late.state, 'receipt_rendered'), 0);
  const lateJournal = await journalFailure(late.journal);
  assert.equal(lateJournal.failed.error.code, 'STEP.CHECK_FAILED');
  assert.equal(lateJournal.failed.id, waitStep.id);
  assert.deepEqual(stepEvents(late.events, waitStep.id),
    {started: 1, finished: 0, failed: 1, step_finished: 0});
  assert.deepEqual(stepEvents(late.events, 'rec2'),
    {started: 0, finished: 0, failed: 0, step_finished: 0});
  assert.equal(late.review.status, 'failed');
  assert.equal(late.review.last_action_error.code, 'STEP.CHECK_FAILED');
  const lateReady = late.state.events.find(event => event.event === 'ready_visible');
  const lateStart = late.state.events.find(event => event.event === 'start_clicked');
  assert(Math.abs((lateReady.ms - lateStart.ms) - 6000) < 1000,
    `late ready after ${lateReady.ms - lateStart.ms}ms`);

  const report = {
    workflow: mainWorkflow,
    workflow_sha256: mainWorkflowHash,
    recording_rows: mainRows.length,
    checkpoint_source_row: checkpoint.id,
    wait_step: waitStep.id,
    replays,
    before_replays: beforeReplays,
    timeouts,
    timeout_late_6s: {
      aad_exit: late.run.exit_code, aad_status: lateResult.status,
      error: lateResult.error.code, review_status: late.review.status,
      review_last_error: late.review.last_action_error,
      starts: countEvents(late.state, 'start_clicked'),
      ready: countEvents(late.state, 'ready_visible'),
      ready_after_start_ms: Number((lateReady.ms - lateStart.ms).toFixed(1)),
      continues: countEvents(late.state, 'continue_clicked'),
      receipts: countEvents(late.state, 'receipt_rendered'),
      wait_step_events: stepEvents(late.events, waitStep.id),
    },
    zero_overwrite: zeroOverwrite,
    unbound: {
      wrong_name: rebind.marks[0].json.error,
      superseded: rebindSteps.skipped,
      blocked: blocked.json.error,
      ambiguous: ambiguous.marks[0].json.error,
      legacy_mark: legacyMark.json.error,
    },
    plain_note_steps: noteSteps.steps.map(step => step.id),
    legacy_steps: legacyConverted.steps.map(step => step.id),
  };
  await writeJson('comparison.json', report);
  console.log(JSON.stringify(report, null, 2));
} finally {
  if (stopRecording) {
    await command(aad, ['browser', 'record', 'stop', '--out', join(temp, 'recordings', 'validation-checkpoint')]);
    await recorder;
  }
  targetCdp?.close();
  browserCdp?.close();
  await browser?.close();
  await rm(temp, {recursive: true, maxRetries: 5, retryDelay: 100});
}
