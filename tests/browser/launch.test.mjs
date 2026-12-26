import {test} from 'node:test';
import assert from 'node:assert/strict';
import {createServer} from 'node:http';
import {spawn} from 'node:child_process';
import {createInterface} from 'node:readline';
import {mkdtemp,readFile,readdir,rm,stat,lstat,writeFile,mkdir,symlink,readlink} from 'node:fs/promises';
import {join,resolve,dirname,basename} from 'node:path';
import {tmpdir} from 'node:os';
import {setTimeout as delay} from 'node:timers/promises';
import {fixture} from './fixture.mjs';

const aad=process.env.AAD_TEST_CLI || resolve('target/debug/aad');
// Use the installed browser family for operations that select its profiles.
const exe=basename(process.env.AAD_TEST_CHROME||'').toLowerCase();
const family=/msedge|microsoft-edge/.test(exe)?'edge':/brave/.test(exe)?'brave':'chrome';
function command(args,executable=aad,env={}) {
  const child=spawn(executable,args,{stdio:['ignore','pipe','pipe'],env:{...process.env,...env}});let stdout='',stderr='';
  child.stdout.on('data',d=>stdout+=d);child.stderr.on('data',d=>stderr+=d);
  const done=new Promise((resolve,reject)=>{child.on('error',reject);child.on('exit',(code,signal)=>resolve({code,signal,stdout,stderr}));});
  return {child,done};
}
async function until(fn) {
  for(let i=0;i<200;i++){try{const result=await fn();if(result)return result;}catch{}await delay(50);}
  throw new Error('Timed out waiting for launched recorder');
}
const json=async path=>JSON.parse(await readFile(path,'utf8'));
const exists=async path=>stat(path).then(()=>true,()=>false);

async function browserTool(name, args, flags=[], env={}) {
  const child=spawn(aad,['mcp',...flags],{stdio:['pipe','pipe','inherit'],env:{...process.env,...env}});
  try {
    const lines=createInterface({input:child.stdout});
    child.stdin.write(JSON.stringify({jsonrpc:'2.0',id:1,method:'tools/call',params:{name,arguments:args}})+'\n');
    for await(const line of lines) {
      const reply=JSON.parse(line);
      if(reply.id===1) {
        assert.ok(reply.result,line);
        return JSON.parse(reply.result.content[0].text);
      }
    }
    assert.fail('MCP exited before sending a response');
  } finally {
    child.stdin.end();
  }
}

test('background browser_open refuses close_running before profile selection, even headless', {timeout:10000},async()=>{
  const refused=await browserTool('browser_open',{browser:family,headless:true,close_running:true,copy_profile:'Missing'},
    ['--allow-input','--execution','background']);
  assert.equal(refused.code,'CONTROL.BACKGROUND_UNAVAILABLE');
  assert.equal(refused.effect,'not_applied');
  assert.equal(refused.details.dispatched,false);
  assert.match(refused.hint,/close_running/);
});

test('removing a bound variable cannot weaken the background session', {timeout:10000},async()=>{
  const error=await browserTool('browser_open',{browser:family,headless:true,close_running:true,copy_profile:'Missing'},
    ['--allow-input','--allow-secret-input','--secret-env','sample=AAD_EXECUTION','--execution','foreground'],
    {AAD_EXECUTION:'background'});
  assert.equal(error.code,'CONTROL.BACKGROUND_UNAVAILABLE');
  assert.equal(error.details.dispatched,false);
  assert.equal(error.effect,'not_applied');
});

test('background CLI refuses browser interruption before touching profiles', {timeout:15000},async t=>{
  const root=await mkdtemp(join(tmpdir(),'aad-background-'));
  t.after(()=>rm(root,{recursive:true,force:true}));
  const background={AAD_EXECUTION:'background'};
  const missing=['--browser',family,'--existing-profile','Missing','--profile-source',join(root,'absent')];
  const record=['browser','record','start',...missing,'--out',join(root,'recording')];
  const watch=['watch','--seconds','1',...missing,'--kill-browser','--out',join(root,'watch')];
  const download=['browser','download-export','--allow-input','--url','https://example.com','--spec',join(root,'missing.json')];
  for(const args of [record,[...record,'--headless','--kill-browser'],watch,download]) {
    const refused=await command(args,aad,background).done;
    assert.equal(refused.code,1,refused.stderr);
    const payload=JSON.parse(refused.stdout);
    const error=payload.error??payload;
    assert.equal(error.code,'CONTROL.BACKGROUND_UNAVAILABLE');
    assert.equal(error.effect,'not_applied');
    assert.equal(error.details.dispatched,false);
    assert.ok(error.hint);
  }
  const helper=join(dirname(aad),process.platform==='win32'?'aad-browser.exe':'aad-browser');
  const blocked=await command([...missing,'--kill-browser'],helper,background).done;
  assert.equal(blocked.code,1);
  assert.match(blocked.stderr,/CONTROL.BACKGROUND_UNAVAILABLE/);
  const visible=await command(record,aad,{AAD_EXECUTION:'foreground'}).done;
  const invisible=await command([...record,'--headless'],aad,background).done;
  for(const r of [visible,invisible]) {
    assert.equal(JSON.parse(r.stdout).error.code,'BROWSER.RECORDING_FAILED');
    assert.match(r.stdout,/aad browser record profiles/);
  }
  assert.deepEqual(await readdir(root),[]);
});

test('browser_record_start preserves diagnostics when the configured CDP port goes away', {timeout:15000}, async t=>{
  const root=await mkdtemp(join(tmpdir(),'aad-attach-test-'));
  t.after(()=>rm(root,{recursive:true,force:true}));
  const server=createServer();
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
  const port=server.address().port;
  await new Promise(resolve=>server.close(resolve));
  const error=await browserTool('browser_record_start',{page_id:'old-target'},
    ['--allow-input','--browser-port',String(port)],{AAD_RECORDINGS_DIR:root});
  assert.equal(error.code,'BROWSER.FAILED');
  assert.equal(error.effect,'unknown');
  assert.deepEqual(error.details,{failed_stage:'cdp_attach',reason:'endpoint_unreachable',browser_port:port});
  assert.equal(error.cause.message,error.message);
  assert.match(error.hint,/--browser-port.*control_targets.*control_observe/);
});

test('profile occupancy is opt-in, shared by siblings and leaves locks and endpoints alone', {timeout:20000},async t=>{
  const root=await mkdtemp(join(tmpdir(),'aad-occupancy-'));
  t.after(()=>rm(root,{recursive:true,force:true}));
  for(const id of ['Default','Profile 1']) {
    await mkdir(join(root,id));
    await writeFile(join(root,id,'Preferences'),'{}');
  }
  const source=['--browser',family,'--profile-source',root];
  const cli=['browser','record','profiles',...source];
  const plain=JSON.parse((await command(cli,aad,{AAD_EXECUTION:'background'}).done).stdout);
  assert.equal('occupancy' in plain,false);
  const result=await command([...cli,'--include-running']).done;
  assert.equal(result.code,0,result.stderr);
  const {occupancy,...rest}=JSON.parse(result.stdout);
  assert.deepEqual(rest,plain);
  assert.equal(occupancy.status,'not_detected');
  assert.deepEqual(occupancy.owner_pids,[]);
  assert.ok(occupancy.sampled_at_ms>0);
  assert.deepEqual((await readdir(root)).sort(),['Default','Profile 1']);

  let contacts=0;
  const server=createServer((_req,res)=>{contacts++;res.end('{}');});
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
  t.after(()=>server.close());
  await writeFile(join(root,'DevToolsActivePort'),String(server.address().port));
  if(process.platform!=='win32') await symlink('old-host-123',join(root,'SingletonLock'));
  await writeFile(join(root,'.aad-recording.lock'),'');
  const names=await readdir(root);
  const helper=join(dirname(aad),process.platform==='win32'?'aad-browser.exe':'aad-browser');
  const stale=await command(['--profiles',...source,'--include-running'],helper,{AAD_EXECUTION:'background'}).done;
  assert.equal(stale.code,0,stale.stderr);
  const report=JSON.parse(stale.stdout);
  assert.equal(report.occupancy.status,'unknown');
  assert.deepEqual(report.occupancy.owner_pids,[]);
  assert.deepEqual(report.profiles,plain.profiles);
  assert.deepEqual(await readdir(root),names);
  if(process.platform!=='win32') assert.equal(await readlink(join(root,'SingletonLock')),'old-host-123');
  assert.equal(contacts,0);
  const invalid=await browserTool('browser_profiles',{browser:family,include_running:'true'},[],
    {HOME:root,LOCALAPPDATA:root,CHROME_CONFIG_HOME:root});
  assert.equal(invalid.code,'MCP.INVALID_ARGUMENT');
});

test('launch records initial traffic, reuses profiles and cleans only owned browser state', {skip:!process.env.AAD_TEST_CHROME,timeout:90000},async()=>{
  const root=await mkdtemp(join(tmpdir(),'aad-launch-test-'));
  const requests=[];
  const server=createServer((req,res)=>{
    requests.push({url:req.url,cookie:req.headers.cookie});
    res.setHeader('Content-Type',req.url.startsWith('/initial')?'application/json':'text/html');
    if(req.url.startsWith('/initial'))res.end('{"token":"initial-response-secret"}');
    else res.end(`<!doctype html><title>Launch fixture</title><h1>Launch recording</h1><script>
      fetch('/initial?token=initial-query-secret');
      fetch('/state?previous='+encodeURIComponent(localStorage.getItem('fixture')));
      localStorage.setItem('fixture','persisted');
      document.cookie='fixture=persisted-cookie; Max-Age=3600; Path=/';
    </script>`);
  });
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
  const url=`http://127.0.0.1:${server.address().port}/`;
  const base=['browser-record','start','--browser',family,'--browser-executable',process.env.AAD_TEST_CHROME,'--headless','--url',url,'--seconds','15'];
  let running;
  async function record(name,extra=[],check) {
    const out=join(root,name);const requestStart=requests.length;
    running=command([...base,'--out',out,...extra]);
    try {
      const manifest=await until(async()=>{const m=await json(join(out,'manifest.json'));return m.status==='recording'&&m;});
      await until(()=>requests.slice(requestStart).some(r=>r.url.startsWith('/state?')));
      if(check)await check(manifest,out);
      await delay(600);
      const stop=await command(['browser-record','stop','--out',out]).done;
      assert.equal(stop.code,0,stop.stderr);
      const result=await running.done;running=undefined;
      assert.equal(result.code,0,result.stderr+'\n'+result.stdout);
      assert.equal((await json(join(out,'manifest.json'))).status,'complete');
      const network=await readFile(join(out,'evidence/network.jsonl'),'utf8');
      assert.ok(network.includes('initial-query-secret'),'first navigation XHR must be recorded raw');
      assert.ok(network.includes('initial-response-secret'),'first navigation response must be recorded');
      assert.ok(network.split('\n').filter(Boolean).map(JSON.parse).some(r=>r.request?.url===url),'initial Document request must be recorded');
      assert.ok(await exists(join(out,'walkthrough.md')));
      await assert.rejects(fetch(`http://127.0.0.1:${manifest.options.port}/json/version`),'owned browser must close');
      return {result,requests:requests.slice(requestStart)};
    }catch(e){
      // Report why the recorder never got going, not just that it timed out.
      if(running){running.child.kill('SIGINT');const {code,stdout,stderr}=await running.done;running=undefined;e.message+=`\nrecorder exited ${code}\n${stderr}\n${stdout}`;}
      throw e;
    }
  }
  try {
    const fresh=await record('fresh');
    const temporary=fresh.result.stderr.match(/with profile (.*); it closes/)[1];
    assert.equal(await exists(temporary),false,'fresh temporary profile must be removed');
    assert.ok(fresh.requests.some(r=>r.url==='/state?previous=null'));

    const profile=join(root,'working-profile');
    await record('persistent-first',['--profile-dir',profile],async(manifest)=>{
      await writeFile(join(profile,'keep-user-file'),'keep');
      const refused=await command([...base,'--out',join(root,'busy'),'--profile-dir',profile]).done;
      assert.notEqual(refused.code,0,'concurrent profile use must be refused');
      assert.equal(await exists(join(root,'busy')),false);
      assert.equal((await (await fetch(`http://127.0.0.1:${manifest.options.port}/json/list`)).json()).filter(t=>t.type==='page').length,1,'failed launch cannot open another page or close original browser');
      const invalid=await command([...base,'--out',join(root,'mixed'),'--page','existing-page']).done;
      assert.notEqual(invalid.code,0,'attach and launch are mutually exclusive');
    });
    assert.equal(await readFile(join(profile,'keep-user-file'),'utf8'),'keep');
    assert.equal(await exists(join(profile,'.aad-recording.lock')),false);
    const reused=await record('persistent-second',['--profile-dir',profile]);
    assert.ok(reused.requests.some(r=>r.url==='/state?previous=persisted'),'localStorage persists when reusing full profile');
    assert.ok(reused.requests.some(r=>r.url==='/'&&r.cookie?.includes('fixture=persisted-cookie')),'cookie persists across browser restart');

    const listing=await command(['browser-record','profiles','--browser',family,'--profile-source',profile]).done;
    assert.equal(listing.code,0,listing.stderr);
    assert.deepEqual(JSON.parse(listing.stdout).profiles.map(p=>p.id),['Default']);
    const copied=await record('login-copy',['--existing-profile','--profile-source',profile]);
    assert.ok(copied.result.stderr.includes('Using existing profile Default'),'bare flag selects the only profile');
    assert.ok(copied.requests.some(r=>r.url==='/'&&r.cookie?.includes('fixture=persisted-cookie')),'login copy must carry the fixture cookie');
    assert.equal(await exists(copied.result.stderr.match(/with profile (.*); it closes/)[1]),false,'temporary login copy is cleaned');
    assert.equal(await readFile(join(profile,'keep-user-file'),'utf8'),'keep','copy source remains intact');
    await mkdir(join(profile,'Profile 1'));
    await writeFile(join(profile,'Profile 1','Preferences'),'{}');
    const multiple=await command([...base,'--out',join(root,'ambiguous'),'--existing-profile','--profile-source',profile]).done;
    assert.notEqual(multiple.code,0);
    assert.match(multiple.stdout+multiple.stderr,/multiple profiles.*Default.*Profile 1/);
    assert.equal(await exists(join(root,'ambiguous')),false,'ambiguity cannot start recording');
    await record('explicit',['--existing-profile','Default','--profile-source',profile]);
  }finally{
    if(running){running.child.kill('SIGINT');await running.done;}
    await new Promise(resolve=>server.close(resolve));
    await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
  }
});

test('fresh recording services marks during navigation and finishes an observed response after stop',
  {skip:!process.env.AAD_TEST_CHROME, timeout:30000}, async()=>{
    const root=await mkdtemp(join(tmpdir(),'aad-startup-drain-'));
    let document, body;
    const server=createServer((req,res)=>{
      if(req.url==='/start') {res.writeHead(302,{Location:'/page'});res.end();}
      else if(req.url==='/page') document=res;
      else if(req.url==='/data') {body=res;res.writeHead(200,{'Content-Type':'application/json'});res.write(' ');}
      else res.end();
    });
    await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
    const out=join(root,'recording'), url=`http://127.0.0.1:${server.address().port}`;
    const recording=command(['browser-record','start','--browser',family,'--browser-executable',
      process.env.AAD_TEST_CHROME,'--headless','--no-screenshots','--url',url+'/start','--out',out]);
    try {
      await until(()=>document);
      assert.equal((await command(['browser-record','mark','--out',out,'--note','waiting']).done).code,0);
      await until(async()=>(await readFile(join(out,'evidence/actions.jsonl'),'utf8')).includes('waiting'));
      document.writeHead(200,{'Content-Type':'text/html'});
      document.end('<title>Redirect target</title><script>fetch("/data").then(r=>r.text())</script>');
      await until(()=>body);
      assert.equal((await command(['browser-record','stop','--out',out]).done).code,0);
      await delay(300);
      body.end('{"after_stop":42}');
      const result=await recording.done;
      assert.equal(result.code,0,result.stderr+result.stdout);
      assert.equal((await json(join(out,'manifest.json'))).status,'complete');
      const records=(await readFile(join(out,'evidence/network.jsonl'),'utf8')).trim().split('\n').map(JSON.parse);
      assert.ok(records.some(r=>r.request.url===url+'/start' && r.response.status===302));
      assert.deepEqual(JSON.parse(records.find(r=>r.request.url===url+'/data').body),{after_stop:42});
    } finally {
      document?.end();body?.end();recording.child.kill('SIGINT');await recording.done;
      await new Promise(resolve=>server.close(resolve));
      await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
    }
  });

test('an unconfirmed or failed startup navigation finalizes an incomplete recording',
  {skip:!process.env.AAD_TEST_CHROME, timeout:45000}, async()=>{
    const root=await mkdtemp(join(tmpdir(),'aad-startup-stop-'));
    const requests=new Set();
    const server=createServer((req,res)=>{
      requests.add(req.url);
      if(req.url==='/error') res.destroy();
      // The other documents never send headers, so cannot commit.
    });
    await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
    try {
      for(const name of ['stop','timer','error']) {
        const out=join(root,name), url=`http://127.0.0.1:${server.address().port}/${name}`;
        const recording=command(['browser-record','start','--browser',family,'--browser-executable',
          process.env.AAD_TEST_CHROME,'--headless','--no-screenshots','--url',url,'--out',out,
          '--seconds',name==='timer'?'1':'12']);
        try {
          await until(()=>requests.has('/'+name));
          if(name==='stop') assert.equal((await command(['browser-record','stop','--out',out]).done).code,0);
          const result=await recording.done;
          assert.notEqual(result.code,0,result.stdout);
          const manifest=await json(join(out,'manifest.json'));
          assert.equal(manifest.status,'incomplete');
          assert.match(manifest.error,name==='error'?/could not open URL: net::ERR_/:/stopped before startup navigation was confirmed/);
        } finally {recording.child.kill('SIGINT');await recording.done;}
      }
    } finally {
      await new Promise(resolve=>server.close(resolve));
      await rm(root,{recursive:true,force:true,maxRetries:10,retryDelay:100});
    }
  });

test('occupied non-CDP profiles require opt-in termination and unrelated browsers survive', {skip:!process.env.AAD_TEST_CHROME,timeout:90000},async()=>{
  const root=await mkdtemp(join(tmpdir(),'aad-busy-profile-test-'));
  const config=join(root,'source with spaces');
  const profile=join(config,{chrome:'chromium',edge:'microsoft-edge',brave:'BraveSoftware/Brave-Browser'}[family]);
  const other=await fixture((req,res)=>res.end('<title>Unrelated browser</title>'));
  const base=['browser-record','start','--browser',family,'--browser-executable',process.env.AAD_TEST_CHROME,'--headless','--seconds','1','--no-screenshots'];
  let owner;
  async function occupy() {
    owner=spawn(process.env.AAD_TEST_CHROME,['--headless=new',`--user-data-dir=${profile}`,'--no-first-run','--no-default-browser-check','about:blank'],{stdio:'ignore'});
    await until(async()=>await lstat(join(profile,'SingletonLock')).then(()=>true,()=>false) || process.platform==='win32'&&await exists(join(profile,'lockfile')));
    await delay(500);
    assert.equal(owner.exitCode,null);
    if(process.platform==='linux') {
      const env={CHROME_CONFIG_HOME:config};
      const plain=await browserTool('browser_profiles',{browser:family},[],env);
      assert.equal('occupancy' in plain,false);
      const listed=await browserTool('browser_profiles',{browser:family,include_running:true},[],env);
      assert.deepEqual(listed.profiles,plain.profiles);
      assert.equal(listed.occupancy.status,'occupied');
      const pid=Number((await readlink(join(profile,'SingletonLock'))).split('-').at(-1));
      assert.deepEqual(listed.occupancy.owner_pids,[pid]);
      const cli=await command(['browser-record','profiles','--browser',family,'--profile-source',profile,'--include-running']).done;
      assert.deepEqual(JSON.parse(cli.stdout).occupancy.owner_pids,[pid]);
    }
  }
  async function assertAlive() {
    assert.equal(owner.exitCode,null,'source browser must remain running');
    assert.equal(owner.signalCode,null);
    assert.equal(await other.cdp.eval('document.title'),'Unrelated browser');
  }
  try {
    const seed=await command([...base,'--out',join(root,'seed'),'--profile-dir',profile],aad,{AAD_EXECUTION:'background'}).done;
    assert.equal(seed.code,0,seed.stderr+seed.stdout);
    await occupy();
    const selection=['--existing-profile','--profile-source',profile];
    const refused=await command([...base,'--out',join(root,'blocked'),...selection]).done;
    assert.notEqual(refused.code,0);assert.match(refused.stdout+refused.stderr,/--kill-browser/);
    const error=JSON.parse(refused.stdout).error;
    assert.equal(error.code,'BROWSER.RECORDING_FAILED');
    assert.match(error.message,/occupied by browser PID/);
    assert.match(error.hint,/aad apps.*aad describe/);
    assert.match(error.hint,/unsaved/);
    const background=await command([...base,'--out',join(root,'blocked'),'--profile-dir',profile],
      aad,{AAD_EXECUTION:'background'}).done;
    const quiet=JSON.parse(background.stdout).error;
    assert.equal(quiet.code,'BROWSER.RECORDING_FAILED');
    assert.match(quiet.hint,/aad apps.*aad describe/);
    assert.doesNotMatch(quiet.hint,/--kill-browser/);
    await assertAlive();assert.equal(await exists(join(root,'blocked')),false);
    const helper=join(dirname(aad),process.platform==='win32'?'aad-browser.exe':'aad-browser');
    const helperRefused=await command(['--browser',family,'--existing-profile','--profile-source',profile,'--port','19333'],helper).done;
    assert.notEqual(helperRefused.code,0);assert.match(helperRefused.stderr,/--kill-browser/);
    assert.match(helperRefused.stderr,/aad apps.*aad describe.*--kill-browser/);
    const mcp=await browserTool('browser_open',{browser:family,profile_dir:profile,headless:true},['--allow-input']);
    assert.equal(mcp.code,'BROWSER.START_FAILED');
    assert.equal(mcp.effect,'not_applied');
    assert.match(mcp.message,/occupied by browser PID/);
    assert.doesNotMatch(mcp.message,/--kill-browser/);
    assert.match(mcp.hint,/control_targets.*control_observe/);
    assert.match(mcp.hint,/headless/);
    const spec=join(root,'export.json');
    await writeFile(spec,'{}');
    const download=await command(['browser','download-export','--allow-input','--url',other.url,
      '--spec',spec,'--browser',family,'--browser-executable',process.env.AAD_TEST_CHROME,'--headless',
      '--profile-dir',profile],aad,{AAD_EXECUTION:'background'}).done;
    const conflict=JSON.parse(download.stdout);
    assert.equal(conflict.code,'BROWSER.LAUNCH_FAILED');
    assert.match(conflict.hint,/aad apps.*aad describe/);
    assert.doesNotMatch(conflict.hint,/--kill-browser/);
    await assertAlive();
    const invalid=await command([...base,'--out',join(root,'invalid'),'--existing-profile','Missing','--profile-source',profile,'--kill-browser']).done;
    assert.notEqual(invalid.code,0);
    assert.match(invalid.stdout,/aad browser record profiles --browser/);
    if(process.platform==='linux') {
      const missing=await browserTool('browser_open',{browser:family,copy_profile:'Missing',headless:true},
        ['--allow-input','--allow-profile-copy'],{CHROME_CONFIG_HOME:config});
      assert.equal(missing.code,'BROWSER.FAILED');
      assert.match(missing.hint,/browser_profiles/);
    }
    await assertAlive();
    const invalidCopy=await command([...base,'--out',join(root,'bad-copy'),...selection,'--profile-dir',profile,'--kill-browser']).done;
    assert.notEqual(invalidCopy.code,0);await assertAlive();
    const restart=await command([...base,'--out',join(root,'restarted'),...selection,'--kill-browser']).done;
    assert.equal(restart.code,0,restart.stdout+restart.stderr);
    await until(()=>owner.exitCode!==null||owner.signalCode!==null);
    assert.equal(await other.cdp.eval('document.title'),'Unrelated browser');
    assert.ok(await exists(join(profile,'Default','Preferences')));
    await occupy();
    const otherFamily=family==='edge'?'chrome':'edge';
    const switched=base.map((arg,index)=>index===3?otherFamily:arg);
    const crossFamilyRefused=await command([...switched,'--out',join(root,'wrong-family'),'--profile-dir',profile]).done;
    assert.notEqual(crossFamilyRefused.code,0);
    assert.match(crossFamilyRefused.stderr+crossFamilyRefused.stdout,/occupied by browser PID/);
    await assertAlive();
    const reuse=await command([...switched,'--out',join(root,'reused'),'--profile-dir',profile,'--kill-browser']).done;
    assert.equal(reuse.code,0,reuse.stdout+reuse.stderr);
    await until(()=>owner.exitCode!==null||owner.signalCode!==null);
    assert.equal(await other.cdp.eval('document.title'),'Unrelated browser');
  } finally {
    if(owner?.exitCode===null&&owner.signalCode===null) {owner.kill('SIGTERM');await new Promise(resolve=>owner.once('exit',resolve));}
    await other.close();
    await rm(root,{recursive:true,force:true,maxRetries:20,retryDelay:100});
  }
});
