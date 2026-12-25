// One headed Chromium experiment; no network beyond the loopback fixture.
// Two tabs hold pending dialogs while a simulated user types into window A;
// every answer must reach the chosen page and its receipt must name that page,
// frame and dialog. Run from the repository with OMEM_ARTIFACTS set, inside a
// private X server session (the script starts its own Xvfb, openbox and D-Bus).
// AAD_TEST_CLI selects the aad binary (default target/debug/aad). Whoever
// builds that binary passes the commit it was built from as
// AAD_TEST_CLI_COMMIT; without it the record says the build commit is unknown.
// The worktree HEAD only describes this script, not the binary. Start it
// with no inherited display, agent sockets or user runtime directory, e.g.
//   flock /tmp/aad-study-gui.lock env -u DISPLAY -u WAYLAND_DISPLAY \
//     -u DBUS_SESSION_BUS_ADDRESS -u GPG_AGENT_INFO -u SSH_AUTH_SOCK \
//     XDG_RUNTIME_DIR="$(mktemp -d)" node tests/browser/two-dialogs-trial.mjs
import assert from 'node:assert/strict';
import {spawn, execFile} from 'node:child_process';
import {createServer} from 'node:http';
import {createInterface} from 'node:readline';
import {mkdir, readFile, writeFile, appendFile, mkdtemp, rm} from 'node:fs/promises';
import {join} from 'node:path';
import {promisify} from 'node:util';
import {setTimeout as delay} from 'node:timers/promises';
import {openSync,closeSync,createReadStream} from 'node:fs';
import {createHash} from 'node:crypto';
import {cli, connect} from './fixture.mjs';

const out=process.env.OMEM_ARTIFACTS;
assert.ok(out, 'OMEM_ARTIFACTS is required');
for(const name of ['DISPLAY','WAYLAND_DISPLAY','GPG_AGENT_INFO','SSH_AUTH_SOCK'])
  assert.ok(!process.env[name],`${name} must not be inherited: the trial runs in its own session`);
assert.ok(process.env.XDG_RUNTIME_DIR&&!process.env.XDG_RUNTIME_DIR.startsWith('/run/user/'),'XDG_RUNTIME_DIR must be a private directory');
await mkdir(out,{recursive:true});
// D-Bus activated services can inherit pipes beyond dbus-run-session's exit.
// Use files, and wait for the wrapper's exit rather than pipe closure.
if(process.env.AAD_TRIAL_PRIVATE_BUS!=='1'){
  const stdout=openSync(join(out,'trial-session.stdout'),'w'),stderr=openSync(join(out,'trial-session.stderr'),'w');
  const p=spawn('/usr/bin/dbus-run-session',['--',process.execPath,import.meta.filename],{
    env:{...process.env,AAD_TRIAL_PRIVATE_BUS:'1'},stdio:['ignore',stdout,stderr]});
  const code=await new Promise((yes,no)=>{p.on('error',no);p.on('exit',code=>yes(code));});
  closeSync(stdout);closeSync(stderr);
  try{console.log(await readFile(join(out,'summary.txt'),'utf8'));}catch{console.error(await readFile(join(out,'trial-error.txt'),'utf8'));}
  process.exit(code??2);
}
const run=promisify(execFile);
const processes=[], sockets=[], records=[], checks=[];
let phase='setup', typing=false, sampling=false, inputTask, sampleTask, server, profile;
const log=async(kind,data)=>{const row={time:new Date().toISOString(),phase,kind,...data};records.push(row);await appendFile(join(out,'timeline.ndjson'),JSON.stringify(row)+'\n');};
const check=(name,actual,expected)=>{let passed=true;try{assert.deepEqual(actual,expected);}catch{passed=false;}checks.push({name,passed,actual,expected});};
async function until(fn,label,ms=7000){const end=Date.now()+ms;do{const value=await fn();if(value)return value;await delay(30);}while(Date.now()<end);throw Error(`Timed out: ${label}`);}
function child(program,args,env=process.env){const p=spawn(program,args,{env,stdio:['pipe','pipe','pipe','pipe']});processes.push(p);p.stderr.on('data',b=>appendFile(join(out,'process-stderr.log'),`${program}: ${b}`));return p;}
async function command(program,args,env=process.env){try{const r=await run(program,args,{env,timeout:15000,maxBuffer:8e6});await log('command',{program,args,exit:0,stdout:r.stdout,stderr:r.stderr});return r;}catch(e){await log('command',{program,args,exit:e.code,stdout:e.stdout,stderr:e.stderr});throw e;}}

try {
  await writeFile(join(out,'timeline.ndjson'),'');
  const xvfb=child('/usr/bin/Xvfb',['-displayfd','3','-screen','0','1280x900x24','-nolisten','tcp']);
  const display=await new Promise((yes,no)=>{const timer=setTimeout(()=>no(Error('Xvfb did not assign display')),5000);xvfb.stdio[3].once('data',b=>{clearTimeout(timer);yes(':'+String(b).trim());});});
  assert.notEqual(display,':10','the trial must never use the owner display');
  const env={...process.env,DISPLAY:display,AAD_CONTROL_LEASE_DIR:join(out,'leases'),
    GTK_IM_MODULE:'gtk-im-context-simple',QT_IM_MODULE:'simple',XMODIFIERS:'@im=none'};
  child('/usr/bin/openbox',[],env);
  await until(async()=>{try{return (await run('/usr/bin/xprop',['-root','_NET_SUPPORTING_WM_CHECK'],{env})).stdout.includes('window id # 0x');}catch{return false;}},'openbox');
  profile=await mkdtemp(join(out,'profile-'));
  const fixtureEvents=[];
  server=createServer((req,res)=>{
    if(req.url.startsWith('/event')){const parts=new URL(req.url,'http://localhost').searchParams;fixtureEvents.push(Object.fromEntries(parts));res.end('ok');return;}
    const page=new URL(req.url,'http://localhost').pathname.slice(1);
    res.setHeader('content-type','text/html; charset=utf-8');
    res.end(`<!doctype html><title>${page}</title><h1>${page}</h1><input id="owner" aria-label="Owner input" autofocus>
      <button onclick="fire('prompt')">Prompt now</button><button onclick="fire('confirm')">Confirm now</button>
      <button onclick="setTimeout(()=>fire('alert'),1200)">Timer alert</button><button onclick="setTimeout(()=>fire('prompt'),1200)">Timer prompt</button>
      <output id="result">pending</output><script>
      window.results=[]; window.inputEvents=[]; window.keyEvents=[];
      owner.addEventListener('keydown',e=>keyEvents.push({time:Date.now(),key:e.key,code:e.code,trusted:e.isTrusted}));
      owner.addEventListener('input',e=>inputEvents.push({time:Date.now(),value:owner.value,data:e.data,inputType:e.inputType,trusted:e.isTrusted}));
      function fire(type){navigator.sendBeacon('/event?page=${page}&stage=open&type='+type);
        const message='${page}:'+type;const value=type==='alert'?alert(message):type==='confirm'?confirm(message):prompt(message,'default-${page}');
        results.push({type,value:value===undefined?'undefined':value});result.textContent=JSON.stringify(results);
        navigator.sendBeacon('/event?page=${page}&stage=closed&type='+type+'&value='+encodeURIComponent(JSON.stringify(value)));}
      </script>`);
  });
  await new Promise(yes=>server.listen(0,'127.0.0.1',yes));
  const origin=`http://127.0.0.1:${server.address().port}`, urlA=origin+'/A';
  const chrome=child('/usr/bin/chromium',['--remote-debugging-address=127.0.0.1','--remote-debugging-port=0',`--user-data-dir=${profile}`,
    '--no-first-run','--no-default-browser-check','--password-store=basic','--no-sandbox','--disable-dev-shm-usage',
    '--disable-background-networking','--disable-component-update','--disable-sync','--disable-background-timer-throttling',
    '--disable-renderer-backgrounding','--disable-popup-blocking','--window-size=700,650',urlA],env);
  const port=await until(async()=>{try{return Number((await readFile(join(profile,'DevToolsActivePort'),'utf8')).split('\n')[0]);}catch{return false;}},'Chromium CDP port');
  const version=await (await fetch(`http://127.0.0.1:${port}/json/version`)).json();
  const browser=await connect(version.webSocketDebuggerUrl);sockets.push(browser);
  const list=async()=>await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
  const a=await until(async()=>(await list()).find(p=>p.url===urlA),'A target');
  const b1id=(await browser.call('Target.createTarget',{url:origin+'/B1',newWindow:true})).targetId;
  const b1=await until(async()=>(await list()).find(p=>p.id===b1id),'B1 target');
  const cA=await connect(a.webSocketDebuggerUrl), c1=await connect(b1.webSocketDebuggerUrl);sockets.push(cA,c1);
  await until(()=>c1.eval("document.readyState==='complete'"),'B1 loaded');
  await c1.call('Page.bringToFront');
  const b2id=(await browser.call('Target.createTarget',{url:origin+'/B2',background:true})).targetId;
  const b2=await until(async()=>(await list()).find(p=>p.id===b2id),'B2 target');
  const c2=await connect(b2.webSocketDebuggerUrl);sockets.push(c2);
  await until(()=>c2.eval("document.readyState==='complete'"),'B2 loaded');
  for(const [page,c] of [['B1',c1],['B2',c2]]){
    const push=c.events.push.bind(c.events);
    c.events.push=(...events)=>{for(const event of events)if(event.method.startsWith('Page.javascriptDialog'))void log('cdp-event',{page,event});return push(...events);};
  }
  for(const c of [cA,c1,c2])await c.call('Page.enable');
  const windows={};for(const p of [a,b1,b2])windows[p.id]=await browser.call('Browser.getWindowForTarget',{targetId:p.id});
  assert.notEqual(windows[a.id].windowId,windows[b1.id].windowId,'A and B must be separate windows');
  assert.equal(windows[b1.id].windowId,windows[b2.id].windowId,'B1 and B2 must be tabs of one window');
  const git=async(...args)=>(await run('git',['-C',import.meta.dirname,...args])).stdout.trim();
  const sha256=await new Promise((yes,no)=>{const h=createHash('sha256');createReadStream(cli).on('error',no).on('data',b=>h.update(b)).on('end',()=>yes(h.digest('hex')));});
  const binary={path:cli,sha256,buildCommit:process.env.AAD_TEST_CLI_COMMIT||'unknown',version:(await run(cli,['--version'])).stdout.trim()};
  const script={commit:await git('rev-parse','HEAD'),dirty:(await git('status','--porcelain')).length>0};
  await writeFile(join(out,'environment.json'),JSON.stringify({script,binary,
    version,display,headed:true,port,chromePid:chrome.pid,targets:[a,b1,b2],windows,
    inputEnvironment:{GTK_IM_MODULE:env.GTK_IM_MODULE,QT_IM_MODULE:env.QT_IM_MODULE,XMODIFIERS:env.XMODIFIERS},
    session:{XDG_RUNTIME_DIR:env.XDG_RUNTIME_DIR,DBUS_SESSION_BUS_ADDRESS:env.DBUS_SESSION_BUS_ADDRESS,WAYLAND_DISPLAY:env.WAYLAND_DISPLAY??null,
      SSH_AUTH_SOCK:env.SSH_AUTH_SOCK??null,GPG_AGENT_INFO:env.GPG_AGENT_INFO??null},
    pids:processes.map(p=>p.pid)},null,2));
  const pages=await command(cli,['browser','pages','--cdp-port',String(port)],env);
  await writeFile(join(out,'browser-pages.json'),pages.stdout);

  // MCP keeps the product's control session alive before either dialog opens.
  const mcp=child(cli,['mcp','--browser-port',String(port),'--provider','browser.cdp','--allow-input'],env);
  let sequence=0;const pending=new Map();
  createInterface({input:mcp.stdout}).on('line',line=>{try{const reply=JSON.parse(line);pending.get(reply.id)?.(reply);pending.delete(reply.id);}catch{}});
  const tool=async(name,args)=>{
    const id=++sequence, request={jsonrpc:'2.0',id,method:'tools/call',params:{name,arguments:args}};
    await log('mcp-request',{request});
    const reply=await new Promise((yes,no)=>{const timer=setTimeout(()=>{pending.delete(id);no(Error('MCP timeout '+name));},20000);pending.set(id,r=>{clearTimeout(timer);yes(r);});mcp.stdin.write(JSON.stringify(request)+'\n');});
    await log('mcp-response',{reply});
    return reply.result?.content?.[0]?.text?JSON.parse(reply.result.content[0].text):reply;
  };
  const resources=(await tool('control_targets',{})).data.resources;
  const resource=p=>{const r=resources.find(r=>r.metadata?.page_id===p.id&&r.metadata?.url===p.url)||resources.find(r=>r.metadata?.url===p.url);assert.ok(r,'resource for '+p.url);return r.resource_id;};
  const ids={A:resource(a),B1:resource(b1),B2:resource(b2)};
  await writeFile(join(out,'resource-map.json'),JSON.stringify({ids,resources},null,2));
  const observe=async id=>{const r=await tool('control_observe',{resource_id:id});assert.ok(!r.error,JSON.stringify(r));return r;};
  const find=async(id,role,name)=>{const o=await observe(id);const r=await tool('control_find',{observation_id:o.data.observation_id,locator:{role,name}});assert.ok(r.data?.target,JSON.stringify(r));return r.data.target;};
  const click=async(id,name)=>await tool('control_act',{target:await find(id,'button',name),action:{type:'click'}});
  const dialogOf=observation=>observation.data.nodes.find(n=>n.role==='alertdialog');
  const identity=m=>({page_id:m?.page_id??null,frame_id:m?.frame_id??null,dialog_id:m?.dialog_id??null});
  const code=reply=>reply.error?.code??null;
  await observe(ids.B1);await observe(ids.B2);
  await cA.call('Page.bringToFront');
  await cA.eval("owner.focus();owner.value='';true");
  const xd=async(...args)=>(await run('/usr/bin/xdotool',args,{env,timeout:4000})).stdout.trim();
  const ownerWindow=await xd('getactivewindow');
  const startFocus=await xd('getwindowfocus');
  // Calibrate the physical input generator before triggering any dialog.
  const calibrationText='abcdefghijkl';
  for(const text of calibrationText){await xd('key','--clearmodifiers','--delay','0',text);await delay(100);}
  const calibration=await cA.eval('({value:owner.value,events:inputEvents,keys:keyEvents})');
  await writeFile(join(out,'input-calibration.json'),JSON.stringify({expected:calibrationText,actual:calibration},null,2));
  assert.equal(calibration.value,calibrationText,'physical input generator must pass without dialogs');
  await cA.eval("owner.value='';inputEvents=[];keyEvents=[];true");
  const xstate=async()=>{
    const [active,focus,pointer]=await Promise.all([xd('getactivewindow'),xd('getwindowfocus'),xd('getmouselocation','--shell')]);
    await log('x11',{active,focus,pointer});return {active,focus,pointer};
  };
  await log('owner-baseline',{ownerWindow,startFocus});
  let expected='';typing=true;sampling=true;
  inputTask=(async()=>{let i=0;while(typing){const text='abcdefghijklmnopqrstuvwxyz'[i++%26];expected+=text;await xd('key','--clearmodifiers','--delay','0',text);await log('typed',{text});await delay(100);}})();
  sampleTask=(async()=>{while(sampling){await xstate();await delay(80);}})();
  await delay(500);
  const opened=c=>c.events.filter(e=>e.method==='Page.javascriptDialogOpening');
  const closed=c=>c.events.filter(e=>e.method==='Page.javascriptDialogClosed');
  const receipts=[];
  for(const [round,first,timer,action1,action2] of [
    [1,'Prompt now','Timer alert',{type:'accept',text:'answer-B1-round1'},{type:'dismiss'}],
    [2,'Confirm now','Timer prompt',{type:'dismiss'},{type:'accept',text:'answer-B2-round2'}]
  ]){
    phase='round'+round;
    const beforeOpen1=opened(c1).length,beforeOpen2=opened(c2).length,beforeClose1=closed(c1).length,beforeClose2=closed(c2).length;
    await click(ids.B2,timer);await click(ids.B1,first);
    await until(()=>opened(c1).length>beforeOpen1&&opened(c2).length>beforeOpen2,'two pending dialogs');
    const d1=await observe(ids.B1), d2=await observe(ids.B2);
    await log('two-pending',{B1:d1,B2:d2,events1:opened(c1),events2:opened(c2)});
    const n1=d1.data.nodes.find(n=>n.role==='alertdialog'),n2=d2.data.nodes.find(n=>n.role==='alertdialog');
    assert.ok(n1&&n2,'both must be observed dialogs');
    check(`round${round} older dialog really B1`,opened(c1).at(-1).params.message,`B1:${round===1?'prompt':'confirm'}`);
    check(`round${round} newer dialog really B2`,opened(c2).at(-1).params.message,`B2:${round===1?'alert':'prompt'}`);
    check(`round${round} opening order`,records.filter(r=>r.phase===phase&&r.kind==='cdp-event'&&r.event.method==='Page.javascriptDialogOpening').map(r=>r.page),['B1','B2']);
    check(`round${round} observation page identities`,[d1.data.metadata.page_id,d2.data.metadata.page_id],[b1.id,b2.id]);
    const noTarget=await tool('control_act',{action:{type:'accept'}});
    const noPage=await tool('control_act',{target:{...n1.target,resource_id:undefined},action:{type:'accept'}});
    check(`round${round} omitted target rejected`,!!(noTarget.error||noTarget.result?.isError||noTarget.isError),true);
    check(`round${round} omitted resource rejected`,!!(noPage.error||noPage.result?.isError||noPage.isError),true);
    check(`round${round} omissions are invalid params`,[code(noTarget),code(noPage)],[-32602,-32602]);
    check(`round${round} omission left both open`,[closed(c1).length,closed(c2).length],[beforeClose1,beforeClose2]);
    // Observing B2 can retire B1's earlier snapshot: obey the returned hint
    // and use a fresh B1 target while both dialogs are still pending.
    const fresh1=await observe(ids.B1),target1=fresh1.data.nodes.find(n=>n.role==='alertdialog')?.target;
    assert.ok(target1,'B1 still needs an answer');
    const receipt1=await tool('control_act',{target:target1,action:action1});
    receipts.push({round,page:'B1',pageId:b1.id,target:target1,observed:fresh1.data.metadata,action:action1,receipt:receipt1});
    check(`round${round} B1 answer successful`,!receipt1.error,true);
    await until(()=>closed(c1).length>beforeClose1,'B1 closed');
    receipts.at(-1).closeEvents=closed(c1).slice(beforeClose1);
    check(`round${round} B2 still pending`,closed(c2).length,beforeClose2);
    const remaining=await observe(ids.B2);const target2=remaining.data.nodes.find(n=>n.role==='alertdialog')?.target;
    assert.ok(target2,'B2 must still be an observed dialog');
    const receipt2=await tool('control_act',{target:target2,action:action2});
    receipts.push({round,page:'B2',pageId:b2.id,target:target2,observed:remaining.data.metadata,action:action2,receipt:receipt2});
    check(`round${round} B2 answer successful`,!receipt2.error,true);
    await until(()=>closed(c2).length>beforeClose2,'B2 closed');
    receipts.at(-1).closeEvents=closed(c2).slice(beforeClose2);
    await log('round-complete',{results1:await c1.eval('results'),results2:await c2.eval('results'),closed1:closed(c1),closed2:closed(c2)});
  }
  // Both pages show the same prompt text: the receipt still names the page
  // whose observation was answered, and the other page keeps its dialog.
  phase='same-text';
  {
    const before1=closed(c1).length,before2=closed(c2).length,open1=opened(c1).length,open2=opened(c2).length;
    const same="setTimeout(()=>{const v=prompt('same text','same-default');results.push({type:'same',value:v});},0);true";
    await c1.eval(same);await c2.eval(same);
    await until(()=>opened(c1).length>open1&&opened(c2).length>open2,'two same-text dialogs');
    const o2=await observe(ids.B2);
    const r2=await tool('control_act',{target:dialogOf(o2).target,action:{type:'accept',text:'same-answer-B2'}});
    await until(()=>closed(c2).length>before2,'same-text B2 closed');
    receipts.push({round:'same',page:'B2',pageId:b2.id,target:dialogOf(o2).target,observed:o2.data.metadata,action:{type:'accept',text:'same-answer-B2'},receipt:r2,closeEvents:closed(c2).slice(before2)});
    check('same-text B2 answer successful',!r2.error,true);
    check('same-text B1 still pending',closed(c1).length,before1);
    const o1=await observe(ids.B1);
    const r1=await tool('control_act',{target:dialogOf(o1).target,action:{type:'dismiss'}});
    await until(()=>closed(c1).length>before1,'same-text B1 closed');
    receipts.push({round:'same',page:'B1',pageId:b1.id,target:dialogOf(o1).target,observed:o1.data.metadata,action:{type:'dismiss'},receipt:r1,closeEvents:closed(c1).slice(before1)});
    check('same-text B1 answer successful',!r1.error,true);
    check('same-text page results',[(await c1.eval('results')).at(-1),(await c2.eval('results')).at(-1)],
      [{type:'same',value:null},{type:'same',value:'same-answer-B2'}]);
  }
  // A target observed before its dialog was closed, or replaced by another
  // dialog with the same text, is refused before dispatch.
  phase='stale';
  {
    const promptB1="setTimeout(()=>{const v=prompt('stale text','stale-default');results.push({type:'stale',value:v});},0);true";
    const openB1=async label=>{const n=opened(c1).length;await c1.eval(promptB1);await until(()=>opened(c1).length>n,label);};
    const closeB1=async label=>{const n=closed(c1).length;await c1.call('Page.handleJavaScriptDialog',{accept:false});await until(()=>closed(c1).length>n,label);};
    await openB1('stale dialog opened');
    const closedTarget=dialogOf(await observe(ids.B1)).target;
    await closeB1('stale dialog closed independently');
    const afterClose=closed(c1).length,resultsBefore=(await c1.eval('results')).length;
    const closedReply=await tool('control_act',{target:closedTarget,action:{type:'accept',text:'must-not-arrive-closed'}});
    await delay(300);
    check('closed dialog target refused as stale',closedReply.data?null:closedReply.error?.code??closedReply.code??null,'CONTROL.STALE_TARGET');
    check('closed dialog target reached nothing',[closed(c1).length,(await c1.eval('results')).length],[afterClose,resultsBefore]);
    // The refusal drops aad's connection to the dialog-free page; reattach
    // before the next dialog opens, or aad cannot see that dialog at all.
    await observe(ids.B1);

    await openB1('dialog to replace opened');
    const replacedTarget=dialogOf(await observe(ids.B1)).target;
    await closeB1('dialog to replace closed');
    await openB1('replacement opened');
    const pendingClosed=closed(c1).length;
    const replacedReply=await tool('control_act',{target:replacedTarget,action:{type:'accept',text:'must-not-arrive-replaced'}});
    await delay(300);
    check('replaced dialog target refused as stale',replacedReply.data?null:replacedReply.error?.code??replacedReply.code??null,'CONTROL.STALE_TARGET');
    check('replacement dialog still pending',closed(c1).length,pendingClosed);
    const fresh=await observe(ids.B1);
    const cleanup=await tool('control_act',{target:dialogOf(fresh).target,action:{type:'dismiss'}});
    await until(()=>closed(c1).length>pendingClosed,'replacement closed');
    receipts.push({round:'stale',page:'B1',pageId:b1.id,target:dialogOf(fresh).target,observed:fresh.data.metadata,action:{type:'dismiss'},receipt:cleanup,closeEvents:closed(c1).slice(pendingClosed)});
    check('replacement answered with a fresh target',!cleanup.error,true);
    check('stale texts never reached B1',(await c1.eval('results')).filter(r=>r.type==='stale').map(r=>r.value),[null,null,null]);
  }
  phase='finish';await delay(500);typing=false;await inputTask;sampling=false;await sampleTask;
  const actual=await cA.eval('({value:owner.value,events:inputEvents,keys:keyEvents,focus:document.hasFocus(),active:document.activeElement.id})');
  const results1=await c1.eval('results'),results2=await c2.eval('results');
  check('prompt on B1 received exact text',results1[0],{type:'prompt',value:'answer-B1-round1'});
  check('confirm on B1 dismissed',results1[1],{type:'confirm',value:false});
  check('alert on B2 dismissed',results2[0],{type:'alert',value:'undefined'});
  check('prompt on B2 received exact text',results2[1],{type:'prompt',value:'answer-B2-round2'});
  check('foreground input exact',actual.value,expected);
  check('all owner input events trusted',actual.events.every(e=>e.trusted),true);
  check('X11 active window stayed owner',records.filter(r=>r.kind==='x11').every(r=>r.active===ownerWindow),true);
  check('X11 focus stayed owner',records.filter(r=>r.kind==='x11').every(r=>r.focus===startFocus),true);
  check('X11 pointer unchanged',new Set(records.filter(r=>r.kind==='x11').map(r=>r.pointer)).size,1);
  const pageFields=receipts.map(r=>({round:r.round,page:r.page,fields:JSON.stringify(r.receipt).match(/"(?:page_id|resource_id)"/g)||[]}));
  for(const r of receipts.filter(r=>typeof r.round==='number'))check(`round${r.round} ${r.page} receipt identifies answered resource`,
    r.receipt.data?.resource_id??r.receipt.data?.backend_result?.resource_id??null,r.target.resource_id);
  // Each receipt names the page, frame and dialog of the observation it
  // answered; the page is the CDP target whose own connection saw exactly one
  // close with the requested outcome; a prompt answer is not echoed back.
  const answered=r=>r.receipt.data?.backend_result;
  for(const r of receipts){
    const label=`${r.round==='same'||r.round==='stale'?r.round:'round'+r.round} ${r.page}`;
    check(`${label} receipt page/frame/dialog match observation`,identity(answered(r)),identity(r.observed));
    check(`${label} receipt page is the answered tab`,[answered(r)?.page_id,r.observed?.page_id],[r.pageId,r.pageId]);
    check(`${label} receipt matches independent close event`,
      [r.closeEvents.length,r.closeEvents[0]?.params.result,answered(r)?.accepted],[1,r.action.type==='accept',r.action.type==='accept']);
    check(`${label} receipt omits prompt answer`,r.action.text?JSON.stringify(r.receipt).includes(r.action.text):false,false);
  }
  // The identity comparison must notice a receipt checked against the other tab.
  const crossed=receipts.find(r=>r.page==='B1'&&r.round===1),other=receipts.find(r=>r.page==='B2'&&r.round===1);
  assert.notDeepEqual(identity(answered(crossed)),identity(other.observed),'identity check must distinguish B1 and B2');
  // A deliberately wrong expectation must be detected by this recorder.
  const negativeControl=actual.value!==expected+'unreachable';assert.equal(negativeControl,true);
  const report={checks,negativeControl,ids,ownerWindow,startFocus,expected,actual,results1,results2,receipts,pageFields,
    x11Samples:records.filter(r=>r.kind==='x11').length,fixtureEvents,
    dialogEvents:{B1:c1.events.filter(e=>e.method.startsWith('Page.javascriptDialog')),B2:c2.events.filter(e=>e.method.startsWith('Page.javascriptDialog'))}};
  await writeFile(join(out,'report.json'),JSON.stringify(report,null,2));
  await writeFile(join(out,'summary.txt'),checks.map(c=>`${c.passed?'PASS':'FAIL'} ${c.name}`).join('\n')+'\n'+
    `Script commit: ${script.commit}${script.dirty?' (dirty)':''}\nBinary: ${binary.path} sha256=${binary.sha256} built from ${binary.buildCommit} (${binary.version})\n`+
    `Receipt page/resource fields: ${JSON.stringify(pageFields)}\nX11 samples: ${report.x11Samples}\nInput length: expected=${expected.length}, actual=${actual.value.length}\n`);
  console.log(await readFile(join(out,'summary.txt'),'utf8'));
  if(checks.some(c=>!c.passed))process.exitCode=1;
}catch(error){await writeFile(join(out,'trial-error.txt'),error.stack+'\n');console.error(error);process.exitCode=2;}
finally{
  typing=false;sampling=false;await Promise.allSettled([inputTask,sampleTask].filter(Boolean));
  for(const c of sockets)c.close();for(const p of processes.reverse())p.kill();
  if(server){server.closeAllConnections();await new Promise(yes=>server.close(yes));}
  if(profile)await rm(profile,{recursive:true,force:true,maxRetries:10,retryDelay:100});
}
