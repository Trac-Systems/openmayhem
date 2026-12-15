// Local UI regression fixture. No wallet, provider connection or paid action.
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { readFile } from 'node:fs/promises';
const require = createRequire(import.meta.url);
const { chromium } = require(process.env.MAYHEM_PLAYWRIGHT_MODULE || '@playwright/test');
const browser = await chromium.launch({ headless:true });
const source = path => readFile(new URL('../src/openai/proxy_setup' + path, import.meta.url), 'utf8');
try {
  for (const width of [390,1280]) {
    const page = await browser.newPage({ viewport:{ width,height:840 } });
    page.setDefaultTimeout(4000);
    const errors = [];
    page.on('pageerror', e => errors.push(e.message));
    let first = false, reads = 0;
    const membership = {served_context:4096,max_concurrency:1,accepted_rails:['fiat'],revision:1};
    const monitoring = { status:'checking', reason:'probe_budget_exhausted', age_ms:310,
      heartbeat:'published',free_slots:0,advertised_free_slots:0,throughput_remaining_ms:0,throughput_evidence:'stale',local_ready:false,
      command:'mayhem provider proxy setup probe-budget --name example --renew-every-seconds 30',
      probe_budget:{ used_attempts:5,max_attempts:5,remaining_by_budget:0,allocated_cost_microusd:0,
        max_cost_microusd:0,per_attempt_cost_microusd:0 } };
    const view = { monitoring, steps:[], connection:{id:'local',revision:1}, capabilities:{},
      selection:{upstream_model:'fixture',market:{action:'join_market'},membership,offers:[]} };
    const bootstrap = {network:{network_id:'test'},tokenizers:[],credential_references:[]};
    await page.route('**/*',async route=>{
      const req=route.request(), url=new URL(req.url());
      if (req.method()!=='GET'||url.hostname!=='127.0.0.1') {
        errors.push('unexpected request'); return route.abort();
      }
      if(url.pathname.endsWith('/setup/state')){
        reads++;
        return route.fulfill({json:first?{bootstrap}:{view}});
      }
      if(req.resourceType()==='document') return route.fulfill({contentType:'text/html',body:await source(first?'/bootstrap.html':'.html')});
      if(req.resourceType()==='script') return route.fulfill({contentType:'application/javascript',body:await source(first?'/bootstrap.js':'.js')});
      return route.fulfill({status:204});
    });
    const base='http://127.0.0.1/mayhem/dashboard/provider/setup';
    await page.goto(base);
    await page.locator('#monitoring code').waitFor();
    assert.match(await page.locator('#monitoring').innerText(),/does not refill/);
    await page.locator('#model').fill('keep-my-edits');
    Object.assign(monitoring,{status:'ready',reason:'ready',free_slots:1,advertised_free_slots:1,throughput_remaining_ms:46000,throughput_evidence:'fresh',command:null});
    Object.assign(monitoring.probe_budget,{used_attempts:6,renew_every_seconds:30,retry_after_ms:5000});
    await page.locator('[data-action="monitoring_refresh"]').click();
    await page.locator('#monitoring-summary').filter({hasText:'Ready'}).waitFor();
    assert.equal(await page.locator('#model').inputValue(),'keep-my-edits');
    assert.match(await page.locator('#monitoring').innerText(),/30 s/);
    assert.match(await page.locator('#monitoring').innerText(),/46 s/);
    assert.equal(await page.locator('#monitoring code').count(),0);
    first=true;
    await page.goto(base+'/new');
    const fill=async values=>{for(const [id,value] of Object.entries(values)) await page.locator('#'+id).fill(value);};
    const choose=async values=>{for(const [id,value] of Object.entries(values)) await page.locator('#'+id).selectOption(value);};
    await fill({'base-url':'https://example.invalid/v1/','model':'sample'});
    await choose({endpoint:'mayhem_decisions',network:'public',credential:'none'});
    await page.locator('#next-step').click();
    // Supply one synthetic catalog choice without opening a network connection.
    await page.locator('#family').evaluate(el=>el.add(new Option('Sample','sample')));
    await choose({family:'sample','market-action':'create'});
    await fill({'public-model':'sample',slug:'sample',context:'4096',concurrency:'1'});
    await page.locator('#next-step').click();
    await fill({rails:'fiat','per-request':'0','min-session':'0','decision-rate':'0.000001'});
    await choose({partial:'no',refused:'no',cancelled:'no',checkpoints:'no','hold-expiry':'none'});
    await page.locator('#next-step').click();
    await page.locator('#recovery').selectOption('yes');
    assert.equal(await page.locator('#renew').inputValue(),'');
    await page.locator('#attempts').fill('5');
    await page.locator('#renew').selectOption('yes');
    assert.equal(await page.locator('#renew-every').inputValue(),'30');
    await page.locator('#renew-every').fill('14');
    assert.equal(await page.locator('#renew-every').evaluate(el=>el.validity.valid),false);
    await page.locator('#renew-every').fill('30');
    await page.locator('#cost').fill('0.01');
    await page.locator('#attempt-cost').fill('0.005');
    assert.match(await page.locator('#budget-note').innerText(),/only 2 metered/);
    await page.locator('#recovery').selectOption('no');
    assert.ok(await page.locator('#renew-every').isDisabled());
    assert.equal(reads,3);
    assert.deepEqual(errors,[]);
    await page.close();
    console.log('Monitoring controls passed at width',width);
  }
} finally { await browser.close(); }
