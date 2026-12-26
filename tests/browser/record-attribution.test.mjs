import {test} from 'node:test';
import assert from 'node:assert/strict';
import {execFile,spawn} from 'node:child_process';
import {once} from 'node:events';
import {createInterface} from 'node:readline';
import {chmod,cp,mkdir,mkdtemp,readFile,rm,writeFile} from 'node:fs/promises';
import {join,resolve} from 'node:path';
import {tmpdir} from 'node:os';
import {setTimeout as delay} from 'node:timers/promises';
import {fixture} from './fixture.mjs';

const aad=process.env.AAD_TEST_CLI || resolve('target/debug/aad');
// Acceptance runs drive a real headed Chromium under an isolated Xvfb display;
// CI stays headless so the same suite runs without a display.
const headed=process.env.AAD_TEST_HEADED==='1';

function command(args,env,timeout=60_000) {
  return new Promise(resolve=>{
    const child=execFile(aad,args,{env,timeout,maxBuffer:16*1024*1024},(error,stdout,stderr)=>{
      resolve({code:error?error.code??null:0,stdout,stderr,args});
    });
    void child;
  });
}
async function ok(args,env,timeout=60_000) {
  const result=await command(args,env,timeout);
  if(result.code!==0) throw new Error(JSON.stringify(result));
  return JSON.parse(result.stdout);
}
async function until(description,fn,ms=20000) {
  const end=Date.now()+ms;
  while(Date.now()<end){const value=await fn();if(value)return value;await delay(50);}
  throw new Error('Timed out: '+description);
}
const jsonl=async path=>(await readFile(path,'utf8')).trim().split('\n').filter(Boolean).map(JSON.parse);
const evidence=async(out,name)=>jsonl(join(out,'evidence',name)).catch(()=>[]);
// A failed run must keep the recording that located the defect. The default
// run still removes its temporary root; setting AAD_TEST_KEEP_DIR copies each
// recording into a distinct directory first.
async function keepRecordingForReview(out){
  const dir=process.env.AAD_TEST_KEEP_DIR;
  if(!dir||!out) return;
  const name=out.slice(out.lastIndexOf('/')+1);
  const target=join(dir,`${name}-${Date.now()}`);
  try{
    await mkdir(dir,{recursive:true});
    await cp(out,target,{recursive:true});
  }catch(err){
    console.error(`keepRecordingForReview failed: could not copy ${out} to ${target}:`,err);
  }
}
// The highest-revision decision for a request, cross-checked against the
// network projection walkthrough and export read.
async function finalDecision(out,ref){
  const rows=(await evidence(out,'attribution.jsonl')).filter(r=>r.request_ref===ref);
  assert.ok(rows.length>0,`no attribution rows for ${ref}`);
  rows.sort((a,b)=>(a.revision??0)-(b.revision??0));
  const chosen=rows[rows.length-1];
  assert.equal(chosen.final,true,`the highest revision for ${ref} is not final: ${JSON.stringify(chosen)}`);
  const group=(await evidence(out,'network.jsonl')).find(g=>g.id===ref);
  assert.ok(group,`no network projection for ${ref}`);
  assert.deepEqual(group.attribution,chosen,`the network projection for ${ref} differs from its highest final revision`);
  return chosen;
}
// The part of walkthrough.md that belongs to one step, so a request can be
// checked under the step it was assigned to and nowhere else.
function walkthroughSection(text,stepId){
  const marker=`## ${stepId}. `;
  const start=text.indexOf(marker);
  if(start<0) return '';
  const rest=text.slice(start+marker.length);
  const next=rest.indexOf('\n## ');
  return next<0?rest:rest.slice(0,next);
}
// The window `decide` applied to this request: its own async window when the
// initiator chain was captured, otherwise the short window.
function approvedWindow(start){
  return {window_ms:start.stack_async===true?2000:250,lo_ms:start.mapped_lo_ms,hi_ms:start.mapped_hi_ms};
}
// Whether an intent falls inside the request's approved window, using the same
// comparison as attribution::decide for a mapped clock (lag 0).
function inApprovedWindow(intent,start){
  assert.equal(typeof intent.mapped_lo_ms,'number',JSON.stringify(intent));
  assert.equal(typeof intent.mapped_hi_ms,'number',JSON.stringify(intent));
  assert.equal(typeof start.mapped_lo_ms,'number',JSON.stringify(start));
  assert.equal(typeof start.mapped_hi_ms,'number',JSON.stringify(start));
  const {window_ms}=approvedWindow(start);
  return start.mapped_hi_ms>=intent.mapped_lo_ms&&start.mapped_lo_ms<=intent.mapped_hi_ms+window_ms;
}
async function writeJson(dir,name,value){
  await mkdir(dir,{recursive:true});
  await writeFile(join(dir,name),JSON.stringify(value,null,2));
}
// Drive one click through the normal aad entry: browser-script observes the
// bound resource, revalidates the named element and clicks it with trusted
// pointer input at a normalized element fraction. `url` may be a frame's URL,
// which binds the iframe document so its own button can be revalidated and
// clicked; `waitFor` polls a page locator before acting.
const trustedClick={type:'click',fraction:{fx:0.5,fy:0.5}};
let clickSeq=0;
async function clickElement(root,label,url,port,env,{waitFor}={}){
  const lines=[];
  if(waitFor){
    const locator=JSON.stringify(waitFor);
    lines.push(`const deadline=Date.now()+15000;let seen=false;while(Date.now()<deadline){if(page.present(${locator})){seen=true;break;}}if(!seen)throw new Error('not observed: '+${JSON.stringify(JSON.stringify(waitFor))});`);
  }
  lines.push(`page.act(${JSON.stringify({role:'button',name:label})}, ${JSON.stringify(trustedClick)});`);
  lines.push('return {clicked:true};');
  const script=join(root,`click-${++clickSeq}.js`);
  await writeFile(script,lines.join('\n'));
  const result=await ok(['browser-script',script,'--url',url,'--browser-port',String(port),'--allow-input'],env,120000);
  assert.deepEqual(result.result,{clicked:true},JSON.stringify(result));
  return result;
}
// Both presses must fall within 250ms of the synchronous fetch, including
// any hold on Save. Prepare two independent observations before pressing
// either button: an input attempt expires its session's other observations.
// Each act still revalidates its target. Close the first session to release
// its input lease, but wait for process teardown only after both clicks.
async function notifyThenSave(f,env,status,holdMs){
  const sessions=[];
  async function prepare(url,name){
    const child=spawn(aad,['control','serve','--provider','browser.cdp','--browser-port',String(f.port),'--allow-input'],
      {env,stdio:['pipe','pipe','inherit'],timeout:60000});
    sessions.push({child,closed:once(child,'close')});
    const replies=createInterface({input:child.stdout})[Symbol.asyncIterator]();
    let session_id,seq=0;
    async function call(operation){
      const request_id=String(++seq);
      child.stdin.write(JSON.stringify({request_id,session_id,operation})+'\n');
      const line=await replies.next();
      assert.ok(!line.done,'control session closed before replying to '+operation.method);
      const reply=JSON.parse(line.value);
      assert.equal(reply.request_id,request_id);
      assert.ok(reply.data,JSON.stringify(reply.error));
      return reply.data;
    }
    session_id=(await call({method:'capabilities'})).session_id;
    const {resources}=await call({method:'targets',provider:'browser.cdp'});
    const matches=resources.filter(r=>r.metadata.page_id===f.target.id&&r.metadata.url===url);
    assert.equal(matches.length,1);
    const {observation_id}=await call({method:'observe',resource_id:matches[0].resource_id});
    const {target}=await call({method:'find',observation_id,locator:{role:'button',name}});
    return async hold_ms=>{
      const result=await call({method:'act',target,action:{...trustedClick,hold_ms}});
      assert.equal(result.submitted,true);
      assert.equal(result.backend_result.trusted_event,true);
      assert.equal((await call({method:'close'})).closed,true);
    };
  }
  try {
    const save=await prepare(f.url,'保存');
    const notify=await prepare(new URL('/b',f.url).href,'通知');
    // Observe the first UI change alongside the notification click, without
    // adding a polling interval or another round trip between the presses.
    const changed=f.cdp.eval(`new Promise(resolve=>{
      const text=document.getElementById('status');
      if(text.textContent!=='idle') return resolve(text.textContent);
      const observer=new MutationObserver(()=>{observer.disconnect();resolve(text.textContent);});
      observer.observe(text,{childList:true});
    })`);
    const [observed]=await Promise.all([changed,notify()]);
    assert.equal(observed,status);
    await save(holdMs);
  } finally {
    for(const {child} of sessions) child.stdin.end();
    for(const {closed} of sessions) assert.deepEqual(await closed,[0,null]);
  }
}
// The request must still have two real clicks to choose between.
async function checkedSaveIntents(out,f,start,notifyStep,saveStep){
  const intents=await jsonl(join(out,'evidence','intent.jsonl'));
  const notifyIntent=beginIntentFor(intents,notifyStep.id);
  const saveIntent=beginIntentFor(intents,saveStep.id);
  assert.ok(notifyIntent&&saveIntent,JSON.stringify(intents));
  assert.equal(start.stack_async,false,'the save handler must fetch synchronously');
  for(const [step,intent] of [[notifyStep,notifyIntent],[saveStep,saveIntent]]){
    assert.equal(step.action.kind,'click');
    assert.equal(step.action.trusted,true);
    assert.equal(intent.kind,'pointer');
    assert.equal(intent.trusted,true);
    assert.ok(inApprovedWindow(intent,start),JSON.stringify({intent,window:approvedWindow(start)}));
  }
  assert.equal(await f.cdp.eval("document.getElementById('status').textContent"),'saved');
  return {intents,notifyIntent,saveIntent};
}
// Read the walkthrough, run steps --save and read the saved workflow so each
// normal-entry scenario can assert and persist the request-wait candidate.
async function readStepsBack(out,env,name){
  const walkthrough=await readFile(join(out,'walkthrough.md'),'utf8');
  const answer=await ok(['browser','record','steps','--out',out,'--save',name,'--overwrite'],env,120000);
  const workflowPath=answer.saved?.workflow_path;
  const workflow=workflowPath?JSON.parse(await readFile(workflowPath,'utf8')):null;
  return {walkthrough,answer,workflow,workflowPath};
}
// Persist one normal-entry scenario's recording, truth and readback. `facts`
// carries the scenario-specific evidence the reviewer reads back: page/server
// events and, for the hold and just-before-intent samples, the exact page
// times or the receipt/gap the test actually selected.
async function saveScenarioEvidence(evidenceDir,facts){
  if(!evidenceDir) return;
  await writeJson(evidenceDir,'observations.json',facts.observations);
  await writeJson(evidenceDir,'intents.json',facts.intents);
  await writeJson(evidenceDir,'messages.json',facts.messages);
  await writeJson(evidenceDir,'initiator.json',facts.stacks);
  await writeJson(evidenceDir,'decision.json',facts.decision);
  await writeJson(evidenceDir,'steps-output.json',facts.stepsOutput);
  await writeFile(join(evidenceDir,'walkthrough.md'),facts.walkthrough);
  if(facts.workflowPath) await cp(facts.workflowPath,join(evidenceDir,'workflow.json'));
}
async function startRow(out,ref){
  const row=(await evidence(out,'network-requests.jsonl')).find(r=>r.phase==='start'&&r.ref===ref);
  assert.ok(row,`no start row for ${ref}`);
  return row;
}
async function clockSample(out,ref){
  const row=(await evidence(out,'clocks.jsonl')).find(r=>r.ref===ref);
  assert.ok(row,`clock sample ${ref} is not persisted`);
  return row;
}
// The begin row of the intent that a step was linked to. Begin rows keep
// `step_id:null`; a separate link row carries the step, so resolve through it.
function beginIntentFor(intents,stepId){
  const link=intents.find(i=>i.phase==='link'&&i.step_id===stepId);
  return link?intents.find(i=>i.phase==='begin'&&i.ref===link.ref):undefined;
}
// Compare a request's clock evidence field by field with its own start row and
// the persisted sample it cites.
async function assertRequestClock(out,clock,start){
  assert.equal(clock.status,start.clock_status,JSON.stringify(clock));
  assert.equal(clock.source,start.clock_source,JSON.stringify(clock));
  assert.equal(clock.source_identity,start.clock_source_identity,JSON.stringify(clock));
  assert.equal(clock.version,start.clock_version,JSON.stringify(clock));
  assert.equal(clock.source_ms,start.clock_source_ms,JSON.stringify(clock));
  assert.equal(clock.sample_ref,start.clock_sample_ref,JSON.stringify(clock));
  const interval=start.mapped_lo_ms!=null&&start.mapped_hi_ms!=null?{lo_ms:start.mapped_lo_ms,hi_ms:start.mapped_hi_ms}:null;
  assert.deepEqual(clock.interval,interval,JSON.stringify(clock));
  if(start.source_timestamp!=null){
    assert.ok(Math.abs(clock.source_ms-start.source_timestamp*1000)<1,`original request time ${clock.source_ms} does not match CDP ${start.source_timestamp}`);
  }
  if(clock.sample_ref){
    // The version counter is shared by both clock sources, so the cited sample
    // is whichever read established that map version; require it to exist and
    // carry the same ref and version.
    const sample=await clockSample(out,clock.sample_ref);
    assert.equal(sample.ref,clock.sample_ref,`sample ref ${clock.sample_ref}`);
    assert.equal(sample.version,clock.version,`sample ${clock.sample_ref} version`);
  }
}
// Compare an intent candidate's clock evidence with the intent row that
// produced it, resolving the cited sample.
async function assertIntentClock(out,clock,intent){
  assert.equal(clock.status,intent.clock_status,JSON.stringify(clock));
  assert.equal(clock.source,intent.clock_source,JSON.stringify(clock));
  assert.equal(clock.source_identity,intent.clock_source_identity,JSON.stringify(clock));
  assert.equal(clock.version,intent.clock_version,JSON.stringify(clock));
  assert.equal(clock.source_ms,intent.clock_source_ms,JSON.stringify(clock));
  assert.equal(clock.sample_ref,intent.clock_sample_ref,JSON.stringify(clock));
  const interval=intent.mapped_lo_ms!=null&&intent.mapped_hi_ms!=null?{lo_ms:intent.mapped_lo_ms,hi_ms:intent.mapped_hi_ms}:null;
  assert.deepEqual(clock.interval,interval,JSON.stringify(clock));
  if(clock.sample_ref) await clockSample(out,clock.sample_ref);
}
// Record the same click→POST flow with a healthy clock. Each clock failure case
// runs this normal control so the failure is the injected fault, not the setup.
async function recordClockContrast(root,env,label){
  const route=`/api/contrast-${label}`;
  const page=`<!doctype html><meta charset="UTF-8"><title>对照${label}</title>
<button id="go" type="button">下单</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',()=>{
    fetch('${route}',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='done';});
  });
</script>`;
  let served=false;
  const server=(req,res)=>{
    if(req.url===route){req.resume();req.on('end',()=>{served=true;res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const clean={...env};
  delete clean.AAD_TEST_CLOCK_STALE;
  delete clean.AAD_TEST_CLOCK_CONFLICT;
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  const out=join(env.AAD_RECORDINGS_DIR,`clock-contrast-${label}`);
  let recorder;
  try {
    clean.AAD_CDP_PORT=String(f.port);
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],clean);
    await until('contrast recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    await until('contrast page clock',async()=>(await evidence(out,'clocks.jsonl')).some(r=>r.source==='performance'),20000);
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('contrast request served',()=>served,10000);
    await delay(500);
    await ok(['browser','record','stop','--out',out],clean);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const group=(await evidence(out,'network.jsonl')).find(g=>g.request?.url?.endsWith(route));
    assert.ok(group,`the contrast POST ${route} must be recorded`);
    const decision=await finalDecision(out,group.id);
    assert.equal(decision.state,'assigned',JSON.stringify(decision));
    assert.notEqual(decision.step_id,null,JSON.stringify(decision));
    assert.equal(decision.confidence,'medium',JSON.stringify(decision));
    const start=await startRow(out,group.id);
    await assertRequestClock(out,decision.request_clock,start);
    assert.equal(decision.request_clock.status,'mapped',JSON.stringify(decision.request_clock));
    assert.ok(decision.request_clock.interval,JSON.stringify(decision.request_clock));
    const intent=(await evidence(out,'intent.jsonl')).find(r=>r.phase==='begin'&&r.kind==='pointer');
    assert.ok(intent,'the contrast click must persist a pointer intent');
    assert.equal(intent.clock_status,'mapped',JSON.stringify(intent));
    const candidate=decision.candidates?.find(c=>c.step_id===decision.step_id);
    assert.ok(candidate,'the assigned request must cite the intent candidate');
    await assertIntentClock(out,candidate.clock,intent);
    return out;
  } finally {
    if(recorder) await recorder;
    await f.close();
  }
}

test('an iframe request is not stolen by an earlier main-document click', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  const main=`<!doctype html><meta charset="UTF-8"><title>跨frame归属</title>
<button id="main" type="button">主按钮</button><p id="status">idle</p>
<iframe id="f" src="/frame" width="420" height="200"></iframe>
<script>document.getElementById('main').addEventListener('click',()=>{document.getElementById('status').textContent='main';});</script>`;
  const frame=`<!doctype html><meta charset="UTF-8"><button id="ifr" type="button">ifr提交</button>
<script>document.getElementById('ifr').addEventListener('click',()=>{parent.fetch('/api/from-iframe',{method:'POST'}).then(r=>r.json()).then(()=>{parent.document.getElementById('status').textContent='iframe';});});</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url});
    if(req.url==='/api/from-iframe'){req.resume();req.on('end',()=>{res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(req.url==='/frame'?frame:main);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'cross-frame');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const points=await f.cdp.eval(`(()=>{const m=document.getElementById('main').getBoundingClientRect();const frame=document.getElementById('f');const fr=frame.getBoundingClientRect();const b=frame.contentDocument.getElementById('ifr').getBoundingClientRect();return {main:{x:m.left+m.width/2,y:m.top+m.height/2},ifr:{x:fr.left+b.left+b.width/2,y:fr.top+b.top+b.height/2}};})()`);
    const click=async point=>{
      await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
      await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    };
    const started=Date.now();
    await click(points.main);
    await delay(100);
    await click(points.ifr);
    const gap=Date.now()-started;
    await until('iframe request',()=>requests.some(r=>r.url==='/api/from-iframe'));
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const request=network.find(r=>r.request?.url?.endsWith('/api/from-iframe'));
    assert.ok(request,'iframe request must be recorded');
    assert.equal(request.attribution?.state,'assigned',JSON.stringify(request.attribution));
    const steps=await jsonl(join(out,'steps.jsonl'));
    const actions=steps.filter(s=>s.kind==='action');
    const mainStep=actions.find(s=>s.action?.label==='主按钮'||s.action?.name==='主按钮');
    const iframeStep=actions.find(s=>s.action?.label==='ifr提交'||s.action?.name==='ifr提交');
    assert.ok(mainStep&&iframeStep,JSON.stringify(actions.map(s=>s.action)));
    assert.equal(request.attribution.step_id,iframeStep.id,JSON.stringify(request.attribution));
    assert.notEqual(request.attribution.step_id,mainStep.id);
    assert.ok(request.attribution.reasons?.includes('cross_frame'),JSON.stringify(request.attribution));
    // The two clicks must fall in one short window for the regression to be real.
    assert.ok(gap<250,`clicks were ${gap}ms apart`);
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('an iframe postMessage that makes the main document fetch is attributed to the iframe click', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // The main document has no click action of its own. Only the iframe button is
  // clicked; it asks the main document to fetch through postMessage.
  const main=`<!doctype html><meta charset="UTF-8"><title>消息归属</title>
<p id="status">idle</p><iframe id="f" src="/frame" width="420" height="200"></iframe>
<script>
  window.__log=[];
  window.addEventListener('message',()=>{
    window.__log.push({kind:'message',at:performance.now()});
    window.__log.push({kind:'fetch',at:performance.now()});
    fetch('/api/from-message',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='fetched';});
  });
</script>`;
  const frame=`<!doctype html><meta charset="UTF-8"><button id="ifr" type="button">ifr消息</button>
<script>document.getElementById('ifr').addEventListener('click',()=>{parent.__log.push({kind:'click',at:parent.performance.now()});parent.postMessage({go:true},'*');});</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url,at:Date.now()});
    if(req.url==='/api/from-message'){req.resume();req.on('end',()=>{res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(req.url==='/frame'?frame:main);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1'],{headed});
  let recorder;
  const evidenceDir=process.env.AAD_TEST_EVIDENCE_DIR;
  let out;
  try {
    env.AAD_CDP_PORT=String(f.port);
    out=join(env.AAD_RECORDINGS_DIR,'postmessage');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    // The main document has no clickable action of its own; bind the frame
    // document and let aad revalidate and click its button.
    const frameUrl=new URL('/frame',f.url).href;
    await clickElement(root,'ifr消息',frameUrl,f.port,env);
    await until('message request',()=>requests.some(r=>r.url==='/api/from-message'));
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const pageLog=await f.cdp.eval('window.__log');
    const steps=await jsonl(join(out,'steps.jsonl'));
    const actions=steps.filter(s=>s.kind==='action');
    const iframeStep=actions.find(s=>s.action?.label==='ifr消息'||s.action?.name==='ifr消息');
    assert.ok(iframeStep,JSON.stringify(actions.map(s=>s.action)));
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const request=network.find(r=>r.request?.url?.endsWith('/api/from-message'));
    assert.ok(request,'the main-document request must be recorded');
    const start=await startRow(out,request.id);
    const intents=await jsonl(join(out,'evidence','intent.jsonl'));
    const iframeIntent=beginIntentFor(intents,iframeStep.id);
    assert.ok(iframeIntent,'the iframe click intent must be persisted');
    const messages=await jsonl(join(out,'evidence','messages.jsonl'));
    const stacks=await jsonl(join(out,'evidence','initiator.jsonl'));
    const initiator=stacks.find(s=>s.ref===request.stack_ref);
    assert.ok(initiator,'the request must point at its own initiator');
    const decision=await finalDecision(out,request.id);
    // Independent page/server truth: the click, the message and the request
    // happened once and in that order.
    assert.equal(requests.filter(r=>r.url==='/api/from-message').length,1,JSON.stringify(requests));
    const kinds=pageLog.map(entry=>entry.kind);
    assert.deepEqual(kinds,['click','message','fetch'],JSON.stringify(pageLog));
    // The iframe click is inside the request's approved window, so the message
    // branch (not a coincidental same-frame action) is what must explain it.
    assert.ok(inApprovedWindow(iframeIntent,start),JSON.stringify({iframeIntent,window:approvedWindow(start)}));
    assert.equal(decision.state,'assigned',JSON.stringify(decision));
    assert.equal(decision.step_id,iframeStep.id,JSON.stringify(decision));
    assert.ok(decision.reasons?.includes('cross_frame'),JSON.stringify(decision));
    assert.ok(decision.reasons?.includes('message_receipt'),JSON.stringify(decision));
    // The decision must name the specific receipt it relied on, not just a time.
    assert.ok(decision.message_ref,JSON.stringify(decision));
    // The cited intent must be one of the decision's own candidates.
    assert.ok((decision.candidates??[]).some(c=>c.intent_ref===iframeIntent.ref&&c.step_id===iframeStep.id),
      JSON.stringify(decision.candidates));
    const receipt=messages.find(m=>m.ref===decision.message_ref);
    assert.ok(receipt,'the cited message ref must be a recorded receipt');
    assert.equal(receipt.source_status,'child_window',JSON.stringify(receipt));
    // The receipt's sender document and the initiator's sending frame must both
    // be the iframe action that posted the message.
    assert.equal(receipt.source_document_id,iframeIntent.document_id,JSON.stringify({receipt,iframeIntent}));
    assert.equal(initiator.message,true,'the initiator must name a postMessage dispatch');
    assert.equal(initiator.source,'async',JSON.stringify(initiator));
    assert.equal(initiator.message_frame,iframeIntent.frame_id,JSON.stringify({initiator,iframeIntent}));
    const back=await readStepsBack(out,env,'postmessage');
    const waitStep=back.answer.steps.find(s=>(s.request_wait_candidates||[]).some(c=>String(c.match?.url||'').endsWith('/api/from-message')));
    assert.ok(waitStep,JSON.stringify(back.answer.steps.map(s=>({id:s.id,locator:s.locator,candidates:s.request_wait_candidates}))));
    assert.equal(waitStep.locator?.name,'ifr消息',JSON.stringify(waitStep.locator));
    assert.ok(walkthroughSection(back.walkthrough,iframeStep.id).includes('/api/from-message'),back.walkthrough);
    if(evidenceDir){
      await saveScenarioEvidence(evidenceDir,{
        observations:{
          head:process.env.AAD_TEST_HEAD||null,aad,aad_sha256:process.env.AAD_TEST_SHA256||null,
          headed,chrome:process.env.AAD_TEST_CHROME||null,user_data_dir:f.root,
          flags:['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1'],
          server_requests:requests,page_log:pageLog,start_row:start,approved_window:approvedWindow(start),
          iframe_intent:iframeIntent,selected_message_ref:decision.message_ref,
        },
        intents,messages,stacks,decision,
        stepsOutput:back.answer,walkthrough:back.walkthrough,workflowPath:back.workflowPath,
      });
    }
  } finally {
    if(recorder) await recorder;
    await f.close();
    if(evidenceDir&&out){
      await mkdir(evidenceDir,{recursive:true});
      await cp(out,join(evidenceDir,'recording'),{recursive:true,force:true});
    }
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('an OOPIF postMessage with no verifiable sender stays ambiguous', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // A second origin (different port) plus --isolate-origins forces the iframe
  // into its own process. Its button is placed at a fixed offset so the main
  // document can click it without reading cross-origin DOM.
  const {createServer}=await import('node:http');
  const frame=`<!doctype html><meta charset="UTF-8"><button id="ifr" type="button"
    style="position:absolute;left:20px;top:20px;width:140px;height:44px">ifr跨域</button>
<script>document.getElementById('ifr').addEventListener('click',()=>{parent.postMessage({go:true},'*');});</script>`;
  const frameServer=createServer((req,res)=>{res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});res.end(frame);});
  await new Promise(r=>frameServer.listen(0,'127.0.0.1',r));
  const framePort=frameServer.address().port;
  const frameOrigin=`http://127.0.0.1:${framePort}`;
  const main=`<!doctype html><meta charset="UTF-8"><title>跨域消息归属</title>
<p id="status">idle</p><iframe id="f" src="${frameOrigin}/frame" width="420" height="200" style="border:0"></iframe>
<script>
  window.addEventListener('message',()=>{
    fetch('/api/from-oopif',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='fetched';});
  });
</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url});
    if(req.url==='/api/from-oopif'){req.resume();req.on('end',()=>{res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(main);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server',`--isolate-origins=${frameOrigin}`,'--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'oopif-message');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    // Confirm the iframe really is cross-origin; otherwise this is not an OOPIF.
    const crossOrigin=await f.cdp.eval(`document.getElementById('f').contentDocument===null`);
    assert.ok(crossOrigin,'the iframe must be cross-origin for the OOPIF sample');
    const point=await f.cdp.eval(`(()=>{const r=document.getElementById('f').getBoundingClientRect();return {x:r.left+20+70,y:r.top+20+22};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('oopif request',()=>requests.some(r=>r.url==='/api/from-oopif'));
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const steps=await jsonl(join(out,'steps.jsonl'));
    const actions=steps.filter(s=>s.kind==='action');
    const iframeStep=actions.find(s=>s.action?.label==='ifr跨域'||s.action?.name==='ifr跨域');
    assert.ok(iframeStep,JSON.stringify(actions.map(s=>s.action)));
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const request=network.find(r=>r.request?.url?.endsWith('/api/from-oopif'));
    assert.ok(request,'the main-document request must be recorded');
    // A cross-origin sender exposes no document identity, so the unique
    // iframe candidate is not proof that this action sent the message.
    assert.equal(request.attribution?.state,'ambiguous',JSON.stringify(request.attribution));
    assert.equal(request.attribution?.step_id,null,JSON.stringify(request.attribution));
    assert.ok(request.attribution?.reasons?.includes('message_source_unverified'),JSON.stringify(request.attribution));
    const messages=await jsonl(join(out,'evidence','messages.jsonl'));
    // The sender is still recognizable as a child window by WindowProxy
    // identity; its document identity is unreadable across origins.
    assert.ok(messages.some(m=>m.source_status==='child_window'&&m.source_document_id===undefined),JSON.stringify(messages));
  } finally {
    if(recorder) await recorder;
    await f.close();
    await new Promise(r=>frameServer.close(r));
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a message from another iframe does not land on the clicked iframe', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // Iframe A is clicked but does nothing. Iframe B independently answers a
  // ping from the parent; its message makes the main document fetch. The
  // request must not be handed to the only clicked candidate (A).
  const a=`<!doctype html><meta charset="UTF-8"><button id="ifrA" type="button">A按钮</button>
<script>document.getElementById('ifrA').addEventListener('click',()=>{});</script>`;
  const b=`<!doctype html><meta charset="UTF-8">
<script>window.addEventListener('message',e=>{if(e.data==='ping')parent.postMessage({go:true},'*');});</script>`;
  const main=`<!doctype html><meta charset="UTF-8"><title>他人消息归属</title>
<p id="status">idle</p>
<iframe id="a" src="/a" width="300" height="160"></iframe>
<iframe id="b" src="/b" width="300" height="160"></iframe>
<script>
  window.askB=()=>document.getElementById('b').contentWindow.postMessage('ping','*');
  window.addEventListener('message',()=>{
    fetch('/api/from-b',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='fetched';});
  });
</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url});
    if(req.url==='/api/from-b'){req.resume();req.on('end',()=>{res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(req.url==='/a'?a:req.url==='/b'?b:main);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'other-iframe-message');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const point=await f.cdp.eval(`(()=>{const frame=document.getElementById('a');const fr=frame.getBoundingClientRect();const b=frame.contentDocument.getElementById('ifrA').getBoundingClientRect();return {x:fr.left+b.left+b.width/2,y:fr.top+b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await f.cdp.eval('askB()');
    await until('message request',()=>requests.some(r=>r.url==='/api/from-b'));
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const steps=await jsonl(join(out,'steps.jsonl'));
    const actions=steps.filter(s=>s.kind==='action');
    assert.ok(actions.some(s=>s.action?.label==='A按钮'||s.action?.name==='A按钮'),JSON.stringify(actions.map(s=>s.action)));
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const request=network.find(r=>r.request?.url?.endsWith('/api/from-b'));
    assert.ok(request,'the main-document request must be recorded');
    assert.equal(request.attribution?.state,'ambiguous',JSON.stringify(request.attribution));
    assert.equal(request.attribution?.step_id,null,JSON.stringify(request.attribution));
    assert.ok(request.attribution?.reasons?.includes('message_sender_not_an_action'),JSON.stringify(request.attribution));
    const messages=await jsonl(join(out,'evidence','messages.jsonl'));
    assert.ok(messages.some(m=>m.source_status==='child_window'&&m.source_document_id),JSON.stringify(messages));
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a recent main-document click does not take a request explained by an iframe message', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // A main-document click is recent and the request runs in the main document,
  // but the message that triggered it came from iframe B. The time-only
  // same-frame shortcut must not claim the request for the main click.
  const b=`<!doctype html><meta charset="UTF-8">
<script>window.addEventListener('message',e=>{if(e.data==='ping')parent.postMessage({go:true},'*');});</script>`;
  const main=`<!doctype html><meta charset="UTF-8"><title>主文档点击与消息</title>
<button id="main" type="button">主按钮</button><p id="status">idle</p>
<iframe id="b" src="/b" width="300" height="160"></iframe>
<script>
  window.askB=()=>document.getElementById('b').contentWindow.postMessage('ping','*');
  document.getElementById('main').addEventListener('click',()=>{});
  window.addEventListener('message',()=>{
    fetch('/api/from-b2',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='fetched';});
  });
</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url});
    if(req.url==='/api/from-b2'){req.resume();req.on('end',()=>{res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(req.url==='/b'?b:main);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'main-click-message');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('main').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await f.cdp.eval('askB()');
    await until('message request',()=>requests.some(r=>r.url==='/api/from-b2'));
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const steps=await jsonl(join(out,'steps.jsonl'));
    const actions=steps.filter(s=>s.kind==='action');
    assert.ok(actions.some(s=>s.action?.label==='主按钮'||s.action?.name==='主按钮'),JSON.stringify(actions.map(s=>s.action)));
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const request=network.find(r=>r.request?.url?.endsWith('/api/from-b2'));
    assert.ok(request,'the main-document request must be recorded');
    assert.equal(request.attribution?.state,'ambiguous',JSON.stringify(request.attribution));
    assert.equal(request.attribution?.step_id,null,JSON.stringify(request.attribution));
    assert.ok(request.attribution?.reasons?.includes('message_sender_not_an_action'),JSON.stringify(request.attribution));
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('an iframe message that only updates the UI does not take the later main-button request', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // Iframe B is clicked and posts a message. The main-document handler only
  // updates the UI; it does not fetch. The user then clicks the main save
  // button, whose own handler fetches. The message predates that click, so it
  // is nearby noise, not the trigger: the request belongs to the main button.
  const b=`<!doctype html><meta charset="UTF-8"><button id="notify" type="button"
    style="position:absolute;left:20px;top:20px;width:140px;height:44px">通知</button>
<script>document.getElementById('notify').addEventListener('click',()=>{parent.postMessage({note:true},'*');});</script>`;
  const main=`<!doctype html><meta charset="UTF-8"><title>消息只更新界面</title>
<button id="save" type="button">保存</button><p id="status">idle</p>
<iframe id="b" src="/b" width="300" height="160"></iframe>
<script>
  window.addEventListener('message',()=>{document.getElementById('status').textContent='notified';});
  document.getElementById('save').addEventListener('click',()=>{
    fetch('/api/from-main',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='saved';});
  });
</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url});
    if(req.url==='/api/from-main'){req.resume();req.on('end',()=>{res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(req.url==='/b'?b:main);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'message-ui-only');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const notify=await f.cdp.eval(`(()=>{const frame=document.getElementById('b');const fr=frame.getBoundingClientRect();const b=frame.contentDocument.getElementById('notify').getBoundingClientRect();return {x:fr.left+b.left+b.width/2,y:fr.top+b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...notify});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...notify});
    await until('message handled',()=>f.cdp.eval("document.getElementById('status').textContent==='notified'"));
    // Give the message a clear gap so it is unambiguously older than the click.
    await delay(250);
    const save=await f.cdp.eval(`(()=>{const b=document.getElementById('save').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...save});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...save});
    await until('main request',()=>requests.some(r=>r.url==='/api/from-main'));
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const steps=await jsonl(join(out,'steps.jsonl'));
    const actions=steps.filter(s=>s.kind==='action');
    assert.ok(actions.some(s=>s.action?.label==='通知'||s.action?.name==='通知'),JSON.stringify(actions.map(s=>s.action)));
    const saveStep=actions.find(s=>s.action?.label==='保存'||s.action?.name==='保存');
    assert.ok(saveStep,JSON.stringify(actions.map(s=>s.action)));
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const request=network.find(r=>r.request?.url?.endsWith('/api/from-main'));
    assert.ok(request,'the main-document request must be recorded');
    // The request follows the main click, not the older iframe message.
    assert.equal(request.attribution?.state,'assigned',JSON.stringify(request.attribution));
    assert.equal(request.attribution?.step_id,saveStep.id,JSON.stringify(request.attribution));
    assert.ok(!request.attribution?.reasons?.includes('message_receipt'),JSON.stringify(request.attribution));
    // The message was still captured; it is just not the trigger.
    const messages=await jsonl(join(out,'evidence','messages.jsonl'));
    assert.ok(messages.some(m=>m.source_status==='child_window'&&m.source_document_id),JSON.stringify(messages));
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('an iframe message that arrives during a main-button hold does not take the main click request', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // Iframe B is clicked; its handler waits until the main save button is held
  // down, then posts a message that only updates the UI. The user releases the
  // main button, whose own synchronous click handler fetches. Both actions are
  // inside the request window and the message arrives after the main intent,
  // but the request's own initiator is the click, so the message must not hand
  // it to B.
  const b=`<!doctype html><meta charset="UTF-8"><button id="notify" type="button"
    style="position:absolute;left:20px;top:20px;width:140px;height:44px">通知</button>
<script>
  document.getElementById('notify').addEventListener('click',()=>{
    // Signal the main session that the iframe action happened so it can start
    // its hold; the interval then posts only once the hold has begun.
    parent.document.getElementById('status').textContent='ready';
    const wait=setInterval(()=>{if(parent.__holding){clearInterval(wait);parent.postMessage({note:true},'*');}},5);
  });
</script>`;
  const main=`<!doctype html><meta charset="UTF-8"><title>按住期间消息</title>
<button id="save" type="button">保存</button><p id="status">idle</p>
<iframe id="b" src="/b" width="300" height="160"></iframe>
<script>
  window.__holding=false;
  window.__log=[];
  document.getElementById('save').addEventListener('mousedown',()=>{window.__holding=true;window.__log.push({kind:'down',at:performance.now()});});
  window.addEventListener('message',()=>{window.__log.push({kind:'message',at:performance.now()});document.getElementById('status').textContent='notified';});
  document.getElementById('save').addEventListener('click',()=>{
    window.__holding=false;
    window.__log.push({kind:'click',at:performance.now()});
    fetch('/api/from-main',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='saved';});
  });
</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url});
    if(req.url==='/api/from-main'){req.resume();req.on('end',()=>{res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(req.url==='/b'?b:main);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1'],{headed});
  let recorder;
  const evidenceDir=process.env.AAD_TEST_EVIDENCE_DIR;
  let out;
  try {
    env.AAD_CDP_PORT=String(f.port);
    out=join(env.AAD_RECORDINGS_DIR,'message-during-hold');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    await notifyThenSave(f,env,'ready',120);
    await until('main request',()=>requests.some(r=>r.url==='/api/from-main'));
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const steps=await jsonl(join(out,'steps.jsonl'));
    const actions=steps.filter(s=>s.kind==='action');
    const notifyStep=actions.find(s=>s.action?.label==='通知'||s.action?.name==='通知');
    const saveStep=actions.find(s=>s.action?.label==='保存'||s.action?.name==='保存');
    assert.ok(notifyStep&&saveStep,JSON.stringify(actions.map(s=>s.action)));
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const group=network.find(r=>r.request?.url?.endsWith('/api/from-main'));
    assert.ok(group,'the main-document request must be recorded');
    const start=await startRow(out,group.id);
    const decision=await finalDecision(out,group.id);
    assert.equal(decision.state,'assigned',JSON.stringify(decision));
    assert.equal(decision.step_id,saveStep.id,JSON.stringify(decision));
    assert.notEqual(decision.step_id,notifyStep.id);
    assert.ok(!decision.reasons?.includes('message_receipt'),JSON.stringify(decision));
    // Both actions must sit inside the request candidate window; the regression
    // is only real if B is still a candidate when the request lands.
    const candidateSteps=(decision.candidates??[]).map(c=>c.step_id);
    assert.ok(candidateSteps.includes(saveStep.id),JSON.stringify(decision.candidates));
    assert.ok(candidateSteps.includes(notifyStep.id),`both actions must be candidates: ${JSON.stringify(decision.candidates)}`);
    // The receipt really did arrive after the main intent began.
    const {intents,notifyIntent,saveIntent}=await checkedSaveIntents(out,f,start,notifyStep,saveStep);
    const messages=await jsonl(join(out,'evidence','messages.jsonl'));
    const receipt=messages.find(m=>m.source_status==='child_window'&&m.source_document_id);
    assert.ok(receipt,JSON.stringify(messages));
    assert.equal(receipt.source_document_id,notifyIntent.document_id);
    assert.ok(receipt.mapped_lo_ms>=saveIntent.mapped_lo_ms,`receipt ${receipt.mapped_lo_ms} did not arrive after the main intent ${saveIntent.mapped_lo_ms}`);
    // Page truth: the message really landed between the held press and the
    // release that fires the click, not merely somewhere after the intent.
    const pageLog=await f.cdp.eval('window.__log');
    const at=kind=>pageLog.find(entry=>entry.kind===kind);
    const down=at('down'),message=at('message'),click=at('click');
    assert.ok(down&&message&&click,JSON.stringify(pageLog));
    assert.ok(down.at<=message.at&&message.at<=click.at,`the message must arrive inside the hold: ${JSON.stringify(pageLog)}`);
    const stacks=await jsonl(join(out,'evidence','initiator.jsonl'));
    const initiator=stacks.find(s=>s.ref===group.stack_ref);
    assert.ok(initiator,'the request must point at its own initiator');
    const back=await readStepsBack(out,env,'hold');
    const waitStep=back.answer.steps.find(s=>(s.request_wait_candidates||[]).some(c=>String(c.match?.url||'').endsWith('/api/from-main')));
    assert.ok(waitStep,JSON.stringify(back.answer.steps.map(s=>({id:s.id,locator:s.locator,candidates:s.request_wait_candidates}))));
    assert.equal(waitStep.locator?.name,'保存',JSON.stringify(waitStep.locator));
    assert.ok(walkthroughSection(back.walkthrough,saveStep.id).includes('/api/from-main'),back.walkthrough);
    if(evidenceDir){
      await saveScenarioEvidence(evidenceDir,{
        observations:{
          head:process.env.AAD_TEST_HEAD||null,aad,aad_sha256:process.env.AAD_TEST_SHA256||null,
          headed,chrome:process.env.AAD_TEST_CHROME||null,user_data_dir:f.root,
          flags:['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1'],
          server_requests:requests,page_log:pageLog,hold_times:{down:down.at,message:message.at,click:click.at},
          start_row:start,approved_window:approvedWindow(start),notify_intent:notifyIntent,save_intent:saveIntent,
        },
        intents,messages,stacks,decision,
        stepsOutput:back.answer,walkthrough:back.walkthrough,workflowPath:back.workflowPath,
      });
    }
  } finally {
    if(recorder) await recorder;
    await f.close();
    if(evidenceDir&&out){
      await mkdir(evidenceDir,{recursive:true});
      await cp(out,join(evidenceDir,'recording'),{recursive:true,force:true});
    }
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('an iframe message just before the main intent does not take the main click request', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // The iframe posts every 5ms until save is clicked. Update the UI only once
  // so the repeated receipts don't keep rebuilding the observed paragraph.
  // A receipt just before the main intent must not steal the click's fetch.
  const b=`<!doctype html><meta charset="UTF-8"><button id="notify" type="button"
    style="position:absolute;left:20px;top:20px;width:140px;height:44px">通知</button>
<script>document.getElementById('notify').addEventListener('click',()=>{setInterval(()=>{if(!parent.__stopMessages)parent.postMessage({note:true},'*');},5);});</script>`;
  const main=`<!doctype html><meta charset="UTF-8"><title>紧邻消息</title>
<button id="save" type="button">保存</button><p id="status">idle</p>
<iframe id="b" src="/b" width="300" height="160"></iframe>
<script>
  window.addEventListener('message',()=>{document.getElementById('status').textContent='notified';},{once:true});
  document.getElementById('save').addEventListener('click',()=>{
    window.__stopMessages=true;
    fetch('/api/from-main',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='saved';});
  });
</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url});
    if(req.url==='/api/from-main'){req.resume();req.on('end',()=>{res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(req.url==='/b'?b:main);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1'],{headed});
  let recorder;
  const evidenceDir=process.env.AAD_TEST_EVIDENCE_DIR;
  let out;
  try {
    env.AAD_CDP_PORT=String(f.port);
    out=join(env.AAD_RECORDINGS_DIR,'message-near-intent');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    await notifyThenSave(f,env,'notified');
    await until('main request',()=>requests.some(r=>r.url==='/api/from-main'));
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const steps=await jsonl(join(out,'steps.jsonl'));
    const actions=steps.filter(s=>s.kind==='action');
    const notifyStep=actions.find(s=>s.action?.label==='通知'||s.action?.name==='通知');
    const saveStep=actions.find(s=>s.action?.label==='保存'||s.action?.name==='保存');
    assert.ok(notifyStep&&saveStep,JSON.stringify(actions.map(s=>s.action)));
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const group=network.find(r=>r.request?.url?.endsWith('/api/from-main'));
    assert.ok(group,'the main-document request must be recorded');
    const start=await startRow(out,group.id);
    const decision=await finalDecision(out,group.id);
    assert.equal(decision.state,'assigned',JSON.stringify(decision));
    assert.equal(decision.step_id,saveStep.id,JSON.stringify(decision));
    assert.notEqual(decision.step_id,notifyStep.id);
    assert.ok(!decision.reasons?.includes('message_receipt'),JSON.stringify(decision));
    const {intents,notifyIntent,saveIntent}=await checkedSaveIntents(out,f,start,notifyStep,saveStep);
    const candidateSteps=(decision.candidates??[]).map(c=>c.step_id);
    assert.ok(candidateSteps.includes(saveStep.id),JSON.stringify(decision.candidates));
    assert.ok(candidateSteps.includes(notifyStep.id),`both actions must be candidates: ${JSON.stringify(decision.candidates)}`);
    // The message really did predate the main intent, and by under 50ms. With
    // the 5ms cadence there are many receipts; the closest one that fully
    // precedes the intent is the one this scenario is about.
    const messages=await jsonl(join(out,'evidence','messages.jsonl'));
    const child=messages.filter(m=>m.source_status==='child_window'&&m.source_document_id&&typeof m.mapped_hi_ms==='number');
    const before=child.filter(m=>m.mapped_hi_ms<=saveIntent.mapped_lo_ms);
    const pool=before.length?before:child.filter(m=>saveIntent.mapped_lo_ms-m.mapped_hi_ms>=-5);
    assert.ok(pool.length>0,JSON.stringify(messages));
    const receipt=pool.reduce((a,b)=>b.mapped_hi_ms>a.mapped_hi_ms?b:a);
    assert.equal(receipt.source_document_id,notifyIntent.document_id);
    const gap=saveIntent.mapped_lo_ms-receipt.mapped_hi_ms;
    assert.ok(gap>=-5&&gap<50,`message must precede the main intent by under 50ms, got ${gap}ms`);
    const stacks=await jsonl(join(out,'evidence','initiator.jsonl'));
    const initiator=stacks.find(s=>s.ref===group.stack_ref);
    assert.ok(initiator,'the request must point at its own initiator');
    const back=await readStepsBack(out,env,'near-intent');
    const waitStep=back.answer.steps.find(s=>(s.request_wait_candidates||[]).some(c=>String(c.match?.url||'').endsWith('/api/from-main')));
    assert.ok(waitStep,JSON.stringify(back.answer.steps.map(s=>({id:s.id,locator:s.locator,candidates:s.request_wait_candidates}))));
    assert.equal(waitStep.locator?.name,'保存',JSON.stringify(waitStep.locator));
    assert.ok(walkthroughSection(back.walkthrough,saveStep.id).includes('/api/from-main'),back.walkthrough);
    if(evidenceDir){
      await saveScenarioEvidence(evidenceDir,{
        observations:{
          head:process.env.AAD_TEST_HEAD||null,aad,aad_sha256:process.env.AAD_TEST_SHA256||null,
          headed,chrome:process.env.AAD_TEST_CHROME||null,user_data_dir:f.root,
          flags:['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1'],
          server_requests:requests,start_row:start,approved_window:approvedWindow(start),
          notify_intent:notifyIntent,save_intent:saveIntent,selected_receipt:receipt,gap_ms:gap,
        },
        intents,messages,stacks,decision,
        stepsOutput:back.answer,walkthrough:back.walkthrough,workflowPath:back.workflowPath,
      });
    }
  } finally {
    if(recorder) await recorder;
    await f.close();
    if(evidenceDir&&out){
      await mkdir(evidenceDir,{recursive:true});
      await cp(out,join(evidenceDir,'recording'),{recursive:true,force:true});
    }
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a self-message to the main window does not take a nearby iframe message', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // Iframe B is clicked and posts a message that only updates the UI. The user
  // then clicks the main save button, whose handler posts a message to its own
  // window; the fetch runs in that self-message handler. The request's own
  // postMessage parent stack is the main document, so the earlier iframe
  // receipt must not be treated as the trigger.
  const b=`<!doctype html><meta charset="UTF-8"><button id="notify" type="button"
    style="position:absolute;left:20px;top:20px;width:140px;height:44px">通知</button>
<script>document.getElementById('notify').addEventListener('click',()=>{parent.__log.push({kind:'notify_click',at:parent.performance.now()});parent.postMessage({note:true},'*');});</script>`;
  const main=`<!doctype html><meta charset="UTF-8"><title>自身消息归属</title>
<button id="save" type="button">保存</button><p id="status">idle</p>
<iframe id="b" src="/b" width="300" height="160"></iframe>
<script>
  window.__log=[];
  window.addEventListener('message',event=>{
    window.__log.push({kind:'message',task:(event.data&&event.data.task)||null,at:performance.now()});
    if(event.data&&event.data.task==='save'){
      window.__log.push({kind:'fetch',at:performance.now()});
      fetch('/api/from-self',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='saved';});
    }else{
      document.getElementById('status').textContent='notified';
    }
  });
  document.getElementById('save').addEventListener('click',()=>{window.__log.push({kind:'save_click',at:performance.now()});window.postMessage({task:'save'},'*');});
</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url,at:Date.now()});
    if(req.url==='/api/from-self'){req.resume();req.on('end',()=>{res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(req.url==='/b'?b:main);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1'],{headed});
  let recorder;
  const evidenceDir=process.env.AAD_TEST_EVIDENCE_DIR;
  let out;
  try {
    env.AAD_CDP_PORT=String(f.port);
    out=join(env.AAD_RECORDINGS_DIR,'self-message');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const frameUrl=new URL('/b',f.url).href;
    // Both actions go through the normal aad element entry. The main session
    // waits for the iframe UI-only message, then clicks save; the iframe
    // session clicks its notification button. The earlier receipt stays a
    // candidate inside the self-message request's 2s async window, but the
    // request's own initiator is the main-document self-post.
    const waiter=clickElement(root,'保存',f.url,f.port,env,{waitFor:{role:'paragraph',name:'notified'}});
    await delay(1200);
    await clickElement(root,'通知',frameUrl,f.port,env);
    await waiter;
    await until('main request',()=>requests.some(r=>r.url==='/api/from-self'));
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const pageLog=await f.cdp.eval('window.__log');
    const steps=await jsonl(join(out,'steps.jsonl'));
    const actions=steps.filter(s=>s.kind==='action');
    const notifyStep=actions.find(s=>s.action?.label==='通知'||s.action?.name==='通知');
    const saveStep=actions.find(s=>s.action?.label==='保存'||s.action?.name==='保存');
    assert.ok(notifyStep&&saveStep,JSON.stringify(actions.map(s=>s.action)));
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const group=network.find(r=>r.request?.url?.endsWith('/api/from-self'));
    assert.ok(group,'the main-document request must be recorded');
    const start=await startRow(out,group.id);
    const intents=await jsonl(join(out,'evidence','intent.jsonl'));
    const notifyIntent=beginIntentFor(intents,notifyStep.id);
    const saveIntent=beginIntentFor(intents,saveStep.id);
    assert.ok(notifyIntent&&saveIntent,JSON.stringify(intents));
    const messages=await jsonl(join(out,'evidence','messages.jsonl'));
    const stacks=await jsonl(join(out,'evidence','initiator.jsonl'));
    const initiator=stacks.find(s=>s.ref===group.stack_ref);
    assert.ok(initiator,'the request must point at its own initiator');
    // Persist the raw page/server truth before any verdict, so a failing
    // pre-fix build still leaves its times and the approved window.
    if(evidenceDir){
      await writeJson(evidenceDir,'observations.json',{
        head:process.env.AAD_TEST_HEAD||null,aad,aad_sha256:process.env.AAD_TEST_SHA256||null,
        headed,chrome:process.env.AAD_TEST_CHROME||null,user_data_dir:f.root,
        flags:['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1'],
        server_requests:requests,page_log:pageLog,start_row:start,approved_window:approvedWindow(start),
        notify_intent:notifyIntent,save_intent:saveIntent,
      });
      await writeJson(evidenceDir,'intents.json',intents);
      await writeJson(evidenceDir,'messages.json',messages);
      await writeJson(evidenceDir,'initiator.json',stacks);
    }
    // Independent page/server truth: one iframe notification, then the save
    // click, then one self-message and the request it starts.
    assert.equal(requests.filter(r=>r.url==='/api/from-self').length,1,JSON.stringify(requests));
    const at=kind=>pageLog.findIndex(entry=>entry.kind===kind);
    const noteMessage=pageLog.findIndex(entry=>entry.kind==='message'&&entry.task===null);
    const saveMessage=pageLog.findIndex(entry=>entry.kind==='message'&&entry.task==='save');
    assert.ok(at('notify_click')>=0&&noteMessage>at('notify_click'),JSON.stringify(pageLog));
    assert.ok(at('save_click')>noteMessage,JSON.stringify(pageLog));
    assert.ok(saveMessage>=at('save_click')&&at('fetch')>=saveMessage,JSON.stringify(pageLog));
    // Both actions are inside the request's own approved window, so the earlier
    // iframe action is a real candidate and the decision cannot be explained by
    // it merely being out of range.
    assert.ok(inApprovedWindow(notifyIntent,start),JSON.stringify({notifyIntent,window:approvedWindow(start)}));
    assert.ok(inApprovedWindow(saveIntent,start),JSON.stringify({saveIntent,window:approvedWindow(start)}));
    const decision=await finalDecision(out,group.id);
    assert.equal(decision.state,'assigned',JSON.stringify(decision));
    assert.equal(decision.step_id,saveStep.id,JSON.stringify(decision));
    assert.notEqual(decision.step_id,notifyStep.id);
    assert.ok(!decision.reasons?.includes('message_receipt'),JSON.stringify(decision));
    const candidateSteps=(decision.candidates??[]).map(c=>c.step_id);
    assert.ok(candidateSteps.includes(saveStep.id),JSON.stringify(decision.candidates));
    assert.ok(candidateSteps.includes(notifyStep.id),`both actions must be candidates: ${JSON.stringify(decision.candidates)}`);
    const candidateIntents=(decision.candidates??[]).map(c=>c.intent_ref);
    assert.ok(candidateIntents.includes(notifyIntent.ref)&&candidateIntents.includes(saveIntent.ref),JSON.stringify(decision.candidates));
    // The request's own initiator names a postMessage dispatch, but the sending
    // frame is the main document itself, so the nearby iframe receipt is not
    // the trigger.
    assert.equal(initiator.message,true,'the self-post is still a message dispatch');
    assert.equal(initiator.message_frame,group.frame_id,'the sending frame is the main document');
    assert.ok(messages.some(m=>m.source_status==='child_window'&&m.source_document_id),JSON.stringify(messages));
    // The walkthrough lists the request under the save step only.
    const walkthrough=await readFile(join(out,'walkthrough.md'),'utf8');
    const saveSection=walkthroughSection(walkthrough,saveStep.id);
    const notifySection=walkthroughSection(walkthrough,notifyStep.id);
    assert.ok(saveSection.includes('/api/from-self'),saveSection);
    assert.ok(!notifySection.includes('/api/from-self'),notifySection);
    // Steps and the saved workflow expose the POST as a wait candidate on the
    // save step, not on the iframe notification.
    const answer=await ok(['browser','record','steps','--out',out,'--save','self-message','--overwrite'],env,120000);
    const waitSteps=answer.steps.filter(s=>(s.request_wait_candidates||[]).some(c=>String(c.match?.url||'').endsWith('/api/from-self')));
    assert.equal(waitSteps.length,1,JSON.stringify(answer.steps.map(s=>({id:s.id,locator:s.locator,candidates:s.request_wait_candidates}))));
    assert.equal(waitSteps[0].locator?.name,'保存',JSON.stringify(waitSteps[0].locator));
    const workflowPath=answer.saved?.workflow_path;
    assert.ok(workflowPath,JSON.stringify(answer.saved));
    const workflow=JSON.parse(await readFile(workflowPath,'utf8'));
    const annotations=workflow.metadata?.annotations?.request_wait_candidates||{};
    assert.ok(JSON.stringify(annotations[waitSteps[0].id]||[]).includes('/api/from-self'),JSON.stringify(annotations));
    if(evidenceDir){
      await writeJson(evidenceDir,'decision.json',decision);
      await writeJson(evidenceDir,'steps-output.json',answer);
      await writeFile(join(evidenceDir,'walkthrough.md'),walkthrough);
      await cp(workflowPath,join(evidenceDir,'workflow.json'));
    }
  } finally {
    if(recorder) await recorder;
    await f.close();
    if(evidenceDir&&out){
      await mkdir(evidenceDir,{recursive:true});
      await cp(out,join(evidenceDir,'recording'),{recursive:true,force:true});
    }
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('the first fire of a background timer is not attributed to a click', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  const page=`<!doctype html><meta charset="UTF-8"><title>定时器归属</title>
<button id="go" type="button">无关按钮</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',()=>{
    fetch('/api/click',{method:'POST'}).then(r=>r.text()).then(()=>{document.getElementById('status').textContent='clicked';});
  });
</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url});
    if(req.url.startsWith('/api/')){req.resume();req.on('end',()=>{res.writeHead(200,{'content-type':'text/plain'});res.end('ok');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'timer-window');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    // Schedule a background timer just before the click so its first fire lands
    // inside the click's short window, with no request before the action.
    await f.cdp.eval(`setTimeout(()=>{fetch('/api/timer').then(r=>r.text());},150)`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('timer request',()=>requests.some(r=>r.url==='/api/timer'));
    await until('click request',()=>requests.some(r=>r.url==='/api/click'));
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const timer=network.find(r=>r.request?.url?.endsWith('/api/timer'));
    assert.ok(timer,'the timer request must be recorded');
    assert.equal(timer.attribution?.state,'unassigned',JSON.stringify(timer.attribution));
    assert.equal(timer.attribution?.step_id,null,JSON.stringify(timer.attribution));
    assert.ok(timer.attribution?.reasons?.includes('timer_initiator'),JSON.stringify(timer.attribution));
    const click=network.find(r=>r.request?.url?.endsWith('/api/click'));
    assert.ok(click,'the click request must be recorded');
    assert.equal(click.attribution?.state,'assigned',JSON.stringify(click.attribution));
    assert.ok(click.attribution?.step_id!=null,JSON.stringify(click.attribution));
    assert.notEqual(timer.attribution?.step_id,click.attribution?.step_id);
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('an Enter request binds to the enter action', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  const page=`<!doctype html><meta charset="UTF-8"><title>搜索归属</title>
<input id="q" type="text" aria-label="搜索框"><p id="status">idle</p>
<script>
  const q=document.getElementById('q');
  q.addEventListener('keydown',event=>{
    if(event.key==='Enter'){
      event.preventDefault();
      fetch('/api/search',{method:'POST',headers:{'content-type':'application/json'},body:'{"q":"x"}'})
        .then(r=>r.json()).then(b=>{document.getElementById('status').textContent=b.ok?'done':'no';});
    }
  });
</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url});
    if(req.url==='/api/search'){req.resume();req.on('end',()=>{res.writeHead(200,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'enter');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    await f.cdp.eval(`document.getElementById('q').focus()`);
    const enter={type:'keyDown',key:'Enter',code:'Enter',windowsVirtualKeyCode:13,nativeVirtualKeyCode:13};
    await f.cdp.call('Input.dispatchKeyEvent',enter);
    await f.cdp.call('Input.dispatchKeyEvent',{...enter,type:'keyUp'});
    await until('search request',()=>requests.some(r=>r.url==='/api/search'));
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const steps=await jsonl(join(out,'steps.jsonl'));
    const actions=steps.filter(s=>s.kind==='action');
    assert.equal(actions.length,1,JSON.stringify(actions.map(s=>s.action.kind)));
    assert.equal(actions[0].action.kind,'enter');
    assert.ok(actions[0].action.intent_sequence!=null,JSON.stringify(actions[0].action));
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const search=network.find(r=>r.request?.url?.endsWith('/api/search'));
    assert.ok(search,'the search POST must be recorded');
    assert.equal(search.attribution?.state,'assigned',JSON.stringify(search.attribution));
    assert.equal(search.attribution?.step_id,actions[0].id,JSON.stringify(search.attribution));
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a submit click ties polling to the order POST, not the earlier log POST', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  const page=`<!doctype html><meta charset="UTF-8"><title>订单归属</title>
<button id="submit" type="button">提交订单</button><p id="status">idle</p>
<script>
  document.getElementById('submit').addEventListener('click',async()=>{
    await fetch('/api/log',{method:'POST',headers:{'content-type':'application/json'},body:'{"action":"log"}'});
    const order=await fetch('/api/order',{method:'POST',headers:{'content-type':'application/json'},body:'{"sku":"SKU-9"}'}).then(r=>r.json());
    for(let i=0;i<3;i++)setTimeout(()=>fetch('/api/status?order_id='+order.order_id).then(r=>r.json()).then(b=>{document.getElementById('status').textContent=b.status;}),i*50);
  });
</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url});
    if(req.url==='/api/log'){req.resume();req.on('end',()=>{res.writeHead(200,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    if(req.url==='/api/order'){req.resume();req.on('end',()=>{res.writeHead(201,{'content-type':'application/json'});res.end('{"order_id":"ORD-9"}');});return;}
    if(req.url.startsWith('/api/status')){res.writeHead(200,{'content-type':'application/json'});res.end('{"order_id":"ORD-9","status":"waiting"}');return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'order-root');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const apps=await ok(['apps','--title','订单归属'],env);
    const match=apps.apps.find(a=>a.provider==='browser.cdp'&&a.metadata.url===f.url);
    assert.ok(match,JSON.stringify(apps));
    const id=match.resource_id;
    await ok(['find',id,'--role','button','--name','提交订单'],env);
    await ok(['do','click',id,'--role','button','--name','提交订单','--fx','0.5','--fy','0.5'],env);
    await until('three polls',()=>requests.filter(r=>r.url.startsWith('/api/status')).length>=3);
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const status=network.find(r=>r.request?.url?.includes('/api/status'));
    assert.ok(status,'status polling must be recorded');
    assert.equal(status.polling?.related,'inferred',JSON.stringify(status.polling));
    const rootRef=status.polling?.root_request_ref;
    assert.ok(rootRef,JSON.stringify(status.polling));
    const root=network.find(r=>r.id===rootRef);
    assert.ok(root,'root must be a recorded request');
    assert.ok(root.request.url.endsWith('/api/order'),`root must be the order POST, got ${root.request.url}`);
    assert.ok(status.polling?.reasons?.includes('shared_business_key'),JSON.stringify(status.polling));
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a long press keeps each repeated request on its own evidence', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  const page=`<!doctype html><meta charset="UTF-8"><title>长按归属</title>
<button id="hold" type="button">按住</button>
<p id="status">idle</p>
<script>
  const hold=document.getElementById('hold');
  const ping=()=>fetch('/api/press',{method:'POST'}).then(r=>r.json()).then(b=>{document.getElementById('status').textContent='pressed '+b.n;});
  hold.addEventListener('pointerdown',()=>{ping();setTimeout(ping,3000);});
</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url});
    if(req.url==='/api/press'&&req.method==='POST'){req.resume();req.on('end',()=>{res.writeHead(200,{'content-type':'application/json'});res.end('{"n":1}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    const out=join(env.AAD_RECORDINGS_DIR,'long-press');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('hold');const r=b.getBoundingClientRect();return {x:r.left+r.width/2,y:r.top+r.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await delay(3500);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('both requests',()=>requests.filter(r=>r.url==='/api/press').length>=2);
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const presses=network.filter(r=>r.request?.url?.endsWith('/api/press'));
    assert.equal(presses.length,2,JSON.stringify(presses));
    const assigned=presses.filter(r=>r.attribution?.state==='assigned');
    const unassigned=presses.filter(r=>r.attribution?.state==='unassigned');
    assert.equal(assigned.length,1,JSON.stringify(presses));
    assert.equal(unassigned.length,1,JSON.stringify(presses));
    assert.ok(unassigned[0].attribution?.reasons?.includes('no_action_in_window'),JSON.stringify(unassigned));
    assert.notEqual(assigned[0].attribution?.evidence_refs?.[0],unassigned[0].attribution?.evidence_refs?.[0]);
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('more than 128 earlier stacks do not starve a later click attribution', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  const page=`<!doctype html><meta charset="UTF-8"><title>栈额度</title>
<button id="submit" type="button">提交订单</button><p id="status">idle</p>
<script>
  document.getElementById('submit').addEventListener('click',()=>{
    fetch('/api/order',{method:'POST',headers:{'content-type':'application/json'},body:'{"sku":"SKU-B"}'})
      .then(r=>r.json()).then(b=>{document.getElementById('status').textContent='已提交 '+b.order_id;});
  });
</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url});
    if(req.url.startsWith('/api/bg')){req.resume();res.writeHead(204,{'cache-control':'no-store'});res.end();return;}
    if(req.url==='/api/order'&&req.method==='POST'){req.resume();req.on('end',()=>{res.writeHead(201,{'content-type':'application/json'});res.end('{"order_id":"ORD-B"}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'stack-budget');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    // Fire a burst of background requests with a script initiator, well past
    // the old cumulative cap, before the business click.
    await f.cdp.eval("(()=>{for(let i=0;i<160;i++)fetch('/api/bg?i='+i);return true;})()");
    await until('background burst',()=>requests.filter(r=>r.url.startsWith('/api/bg')).length>=160,40000);
    await delay(300);
    const apps=await ok(['apps','--title','栈额度'],env);
    const match=apps.apps.find(a=>a.provider==='browser.cdp'&&a.metadata.url===f.url);
    assert.ok(match,JSON.stringify(apps));
    const id=match.resource_id;
    await ok(['find',id,'--role','button','--name','提交订单'],env);
    await ok(['do','click',id,'--role','button','--name','提交订单','--fx','0.5','--fy','0.5'],env);
    await until('order response',()=>requests.some(r=>r.url==='/api/order'&&r.method==='POST'));
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8'));
    assert.ok(manifest.request_attribution.counts.stacks>=128,`only ${manifest.request_attribution.counts.stacks} stacks were parsed`);
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const order=network.find(r=>r.request?.url?.endsWith('/api/order'));
    assert.ok(order,'the order POST must be recorded');
    assert.equal(order.attribution?.state,'assigned',JSON.stringify(order.attribution));
    assert.ok(order.attribution?.step_id!=null,JSON.stringify(order.attribution));
    assert.ok(order.attribution?.reasons?.includes('script_stack'),JSON.stringify(order.attribution));
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a request stays attributed to its action after the document navigates', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  const requests=[];
  const page=`<!doctype html><meta charset="UTF-8"><title>归属试验</title>
<button id="send" type="button">发送订单</button>
<button id="next" type="button">继续</button>
<p id="status">未提交</p>
<script>
  document.getElementById('send').addEventListener('click',()=>{
    fetch('/api/order',{method:'POST',headers:{'content-type':'application/json'},body:'{"sku":"A1"}'})
      .then(r=>r.json()).then(b=>{document.getElementById('status').textContent='已提交 '+b.order_id;});
  });
  document.getElementById('next').addEventListener('click',()=>{location.href='/next';});
</script>`;
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url});
    if(req.url==='/api/order'&&req.method==='POST'){req.resume();req.on('end',()=>{res.writeHead(201,{'content-type':'application/json'});res.end('{"order_id":"A1"}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(req.url==='/next'?'<title>Done</title><h1>next</h1>':page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'navigation');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const apps=await ok(['apps','--title','归属试验'],env);
    const match=apps.apps.find(a=>a.provider==='browser.cdp'&&a.metadata.url===f.url);
    assert.ok(match,JSON.stringify(apps));
    const id=match.resource_id;
    await ok(['find',id,'--role','button','--name','发送订单'],env);
    await ok(['do','click',id,'--role','button','--name','发送订单','--fx','0.5','--fy','0.5'],env);
    await until('order response',()=>f.cdp.eval("document.getElementById('status').textContent.startsWith('已提交')"));
    await delay(300);
    await ok(['find',id,'--role','button','--name','继续'],env);
    await ok(['do','click',id,'--role','button','--name','继续','--fx','0.5','--fy','0.5'],env);
    await until('navigated',()=>f.cdp.eval("location.pathname === '/next'"));
    await delay(800);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8'));
    assert.equal(manifest.status,'complete');
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const order=network.find(r=>r.request?.url?.endsWith('/api/order'));
    assert.ok(order,'the POST must be recorded');
    assert.equal(order.attribution?.state,'assigned',JSON.stringify(order.attribution));
    assert.ok(order.attribution?.step_id!=null,JSON.stringify(order.attribution));
    assert.ok(!order.attribution?.reasons?.includes('clock_missing'),'navigation must not erase the request clock');
    const walkthrough=await readFile(join(out,'walkthrough.md'),'utf8');
    assert.ok(walkthrough.includes('/api/order'),'the walkthrough lists the attributed request');
    assert.equal(requests.filter(r=>r.url==='/api/order').length,1);
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('an async initiator chain is captured from a real page', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // The fetch is raised from a promise continuation, so the initiator carries
  // an async parent chain that the recorder must keep on the request's stack.
  const page=`<!doctype html><meta charset="UTF-8"><title>异步父栈</title>
<button id="go" type="button">异步请求</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',()=>{
    Promise.resolve().then(()=>Promise.resolve().then(()=>fetch('/api/async',{method:'POST'}).then(()=>{document.getElementById('status').textContent='done';})));
  });
</script>`;
  let done=false;
  const server=(req,res)=>{
    if(req.url==='/api/async'){req.resume();req.on('end',()=>{done=true;res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'async-stack');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('async request',()=>done);
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const stacks=await jsonl(join(out,'evidence','initiator.jsonl'));
    const asyncStack=stacks.find(s=>s.async===true&&s.source==='async');
    assert.ok(asyncStack,'the promise continuation must be recorded as an async initiator');
    assert.ok(asyncStack.segments>=2,JSON.stringify(asyncStack));
    assert.equal(asyncStack.status,'complete',JSON.stringify(asyncStack));
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const request=network.find(r=>r.request?.url?.endsWith('/api/async'));
    assert.ok(request,'the async request must be recorded');
    assert.ok(request.stack_ref,'the request must point at its stack evidence');
    // A parent lookup is only written when Chromium externalises a parent
    // stack. The local Chromium inlines the promise chain, so zero rows must
    // correspond to an inline chain, not a missing `parentId` lookup; a target
    // Chromium that emits `parentId` is still pending.
    const queries=await jsonl(join(out,'evidence','stack-queries.jsonl')).catch(()=>[]);
    if(queries.length===0){
      assert.equal((asyncStack.resolved_parents??[]).length,0,'an inline chain has no resolved parent ids');
    }
    for(const query of queries){
      assert.ok(query.stack_trace_id?.id,JSON.stringify(query));
      if(query.status==='ok'){
        assert.ok(Array.isArray(query.response?.stackTrace?.callFrames),JSON.stringify(query));
      }else if(query.status==='error'){
        assert.ok(query.error,JSON.stringify(query));
      }else{
        assert.equal(query.status,'unknown_debugger',JSON.stringify(query));
      }
    }
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});
test('every intent and request names the clock sample and version behind it', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  const page=`<!doctype html><meta charset="UTF-8"><title>时钟证据</title>
<button id="go" type="button">下单</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',()=>{
    fetch('/api/clock',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='done';});
  });
</script>`;
  let done=false;
  const server=(req,res)=>{
    if(req.url==='/api/clock'){req.resume();req.on('end',()=>{done=true;res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'clock-evidence');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('clock request',()=>done);
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const samples=await jsonl(join(out,'evidence','clocks.jsonl'));
    assert.ok(samples.length>0,'the recorder must persist clock samples');
    const refs=new Set(samples.map(s=>s.ref));
    for(const sample of samples){
      assert.ok(sample.ref,JSON.stringify(sample));
      assert.equal(typeof sample.version,'number',JSON.stringify(sample));
    }
    // Every intent's arrival row names the calibration it was located on; the
    // later phase/link rows only reference the same intent by id.
    const intents=(await jsonl(join(out,'evidence','intent.jsonl'))).filter(r=>r.phase==='begin');
    assert.ok(intents.length>0,'the click must persist an intent begin row');
    for(const intent of intents){
      assert.equal(typeof intent.clock_version,'number',JSON.stringify(intent));
      assert.ok(intent.clock_status,JSON.stringify(intent));
      assert.ok(intent.clock_source,JSON.stringify(intent));
      if(intent.clock_sample_ref) assert.ok(refs.has(intent.clock_sample_ref),`intent sample ${intent.clock_sample_ref} must exist`);
      if(intent.clock_status==='mapped'){
        assert.ok(intent.clock_sample_ref,`mapped intent ${intent.id} must name its sample`);
        assert.equal(typeof intent.mapped_lo_ms,'number',JSON.stringify(intent));
        assert.equal(typeof intent.mapped_hi_ms,'number',JSON.stringify(intent));
      }
    }
    // Every request start row keeps its own clock identity and version.
    const starts=(await jsonl(join(out,'evidence','network-requests.jsonl'))).filter(r=>r.phase==='start');
    assert.ok(starts.length>0,'the request must persist a start phase');
    for(const start of starts){
      assert.equal(typeof start.clock_version,'number',JSON.stringify(start));
      assert.ok(start.clock_status,JSON.stringify(start));
      assert.ok(start.clock_source,JSON.stringify(start));
      if(start.clock_sample_ref) assert.ok(refs.has(start.clock_sample_ref),`request sample ${start.clock_sample_ref} must exist`);
    }
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const request=network.find(r=>r.request?.url?.endsWith('/api/clock'));
    assert.ok(request,'the POST must be recorded');
    assert.equal(request.attribution?.state,'assigned',JSON.stringify(request.attribution));
    const requestClock=request.attribution?.request_clock;
    assert.equal(requestClock?.status,'mapped',JSON.stringify(requestClock));
    assert.ok(requestClock?.sample_ref,JSON.stringify(requestClock));
    assert.equal(typeof requestClock?.version,'number',JSON.stringify(requestClock));
    assert.ok(requestClock?.interval,JSON.stringify(requestClock));
    const candidate=request.attribution?.candidates?.[0];
    assert.ok(candidate,'the assigned request keeps its candidate');
    assert.equal(candidate.clock?.status,'mapped',JSON.stringify(candidate));
    assert.ok(candidate.clock?.sample_ref,JSON.stringify(candidate));
    assert.ok(candidate.clock?.interval,JSON.stringify(candidate));
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a request whose document has no clock sample stays unmapped with its own clock evidence', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // Normal control: the same click→POST with a healthy clock must be assigned.
  await recordClockContrast(root,env,'missing');
  const page=`<!doctype html><meta charset="UTF-8"><title>时钟缺失</title>
<button id="go" type="button">下单</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',()=>{
    fetch('/api/unmapped',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='done';});
  });
</script>`;
  let served=false;
  const server=(req,res)=>{
    if(req.url==='/api/unmapped'){req.resume();req.on('end',()=>{served=true;res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'clock-missing');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const clockRows=async()=>{
      const rows=await jsonl(join(out,'evidence','clocks.jsonl')).catch(()=>[]);
      return rows.length;
    };
    // Start just after a periodic sample, then navigate: the recorder drops the
    // session's samples on the context clear, so the next sample is up to ten
    // seconds away. Acting now leaves the request's own clock unmapped.
    const before=await clockRows();
    await until('a clock sample',async()=>await clockRows()>before,20000);
    await f.cdp.call('Page.reload',{});
    await until('reloaded',()=>f.cdp.eval("document.readyState==='complete'"));
    await delay(1500);
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('request served',()=>served,10000);
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);

    const group=(await evidence(out,'network.jsonl')).find(r=>r.request?.url?.endsWith('/api/unmapped'));
    assert.ok(group,'the POST must be recorded');
    // Select the highest final revision and require it to match the network
    // projection that walkthrough/export read.
    const decision=await finalDecision(out,group.id);
    assert.equal(decision.state,'unassigned',JSON.stringify(decision));
    assert.equal(decision.confidence,'none',JSON.stringify(decision));
    assert.equal(decision.step_id,null,JSON.stringify(decision));
    assert.ok(decision.reasons.includes('clock_missing'),JSON.stringify(decision));
    const start=await startRow(out,group.id);
    // The request start row keeps the source identity, status, version and
    // sample ref even though the interval could not be built.
    assert.equal(start.clock_status,'missing',JSON.stringify(start));
    assert.equal(start.clock_source,'cdp',JSON.stringify(start));
    assert.match(start.clock_source_identity,/^cdp:/,JSON.stringify(start));
    assert.equal(typeof start.clock_version,'number',JSON.stringify(start));
    assert.ok(start.clock_sample_ref,JSON.stringify(start));
    // The failure decision carries the same evidence, field for field, and its
    // sample ref resolves to a persisted sample.
    await assertRequestClock(out,decision.request_clock,start);
    assert.equal(decision.request_clock.status,'missing',JSON.stringify(decision.request_clock));
    assert.equal(decision.request_clock.interval,null,JSON.stringify(decision.request_clock));
    // The request's own clock is the unmapped one. The click intent stays a
    // candidate with whatever mapping its page clock had, and the candidate's
    // evidence still matches the intent row it came from.
    const intent=(await evidence(out,'intent.jsonl')).find(r=>r.phase==='begin'&&r.kind==='pointer');
    assert.ok(intent,'the click must persist a pointer intent begin row');
    const candidate=decision.candidates?.find(c=>c.intent_ref===intent.ref);
    assert.ok(candidate,'the click intent must remain a candidate');
    await assertIntentClock(out,candidate.clock,intent);
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a clock sample that cannot be written leaves the request unmapped and reports the gap', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // Normal control: the same click→POST with a writable clock must be assigned.
  await recordClockContrast(root,env,'unwritable');
  const page=`<!doctype html><meta charset="UTF-8"><title>时钟写失败</title>
<button id="go" type="button">下单</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',()=>{
    fetch('/api/unwritable',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='done';});
  });
</script>`;
  let served=false;
  const server=(req,res)=>{
    if(req.url==='/api/unwritable'){req.resume();req.on('end',()=>{served=true;res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'clock-unwritable');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const clockRows=async()=>{
      const rows=await jsonl(join(out,'evidence','clocks.jsonl')).catch(()=>[]);
      return rows.length;
    };
    const before=await clockRows();
    await until('a clock sample',async()=>await clockRows()>before,20000);
    // Drop the session's samples, then make the journal unwritable so the next
    // periodic sample cannot be stored or cited by a later mapping.
    await f.cdp.call('Page.reload',{});
    await until('reloaded',()=>f.cdp.eval("document.readyState==='complete'"));
    await chmod(join(out,'evidence','clocks.jsonl'),0o444);
    const health=async()=>{
      const rows=await jsonl(join(out,'evidence','health.jsonl')).catch(()=>[]);
      return rows.some(row=>row.kind==='clock_sample_write_failed');
    };
    await until('clock write failure',health,20000);
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('request served',()=>served,10000);
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);

    const gaps=await evidence(out,'health.jsonl');
    assert.ok(gaps.some(row=>row.kind==='clock_sample_write_failed'),'the failed sample must be reported');
    const group=(await evidence(out,'network.jsonl')).find(r=>r.request?.url?.endsWith('/api/unwritable'));
    assert.ok(group,'the POST must be recorded');
    const decision=await finalDecision(out,group.id);
    assert.equal(decision.state,'unassigned',JSON.stringify(decision));
    assert.equal(decision.confidence,'none',JSON.stringify(decision));
    assert.equal(decision.step_id,null,JSON.stringify(decision));
    assert.ok(decision.reasons.includes('clock_missing'),JSON.stringify(decision));
    const start=await startRow(out,group.id);
    await assertRequestClock(out,decision.request_clock,start);
    assert.equal(decision.request_clock.status,'missing',JSON.stringify(decision.request_clock));
    assert.equal(decision.request_clock.interval,null,JSON.stringify(decision.request_clock));
    // A sample that could not be written is never cited: every sample ref in
    // the request, intent and decision resolves to a persisted row.
    const persisted=new Set((await evidence(out,'clocks.jsonl')).map(r=>r.ref));
    const intent=(await evidence(out,'intent.jsonl')).find(r=>r.phase==='begin'&&r.kind==='pointer');
    assert.ok(intent,'the click must persist a pointer intent begin row');
    for(const row of [start,intent,decision.request_clock]){
      for(const ref of [row.clock_sample_ref,row.sample_ref]){
        if(ref) assert.ok(persisted.has(ref),`${ref} was cited but never persisted`);
      }
    }
    // The failed request is never assigned or medium confidence; the click
    // intent stays a candidate with its own evidence.
    assert.equal(decision.step_id,null,JSON.stringify(decision));
    const candidate=decision.candidates?.find(c=>c.intent_ref===intent.ref);
    assert.ok(candidate,'the click intent must remain a candidate');
    await assertIntentClock(out,candidate.clock,intent);
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a conflicting page clock keeps the request unassigned with the conflict reason', {skip:!process.env.AAD_TEST_CLOCK_HOOKS}, async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // Normal control: the same click→POST with agreeing clocks must be assigned.
  await recordClockContrast(root,env,'conflict');
  // Test-only hook: every page-clock refresh also persists a second sample
  // whose offset cannot intersect the real one, so a mapping must report a
  // conflict instead of silently choosing one read.
  env.AAD_TEST_CLOCK_CONFLICT='1';
  const page=`<!doctype html><meta charset="UTF-8"><title>时钟冲突</title>
<button id="go" type="button">下单</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',()=>{
    fetch('/api/conflict',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='done';});
  });
</script>`;
  let served=false;
  const server=(req,res)=>{
    if(req.url==='/api/conflict'){req.resume();req.on('end',()=>{served=true;res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'clock-conflict');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    // The conflict only exists after a periodic refresh, so wait until the
    // page's document has two performance samples that cannot agree.
    const conflicted=async()=>{
      const rows=(await jsonl(join(out,'evidence','clocks.jsonl')).catch(()=>[])).filter(r=>r.source==='performance');
      const byDocument=new Map();
      for(const row of rows){
        const values=byDocument.get(row.document_id)??[];
        values.push(row.source_ms);byDocument.set(row.document_id,values);
      }
      for(const values of byDocument.values()) if(Math.max(...values)-Math.min(...values)>50000) return true;
      return false;
    };
    await until('conflicting clock sample',conflicted,25000);
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('request served',()=>served,10000);
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);

    const intents=(await evidence(out,'intent.jsonl')).filter(r=>r.phase==='begin'&&r.kind==='pointer');
    assert.ok(intents.length>0,'the click must persist a pointer intent begin row');
    const intent=intents[0];
    assert.equal(intent.clock_status,'conflict',JSON.stringify(intent));
    assert.equal(intent.clock_source,'performance',JSON.stringify(intent));
    assert.match(intent.clock_source_identity,/^perf:/,JSON.stringify(intent));
    assert.equal(typeof intent.clock_version,'number',JSON.stringify(intent));
    assert.ok(intent.clock_sample_ref,JSON.stringify(intent));
    assert.equal(typeof intent.clock_source_ms,'number',JSON.stringify(intent));
    assert.equal(intent.mapped_lo_ms,undefined,'a conflict must not carry a trusted interval');

    const group=(await evidence(out,'network.jsonl')).find(r=>r.request?.url?.endsWith('/api/conflict'));
    assert.ok(group,'the POST must be recorded');
    const decision=await finalDecision(out,group.id);
    assert.equal(decision.state,'unassigned',JSON.stringify(decision));
    assert.equal(decision.step_id,null,JSON.stringify(decision));
    assert.equal(decision.confidence,'low',JSON.stringify(decision));
    assert.ok(decision.reasons.includes('clock_conflict'),JSON.stringify(decision));
    // The request's own CDP clock stayed valid; only the action's page clock
    // conflicted, so the failure is on the candidate, not the request.
    const start=await startRow(out,group.id);
    await assertRequestClock(out,decision.request_clock,start);
    assert.equal(decision.request_clock.status,'mapped',JSON.stringify(decision.request_clock));
    assert.equal(decision.request_clock.source,'cdp',JSON.stringify(decision.request_clock));
    const candidate=decision.candidates?.find(c=>c.intent_ref===intent.ref);
    assert.ok(candidate,'the conflicted intent must remain a candidate');
    assert.equal(candidate.clock.status,'conflict',JSON.stringify(candidate));
    assert.equal(candidate.clock.interval,null,JSON.stringify(candidate));
    await assertIntentClock(out,candidate.clock,intent);
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a page clock that went stale before the click keeps the request unassigned', {skip:!process.env.AAD_TEST_CLOCK_HOOKS}, async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // Normal control: the same click→POST with a fresh clock must be assigned.
  await recordClockContrast(root,env,'stale');
  // Test-only hook: withhold page-clock refreshes so the initial sample ages
  // past the freshness window and a mapping must report `stale`.
  env.AAD_TEST_CLOCK_STALE='1';
  const page=`<!doctype html><meta charset="UTF-8"><title>时钟过期</title>
<button id="go" type="button">下单</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',()=>{
    fetch('/api/stale',{method:'POST'}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='done';});
  });
</script>`;
  let served=false;
  const server=(req,res)=>{
    if(req.url==='/api/stale'){req.resume();req.on('end',()=>{served=true;res.writeHead(201,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'clock-stale');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    // The recorder sampled the page clock once at install. Stop refreshing it
    // and let that sample age past the freshness window before clicking.
    await delay(32000);
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('request served',()=>served,10000);
    await delay(500);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);

    const intents=(await evidence(out,'intent.jsonl')).filter(r=>r.phase==='begin'&&r.kind==='pointer');
    assert.ok(intents.length>0,'the click must persist a pointer intent begin row');
    const intent=intents[0];
    assert.equal(intent.clock_status,'stale',JSON.stringify(intent));
    assert.equal(intent.clock_source,'performance',JSON.stringify(intent));
    assert.match(intent.clock_source_identity,/^perf:/,JSON.stringify(intent));
    assert.equal(typeof intent.clock_version,'number',JSON.stringify(intent));
    assert.ok(intent.clock_sample_ref,JSON.stringify(intent));
    assert.equal(typeof intent.clock_source_ms,'number',JSON.stringify(intent));
    assert.equal(intent.mapped_lo_ms,undefined,'a stale sample must not be extrapolated into an interval');

    const group=(await evidence(out,'network.jsonl')).find(r=>r.request?.url?.endsWith('/api/stale'));
    assert.ok(group,'the POST must be recorded');
    const decision=await finalDecision(out,group.id);
    assert.equal(decision.state,'unassigned',JSON.stringify(decision));
    assert.equal(decision.step_id,null,JSON.stringify(decision));
    assert.equal(decision.confidence,'low',JSON.stringify(decision));
    assert.ok(decision.reasons.includes('clock_stale'),JSON.stringify(decision));
    const start=await startRow(out,group.id);
    await assertRequestClock(out,decision.request_clock,start);
    assert.equal(decision.request_clock.status,'mapped',JSON.stringify(decision.request_clock));
    assert.equal(decision.request_clock.source,'cdp',JSON.stringify(decision.request_clock));
    const candidate=decision.candidates?.find(c=>c.intent_ref===intent.ref);
    assert.ok(candidate,'the stale intent must remain a candidate');
    assert.equal(candidate.clock.status,'stale',JSON.stringify(candidate));
    assert.equal(candidate.clock.interval,null,JSON.stringify(candidate));
    await assertIntentClock(out,candidate.clock,intent);
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('more than 128 identical requests keep their total and each final revision', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  const total=140;
  // One click fires many identical requests. The display group folds them and
  // its member list is bounded, so the stop-time revision must enumerate every
  // request from the persisted log instead of only the visible members.
  const page=`<!doctype html><meta charset="UTF-8"><title>重复请求</title>
<button id="go" type="button">批量轮询</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',()=>{
    const calls=[];
    for(let i=0;i<${total};i++) calls.push(fetch('/api/poll',{method:'POST'}).then(r=>r.json()));
    Promise.all(calls).then(()=>{document.getElementById('status').textContent='done';});
  });
</script>`;
  let done=false;
  const server=(req,res)=>{
    if(req.url==='/api/poll'){req.resume();req.on('end',()=>{res.writeHead(200,{'content-type':'application/json'});res.end('{"state":"waiting"}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'many-identical');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('all requests',()=>f.cdp.eval("document.getElementById('status').textContent==='done'"),30000);
    await delay(800);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const starts=(await jsonl(join(out,'evidence','network-requests.jsonl'))).filter(r=>r.phase==='start');
    const index=await jsonl(join(out,'evidence','request-index.jsonl'));
    assert.equal(starts.length,total,`the persisted log keeps every request start`);
    assert.equal(index.length,total,`every request keeps its group relation`);
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const polls=network.filter(r=>r.request?.url?.endsWith('/api/poll'));
    assert.equal(polls.length,1,'identical requests fold into one display group');
    assert.equal(polls[0].count,total,'the folded count keeps the true total');
    assert.equal(polls[0].member_count,total);
    assert.ok(polls[0].members.length<=128,'the display member list stays bounded');
    assert.equal(polls[0].members_truncated,true);
    // Every request gets exactly one final revision even beyond the visible list.
    const finals=(await jsonl(join(out,'evidence','attribution.jsonl'))).filter(r=>r.revision===2);
    const refs=new Set(finals.map(r=>r.request_ref));
    assert.equal(finals.length,total,`every request is re-decided once`);
    assert.equal(refs.size,total,`each final row names a distinct request`);
    for(const row of finals){
      assert.ok(row.request_ref,JSON.stringify(row));
      assert.equal(row.final,true,JSON.stringify(row));
    }
    // The read boundary must accept the recorder's own complete evidence.
    const summary=await ok(['browser','record','summary','--out',out],env);
    assert.equal(summary.needs_review,false,JSON.stringify(summary));
    assert.ok(!summary.evidence_integrity,JSON.stringify(summary));
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('more than 256 groups flush and each head keeps its own stack', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // 260 distinct endpoints force the 256-group flush while the recording is
  // still running. Every request must still get a final decision from the
  // flushed evidence, and each group head must cite its own stack.
  const total=260;
  const page=`<!doctype html><meta charset="UTF-8"><title>刷盘分组</title>
<button id="go" type="button">多端点</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',()=>{
    const calls=[];
    for(let i=0;i<${total};i++) calls.push(fetch('/api/item/'+i,{method:'POST'}).then(r=>r.json()));
    Promise.all(calls).then(()=>{document.getElementById('status').textContent='done';});
  });
</script>`;
  const server=(req,res)=>{
    if(req.url.startsWith('/api/item/')){req.resume();req.on('end',()=>{res.writeHead(200,{'content-type':'application/json'});res.end(JSON.stringify({i:req.url}));});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'flush-groups');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','120'],env,120_000);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('all requests',()=>f.cdp.eval("document.getElementById('status').textContent==='done'"),60000);
    await delay(800);
    await ok(['browser','record','stop','--out',out],env,120_000);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const starts=(await jsonl(join(out,'evidence','network-requests.jsonl'))).filter(r=>r.phase==='start');
    assert.equal(starts.length,total,`the persisted log keeps every request start`);
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    assert.equal(network.length,total,`each distinct endpoint is its own group`);
    let memberTotal=0;
    for(const group of network){
      memberTotal+=group.member_count??group.count??1;
      const ref=group.id;
      assert.ok(ref.startsWith('req-'),JSON.stringify(group));
      assert.equal(group.attribution?.request_ref,ref,JSON.stringify(group));
      if(group.stack_ref){
        assert.equal(group.stack_ref,'stack-'+ref.slice(4),`group ${ref} borrowed a stack`);
        assert.ok((group.attribution?.evidence_refs||[]).includes(group.stack_ref),
          `group ${ref} stack ${group.stack_ref} missing from its own evidence ${JSON.stringify(group.attribution?.evidence_refs)}`);
      }
    }
    assert.equal(memberTotal,total,`the groups account for every request`);
    const summary=await ok(['browser','record','summary','--out',out],env);
    assert.equal(summary.needs_review,false,JSON.stringify(summary));
    assert.ok(!summary.evidence_integrity,JSON.stringify(summary));
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});


test('more than 8192 completed requests evict inputs but every group head keeps its own stack', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // One endpoint per request forces a group flush every 256 requests, and the
  // 8200 completed requests exceed the 8192 resident input cache. The paced
  // chunks keep the recorder's pending set under its 1024 limit so every
  // request start is persisted; without pacing the burst is rejected.
  const total=8200;
  const page=`<!doctype html><meta charset="UTF-8"><title>超过缓存</title>
<button id="go" type="button">多请求</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',async()=>{
    const total=${total}; const chunk=10;
    const wait=ms=>new Promise(r=>setTimeout(r,ms));
    for(let i=0;i<total;i+=chunk){
      const calls=[];
      for(let j=i;j<Math.min(i+chunk,total);j++) calls.push(fetch('/api/item/'+j,{method:'POST'}).then(r=>r.json()));
      await Promise.all(calls);
      await wait(30);
    }
    document.getElementById('status').textContent='done';
  });
</script>`;
  const server=(req,res)=>{
    if(req.url.startsWith('/api/item/')){req.resume();req.on('end',()=>{res.writeHead(200,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'evict-inputs');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','180'],env,180_000);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('all requests served',()=>f.cdp.eval("document.getElementById('status').textContent==='done'"),150000);
    await delay(1500);
    await ok(['browser','record','stop','--out',out],env,180_000);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);
    const starts=(await jsonl(join(out,'evidence','network-requests.jsonl'))).filter(r=>r.phase==='start');
    assert.equal(starts.length,total,`the persisted log keeps every request start`);
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    assert.equal(network.length,total,`each distinct endpoint is its own group`);
    let evicted=0, memberTotal=0;
    for(const group of network){
      memberTotal+=group.member_count??group.count??1;
      const ref=group.id;
      assert.ok(ref.startsWith('req-'),JSON.stringify(group));
      assert.equal(group.attribution?.request_ref,ref,JSON.stringify(group));
      if((group.attribution?.reasons||[]).includes('revision_evicted')) evicted++;
      if(group.stack_ref){
        assert.equal(group.stack_ref,'stack-'+ref.slice(4),`group ${ref} borrowed a stack`);
        assert.ok((group.attribution?.evidence_refs||[]).includes(group.stack_ref),
          `group ${ref} stack ${group.stack_ref} missing from its own evidence ${JSON.stringify(group.attribution?.evidence_refs)}`);
      }
    }
    assert.equal(memberTotal,total,`the groups account for every request`);
    assert.ok(evicted>0,`the run must exceed the 8192 resident input cache`);
    // Eviction is a degraded but honest state: the evidence is marked
    // incomplete for review, and it must not report a concrete inconsistency.
    const summary=await ok(['browser','record','summary','--out',out],env,180_000);
    assert.equal(summary.needs_review,true,JSON.stringify(summary));
    assert.equal(summary.evidence_integrity?.complete,false,JSON.stringify(summary.evidence_integrity));
    assert.deepEqual(summary.evidence_integrity?.problems,[],JSON.stringify(summary.evidence_integrity));
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a folded endpoint past the input cache rebuilds its head from its own evidence', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // One endpoint for every request folds them into a display group, and the
  // 8200 completions exceed the 8192 resident input cache. The last requests
  // lose their input, so the group that folds them is rebuilt from their own
  // start rows and completion decisions, never the original head's template.
  const total=8200;
  const page=`<!doctype html><meta charset="UTF-8"><title>折叠缓存</title>
<button id="go" type="button">重复轮询</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',async()=>{
    const total=${total}; const chunk=10;
    const wait=ms=>new Promise(r=>setTimeout(r,ms));
    for(let i=0;i<total;i+=chunk){
      const calls=[];
      for(let j=i;j<Math.min(i+chunk,total);j++) calls.push(fetch('/api/same',{method:'POST'}).then(r=>r.json()));
      await Promise.all(calls);
      await wait(20);
    }
    document.getElementById('status').textContent='done';
  });
</script>`;
  const server=(req,res)=>{
    if(req.url==='/api/same'){req.resume();req.on('end',()=>{res.writeHead(200,{'content-type':'application/json'});res.end('{"state":"waiting"}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  try {
    env.AAD_CDP_PORT=String(f.port);
    const out=join(env.AAD_RECORDINGS_DIR,'folded-evict');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','180'],env,180_000);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('all requests served',()=>f.cdp.eval("document.getElementById('status').textContent==='done'"),150000);
    await delay(1500);
    await ok(['browser','record','stop','--out',out],env,180_000);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);

    const starts=(await jsonl(join(out,'evidence','network-requests.jsonl'))).filter(r=>r.phase==='start');
    assert.equal(starts.length,total,`the persisted log keeps every request start`);
    const ownStack=new Map(starts.map(row=>[row.ref,row.stack_ref]));
    for(const [ref,stack] of ownStack){
      assert.equal(stack,'stack-'+ref.slice(4),`start ${ref} did not keep its own stack`);
    }
    // Every request keeps an attribution row that names it and cites its own
    // stack, whether it was re-decided or evicted.
    const latest=new Map();
    for(const row of await jsonl(join(out,'evidence','attribution.jsonl'))){
      const ref=row.request_ref;
      if(!ref) continue;
      const revision=row.revision??1;
      if(!latest.has(ref)||revision>=(latest.get(ref).revision??1)) latest.set(ref,row);
    }
    for(const [ref,stack] of ownStack){
      const row=latest.get(ref);
      assert.ok(row,`no attribution row for ${ref}`);
      assert.equal(row.request_ref,ref,JSON.stringify(row));
      assert.ok((row.evidence_refs||[]).includes(stack),
        `${ref} attribution cites ${JSON.stringify(row.evidence_refs)} instead of ${stack}`);
    }
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    let memberTotal=0,evictedGroups=0;
    for(const group of network){
      memberTotal+=group.member_count??group.count??1;
      const head=group.id;
      assert.ok(head.startsWith('req-'),JSON.stringify(group));
      assert.equal(group.attribution?.request_ref,head,JSON.stringify(group));
      if(group.stack_ref){
        assert.equal(group.stack_ref,'stack-'+head.slice(4),`group ${head} borrowed a stack`);
        assert.ok((group.attribution?.evidence_refs||[]).includes(group.stack_ref),
          `group ${head} stack ${group.stack_ref} missing from its own evidence ${JSON.stringify(group.attribution?.evidence_refs)}`);
      }
      if((group.attribution?.reasons||[]).includes('revision_evicted')){
        evictedGroups++;
        // The evicted members become their own group head. It must keep its
        // own stack and drop the template's borrowed initiator.
        assert.equal(group.stack_ref,'stack-'+head.slice(4),`evicted head ${head} borrowed a stack`);
        assert.equal(group.initiator,null,`evicted head ${head} kept the template initiator`);
      }
    }
    assert.equal(memberTotal,total,`the groups account for every request`);
    assert.ok(evictedGroups>0,`the run must exceed the 8192 resident input cache`);
    const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8'));
    assert.ok(manifest.request_attribution.counts.evicted_attributions>0,JSON.stringify(manifest.request_attribution));
    const summary=await ok(['browser','record','summary','--out',out],env,180_000);
    assert.equal(summary.needs_review,true,JSON.stringify(summary));
    assert.equal(summary.evidence_integrity?.complete,false,JSON.stringify(summary.evidence_integrity));
    assert.deepEqual(summary.evidence_integrity?.problems,[],JSON.stringify(summary.evidence_integrity));
  } finally {
    if(recorder) await recorder;
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a flushed run then a folded endpoint rebuilds an evicted head from its own evidence', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // 260 distinct endpoints force the 256-group flush while recording, then 7940
  // requests to one endpoint fold into a display group. The 8200 completions
  // exceed the 8192 resident input cache, so the last folded members lose their
  // input and are rebuilt as their own group heads from their start rows.
  const distinct=260;
  const same=7940;
  const total=distinct+same;
  const page=`<!doctype html><meta charset="UTF-8"><title>刷盘后折叠</title>
<button id="go" type="button">混合</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',async()=>{
    const first=[];
    for(let i=0;i<${distinct};i++) first.push(fetch('/api/item/'+i,{method:'POST'}).then(r=>r.json()));
    await Promise.all(first);
    const wait=ms=>new Promise(r=>setTimeout(r,ms));
    for(let i=0;i<${same};i+=10){
      const calls=[];
      for(let j=i;j<Math.min(i+10,${same});j++) calls.push(fetch('/api/same',{method:'POST'}).then(r=>r.json()));
      await Promise.all(calls);
      await wait(20);
    }
    document.getElementById('status').textContent='done';
  });
</script>`;
  const server=(req,res)=>{
    if(req.url.startsWith('/api/item/')||req.url==='/api/same'){req.resume();req.on('end',()=>{res.writeHead(200,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  let out;
  try {
    env.AAD_CDP_PORT=String(f.port);
    out=join(env.AAD_RECORDINGS_DIR,'flush-fold-evict');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','180'],env,180_000);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    await until('all requests served',()=>f.cdp.eval("document.getElementById('status').textContent==='done'"),150000);
    await delay(1500);
    await ok(['browser','record','stop','--out',out],env,180_000);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);

    // Read the four persisted sources and select the highest revision per ref.
    const starts=(await jsonl(join(out,'evidence','network-requests.jsonl'))).filter(r=>r.phase==='start');
    assert.equal(starts.length,total,`the persisted log keeps every request start`);
    const startByRef=new Map(starts.map(row=>[row.ref,row]));
    const index=new Map();
    const recorded=new Map();
    for(const row of await jsonl(join(out,'evidence','request-index.jsonl'))){
      if(row.ref){index.set(row.ref,row.group_ref);recorded.set(row.ref,row.recorded_group_ref);}
    }
    assert.equal(index.size,total,`request-index must name every request`);
    assert.deepEqual(new Set(index.keys()),new Set(startByRef.keys()));
    const latest=new Map();
    for(const row of await jsonl(join(out,'evidence','attribution.jsonl'))){
      const ref=row.request_ref;
      if(!ref) continue;
      const revision=row.revision??1;
      if(!latest.has(ref)||revision>=(latest.get(ref).revision??1)) latest.set(ref,row);
    }
    assert.equal(latest.size,total,`every request must keep a decision revision`);
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const heads=new Set(network.map(g=>g.id));
    const totalCount=network.reduce((n,g)=>n+(g.count??g.member_count??1),0);
    assert.equal(totalCount,total,`the groups must account for every request`);
    // Every request resolves to a persisted group: itself if it is a head,
    // otherwise the group its index row names, and keeps a decision revision.
    for(const ref of startByRef.keys()){
      const head=heads.has(ref)?ref:index.get(ref);
      assert.ok(head&&heads.has(head),`${ref} has no persisted network group`);
      assert.ok(latest.has(ref),`${ref} has no highest decision revision`);
    }
    // At least one evicted member became its own head and was previously a
    // folded member of another group; its own identity must survive the split.
    const evicted=network.filter(g=>(g.attribution?.reasons||[]).includes('revision_evicted'));
    assert.ok(evicted.length>0,`the run must exceed the 8192 resident input cache`);
    let previouslyFolded=0;
    for(const group of evicted){
      const ref=group.id;
      const start=startByRef.get(ref);
      assert.ok(start,`evicted head ${ref} has no start row`);
      const recordedHead=recorded.get(ref);
      assert.ok(typeof recordedHead==='string'&&recordedHead.length>0,
        `evicted head ${ref} has no recorded group head`);
      if(recordedHead!==ref) previouslyFolded++;
      assert.equal(group.stack_ref,start.stack_ref,`evicted head ${ref} borrowed a stack`);
      assert.equal(group.request_id,start.request_id,`evicted head ${ref} borrowed a request id`);
      assert.equal(group.clock_source_identity,start.clock_source_identity,`evicted head ${ref} borrowed a clock identity`);
      assert.ok((group.attribution?.evidence_refs||[]).includes(start.stack_ref),
        `evicted head ${ref} evidence ${JSON.stringify(group.attribution?.evidence_refs)} misses its own stack ${start.stack_ref}`);
      assert.equal(group.initiator,null,`evicted head ${ref} kept the template initiator`);
    }
    assert.ok(previouslyFolded>0,`no evicted head came from a folded member`);
  } finally {
    if(recorder) await recorder;
    await keepRecordingForReview(out);
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a later-started request that finishes first keeps an index at the final head', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // Two identical requests start in order, but the first response is held until
  // the recorder has persisted the second completion. The second request is the
  // completion-time group head; the stop-time projection sorts by start time,
  // makes the first request the final head and folds the second into it. The
  // persisted index must follow the final projection, not the recording-time
  // head.
  const page=`<!doctype html><meta charset="UTF-8"><title>完成顺序与开始顺序相反</title>
<button id="go" type="button">重排</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',()=>{
    const first=fetch('/api/same',{method:'POST'}).then(r=>r.json());
    const second=fetch('/api/same',{method:'POST'}).then(r=>r.json());
    Promise.all([first,second]).then(()=>{document.getElementById('status').textContent='done';});
  });
</script>`;
  let sameCount=0,releaseHeld=null;
  const server=(req,res)=>{
    if(req.url==='/api/same'){
      req.resume();req.on('end',()=>{
        sameCount++;
        const reply=()=>{res.writeHead(200,{'content-type':'application/json'});res.end('{"ok":true}');};
        if(sameCount===1) releaseHeld=reply;
        else reply();
      });
      return;
    }
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  let out;
  try {
    env.AAD_CDP_PORT=String(f.port);
    out=join(env.AAD_RECORDINGS_DIR,'reordered-completion');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env,120000);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    // Only these two requests exist in this recording, in start order.
    let starts=[];
    await until('both request starts',async()=>{
      starts=(await evidence(out,'network-requests.jsonl')).filter(row=>row.phase==='start');
      return starts.length===2;
    },30000);
    const [first,second]=starts;
    assert.ok(releaseHeld,'the first response was not held');
    // Wait for the exact recorder-side condition: the later-started request has
    // a persisted completion row while the earlier one is still held.
    await until('the later-started request completes first',async()=>{
      const index=await evidence(out,'request-index.jsonl');
      return index.some(row=>row.ref===second.ref);
    },30000);
    const beforeRelease=await evidence(out,'request-index.jsonl');
    assert.ok(!beforeRelease.some(row=>row.ref===first.ref),'the first request completed before its response was released');
    releaseHeld();releaseHeld=null;
    await until('both completions',async()=>{
      const index=await evidence(out,'request-index.jsonl');
      return index.some(row=>row.ref===first.ref);
    },30000);
    await until('both served',()=>f.cdp.eval("document.getElementById('status').textContent==='done'"),30000);
    await ok(['browser','record','stop','--out',out],env,120000);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);

    const startByRef=new Map(starts.map(row=>[row.ref,row]));
    const indexRows=await jsonl(join(out,'evidence','request-index.jsonl'));
    const index=new Map(indexRows.map(row=>[row.ref,row]));
    assert.equal(index.size,2,'request-index must name every request');
    assert.equal(indexRows.length,2,'request-index must keep exactly one row per request');
    assert.equal(new Set(indexRows.map(row=>row.ref)).size,2,'request-index must not repeat a ref');
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const heads=new Set(network.map(group=>group.id));
    assert.equal(network.length,1,'the two identical requests fold into one final group');
    const group=network[0];
    assert.equal(group.id,first.ref,'the final head is the earlier-started request');
    assert.equal(group.member_count,2);
    assert.deepEqual(new Set(group.members),new Set([first.ref,second.ref]));
    for(const ref of startByRef.keys()){
      const row=index.get(ref);
      assert.ok(row,`${ref} has no request-index row`);
      assert.ok(heads.has(row.group_ref),`${ref} index points at ${row.group_ref}, which is not a persisted group head`);
      assert.equal(row.group_ref,group.id,`${ref} index must point at the final head`);
    }
    // The recording-time relation stays reviewable: the later-started request
    // was the head while recording, so the earlier one folded into it.
    assert.equal(index.get(second.ref).recorded_group_ref,second.ref);
    assert.equal(index.get(first.ref).recorded_group_ref,second.ref);
    // The stop-time head owns its own wire key and initiator, not the template's.
    assert.equal(group.wire_key,startByRef.get(first.ref).wire_key);
    const initiatorRows=await evidence(out,'initiator.jsonl');
    const ownInitiator=initiatorRows.find(row=>row.ref===startByRef.get(first.ref).stack_ref)?.initiator;
    assert.ok(ownInitiator,'the final head has no own initiator journal row');
    assert.deepEqual(group.initiator,ownInitiator);
    // Each request keeps its own highest final decision; the group head speaks
    // only for itself.
    const latest=new Map();
    for(const row of await jsonl(join(out,'evidence','attribution.jsonl'))){
      const ref=row.request_ref;
      if(!ref) continue;
      const revision=row.revision??1;
      if(!latest.has(ref)||revision>=(latest.get(ref).revision??1)) latest.set(ref,row);
    }
    for(const ref of startByRef.keys()){
      const decision=latest.get(ref);
      assert.ok(decision,`${ref} has no final decision`);
      assert.equal(decision.final,true,`${ref} highest revision is not final`);
      assert.equal(decision.request_ref,ref);
      assert.ok((decision.evidence_refs||[]).includes(startByRef.get(ref).stack_ref),
        `${ref} final decision ${JSON.stringify(decision.evidence_refs)} misses its own stack`);
    }
    assert.deepEqual(group.attribution,latest.get(first.ref));
  } finally {
    if(releaseHeld){try{releaseHeld();}catch{}}
    if(recorder) await recorder;
    await keepRecordingForReview(out);
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a stop-time head keeps the redacted initiator URL', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // Same completion-order reversal as the previous case, but the document URL
  // carries a sensitive query and redaction is on. initiator.jsonl keeps the raw
  // journal row; the stop-time head must filter the restored copy again.
  const secret='SECRET_ATTRIBUTION_TOKEN';
  const page=`<!doctype html><meta charset="UTF-8"><title>脱敏后的组头</title>
<button id="go" type="button">重排</button><p id="status">idle</p>
<script>
  document.getElementById('go').addEventListener('click',()=>{
    const first=fetch('/api/same',{method:'POST'}).then(r=>r.json());
    const second=fetch('/api/same',{method:'POST'}).then(r=>r.json());
    Promise.all([first,second]).then(()=>{document.getElementById('status').textContent='done';});
  });
</script>`;
  let sameCount=0,releaseHeld=null;
  const server=(req,res)=>{
    if(req.url==='/api/same'){
      req.resume();req.on('end',()=>{
        sameCount++;
        const reply=()=>{res.writeHead(200,{'content-type':'application/json'});res.end('{"ok":true}');};
        if(sameCount===1) releaseHeld=reply;
        else reply();
      });
      return;
    }
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  let out;
  try {
    env.AAD_CDP_PORT=String(f.port);
    await f.cdp.call('Page.navigate',{url:`${f.url}?token=${secret}`});
    await until('sensitive page loaded',()=>f.cdp.eval(`document.readyState==='complete'&&location.search.includes(${JSON.stringify(secret)})`),15000);
    out=join(env.AAD_RECORDINGS_DIR,'redacted-reordered');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60','--redact-network'],env,120000);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    const point=await f.cdp.eval(`(()=>{const b=document.getElementById('go').getBoundingClientRect();return {x:b.left+b.width/2,y:b.top+b.height/2};})()`);
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...point});
    await f.cdp.call('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...point});
    let starts=[];
    await until('both request starts',async()=>{
      starts=(await evidence(out,'network-requests.jsonl')).filter(row=>row.phase==='start');
      return starts.length===2;
    },30000);
    const [first,second]=starts;
    assert.ok(releaseHeld,'the first response was not held');
    await until('the later-started request completes first',async()=>{
      const index=await evidence(out,'request-index.jsonl');
      return index.some(row=>row.ref===second.ref);
    },30000);
    releaseHeld();releaseHeld=null;
    await until('both completions',async()=>{
      const index=await evidence(out,'request-index.jsonl');
      return index.some(row=>row.ref===first.ref);
    },30000);
    await until('both served',()=>f.cdp.eval("document.getElementById('status').textContent==='done'"),30000);
    await ok(['browser','record','stop','--out',out],env,120000);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);

    const startByRef=new Map(starts.map(row=>[row.ref,row]));
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    assert.equal(network.length,1,'the two identical requests fold into one final group');
    const group=network[0];
    assert.equal(group.id,first.ref,'the final head is the earlier-started request');
    const url=group.initiator?.stack?.callFrames?.[0]?.url||'';
    assert.ok(url.includes('REDACTED'),`the final head initiator was not redacted: ${url}`);
    assert.ok(!url.includes(secret),`the final head initiator leaked the secret: ${url}`);
    // The journal keeps the raw row, so this asserts the projection did the
    // filtering rather than the source never carrying the secret.
    const own=await evidence(out,'initiator.jsonl');
    const row=own.find(entry=>entry.ref===startByRef.get(first.ref).stack_ref);
    assert.ok(row?.initiator?.stack?.callFrames?.[0]?.url?.includes(secret),'the initiator journal did not carry the raw URL');
  } finally {
    if(releaseHeld){try{releaseHeld();}catch{}}
    if(recorder) await recorder;
    await keepRecordingForReview(out);
    await f.close();
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('a page-load timer sharing a product key with a button stays a root candidate only', async () => {
  const root=await mkdtemp(join(tmpdir(),'aad-attribution-'));
  await mkdir(join(root,'leases'),{recursive:true});
  await chmod(join(root,'leases'),0o700);
  const env={...process.env,AAD_RECORDINGS_DIR:join(root,'store'),AAD_CONTROL_LEASE_DIR:join(root,'leases')};
  await mkdir(env.AAD_RECORDINGS_DIR,{recursive:true});
  for(const name of ['OMEM_URL','OMEM_TOKEN','AAD_REQUEST_GATE_URL','AAD_REQUEST_GATE_TOKEN']) delete env[name];
  // The interval is registered at page load, before any action. Its first fire
  // is delayed until 400ms after arming so the button's unrelated POST always
  // starts first; four fires then land inside the click's 2s window. The timer
  // and the button share sku-42, so only the timer's own initiator and the
  // root-candidate contract keep them apart.
  const page=`<!doctype html><meta charset="UTF-8"><title>后台定时器共享键</title>
<button id="save" type="button">保存</button><p id="status">idle</p>
<script>
  const SKU='sku-42';
  window.__registeredAt=performance.now();
  window.__log=[];
  let n=0, armedAt=0;
  const timer=setInterval(()=>{
    if(!window.__armed) return;
    if(armedAt===0) armedAt=performance.now();
    const elapsed=performance.now()-armedAt;
    const due=n===0?80:80+n*300;
    if(elapsed<due) return;
    n++;
    window.__log.push({kind:'tick',n,at:performance.now()});
    fetch('/api/tick?sku='+SKU).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='tick'+n;});
    if(n>=4) clearInterval(timer);
  },50);
  document.getElementById('save').addEventListener('click',()=>{
    window.__clickAt=performance.now();
    fetch('/api/save',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify({sku:SKU})}).then(r=>r.json()).then(()=>{document.getElementById('status').textContent='saved';});
  });
</script>`;
  const requests=[];
  const server=(req,res)=>{
    requests.push({method:req.method,url:req.url,at:Date.now()});
    if(req.url.startsWith('/api/')){req.resume();req.on('end',()=>{res.writeHead(200,{'content-type':'application/json'});res.end('{"ok":true}');});return;}
    res.writeHead(200,{'content-type':'text/html; charset=utf-8','cache-control':'no-store'});
    res.end(page);
  };
  const f=await fixture(server,['--window-size=1024,768','--disable-background-networking','--disable-component-update','--disable-sync','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']);
  let recorder;
  const evidenceDir=process.env.AAD_TEST_EVIDENCE_DIR;
  let out;
  try {
    env.AAD_CDP_PORT=String(f.port);
    out=join(env.AAD_RECORDINGS_DIR,'timer-shared-key');
    recorder=command(['browser','record','start','--cdp-port',String(f.port),'--page',f.target.id,'--out',out,'--seconds','60'],env);
    await until('recorder ready',async()=>{
      const manifest=JSON.parse(await readFile(join(out,'manifest.json'),'utf8').catch(()=>'{}'));
      const ui=await readFile(join(out,'evidence','ui.jsonl'),'utf8').catch(()=> '');
      return manifest.status==='recording'&&ui.length>0;
    });
    // Reload under the active recorder so the page-load interval is registered
    // while async stack capture is enabled; Chromium only exposes the timer
    // parent for callbacks scheduled after that. A reload clears the session
    // clock samples, so wait for the next periodic CDP sample before acting;
    // the click and both requests then keep a mapped time.
    const cdpRows=async()=>(await jsonl(join(out,'evidence','clocks.jsonl')).catch(()=>[])).filter(row=>row.source==='cdp').length;
    const cdpBefore=await cdpRows();
    await f.cdp.call('Page.reload',{});
    await until('reloaded',()=>f.cdp.eval("document.readyState==='complete'"));
    await until('fresh cdp clock',async()=>await cdpRows()>cdpBefore,20000);
    // Drive the button through the normal aad entry: browser-script observes
    // the page, revalidates the named button and clicks it with trusted
    // pointer input. A normalized element fraction selects the click point, so
    // the observer records a trusted press intent; the timer is armed only
    // after that click returns, so its first fire cannot precede the POST.
    const clickScript=join(root,'click-save.js');
    await writeFile(clickScript,"page.act({role:'button', name:'保存'}, {type:'click', fraction:{fx:0.5,fy:0.5}});\nreturn {clicked:true};\n");
    const clicked=await ok(['browser-script',clickScript,'--url',f.url,'--browser-port',String(f.port),'--allow-input'],env,120000);
    assert.deepEqual(clicked.result,{clicked:true},JSON.stringify(clicked));
    await f.cdp.eval('window.__armed=true');
    await until('four ticks',()=>requests.filter(r=>r.url.includes('/api/tick')).length>=4,20000);
    await until('save request',()=>requests.some(r=>r.url==='/api/save'),20000);
    const pageLog=await f.cdp.eval('({registered:window.__registeredAt,click:window.__clickAt,log:window.__log})');
    await delay(600);
    await ok(['browser','record','stop','--out',out],env);
    const result=await recorder;recorder=undefined;
    assert.equal(result.code,0,`${result.stdout}\n${result.stderr}`);

    // Independent server and page time: the timer was registered before the
    // action, no tick reached the server before the button's POST, and the
    // first tick fired after the click but inside its 2s window.
    const saveIndex=requests.findIndex(r=>r.url==='/api/save');
    const tickIndexes=requests.map((r,i)=>r.url.includes('/api/tick')?i:-1).filter(i=>i>=0);
    assert.ok(saveIndex>=0,'the button POST must reach the server');
    assert.ok(tickIndexes.length>=4,JSON.stringify(requests));
    assert.ok(saveIndex<tickIndexes[0],`no timer sample may precede the action: ${JSON.stringify(requests)}`);
    assert.ok(pageLog.registered<pageLog.click,'the interval must be registered before the action');
    assert.ok(pageLog.log.length>=4,JSON.stringify(pageLog));
    const firstGap=pageLog.log[0].at-pageLog.click;
    assert.ok(firstGap>0&&firstGap<2000,`first tick must land in the click window: ${firstGap}`);

    // The group projection: one folded timer group, unassigned, with the POST
    // only as a root candidate, never as its step.
    const network=await jsonl(join(out,'evidence','network.jsonl'));
    const saveGroup=network.find(r=>String(r.request?.url||'').endsWith('/api/save'));
    const tickGroup=network.find(r=>String(r.request?.url||'').includes('/api/tick'));
    assert.ok(saveGroup&&tickGroup,JSON.stringify(network.map(r=>r.request?.url)));
    // Persist the raw server/page truth before any attribution verdict, so the
    // failing pre-fix build still leaves its times and projected groups.
    if(evidenceDir){
      await mkdir(evidenceDir,{recursive:true});
      await writeFile(join(evidenceDir,'observations.json'),JSON.stringify({
        head:process.env.AAD_TEST_HEAD||null,
        aad,aad_sha256:process.env.AAD_TEST_SHA256||null,
        server_requests:requests,page:pageLog,first_gap_ms:firstGap,
        save_group:saveGroup,tick_group:tickGroup,
      },null,2));
    }
    assert.equal(saveGroup.attribution?.state,'assigned',JSON.stringify(saveGroup.attribution));
    assert.ok(saveGroup.attribution?.step_id!=null,JSON.stringify(saveGroup.attribution));
    assert.equal(tickGroup.count,4,JSON.stringify(tickGroup));
    assert.equal(tickGroup.attribution?.state,'unassigned',JSON.stringify(tickGroup.attribution));
    assert.equal(tickGroup.attribution?.step_id,null,JSON.stringify(tickGroup.attribution));
    assert.ok((tickGroup.attribution?.reasons||[]).some(r=>r==='timer_initiator'||r==='background_or_timer'),JSON.stringify(tickGroup.attribution));
    assert.deepEqual(tickGroup.attribution?.root_candidates,[saveGroup.id],JSON.stringify(tickGroup.attribution));
    assert.ok((tickGroup.attribution?.reasons||[]).includes('polling_root_candidate'),JSON.stringify(tickGroup.attribution));

    // The persisted clock evidence covers both requests. A start row carries
    // no URL, so select rows by the request refs the groups name.
    const starts=(await jsonl(join(out,'evidence','network-requests.jsonl'))).filter(r=>r.phase==='start');
    const tickRefs=new Set(tickGroup.members||[tickGroup.id]);
    const saveStart=starts.find(r=>r.ref===saveGroup.id);
    const tickStarts=starts.filter(r=>tickRefs.has(r.ref));
    assert.ok(saveStart,'the button POST start row must persist');
    assert.equal(tickStarts.length,4,JSON.stringify(starts.map(r=>r.ref)));
    for(const row of [saveStart,...tickStarts]){
      assert.equal(row.clock_status,'mapped',JSON.stringify(row));
      assert.ok(row.clock_sample_ref,JSON.stringify(row));
      assert.ok(row.clock_version!==undefined&&row.clock_version!==null,JSON.stringify(row));
    }

    // Every request's highest final revision keeps the timer unassigned.
    const journal=await jsonl(join(out,'evidence','attribution.jsonl'));
    const finalByRef=new Map();
    for(const row of journal){
      const ref=row.request_ref;
      if(!ref) continue;
      const prev=finalByRef.get(ref);
      if(!prev||(row.revision??0)>=(prev.revision??0)) finalByRef.set(ref,row);
    }
    const saveFinal=finalByRef.get(saveStart.ref);
    assert.ok(saveFinal,'the button POST must have a final decision');
    assert.equal(saveFinal.state,'assigned',JSON.stringify(saveFinal));
    assert.ok(saveFinal.step_id!=null,JSON.stringify(saveFinal));
    for(const row of tickStarts){
      const decision=finalByRef.get(row.ref);
      assert.ok(decision,`timer ${row.ref} must have a final decision`);
      assert.equal(decision.final,true,JSON.stringify(decision));
      assert.equal(decision.state,'unassigned',JSON.stringify(decision));
      assert.equal(decision.step_id,null,JSON.stringify(decision));
      // Every timer request, not only the folded head, keeps the POST as an
      // auxiliary root candidate and never as its step.
      assert.deepEqual(decision.root_candidates,[saveGroup.id],JSON.stringify(decision));
      assert.ok((decision.reasons||[]).includes('polling_root_candidate'),JSON.stringify(decision));
    }

    // The first timer's persisted clock interval must sit inside the button
    // intent's approved window: that is the condition that would have made it
    // assignable if its own initiator were not a timer. The interval is read
    // back from the start row, not recomputed from page time.
    const intents=await evidence(out,'intent.jsonl');
    const buttonIntent=beginIntentFor(intents,saveFinal.step_id);
    assert.ok(buttonIntent,'the button POST step must link to a begin intent');
    assert.equal(buttonIntent.clock_status,'mapped',JSON.stringify(buttonIntent));
    assert.equal(typeof buttonIntent.mapped_lo_ms,'number',JSON.stringify(buttonIntent));
    assert.equal(typeof buttonIntent.mapped_hi_ms,'number',JSON.stringify(buttonIntent));
    const firstTickStart=tickStarts.slice().sort((a,b)=>a.started_ms-b.started_ms)[0];
    assert.ok(firstTickStart,'the first timer request must persist a start row');
    assert.equal(firstTickStart.clock_status,'mapped',JSON.stringify(firstTickStart));
    assert.equal(typeof firstTickStart.mapped_lo_ms,'number',JSON.stringify(firstTickStart));
    assert.equal(typeof firstTickStart.mapped_hi_ms,'number',JSON.stringify(firstTickStart));
    const window=firstTickStart.stack_async===true?2000:250;
    assert.ok(firstTickStart.mapped_hi_ms>=buttonIntent.mapped_lo_ms,
      `the first timer starts before the button intent: ${JSON.stringify({firstTickStart,buttonIntent})}`);
    assert.ok(firstTickStart.mapped_lo_ms<=buttonIntent.mapped_hi_ms+window,
      `the first timer is outside the button's approved window: ${JSON.stringify({firstTickStart,buttonIntent,window})}`);
    // The first timer's own decision keeps the button as a candidate only.
    const firstTickDecision=finalByRef.get(firstTickStart.ref);
    assert.ok(firstTickDecision,`the first timer ${firstTickStart.ref} must have a final decision`);
    assert.ok((firstTickDecision.candidates||[]).some(c=>c.intent_ref===buttonIntent.ref),
      `the first timer's candidates must include the button intent: ${JSON.stringify(firstTickDecision.candidates)}`);

    // The folded group head projects the head request's own highest final
    // revision and lists every folded timer request as a member.
    const tickHead=await finalDecision(out,tickGroup.id);
    assert.ok(tickRefs.has(tickHead.request_ref),JSON.stringify(tickHead));
    assert.equal(tickGroup.count,4,JSON.stringify(tickGroup));
    assert.equal(tickGroup.members?.length,4,JSON.stringify(tickGroup));
    assert.equal(new Set(tickGroup.members).size,4,JSON.stringify(tickGroup.members));
    for(const member of tickGroup.members) assert.ok(tickRefs.has(member),JSON.stringify(tickGroup.members));
    if(evidenceDir){
      await writeFile(join(evidenceDir,'verdict.json'),JSON.stringify({
        save_final:saveFinal,tick_head:tickHead,
        button_intent:buttonIntent,first_tick_start:firstTickStart,
        approved_window:{window_ms:window,lo_ms:buttonIntent.mapped_lo_ms,hi_ms:buttonIntent.mapped_hi_ms},
        first_tick_candidates:firstTickDecision.candidates,
      },null,2));
    }

    // Walkthrough: the POST under its step, the timer only in the unassigned
    // section.
    const walkthrough=await readFile(join(out,'walkthrough.md'),'utf8');
    const split=walkthrough.split('## 未归属与歧义请求');
    assert.equal(split.length,2,'the walkthrough must have an unassigned section');
    assert.ok(split[0].includes('/api/save'),split[0]);
    assert.ok(!split[0].includes('/api/tick'),'the timer must not be listed under the action step');
    assert.ok(split[1].includes('/api/tick'),split[1]);

    // Steps and the saved workflow expose the POST as a wait candidate but
    // never the timer.
    const answer=await ok(['browser','record','steps','--out',out,'--save','timer-shared-key','--overwrite'],env,120000);
    const candidates=answer.steps.flatMap(step=>step.request_wait_candidates||[]);
    assert.ok(!candidates.some(c=>String(c.match?.url||'').includes('/api/tick')),JSON.stringify(candidates));
    assert.ok(candidates.some(c=>String(c.match?.url||'').endsWith('/api/save')),JSON.stringify(candidates));
    const workflowPath=answer.saved?.workflow_path;
    assert.ok(workflowPath,JSON.stringify(answer.saved));
    const workflow=JSON.parse(await readFile(workflowPath,'utf8'));
    const annotations=JSON.stringify(workflow.metadata?.annotations?.request_wait_candidates||{});
    assert.ok(!annotations.includes('/api/tick'),annotations);
    assert.ok(annotations.includes('/api/save'),annotations);
    // The derived steps and the saved workflow live outside the recording
    // directory, so keep them next to it for offline review.
    if(evidenceDir){
      await writeFile(join(evidenceDir,'steps-output.json'),JSON.stringify(answer,null,2));
      await cp(workflowPath,join(evidenceDir,'workflow.json'));
    }
  } finally {
    if(recorder) await recorder;
    await f.close();
    // Keep the whole recording (clocks, initiator, network, attribution,
    // walkthrough, steps, saved workflow) for offline review before the temp
    // root is removed.
    if(evidenceDir&&out){
      await mkdir(evidenceDir,{recursive:true});
      await cp(out,join(evidenceDir,'recording'),{recursive:true,force:true});
    }
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});
