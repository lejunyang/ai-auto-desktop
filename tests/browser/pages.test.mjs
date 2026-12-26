import {test} from 'node:test';
import assert from 'node:assert/strict';
import {execFile} from 'node:child_process';
import {createHash} from 'node:crypto';
import {createServer} from 'node:http';
import {promisify} from 'node:util';
import {setTimeout as delay} from 'node:timers/promises';
import {cli, connect, fixture} from './fixture.mjs';

const run = promisify(execFile);
const page = id => ({id, title:'Same title', url:'about:blank'});
const unknown = id => ({...page(id), cdp_window_id:null, window_state:null});

// Only short, masked, unfragmented text requests occur in this fixture.
function accept(socket, key, onCommand) {
  const hash = createHash('sha1').update(key+'258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
  socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n'+
    'Sec-WebSocket-Accept: '+hash+'\r\n\r\n');
  const send = message => {
    const bytes = Buffer.from(JSON.stringify(message));
    assert.ok(bytes.length < 126);
    socket.write(Buffer.concat([Buffer.from([0x81, bytes.length]), bytes]));
  };
  let buffer = Buffer.alloc(0);
  socket.on('data', chunk => {
    buffer = Buffer.concat([buffer, chunk]);
    while (buffer.length >= 6) {
      assert.equal(buffer[0], 0x81);
      assert.ok(buffer[1] >= 128 && buffer[1] < 254);
      const size = buffer[1] - 128;
      if (buffer.length < 6 + size) return;
      const body = buffer.subarray(6, 6 + size);
      for (let i = 0; i < size; i++) body[i] ^= buffer[2 + i % 4];
      buffer = buffer.subarray(6 + size);
      onCommand(JSON.parse(body), send, socket);
    }
  });
}

async function endpoint(t, ids, {listDelay=0, version=true, reply}={}) {
  const paths = [], seen = [];
  const server = createServer(async (req, res) => {
    paths.push(req.url);
    if (req.url === '/json/list') {
      await delay(listDelay);
      res.end(JSON.stringify(ids.map(id => ({...page(id), type:'page',
        webSocketDebuggerUrl:`ws://127.0.0.1:${port}/devtools/page/${id}`}))));
    } else if (req.url === '/json/version' && version) {
      res.end(JSON.stringify({webSocketDebuggerUrl:`ws://127.0.0.1:${port}/devtools/browser/test`}));
    } else {
      res.writeHead(404, 'private fixture detail');
      res.end();
    }
  });
  server.on('upgrade', (req, socket) => {
    paths.push(req.url);
    assert.equal(req.url, '/devtools/browser/test');
    accept(socket, req.headers['sec-websocket-key'], (request, send, connection) => {
      const {id, params:{targetId}} = request;
      assert.deepEqual(request, {id, method:'Browser.getWindowForTarget', params:{targetId}});
      seen.push(targetId);
      reply(targetId, id, send, connection);
    });
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  const {port} = server.address();
  t.after(() => server.close());
  async function list(args=['pages','--windows']) {
    const {stdout, stderr} = await run(cli, ['browser', ...args, '--cdp-port', String(port),
      '--request-gate-url', `http://127.0.0.1:${port}/policy`], {timeout:6000});
    assert.equal(stderr, '');
    return stdout;
  }
  return {paths, seen, list};
}

test('plain pages and record targets keep their exact JSON and never contact the browser socket', async t => {
  const ids = ['b','a'];
  const {paths,list} = await endpoint(t, ids, {version:false});
  for (const args of [['pages'], ['record','targets']]) {
    const expected = {pages:ids.map(page)};
    assert.equal(await list(args), JSON.stringify(expected, null, 2)+'\n');
    assert.equal(await list([...args,'--compact']), JSON.stringify(expected)+'\n');
  }
  assert.deepEqual(paths, Array(4).fill('/json/list'));
  assert.deepEqual(JSON.parse(await list()), {pages:ids.map(unknown)});
  assert.deepEqual(paths.slice(4), ['/json/list','/json/version']);
});

test('window lookups ignore late replies, retain list order and survive a disconnect', async t => {
  const ids = ['slow','b','bad','c','gone','partial','cut','later'];
  let late;
  const {paths,seen,list} = await endpoint(t, ids, {reply(target, id, send, socket) {
    const window = (windowId, windowState) => send({id, result:{windowId, bounds:{windowState,left:20}}});
    switch (target) {
      case 'slow': late = () => window(99,'fullscreen'); break;
      case 'b': late(); window(7,'minimized'); break;
      case 'bad': window('invalid','normal'); break;
      case 'c': window(5,'normal'); late(); break;
      case 'gone': send({id,error:{code:-32000,message:'private fixture detail'}}); break;
      case 'partial': window(8,'private fixture detail'); break;
      case 'cut': socket.destroy(); break;
      default: assert.fail(target);
    }
  }});
  assert.deepEqual(JSON.parse(await list()), {pages:[
    unknown('slow'), {...page('b'),cdp_window_id:7,window_state:'minimized'}, unknown('bad'),
    {...page('c'),cdp_window_id:5,window_state:'normal'}, unknown('gone'),
    {...unknown('partial'),cdp_window_id:8}, unknown('cut'), unknown('later')
  ]});
  assert.deepEqual(seen, ids.slice(0,-1));
  assert.deepEqual(paths, ['/json/list','/json/version','/devtools/browser/test']);
});

test('a slow list and silent browser share one deadline across all pages', async t => {
  const ids = Array.from({length:32}, (_,i) => 't'+i);
  const {seen,list} = await endpoint(t, ids, {listDelay:1500, reply() {}});
  const start = performance.now();
  assert.deepEqual(JSON.parse(await list()), {pages:ids.map(unknown)});
  assert.ok(performance.now() - start < 4200, 'lookup restarted the list deadline');
  assert.ok(seen.length > 0 && seen.length < ids.length);
});

test('Chromium groups identical pages while another window has an open alert', {
  skip: !process.env.AAD_TEST_CHROME, timeout: 20000
}, async () => {
  const f = await fixture((req, res) => {
    res.setHeader('Content-Type', 'text/html');
    res.end(`<title>Same title</title><script>
      window.events = [];
      for (const name of ['focus','blur','visibilitychange']) addEventListener(name, () => events.push(name));
      Object.defineProperty(document, 'visibilityState', {get(){events.push('getter')}});
      document.hasFocus = () => events.push('hasFocus');
    </script>`);
  });
  let observer;
  try {
    const a = f.target.id;
    const {targetId:b} = await f.cdp.call('Target.createTarget', {url:f.url, background:true});
    const {targetId:c} = await f.cdp.call('Target.createTarget', {url:f.url, newWindow:true});
    const list = async () => (await fetch(`http://127.0.0.1:${f.port}/json/list`)).json();
    const ready = async check => {
      for (let i=0; i<100; i++) {
        const value = await check();
        if (value) return value;
        await delay(30);
      }
      assert.fail('fixture did not reach the expected state');
    };
    const targets = await ready(async () => {
      const pages = (await list()).filter(p => p.url === f.url && p.title === 'Same title');
      return pages.length === 3 && pages;
    });
    observer = await connect(targets.find(p => p.id === c).webSocketDebuggerUrl);
    await observer.call('Page.enable');
    await observer.eval("setTimeout(() => alert('fixture'), 10)");
    await ready(() => observer.events.some(e => e.method === 'Page.javascriptDialogOpening'));
    const before = await f.cdp.eval('events.slice()');
    const {stdout} = await run(cli, ['browser','pages','--windows','--cdp-port',String(f.port)], {timeout:5000});
    const rows = JSON.parse(stdout).pages;
    const byId = id => rows.find(p => p.id === id);
    assert.ok(byId(a).cdp_window_id > 0 && byId(c).cdp_window_id > 0);
    assert.equal(byId(a).cdp_window_id, byId(b).cdp_window_id);
    assert.notEqual(byId(a).cdp_window_id, byId(c).cdp_window_id);
    assert.deepEqual(await f.cdp.eval('events.slice()'), before);
    assert.ok(!observer.events.some(e => e.method === 'Page.javascriptDialogClosed'));
    // Verify the same pending alert can still be answered by its original observer.
    await observer.call('Page.handleJavaScriptDialog', {accept:true});
    await ready(() => observer.events.some(e => e.method === 'Page.javascriptDialogClosed'));
  } finally {
    observer?.close();
    await f.close();
  }
});
