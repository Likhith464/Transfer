const {spawnSync}=require("node:child_process");
const fs=require("node:fs");
const {DatabaseSync}=require('node:sqlite');
const assert=require('node:assert/strict');
const dir=fs.mkdtempSync('target/cli-review-');
const dbfile=dir+'/test.db';
function cli(args,code=0) {
  const r=spawnSync('target/debug/usb-sync.exe',['--state-db',dbfile,'--json',...args],{encoding:'utf8'});
  assert.equal(r.status,code, r.stderr || String(r.error));
  return JSON.parse(r.stdout);
}
assert.deepEqual(cli(['status']).sessions,[]);
console.log("PASS empty status JSON");
const db=new DatabaseSync(dbfile);
const hash='af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262';
db.exec("INSERT INTO devices(device_id,display_name,preferred_transport,last_mode,first_seen_at,last_seen_at) VALUES ('fake','fake','adb','adb',1,1)");
db.prepare("INSERT INTO content_blobs VALUES(?,0,'empty.jpg',?,'photo','unsorted',NULL,'fake',1,NULL)").run(Buffer.from(hash,'hex'),dir);
db.prepare("INSERT INTO blob_locations VALUES(?,?,'empty.jpg',NULL,NULL)").run(Buffer.from(hash,'hex'),dir);
db.close();
const verify=['verify','--dest',dir,'--rehash'];
assert.deepEqual(cli(verify,1).missing,['empty.jpg']);
console.log("PASS missing file returns JSON and nonzero");
fs.writeFileSync(dir+'/empty.jpg','');
assert.equal(cli(verify).ok,1);
console.log("PASS indexed file full hash check");
fs.writeFileSync(dir+'/empty.jpg','different');
assert.deepEqual(cli(verify,1).mismatched,['empty.jpg']);
console.log("PASS mismatched hash returns JSON and nonzero");
