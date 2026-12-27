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
      const plan = { summary: { to_copy: 2 }, items: files.map(f=>({source_identity:f.id,action:'copy'})) };
      const report = {session_id:'synthetic-session',device_id:'mock', plan, errors:[], files_failed:0, files_copied:0, files_deleted:0, files_deduped:0};
      window.calls = [];
      window.__TAURI_INTERNALS__ = {
        transformCallback: () => 1, convertFileSrc: () => '', metadata: { currentWindow:{label:'main'} },
        invoke: async (cmd,args) => {
          window.calls.push({cmd, args});
          switch(cmd) {
            case 'get_app_info': return {default_dest:'C:/Test',state_db_path:'Test.db',autostart_enabled:false};
            case 'list_devices': return [phone];
            case 'list_device_files': return { device:phone, usb_mode_label:'Mock', files };
            case 'get_history': return [];
            case 'run_dry_run': return {tree_text:'Mock plan',report};
            case 'transfer_selected_files': return {...report,status:'interrupted'};
            case 'start_sync': return {...report,status:'completed',files_copied:2};
            case 'plugin:event|listen': return 1;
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
  } finally { await browser.close(); }
  if (failures) process.exitCode=1;
}
run().catch(e=>{console.error(e);process.exitCode=1;});