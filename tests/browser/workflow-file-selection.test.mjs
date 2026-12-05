import assert from 'node:assert/strict';
import {execFile, spawn} from 'node:child_process';
import {once} from 'node:events';
import {mkdir, readFile, symlink, writeFile} from 'node:fs/promises';
import {join, resolve} from 'node:path';
import {createInterface} from 'node:readline';
import {test} from 'node:test';
import {promisify} from 'node:util';
import {fixture} from './fixture.mjs';

const cli = process.env.AAD_TEST_CLI || resolve('target/debug/aad');
const exec = promisify(execFile);

async function withServer(port, env, grants, run) {
  const child = spawn(cli, ['mcp', '--browser-port', String(port), '--allow-input', ...grants],
    {env, stdio: ['pipe', 'pipe', 'inherit']});
  const closed = once(child, 'close');
  const lines = createInterface({input: child.stdout})[Symbol.asyncIterator]();
  let id = 0;
  try {
    await run(async (name, args) => {
      child.stdin.write(JSON.stringify({jsonrpc: '2.0', id: ++id, method: 'tools/call', params: {name, arguments: args}}) + '\n');
      const message = JSON.parse((await lines.next()).value);
      assert.equal(message.id, id);
      return JSON.parse(message.result.content[0].text);
    });
  } finally {
    child.stdin.end();
    await closed;
  }
}

test('saved file inputs upload only run-supplied files within CLI or MCP server grants',
  {skip: !process.env.AAD_TEST_CHROME, timeout: 60000}, async context => {
    const received = [];
    const page = await fixture(async (request, response) => {
      if (request.method === 'POST') {
        const body = [];
        for await (const chunk of request) body.push(chunk);
        received.push([decodeURIComponent(request.url.slice(1)), Buffer.concat(body).toString()]);
        response.end();
        return;
      }
      response.setHeader('Content-Type', 'text/html');
      response.end(`<input type="file" aria-label="Attachments" multiple><script>
        document.querySelector('input').onchange = event => window.sent = (async () => {
          for (const file of event.target.files) await fetch('/' + encodeURIComponent(file.name), {method:'POST', body:file});
        })();</script>`);
    });
    context.after(() => page.close());
    const env = {...process.env, AAD_CDP_PORT: String(page.port), AAD_RECORDINGS_DIR: join(page.root, 'store'),
      AAD_CONTROL_LEASE_DIR: join(page.root, 'leases')};
    const firstRoot = join(page.root, 'inbox'), secondRoot = join(page.root, 'more');
    await Promise.all([mkdir(firstRoot), mkdir(secondRoot)]);
    const first = join(firstRoot, 'first.txt'), second = join(secondRoot, 'second.txt');
    await Promise.all([writeFile(first, 'first payload'), writeFile(second, 'second payload')]);
    const inputs = files => ({rec1_files: files});
    await withServer(page.port, env, [], async tool => {
      for (const type of ['upload', 'choose_files']) {
        const result = await tool('save_workflow', {name: type, steps: [{id: 'rec1', app: {provider:'browser.cdp', url:page.url},
          locator: {name:'Attachments'}, action: {type, files:[first]}, input: {name:'rec1_files', sensitive:false}}]});
        assert.deepEqual(result.inputs_required, ['rec1_files'], JSON.stringify(result));
        for (const path of [result.recording_path, result.path]) assert.ok(!(await readFile(path, 'utf8')).includes('first.txt'));
        const described = await tool('describe_workflow', {name:type});
        assert.deepEqual(described.inputs.rec1_files.schema, {type:'array', items:{type:'string'}});
      }
      const args = {name:'upload', inputs:inputs([first])};
      assert.equal((await tool('run_workflow', args)).error.code, 'POLICY.DENIED');
      assert.equal((await tool('run_workflow', {...args, upload_dirs:[firstRoot]})).code, 'MCP.INVALID_ARGUMENT');
    });
    const run = (files, ...flags) => exec(cli, ['run', 'upload', '--inputs', JSON.stringify(inputs(files)),
      '--permission', 'desktop.observe', ...flags], {env});
    const input = ['--permission', 'desktop.input'];
    const root = ['--allow-upload-dir', firstRoot];
    const denied = error => JSON.parse(error.stdout).error.code === 'POLICY.DENIED';
    await assert.rejects(run([first], ...root), denied);
    await assert.rejects(run([first], ...input), denied);
    await assert.rejects(run([first, second], ...input, ...root), denied);
    if (process.platform !== 'win32') {
      const link = join(firstRoot, 'outside-link');
      await symlink(second, link);
      await assert.rejects(run([link], ...input, ...root), denied);
    }
    assert.deepEqual(received, []);
    assert.equal(await page.cdp.eval('document.querySelector("input").files.length'), 0);

    const result = await run([first, second], ...input, ...root, '--allow-upload-dir', secondRoot);
    assert.equal(JSON.parse(result.stdout).status, 'succeeded');
    await page.cdp.eval('window.sent');
    assert.deepEqual(received, [['first.txt','first payload'], ['second.txt','second payload']]);
    await withServer(page.port, env, root, async tool => {
      const replay = files => tool('run_workflow', {name:'choose_files', inputs:inputs(files)});
      assert.equal((await replay([second])).error.code, 'POLICY.DENIED');
      assert.equal((await replay([first])).status, 'succeeded');
      await page.cdp.eval('window.sent');
      assert.deepEqual(received.slice(2), [['first.txt','first payload']]);
    });
  });

test('CLI and MCP identify the declared input behind a table argument or whole-object upload binding',
  {skip: !process.env.AAD_TEST_CHROME, timeout: 60000}, async context => {
    const received = [];
    const page = await fixture(async (request, response) => {
      if (request.method === 'POST') {
        const body = [];
        for await (const chunk of request) body.push(chunk);
        received.push(Buffer.concat(body));
        response.end();
        return;
      }
      response.setHeader('Content-Type', 'text/html');
      response.end(`<input type="file" aria-label="Attachments">
        <table aria-label="Bills"><tr><th>ID</th></tr><tr><td>B1</td></tr></table>
        <button disabled>Next</button><script>
        document.querySelector('input').onchange = event => window.sent = fetch('/', {
          method:'POST', body:event.target.files[0]
        }).then(response => response.status);</script>`);
    });
    context.after(() => page.close());
    const store = join(page.root, 'store');
    const env = {...process.env, AAD_CDP_PORT:String(page.port), AAD_RECORDINGS_DIR:store,
      AAD_CONTROL_LEASE_DIR:join(page.root, 'leases')};
    const common = {
      label:{schema:{type:'string'}, required:true},
      note:{schema:{type:'string'}, required:false},
      secret:{schema:{type:'string'}, sensitive:true, default:'stored private value'},
    };
    const save = (name, inputs, action, args) => writeFile(join(store, `${name}.workflow.json`), JSON.stringify({
      apiVersion:'ai-auto-desktop.dev/v1alpha1', kind:'Workflow', metadata:{name, version:'0.1.0'},
      requires:{capabilities:[{name:'control.session', version:'>=0.1.0'}], permissions:['desktop.input', 'desktop.observe']},
      budgets:{max_duration:'15s', max_executed_steps:1},
      inputs:{...common, ...inputs}, steps:[{id:'step', type:'action', uses:`control.session.${action}@1`,
        with:args, effect:{class:'non_idempotent'}, risk:{category:'modify', level:'high'}}],
    }));
    const app = {provider:'browser.cdp', url:page.url};
    const file = join(page.root, 'new.txt');
    const payload = Buffer.from('new attachment for both clients\n');
    await mkdir(store);
    await writeFile(file, payload);
    const tableArgs = {
      app, table:{role:'table', name:'Bills'}, columns:['ID'], row_key:'${{ inputs.label }}',
      traversal:{mode:'pagination', next:{role:'button', name:'Next'}}, expected_rows:1, max_rows:"${{ inputs['row_limit'] }}",
    };
    const rowLimit = {row_limit:{schema:{type:'integer', minimum:1}, required:true}};
    await save('table', rowLimit, 'collect_table', tableArgs);
    await save('invalid-table', rowLimit, 'collect_table', {...tableArgs, extra:'${{ inputs.label }}'});
    await save('attachment', {rec1_files:{schema:{type:'array', items:{type:'string'}}, required:true}}, 'act', {
      step:{id:'rec1', app, locator:{name:'Attachments'}, action:{type:'upload'}, input:{name:'rec1_files'}},
      inputs:'${{ (inputs) }}',
    });

    const invoke = async (args, exitCode = 0) => {
      const result = await exec(cli, args, {env}).catch(error => error);
      assert.equal(result.code ?? 0, exitCode, result.stdout ?? result.message);
      return JSON.parse(result.stdout);
    };
    const grants = ['--allow-upload-dir', page.root];
    const cliDescribe = name => invoke(['workflows', name]);
    const cliRun = (name, inputs, exitCode) => invoke(['run', name, '--inputs', JSON.stringify(inputs),
      '--permission', 'desktop.observe', '--permission', 'desktop.input', ...grants], exitCode);
    const supplied = {label:'ID', secret:'supplied private value'};
    const assertFailure = (result, code, keys, template) => {
      assert.equal(result.status, 'failed');
      assert.equal(result.error.code, code);
      assert.deepEqual(result.error.details[code === 'STEP.INVALID' ? 'input' : 'missing'], keys);
      assert.deepEqual(result.error.details.inputs_template, template);
      assert.deepEqual(JSON.parse(result.error.details.inputs_json), template);
      assert.match(result.error.hint, /Merge the updated keys/);
      assert.doesNotMatch(JSON.stringify(result.error), /private value/);
    };
    const verify = async (surface, describe, run, uploadHint) => {
      await context.test(`${surface} table argument`, async () => {
        const table = await describe('table');
        assert.deepEqual(table.inputs_template, {row_limit:1, label:'<string>', note:'<string>', secret:'<secret>'});
        const note = Array.isArray(table.inputs) ? table.inputs.find(input => input.name === 'note') : table.inputs.note;
        assert.equal(note.required, false);
        assert.doesNotMatch(table.inputs_json, /private value/);
        assertFailure(await run('table', supplied, 1), 'INPUT.MISSING', ['row_limit'], {row_limit:1});
        assertFailure(await run('table', {...supplied, row_limit:'2'}, 1), 'STEP.INVALID', 'row_limit', {row_limit:1});
        assertFailure(await run('table', {...supplied, row_limit:2, label:42}, 1), 'STEP.INVALID', 'label', {label:'<string>'});
        assert.equal((await run('table', {...supplied, row_limit:2}, 0)).status, 'succeeded');
        const unrelated = await run('invalid-table', {...supplied, row_limit:2}, 1);
        assert.equal(unrelated.error.code, 'STEP.INVALID');
        assert.equal(unrelated.error.message, 'invalid table collection: unknown field `extra`');
        assert.equal(unrelated.error.details?.inputs_template, undefined);
      });
      await context.test(`${surface} whole-object upload binding`, async () => {
        const description = await describe('attachment');
        const template = {rec1_files:['/absolute/path/to/file']};
        const previous = received.length;
        const wrongType = await run('attachment', {...supplied, rec1_files:file}, 1);
        assert.equal(await page.cdp.eval('document.querySelector("input").files.length'), 0);
        assert.equal(received.length, previous);
        assert.deepEqual(description.upload_inputs, ['rec1_files']);
        assert.deepEqual(description.inputs_template.rec1_files, template.rec1_files);
        assert.match(description.upload_hint, uploadHint);
        assertFailure(wrongType, 'STEP.INVALID', 'rec1_files', template);
        assert.deepEqual(wrongType.error.details.upload_inputs, ['rec1_files']);
        assert.match(wrongType.error.hint, uploadHint);
        const missing = await run('attachment', supplied, 1);
        assertFailure(missing, 'INPUT.MISSING', ['rec1_files'], template);
        assert.match(missing.error.hint, uploadHint);
        assert.equal((await run('attachment', {...supplied, rec1_files:[file]}, 0)).status, 'succeeded');
        assert.equal(await page.cdp.eval('window.sent'), 200);
        assert.equal(await page.cdp.eval('document.querySelector("input").files[0].name'), 'new.txt');
        assert.deepEqual(received.slice(previous), [payload]);
        await page.cdp.eval('document.querySelector("input").value = ""');
      });
    };
    await verify('CLI', cliDescribe, cliRun, /--allow-upload-dir.*desktop\.input.*desktop\.observe/);
    await withServer(page.port, env, grants, tool => verify('MCP',
      name => tool('describe_workflow', {name}),
      (name, inputs) => tool('run_workflow', {name, inputs}), /control_capabilities\.upload_dirs/));
  });
