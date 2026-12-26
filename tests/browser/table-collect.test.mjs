import assert from 'node:assert/strict';
import {execFile} from 'node:child_process';
import {readFile, writeFile} from 'node:fs/promises';
import {createServer} from 'node:http';
import {join} from 'node:path';
import {test} from 'node:test';
import {promisify} from 'node:util';
import {cli, fixture} from './fixture.mjs';

test('one CLI invocation traverses Chromium, exports CSV and compares exact amounts',
  {skip: !process.env.AAD_TEST_CHROME, timeout: 60000}, async t => {
    const page = await fixture((_req, res) => {
      res.setHeader('Content-Type','text/html;charset=utf-8');
      res.end(`<table aria-label="Bills"><tr><th>ID</th><th>Amount</th><th>Note</th></tr>
        <tr id="row"><td>B1</td><td>0.10</td><td>A, &quot;quote&quot;</td></tr></table><button>Next</button>
        <script>document.querySelector('button').onclick=e=>{
          document.querySelector('#row').innerHTML='<td>B2</td><td>0.20</td><td>Tea</td>';
          e.target.disabled=true;
        };</script>`);
    });
    t.after(() => page.close());
    const spec={table:{role:'table',name:'Bills'},columns:['ID','Amount','Note'],row_key:'ID',
      expected_rows:2,traversal:{mode:'pagination',next:{role:'button',name:'Next'}}};
    const args=['browser','collect-table','--url',page.url,'--spec','spec.json','--browser-port',String(page.port)];
    const invoke=(...options)=>promisify(execFile)(cli,[...args,...options],{
      cwd:page.root,env:{...process.env,AAD_CONTROL_LEASE_DIR:join(page.root,'leases')}
    });
    const expected='Note,Amount,ID\r\nTea,0.2,B2\r\n"A, ""quote""",0.100,B1\r\n';
    await writeFile(join(page.root,'expected.csv'),expected);
    await writeFile(join(page.root,'spec.json'),JSON.stringify(spec));
    await assert.rejects(invoke(), error=>error.code===1 && /allow-input/.test(error.stdout));
    for(const limit of ['0','120001']) {
      await assert.rejects(invoke('--allow-input','--timeout-ms',limit),error=>error.code===2 && /timeout-ms/.test(error.stderr));
    }
    assert.equal(await page.cdp.eval('row.cells[0].innerText'),'B1');
    const compare=['--allow-input','--compare-csv','expected.csv','--decimal','Amount'];
    const {stdout}=await invoke(...compare,'--output','actual.csv','--timeout-ms','120000');
    const report=JSON.parse(stdout);
    assert.equal(report.complete,true);
    assert.equal(report.matches,true);
    assert.deepEqual(report.comparison.totals.Amount,{expected:'0.3',actual:'0.3'});
    assert.deepEqual(report.records.map(r=>r.ID),['B1','B2']);
    assert.equal(await readFile(join(page.root,'actual.csv'),'utf8'),
      'ID,Amount,Note\r\nB1,0.10,"A, ""quote"""\r\nB2,0.20,Tea\r\n');
    assert.equal(await page.cdp.eval('row.cells[0].innerText'),'B2');
    await assert.rejects(invoke(...compare,'--output','partial.csv'),error=>{
      const result=JSON.parse(error.stdout);
      return error.code===1 && result.complete===false && result.stop_reason==='row_count_mismatch';
    });
    await assert.rejects(readFile(join(page.root,'partial.csv')), {code:'ENOENT'});
    delete spec.expected_rows;
    await writeFile(join(page.root,'spec.json'),JSON.stringify(spec));
    await page.cdp.eval(`document.querySelector('table').setAttribute('aria-rowcount','2');
      const next=document.querySelector('button');
      const first=document.createElement('button');first.textContent='First';next.after(first);
      window.firstClicks=0;
      first.onclick=()=>{firstClicks++;setTimeout(()=>{
        row.innerHTML='<td>B1</td><td>0.10</td><td>A, &quot;quote&quot;</td>';
        first.disabled=true;next.disabled=false;
      },180)};
      next.addEventListener('click',()=>{first.disabled=false});
      true`);
    await assert.rejects(invoke(...compare,'--output','suffix.csv'),error=>{
      const result=JSON.parse(error.stdout);
      return error.code===1 && result.stop_reason==='start_unverified' && !result.complete &&
        result.scope==='pagination_from_current_page' && result.records.length===1 && !result.comparison;
    });
    await assert.rejects(readFile(join(page.root,'suffix.csv')), {code:'ENOENT'});
    spec.traversal.first={role:'button',name:'First'};
    await writeFile(join(page.root,'spec.json'),JSON.stringify(spec));
    const rewound=JSON.parse((await invoke(...compare,'--output','full.csv')).stdout);
    assert.equal(rewound.complete,true);
    assert.equal(rewound.scope,'pagination_from_first_page');
    assert.equal(rewound.matches,true);
    assert.equal(rewound.actions,2);
    assert.equal(await page.cdp.eval('firstClicks'),1);
    assert.deepEqual(await readFile(join(page.root,'full.csv')),await readFile(join(page.root,'actual.csv')));
    delete spec.traversal.first;
    spec.expected_rows=2;
    await writeFile(join(page.root,'spec.json'),JSON.stringify(spec));
    await page.cdp.eval("location.reload(); true").catch(()=>{});
    for (let i=0;i<100 && await page.cdp.eval("document.querySelector('#row td')?.innerText").catch(()=>null)!=='B1';i++)
      await new Promise(resolve=>setTimeout(resolve,30));
    await writeFile(join(page.root,'expected.csv'),expected.replace('Tea,0.2','Tea,0.21'));
    await assert.rejects(invoke(...compare),error=>{
      const result=JSON.parse(error.stdout);
      return error.code===1 && result.matches===false && result.comparison.differences[0].key==='B2';
    });
    // A wheel can be delivered even when the application never renders
    // another row. The failure must not leak a cell or publish a CSV.
    await page.cdp.eval(`
      document.body.innerHTML='<div role="region" aria-label="Viewport" style="height:200px;overflow:auto">' +
        '<div style="height:500px"><table aria-label="Bills" aria-rowcount="3">' +
        '<tr><th>ID</th><th>Amount</th><th>Note</th></tr>' +
        '<tr><td>private-key</td><td>1</td><td>private-note</td></tr></table></div></div>' +
        '<input type="password" value="private-field">';
      window.wheels=0;
      document.querySelector('[role=region]').onwheel=e=>{e.preventDefault(); if(e.isTrusted) wheels++};
      true`);
    spec.traversal={mode:'virtual_scroll',container:{role:'region',name:'Viewport'}};
    await writeFile(join(page.root,'spec.json'),JSON.stringify(spec));
    await assert.rejects(invoke(...compare,'--output','timeout.csv','--timeout-ms','1400'),error=>{
      const {error:failure}=JSON.parse(error.stdout);
      assert.equal(failure.code,'CLI.TABLE_ERROR');
      assert.equal(failure.cause.code,'CONTROL.TIMEOUT');
      assert.equal(failure.cause.details,undefined);
      assert.equal(failure.effect,'unknown');
      const progress=failure.details.collection;
      assert.equal(progress.complete,false);
      assert.equal(progress.stop_reason,'timeout');
      assert.equal(progress.actions,1);
      assert.equal(progress.row_count,1);
      assert.equal(progress.expected_rows,2);
      assert.equal(progress.last_observation.visibility_state,'visible');
      assert.doesNotMatch(error.stdout,/private-/);
      return error.code===1;
    });
    assert.equal(await page.cdp.eval('wheels'),1);
    await assert.rejects(readFile(join(page.root,'timeout.csv')), {code:'ENOENT'});
  });

test('collect-table checks the request gate even when Next updates the table locally',
  {skip: !process.env.AAD_TEST_CHROME, timeout: 30000}, async t => {
    const asked=[], received=[];
    const page=await fixture((req,res)=>{
      if(req.method==='POST') {
        received.push(req.url.split('?')[0]);
        res.end('ok');
        return;
      }
      res.setHeader('Content-Type','text/html');
      res.end(`<table aria-label="Items"><tr><th>ID</th></tr><tr><td>private-first</td></tr></table>
        <button>Next</button><script>
        const next=document.querySelector('button'), cell=document.querySelector('td');
        window.clicks=[];
        next.onclick=e=>{
          clicks.push(e.isTrusted);
          window.sent=fetch('/second?token=private-query',{method:'POST',body:'private-body'}).then(()=>true,()=>false);
          cell.textContent='private-second';
          next.disabled=true;
        };
        </script>`);
    });
    t.after(()=>page.close());
    let decision='deny';
    const policy=createServer(async (req,res)=>{
      if(req.method==='POST') {
        let body='';
        for await(const chunk of req) body+=chunk;
        asked.push(new URL(JSON.parse(body).url).pathname);
        if(decision==='wait') return;
        res.end(JSON.stringify({decision,message:'policy private-token'}));
      } else {
        res.end(JSON.stringify({revision:'1',watch:[{host:'127.0.0.1',methods:['POST']}]}));
      }
    });
    await new Promise(resolve=>policy.listen(0,'127.0.0.1',resolve));
    t.after(()=>{policy.close();policy.closeAllConnections()});
    const env={...process.env,HOME:page.root,LOCALAPPDATA:page.root,AAD_CONTROL_LEASE_DIR:join(page.root,'leases'),
      AAD_REQUEST_GATE_URL:'http://127.0.0.1:'+policy.address().port+'/policy',AAD_REQUEST_GATE_TOKEN:'private-token'};
    delete env.OMEM_URL;
    delete env.OMEM_TOKEN;
    await writeFile(join(page.root,'spec.json'),JSON.stringify({
      table:{role:'table',name:'Items'},columns:['ID'],row_key:'ID',expected_rows:2,
      traversal:{mode:'pagination',next:{role:'button',name:'Next'}}
    }));
    const csv='ID\r\nprivate-first\r\nprivate-second\r\n';
    await writeFile(join(page.root,'expected.csv'),csv);
    for(const mode of ['deny','allow','wait']) {
      decision=mode;
      const output=mode+'.csv';
      await page.cdp.eval("cell.textContent='private-first'; next.disabled=false; clicks=[]");
      const {stdout,code=0}=await promisify(execFile)(cli,['browser','collect-table','--url',page.url,
        '--spec','spec.json','--browser-port',String(page.port),'--allow-input','--compare-csv','expected.csv',
        '--output',output,'--timeout-ms','2500'],{cwd:page.root,env}).catch(error=>error);
      const report=JSON.parse(stdout);
      // Pagination uses ordinary DOM activation. It must happen exactly once.
      assert.deepEqual(await page.cdp.eval('[clicks,cell.textContent,next.disabled]'),[[false],'private-second',true]);
      assert.deepEqual(asked.splice(0),['/second']);
      if(mode!=='wait') assert.equal(await page.cdp.eval('sent'),mode==='allow');
      assert.deepEqual(received.splice(0),mode==='allow'?['/second']:[]);
      if(mode==='allow') {
        assert.equal(code,0);
        assert.equal(report.complete,true);
        assert.equal(report.matches,true);
        assert.equal(await readFile(join(page.root,output),'utf8'),csv);
        continue;
      }
      assert.equal(code,1);
      assert.doesNotMatch(stdout,/private-/);
      assert.equal(report.comparison,undefined);
      assert.equal(report.error.code,'CLI.TABLE_ERROR');
      assert.equal(report.error.cause.code,mode==='deny'?'BROWSER.REQUEST_BLOCKED':'CONTROL.TIMEOUT');
      assert.equal(report.error.effect,'unknown');
      const {collection,blocked_requests,request_gate_decided}=report.error.details;
      assert.equal(request_gate_decided,mode==='deny');
      if(mode==='deny') assert.deepEqual(blocked_requests.map(r=>r.decision),['deny']);
      assert.equal(collection.complete,false);
      assert.equal(collection.failed_stage,'request_gate');
      assert.equal(collection.stop_reason,mode==='deny'?'provider_error':'timeout');
      assert.equal(collection.actions,1);
      assert.equal(collection.row_count,2);
      await assert.rejects(readFile(join(page.root,output)),{code:'ENOENT'});
    }
  });
