// node scripts/pack.cjs   -> pack/{renderer,app,tauri.pack.json}: what the app window embeds and the files installed next to the exe.
const fs = require('fs'), path = require('path');
const ROOT = path.join(__dirname, '..'), OUT = path.join(ROOT, 'pack'), APP = path.join(OUT, 'app');
const FILES = ['rust-host/shim.js', 'rust-host/codec.cjs', 'preload.cjs', 'backtest-lab-preload.cjs', 'vault-preload.cjs', 'history-packs.json', 'macro-world.json',
  'shelf-catalog.json', 'update-config.json', 'brokers', 'assets', 'renderer', 'LICENSE', 'LICENSING.md', 'NOTICE', 'LICENSES'];
fs.rmSync(OUT, { recursive: true, force: true });
fs.cpSync(path.join(ROOT, 'renderer'), path.join(OUT, 'renderer'), { recursive: true });
for (const f of FILES) fs.cpSync(path.join(ROOT, f), path.join(APP, f), { recursive: true });
fs.cpSync(path.join(ROOT, 'assets/app.ico'), path.join(APP, 'rust-host/resources/app.ico'));
fs.writeFileSync(path.join(APP, '.penny-app'), 'Penny Chart app folder\n');
const p = f => path.join(ROOT, f).replace(/\\/g, '/');
fs.writeFileSync(path.join(OUT, 'tauri.pack.json'), JSON.stringify({
  build: { frontendDist: '../pack/renderer' /* from src-tauri; an absolute 'C:\\...' would be read as a web address */ },
  bundle: { active: true, targets: ['nsis'], resources: { [APP.replace(/\\/g, '/') + '/']: 'app/' }, publisher: 'Penny Chart', shortDescription: 'Penny Chart',
    windows: { webviewInstallMode: { type: 'downloadBootstrapper' }, nsis: { installMode: 'currentUser', languages: ['Korean', 'English'], displayLanguageSelector: false, installerIcon: p('assets/app.ico'), installerHooks: p('assets/nsis-hooks.nsh') } } },
}, null, 2));
console.log('packed: ' + OUT);
