import {createServer} from 'node:http';
import {spawn} from 'node:child_process';
import {mkdir,mkdtemp,readFile,rm,writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join, resolve} from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';

export const cli = process.env.AAD_TEST_CLI || resolve('target/debug/aad');

// A recording manifest covers startup. A page change proves the recorder
// actually sampled the requested document, including after navigation.
export async function recordedDocument(out, url) {
  let evidence;
  try { evidence = await readFile(join(out, 'evidence', 'ui.jsonl'), 'utf8'); }
  catch (error) { if (error.code === 'ENOENT') return false; throw error; }
  // The recorder may still be appending the last line.
  return evidence.split('\n').slice(0, -1).some(line => {
    const {change} = JSON.parse(line);
    return change.kind === 'page' && change.url === url && !!change.document_id;
  });
}

export async function connect(url) {
  const ws = new WebSocket(url), pending = new Map(), events = [];
  let sequence = 0;
  ws.onmessage = ({data}) => {
    const message = JSON.parse(data);
    if (message.id) { const task=pending.get(message.id); pending.delete(message.id); task?.(message); }
    else events.push(message);
  };
  await new Promise((resolve,reject)=>{ws.onopen=resolve;ws.onerror=reject;});
  return {
    events, close:()=>ws.close(),
    async call(method,params={},sessionId) {
      const id=++sequence;
      return new Promise((resolve,reject)=>{
        const timer=setTimeout(()=>{pending.delete(id);reject(new Error(`Timed out: ${method}`));},10000);
        pending.set(id,message=>{clearTimeout(timer);message.error?reject(new Error(JSON.stringify(message.error))):resolve(message.result);});
        ws.send(JSON.stringify({id,method,params,...(sessionId?{sessionId}:{})}));
      });
    },
    async eval(expression) {
      const result=await this.call('Runtime.evaluate',{expression,returnByValue:true,awaitPromise:true});
      if(result.exceptionDetails) throw new Error(JSON.stringify(result.exceptionDetails));
      return result.result.value;
    }
  };
}

export async function fixture(handler, flags = [], {headed = false, downloadPrompt} = {}) {
  const root=await mkdtemp(join(tmpdir(),'aad-observation-test-'));
  if (downloadPrompt !== undefined) {
    const directory = join(root,'downloads');
    await mkdir(directory);
    await mkdir(join(root,'Default'));
    await writeFile(join(root,'Default','Preferences'),JSON.stringify({
      download:{prompt_for_download:downloadPrompt,default_directory:directory}
    }));
  }
  const server=createServer(handler);
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
  const url=`http://127.0.0.1:${server.address().port}/`;
  const browser=spawn(process.env.AAD_TEST_CHROME, [...(headed ? [] : ['--headless=new']),'--remote-debugging-address=127.0.0.1',
    '--remote-debugging-port=0',`--user-data-dir=${root}`,'--no-first-run','--no-default-browser-check','--password-store=basic',...flags,url],
    {stdio:'ignore',detached:process.platform!=='win32'});
  let cdp;
  const close=async()=>{
    cdp?.close();
    if(process.platform!=='win32') {try{process.kill(-browser.pid,'SIGTERM');}catch{}}
    else browser.kill();
    await delay(100);
    if(process.platform!=='win32') {try{process.kill(-browser.pid,'SIGKILL');}catch{}}
    await new Promise(resolve=>server.close(resolve));
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  };
  try {
    for(let tries=0;tries<200;tries++) {
      try {
        const port=Number((await readFile(join(root,'DevToolsActivePort'),'utf8')).split('\n')[0]);
        const targets=await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
        const target=targets.find(t=>t.type==='page' && t.url===url);
        if(target) {
          cdp=await connect(target.webSocketDebuggerUrl);
          for(let ready=0;ready<100;ready++) {
            if(await cdp.eval(`document.readyState==='complete' && location.href===${JSON.stringify(url)}`)) return {root,url,port,target,cdp,close};
            await delay(20);
          }
          throw new Error('Fixture document did not finish loading');
        }
      } catch {}
      if(browser.exitCode!==null) throw new Error(`Browser exited ${browser.exitCode}`);
      await delay(50);
    }
    throw new Error('Browser startup timed out');
  } catch(error) {await close();throw error;}
}
// A real click preserves user activation when a preceding native dialog has
// just returned focus. Only click the visible button created by the fixture.
export async function clickPickerButton(page, id, handler) {
  await page.cdp.call('Page.bringToFront');
  const point = await page.cdp.eval(`(() => {
    const button = document.createElement('button');
    button.textContent = button.id = ${JSON.stringify(id)};
    button.onclick = () => { ${handler} };
    document.body.prepend(button);
    const rect = button.getBoundingClientRect();
    const x = rect.left + rect.width / 2, y = rect.top + rect.height / 2;
    if (document.elementFromPoint(x, y) !== button) throw Error('fixture button is covered');
    return {x, y};
  })()`);
  for (const type of ['mousePressed', 'mouseReleased']) {
    await page.cdp.call('Input.dispatchMouseEvent', {type, button: 'left', clickCount: 1, ...point});
  }
}
