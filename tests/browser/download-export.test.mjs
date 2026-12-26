import {test} from 'node:test';
import assert from 'node:assert/strict';
import {execFile} from 'node:child_process';
import {createHash} from 'node:crypto';
import {createServer} from 'node:http';
import {mkdtemp,readFile,readdir,realpath,rm,writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {basename,dirname,join,resolve} from 'node:path';
import {promisify} from 'node:util';

const exec = promisify(execFile);

async function invokeExport(temp,url,data,timeout,extra=[]){
  const path=join(temp,'spec.json');
  await writeFile(path,JSON.stringify(data));
  const family=/edge/.test(basename(process.env.AAD_TEST_CHROME))?'edge':'chrome';
  const args=['browser','download-export','--headless','--url',url,'--spec',path,'--allow-input','--browser',family,
    '--browser-executable',process.env.AAD_TEST_CHROME,'--timeout-ms',String(timeout),...extra];
  try { return {ok:true,report:JSON.parse((await exec(process.env.AAD_TEST_CLI||resolve('target/debug/aad'),args,{env:{...process.env,TMPDIR:temp,TEMP:temp,TMP:temp}})).stdout)}; }
  catch(err){assert.ok(err.stdout,err.stderr||err.message);return {ok:false,report:JSON.parse(err.stdout)};}
}

test('download-export waits for the right ready row, verifies the new file and rejects mismatches', {
  skip:!process.env.AAD_TEST_CHROME, timeout:90000
},async t=>{
  const files={old:'date,total\n2026-11-18,9\n',current:'id,date,total,tax\nA1,2026-11-19,7,0.10\nA2,2026-11-19,-2,0.20\n'};
  const downloads=[];
  let navigations=0;
  const server=createServer(async(req,res)=>{
    if(req.url.startsWith('/file/')){
      const task=req.url.slice(6);
      downloads.push(task);
      res.writeHead(200,{'Content-Type':'text/csv','Content-Disposition':'attachment; filename="bill.csv"'});
      return res.end(files[task]);
    }
    if(req.url!=='/'){res.writeHead(404).end();return;}
    if(++navigations===1) await new Promise(resolve=>setTimeout(resolve,9000));
    res.setHeader('Content-Type','text/html; charset=utf-8');
    res.end(`<title>Export jobs</title><table>
      <tr aria-label="JOB-01"><td>2026-11-18</td><td><a href="/file/old">Get bill</a></td></tr>
      <tr aria-label="JOB-02"><td aria-label="2026-11-19">2026-11-19</td><td id="status">Queued</td></tr></table>
      <script>document.querySelector('a').click();
      const refresh=setInterval(()=>{const row=document.querySelector('#status').parentNode;row.replaceWith(row.cloneNode(true))},20);
      setTimeout(()=>{clearInterval(refresh);document.querySelector('#status').innerHTML='<a href="/file/current">Get bill</a>'},700)</script>`);
  });
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
  t.after(()=>new Promise(resolve=>server.close(resolve)));
  const temp=await mkdtemp(join(tmpdir(),'e-'));
  t.after(()=>rm(temp,{recursive:true,force:true}));
  const url=`http://127.0.0.1:${server.address().port}/`;
  const spec={task_id:'JOB-02',required_names:['2026-11-19'],trigger:{role:'link',name:'Get bill'},
    expected:{filename:'bill.csv',bytes:Buffer.byteLength(files.current),sha256:createHash('sha256').update(files.current).digest('hex')}};
  const invoke=(data,timeout=10000,extra=[])=>invokeExport(temp,url,data,timeout,extra);
  const collection=join(temp,'expected.json');
  await writeFile(collection,JSON.stringify({complete:true,row_count:2,row_key:'id',columns:['id','date','total','tax'],records:[
    {id:'A2',date:'2026-11-19',total:'-2.00',tax:'0.2'},{id:'A1',date:'2026-11-19',total:'7.00',tax:'0.1'}
  ]}));
  const compare=['--compare-collection',collection,'--decimal','total','--decimal','tax'];
  const run=await invoke(spec,900000,compare);
  assert.equal(run.ok,true,JSON.stringify(run));
  assert.equal(run.report.completed_actions,1);
  const {file,verified,task_id,matched_names}=run.report.result;
  assert.equal(verified,true);
  assert.equal(task_id,'JOB-02');
  assert.deepEqual(matched_names,['2026-11-19']);
  assert.equal(run.report.result.comparison.matches,true);
  assert.deepEqual(run.report.result.comparison.totals,{total:{expected:'5',actual:'5'},tax:{expected:'0.3',actual:'0.3'}});
  assert.ok(file.guid && file.frame_id && file.expected_sha256_checked && file.expected_bytes_checked);
  assert.equal(file.attribution,'expected_digest');
  assert.equal(file.sha256,spec.expected.sha256);
  assert.equal(file.filename,'bill.csv');
  assert.match(basename(dirname(dirname(file.path))),/^aad-downloads-/);
  assert.match(basename(dirname(file.path)),/^verified-/);
  assert.ok(!(await readdir(temp)).some(entry=>entry.startsWith('aad-record-profile-')));
  assert.equal(await readFile(file.path,'utf8'),files.current);
  for(const changed of [{...spec.expected,sha256:'0'.repeat(64)},{...spec.expected,filename:'wrong.csv'}]){
    const failed=await invoke({...spec,expected:changed});
    assert.equal(failed.ok,false,JSON.stringify(failed));
    assert.equal(failed.report.error?.code,'BROWSER.EXPORT_MISMATCH',JSON.stringify(failed.report));
    assert.equal(failed.report.completed_actions,1);
  }
  const wrongDate=await invoke({...spec,required_names:['2026-11-18']},1500);
  assert.equal(wrongDate.ok,false);
  assert.equal(wrongDate.report.completed_actions,0,JSON.stringify(wrongDate.report));
  const compareCurrent=async()=>await invoke({...spec,expected:{filename:'bill.csv'}},10000,compare);
  files.current='id,date,total,tax\nA1,2026-11-18,8.50,0.10\nX9,2026-11-19,1,0\n';
  const mismatch=await compareCurrent();
  assert.equal(mismatch.ok,false);
  assert.equal(mismatch.report.error?.code,'BROWSER.EXPORT_CONTENT_MISMATCH',JSON.stringify(mismatch.report));
  assert.equal(mismatch.report.completed_actions,1);
  assert.equal(mismatch.report.result.verified,true);
  assert.equal(mismatch.report.result.file.attribution,'link_url');
  assert.equal(await readFile(mismatch.report.result.file.path,'utf8'),files.current);
  const diff=mismatch.report.result.comparison;
  assert.equal(diff.matches,false);
  assert.equal(diff.row_key,'id');
  assert.equal(diff.difference_count,4);
  assert.deepEqual(diff.totals,{total:{expected:'5',actual:'9.5'},tax:{expected:'0.3',actual:'0.1'}});
  assert.deepEqual(diff.differences,[
    {kind:'changed',key:'A1',column:'date',expected:'2026-11-19',actual:'2026-11-18'},
    {kind:'changed',key:'A1',column:'total',expected:'7.00',actual:'8.50'},
    {kind:'missing',key:'A2',expected:{id:'A2',date:'2026-11-19',total:'-2.00',tax:'0.2'}},
    {kind:'unexpected',key:'X9',actual:{id:'X9',date:'2026-11-19',total:'1',tax:'0'}}
  ]);
  files.current='id,total\nA1,7\n';
  const malformed=await compareCurrent();
  assert.equal(malformed.ok,false);
  assert.equal(malformed.report.error?.code,'BROWSER.EXPORT_COMPARISON_FAILED',JSON.stringify(malformed.report));
  assert.match(malformed.report.error.message,/header/);
  assert.equal(malformed.report.completed_actions,1);
  assert.equal(await readFile(malformed.report.result.file.path,'utf8'),files.current);
  assert.deepEqual(downloads,['old','current','old','current','old','current','old','old','current','old','current']);
  assert.equal(navigations,6);
});

test('download-export rejects the other task when its same-frame download completes first', {
  skip:!process.env.AAD_TEST_CHROME, timeout:30000
},async t=>{
  const target='task,amount\nJOB-A,10.00\n';
  const other='task,amount\nJOB-B,20.00\n';
  const requests=[];
  let targetRequested;
  let markTargetRequested;
  const server=createServer(async(req,res)=>{
    if(req.url==='/file/JOB-A'){
      requests.push(req.url);
      markTargetRequested();
      // Keep the target's response headers pending until the browser exits.
      return;
    }
    if(req.url==='/file/JOB-B'){
      requests.push(req.url);
      res.writeHead(200,{'Content-Type':'text/csv','Content-Disposition':'attachment; filename="bill.csv"'});
      return res.end(other);
    }
    if(req.url==='/start-b'){
      await targetRequested;
      return res.writeHead(204).end();
    }
    if(req.url!=='/') return res.writeHead(404).end();
    res.setHeader('Content-Type','text/html; charset=utf-8');
    res.end(`<!doctype html><title>Export jobs</title><table>
      <tr aria-label="JOB-A"><td>Ready</td><td><a href="/file/JOB-A" download="bill.csv">Download</a></td></tr>
      <tr aria-label="JOB-B"><td>Ready</td><td><a id="b" href="/file/JOB-B" download="bill.csv">Download</a></td></tr>
      </table><script>fetch('/start-b').then(response=>{if(response.ok)document.getElementById('b').click()})</script>`);
  });
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
  t.after(()=>new Promise(resolve=>{server.close(resolve);server.closeAllConnections()}));
  const temp=await mkdtemp(join(tmpdir(),'e-race-'));
  t.after(()=>rm(temp,{recursive:true,force:true}));
  const url=`http://127.0.0.1:${server.address().port}/`;
  const expected={filename:'bill.csv',bytes:Buffer.byteLength(target)};
  const digest=createHash('sha256').update(target).digest('hex');
  const spec={task_id:'JOB-A',trigger:{role:'link',name:'Download'}};
  for(const [file,code] of [
    [expected,'BROWSER.EXPORT_AMBIGUOUS'],
    [{...expected,sha256:digest},'BROWSER.EXPORT_MISMATCH']
  ]){
    const work=await mkdtemp(join(temp,'case-'));
    requests.length=0;
    targetRequested=new Promise(resolve=>{markTargetRequested=resolve});
    const {ok,report}=await invokeExport(work,url,{...spec,expected:file},7000);
    assert.deepEqual(requests,['/file/JOB-A','/file/JOB-B'],report.error?.code??report.code);
    assert.equal(ok,false,JSON.stringify(report));
    assert.equal(report.error?.code,code,JSON.stringify(report));
    assert.equal(report.completed_actions,1);
    assert.equal(report.result?.file?.path,undefined);
    assert.ok(!(await readdir(work,{recursive:true})).some(path=>basename(path).startsWith('verified-')));
  }
});

test('download-export requires an independent digest when two tasks share a link URL', {
  skip:!process.env.AAD_TEST_CHROME, timeout:45000
},async t=>{
  const body='task,amount\nJOB-A,10.00\n';
  const requests=[];
  const clicks=[];
  const server=createServer((req,res)=>{
    if(req.url.startsWith('/clicked/')){
      clicks.push(req.url);
      return res.writeHead(204).end();
    }
    if(req.url==='/file/shared'){
      requests.push(req.url);
      res.writeHead(200,{'Content-Type':'text/csv','Content-Disposition':'attachment; filename="bill.csv"'});
      return res.end(body);
    }
    const layout=req.url.slice(1);
    if(!['light','closed','distinct','over-budget'].includes(layout)) return res.writeHead(404).end();
    const otherHref=`http://${req.headers.host}/file/${layout==='light'||layout==='closed'?'shared':'other'}`;
    const other=`<a id="JOB-B" href="${otherHref}">Download</a>`;
    const otherCell=layout==='light'?other:'<div id="closed-host"></div>';
    res.setHeader('Content-Type','text/html; charset=utf-8');
    res.end(`<!doctype html><title>Export jobs</title><table>
      <tr aria-label="JOB-A"><td>Ready</td><td><a id="JOB-A" href="/file/shared">Download</a></td></tr>
      <tr aria-label="JOB-B"><td>Ready</td><td>${otherCell}</td></tr>
      </table><script>
      const logClick=link=>link.addEventListener('click',()=>navigator.sendBeacon('/clicked/'+link.id));
      for(const link of document.links)logClick(link);
      const host=document.getElementById('closed-host');
      if(host){
        const root=host.attachShadow({mode:'closed'});
        root.innerHTML=${JSON.stringify(other)}+(${layout==='over-budget'}?'<span></span>'.repeat(20000):'');
        logClick(root.querySelector('a'));
      }
      </script>`);
  });
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
  t.after(()=>new Promise(resolve=>server.close(resolve)));
  // Exercise a Linux TMPDIR longer in bytes than Chromium's Unix socket limit.
  const prefix=process.platform==='linux'?'临时 目录'.repeat(9):'';
  const temp=await mkdtemp(join(tmpdir(),prefix+'e-shared-'));
  t.after(()=>rm(temp,{recursive:true,force:true}));
  const url=`http://127.0.0.1:${server.address().port}/`;
  const digest=createHash('sha256').update(body).digest('hex');
  const spec={task_id:'JOB-A',trigger:{role:'link',name:'Download'}};
  const sharedCases=[
    [undefined,'BROWSER.EXPORT_AMBIGUOUS'],
    ['0'.repeat(64),'BROWSER.EXPORT_MISMATCH'],
    [digest,undefined]
  ];
  for(const [layout,cases] of [
    ['light',sharedCases],
    ['closed',sharedCases],
    ['distinct',[[undefined,undefined]]],
    ['over-budget',[[undefined,'BROWSER.EXPORT_AMBIGUOUS'],[digest,undefined]]],
  ]){
    await t.test(layout,async()=>{
      for(const [sha256,code] of cases){
        const work=await mkdtemp(join(temp,'case-'));
        requests.length=0;
        clicks.length=0;
        const {ok,report}=await invokeExport(work,url+layout,{...spec,expected:{filename:'bill.csv',sha256}},7000);
        assert.deepEqual(requests,['/file/shared'],report.error?.code??report.code);
        assert.deepEqual(clicks,['/clicked/JOB-A']);
        assert.equal(report.completed_actions,1);
        const copies=(await readdir(work,{recursive:true})).filter(path=>basename(path).startsWith('verified-'));
        if(code){
          assert.equal(ok,false,JSON.stringify(report));
          assert.equal(report.error?.code,code,JSON.stringify(report));
          assert.equal(report.result?.file?.path,undefined);
          assert.deepEqual(copies,[]);
          if(code==='BROWSER.EXPORT_AMBIGUOUS'){
            assert.match(report.error.message,/clicked once.*independent manifest/);
            assert.equal(report.error.effect,'applied',JSON.stringify(report));
          }
        }else{
          assert.equal(ok,true,JSON.stringify(report));
          assert.equal(report.result.verified,true);
          assert.equal(report.result.task_id,'JOB-A');
          assert.equal(report.result.file.attribution,sha256?'expected_digest':'link_url');
          assert.equal(report.result.file.sha256,digest);
          assert.equal(await readFile(report.result.file.path,'utf8'),body);
          assert.equal(copies.length,1);
          if(process.platform==='linux'){
            assert.equal(await realpath(dirname(report.result.file.path)),await realpath(join(work,copies[0])));
          }
        }
      }
    });
  }
});
