// Run after building apps/desktop. Playwright and Chrome must already be available.
const { chromium } = require('playwright');
const path = require('node:path');
const assert = require('node:assert/strict');
const root = path.resolve(__dirname, '../apps/desktop/dist');

async function run() {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  let failures = 0;
  try {
    const page = await browser.newPage({ viewport: {width: 1360, height: 940} });
    page.setDefaultTimeout(3500);
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    await page.route('**/*', route => {
      const url = new URL(route.request().url());
      if (url.origin !== 'http://transfer.test') return route.abort();
      const file = path.resolve(root, '.' + (url.pathname === '/' ? '/index.html' : url.pathname));
      if (!file.startsWith(root + path.sep) || !require('node:fs').existsSync(file)) return route.fulfill({status:404});
      return route.fulfill({ path: file });
    });
    await page.addInitScript(() => {
      const phone = { id: 'mock', display_name: 'Test phone', auth_state: 'ready', mode: 'adb', transport: 'adb' };
      const files = ['a','b'].map(id => ({id, name:id+'.jpg', rel_path:'DCIM/'+id+'.jpg', size_bytes:8,
        category:'Photos', already_synced:false, mime_kind:'image', date_taken:'2026-12-27'}));
      if (localStorage.getItem('manyFiles')) {
        for (let i=0;i<240;i++) files.push({...files[0],id:'item'+i,name:'photo'+i+'.jpg'});
      }
      const plan = { summary: { to_copy: 2 }, items: files.map(f=>({source_identity:f.id,action:'copy'})) };
      const report = {session_id:'synthetic-session',device_id:'mock', plan, errors:[], files_failed:0, files_copied:0, files_deleted:0, files_deduped:0};
      window.calls = [];
      const callbacks = [];
      const handlers = {};
      window.emitTestEvent = (name,payload) => handlers[name]({payload});
      window.__TAURI_INTERNALS__ = {
        transformCallback: fn => callbacks.push(fn) - 1, convertFileSrc: () => '', metadata: { currentWindow:{label:'main'} },
        invoke: async (cmd,args) => {
          window.calls.push({cmd, args});
          switch(cmd) {
            case 'get_app_info': return {default_dest:localStorage.getItem('dest') || 'C:/Test',state_db_path:'Test.db',autostart_enabled:false};
            case 'list_devices': return [phone];
            case 'list_device_files': return { device:phone, usb_mode_label:'Mock', files };
            case 'get_history': return [];
            case 'run_dry_run': return {tree_text:'Mock plan',report};
            case 'transfer_selected_files': return {...report,status:'interrupted'};
            case 'start_sync': return {...report,status:'completed',files_copied:2};
            case 'plugin:event|listen': handlers[args.event] = callbacks[args.handler]; return 1;
            case 'save_destination': localStorage.setItem('dest',args.destination); return;
            case 'plugin:dialog|open': return 'D:/Picked';
            default: return null;
          }
        }
      };
    });
    const btn = name => page.getByRole('button',{name,exact:true});
    const click = name => btn(name).click();
    const select = () => click('Select a.jpg');
    const bulk = async () => {
      await click('Sync All'); await click('Cut / Move files'); await click('Generate Dry-Run Tree');
      await page.locator('.check-row input').check();
    };
    async function test(name, fn) {
      try {
        await page.goto('http://transfer.test/');
        await btn('Select a.jpg').waitFor();
        await fn();
        assert.deepEqual(errors.splice(0), []);
        console.log('PASS',name);
      } catch(e) { failures++; console.log('FAIL',name,e.message.slice(0,260)); }
      finally { await page.evaluate(()=>localStorage.clear()); }
    }
    await test('selection change clears Cut approval',async()=>{
      await select(); await click('Cut'); await page.locator('.cut-confirm input').check();
      await click('Select b.jpg');
      assert.equal(await btn('Transfer Selected').isDisabled(),true);
    });
    await test('cancelled batch keeps selection without a synced badge',async()=>{
      await select(); await click('Transfer Selected');
      await page.waitForFunction(()=>window.calls.some(c=>c.cmd==='transfer_selected_files'));
      await page.waitForTimeout(100);
      assert.equal(await page.locator('.synced-dot').count(),0);
      assert.equal(await btn('Transfer Selected').isVisible(),true);
    });
    await test('destination edit invalidates reviewed plan',async()=>{
      await bulk();
      await page.locator('.field-row input').fill('C:/Other');
      assert.equal(await page.getByText('Mock plan').count(),0);
      await page.waitForFunction(()=>localStorage.getItem('dest')==='C:/Other');
    });
    await test('Cut approval cannot carry from Sync All into Browse',async()=>{
      await bulk(); await click('Browse'); await select();
      assert.equal(await btn('Transfer Selected').isDisabled(),true);
    });
    await test('bulk request binds reviewed device and IDs',async()=>{
      await bulk(); await page.getByText('Start Sync All', {exact:false}).click();
      await page.waitForFunction(()=>window.calls.some(c=>c.cmd==='start_sync'));
      const req=await page.evaluate(()=>window.calls.find(c=>c.cmd==='start_sync').args.request);
      assert.equal(req.device_id,'mock'); assert.deepEqual(req.reviewed_ids,['a','b']);
    });
    await test('no duplicate caption controls in the webview',async()=>{
      assert.equal(await page.locator('.windowbuttons').count(),0);
      assert.equal(require('../apps/desktop/src-tauri/tauri.conf.json').app.windows[0].decorations,true);
    });
    await test('Explorer opens by completed session without a caller path',async()=>{
      await click('Sync All'); await click('Generate Dry-Run Tree');
      await page.getByText('Start Sync All', {exact:false}).click();
      await click('Open Folder in Explorer');
      const calls=await page.evaluate(()=>window.calls.filter(c=>c.cmd==='open_transfer_folder'||c.cmd==='plugin:opener|open_path'));
      assert.deepEqual(calls,[{cmd:'open_transfer_folder',args:{sessionId:'synthetic-session'}}]);
    });
    await test('initial browse uses the configured library',async()=>{
      const dest=await page.evaluate(()=>window.calls.find(c=>c.cmd==='list_device_files').args.dest);
      assert.equal(dest,'C:/Test');
    });
    await test('typed library and picked folder survive reload', async()=>{
      await click('Sync All');
      await page.locator('.field-row input').fill('D:/Pictures 2026');
      await page.waitForFunction(()=>localStorage.getItem('dest')==='D:/Pictures 2026');
      await page.reload(); await btn('Select a.jpg').waitFor(); await click('Sync All');
      assert.equal(await page.locator('.field-row input').inputValue(),'D:/Pictures 2026');
      await page.locator('.field-row button').click();
      await page.waitForFunction(()=>localStorage.getItem('dest')==='D:/Picked');
      await page.reload(); await btn('Select a.jpg').waitFor(); await select();
      assert.equal(await page.locator('.dest-mini').inputValue(),'D:/Picked');
      await page.locator('.dest-mini').fill('E:/Archive');
      await page.waitForFunction(()=>localStorage.getItem('dest')==='E:/Archive');
      await page.reload(); await btn('Select a.jpg').waitFor(); await click('Sync All');
      assert.equal(await page.locator('.field-row input').inputValue(),'E:/Archive');
    });
    await test('scrolling and overscroll stay inside the file pane',async()=>{
      await page.evaluate(()=>localStorage.setItem('manyFiles','yes'));
      await page.reload();
      await btn('Select a.jpg').waitFor();
      const pane=page.locator('.browser-main');
      const pinned=async()=>{
        assert.equal(await page.evaluate(()=>window.scrollY),0);
        assert.equal(await page.locator('.shell').evaluate(el=>el.getBoundingClientRect().top),0);
        assert.equal(await page.locator('header').evaluate(el=>el.getBoundingClientRect().top),1);
      };
      for(const [width,height] of [[1920,1000],[680,580]]){
        await page.setViewportSize({width,height});
        await page.mouse.move(width-40, height-100);
        for(const view of ['Grid','List']){
          await click(view);
          await page.mouse.move(width-40, height-100);
          await page.mouse.wheel(0,30000);
          await page.waitForFunction(()=>document.querySelector('.browser-main').scrollTop>0);
          await pinned();
          await page.mouse.wheel(0,-30000);
          await page.waitForFunction(()=>document.querySelector('.browser-main').scrollTop===0);
          await page.mouse.wheel(0,-1200);
          await page.waitForTimeout(70);
          await pinned();
        }
      }
      await page.setViewportSize({width:1360,height:940});
      assert.equal(await pane.evaluate(el=>getComputedStyle(el).overscrollBehaviorY),'none');
      assert.equal(await page.evaluate(()=>getComputedStyle(document.documentElement).overscrollBehaviorY),'none');
    });
    await test('device popup exits after 30 seconds and resets on replacement',async()=>{
      await page.clock.install();
      const notify=()=>page.evaluate(()=>window.emitTestEvent('usb-device-ready',{device_id:'mock',device_name:'Fixture',new_items:2}));
      await notify(); await page.locator('.popup').waitFor();
      await page.clock.fastForward(20_000);
      await notify(); await page.waitForTimeout(60);
      await page.clock.fastForward(29_000);
      assert.equal(await page.locator('.popup:not(.popup-leaving)').count(),1);
      await page.clock.fastForward(1_050);
      await page.locator('.popup-leaving').waitFor({state:'attached'});
      await page.clock.fastForward(500);
      await page.locator('.popup').waitFor({state:'detached'});
      await notify(); await click('Dismiss');
      assert.equal(await page.locator('.popup').count(),0);
    });
  } finally { await browser.close(); }
  if (failures) process.exitCode=1;
}
run().catch(e=>{console.error(e);process.exitCode=1;});