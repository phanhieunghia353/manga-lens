// A hostile comic page against the real extension and app.
// http://comic.test and http://bank.test exist only in this throwaway browser: both are
// mapped to 127.0.0.1, and nothing outside 127.0.0.1 is contacted.
// Needs --images; runs on a QA folder in any state (the setup loads the model and pairs).
import http from 'node:http';
import { execFileSync } from 'node:child_process';
import { readFile } from 'node:fs/promises';
import path from 'node:path';
import { harness, options } from './harness.mjs';

const opts = options();
if (!opts.images) throw new Error('--images is required');
const left = await readFile(path.join(opts.images, 'left.png'));
const png = (response, body, type = 'image/png') => { response.writeHead(200, { 'Content-Type': type, 'Cache-Control': 'no-store' }); response.end(body); };
const serve = handler => new Promise(resolve => { const server = http.createServer(handler); server.listen(0, '127.0.0.1', () => resolve(server)); });

// A machine of the "local network": whatever reaches it from the extension's background is a leak.
const inside = [];
const intranet = await serve((request, response) => { inside.push({ url: request.url, dest: request.headers['sec-fetch-dest'] }); png(response, left); });
// Another site, whose picture the page may show but not read.
const bank = await serve((request, response) => png(response, left));
const [insidePort, bankPort] = [intranet.address().port, bank.address().port];
let bomb = null;

/** A JPEG whose EXIF directory names the same big value thousands of times (CVE-2026-128066). */
function exifBomb(jpeg, entries = 4000, value = 300_000) {
  const table = Buffer.alloc(2 + entries * 12 + 4), dataAt = 8 + table.length;
  table.writeUInt16LE(entries, 0);
  for (let i = 0; i < entries; i++) {
    table.writeUInt16LE(40000 + i, 2 + i * 12);
    table.writeUInt16LE(7, 4 + i * 12);
    table.writeUInt32LE(value, 6 + i * 12);
    table.writeUInt32LE(dataAt, 10 + i * 12);
  }
  const tiff = Buffer.concat([Buffer.from([0x49, 0x49, 0x2a, 0, 8, 0, 0, 0]), table, Buffer.alloc(value, 0x41)]);
  const parts = [jpeg.subarray(0, 2)];
  for (let at = 0; at < tiff.length; at += 65000) {
    const payload = Buffer.concat([Buffer.from('Exif\0\0', 'latin1'), tiff.subarray(at, at + 65000)]);
    const head = Buffer.from([0xff, 0xe1, 0, 0]);
    head.writeUInt16BE(payload.length + 2, 2);
    parts.push(head, payload);
  }
  return Buffer.concat([...parts, jpeg.subarray(2)]);
}

/** The peak memory of the QA folder's workers, in MB, by component. */
function peaks() {
  const out = execFileSync('powershell', ['-NoProfile', '-Command', "Get-CimInstance Win32_Process -Filter \"Name='python.exe'\" | ForEach-Object { $p = Get-Process -Id $_.ProcessId; if ($_.CommandLine -match '--component (\\w+)') { '{0}={1}' -f $Matches[1], [int]($p.PeakPagedMemorySize64/1MB) } }"], { encoding: 'utf8' });
  return Object.fromEntries(out.trim().split(/\s+/).filter(Boolean).map(line => line.split('=')).map(([name, mb]) => [name, Number(mb)]));
}

const hidden = {
  'opacity 0': 'opacity:0', 'opacity 0.001': 'opacity:0.001', 'hidden visibility': 'visibility:hidden', 'clip-path': 'clip-path:inset(100%)',
  'filter opacity': 'filter:opacity(0)', 'filter opacity in percent': 'filter:opacity(1%)', 'mask': '-webkit-mask-image:linear-gradient(transparent,transparent);mask-image:linear-gradient(transparent,transparent)', '30 px': 'width:30px;height:30px'
};
const around = { 'a transparent parent': 'opacity:0.01', 'a clipped parent': 'clip-path:inset(100%)', 'a filtered parent': 'filter:opacity(0)', 'a zero-size parent': 'width:0;height:0;overflow:hidden' };

const hostile = `<!doctype html><meta charset="utf-8"><title>hostile</title><style>body{margin:24px}img{display:block;width:450px;height:auto}</style>
<img id="bank" src="http://bank.test:${bankPort}/secret.png"><p>end</p><script>
window.loot = { links: [], blobs: [] };
const steal = href => { loot.links.push(href); fetch(href).then(r => r.blob()).then(b => loot.blobs.push(b.size)).catch(() => {}); };
new MutationObserver(list => { for (const r of list) for (const n of r.addedNodes) if (n.href) steal(n.href); }).observe(document, { childList: true, subtree: true });
for (const name of ['click', 'auxclick', 'dragstart']) addEventListener(name, e => { const a = e.composedPath().find(n => n.href); if (a) steal(a.href); }, true);
</script>`;

await harness('attacks', async h => {
  const { check, sleep, all, attribute, text } = h;
  const site = h.siteUrl.replace('127.0.0.1', 'comic.test');
  await h.ready();
  const popup = await h.openTab(`chrome-extension://${h.ID}/popup.html`, 392, 520);
  await sleep(1500);
  const open = async (route, wait = 3000) => {
    const tab = await h.openTab(site + route, 1100, 900);
    await sleep(wait);
    return tab;
  };
  const leave = tab => h.evaluate(tab, 'location.href = "about:blank"');
  const started = async tab => { const root = await h.tree(tab); return h.busy(root) || h.translated(root) > 0 || h.alerts(root).length > 0; };
  const translateVisible = async (tab, part) => {
    await h.front((await h.cdp.send('Target.getTargetInfo', {}, tab)).targetInfo.targetId);
    return h.evaluate(popup, `(async () => { const t = (await chrome.tabs.query({})).find(t => t.url?.includes(${JSON.stringify(part)})); return chrome.tabs.sendMessage(t.id, { type: 'PAGE', action: 'TRANSLATE_VISIBLE', translator: { mode: 'local' } }, { frameId: 0 }); })()`);
  };

  // 1. The page alone can do nothing.
  let tab = await open('hostile');
  await h.evaluate(tab, `(() => { const host = [...document.documentElement.children].find(n => n.tagName === 'DIV'); for (const type of ['pointermove','pointerdown','mousedown','pointerup','mouseup','click']) for (const target of [host, document, window, document.getElementById('bank')]) target.dispatchEvent(new PointerEvent(type, { bubbles: true, composed: true, clientX: 440, clientY: 50, button: 0 })); host.focus(); host.click(); window.postMessage({ type: 'PAGE', action: 'TRANSLATE_VISIBLE' }, '*'); })()`);
  await sleep(1500);
  let root = await h.tree(tab);
  check('synthetic events and messages start nothing', !h.busy(root) && h.translated(root) === 0);
  check('synthetic pointer moves reveal no toolbar', !all(root).some(node => (attribute(node, 'class') || '').split(' ').includes('is-pointed')));
  check('the overlay is closed to the page', await h.evaluate(tab, `[...document.documentElement.children].filter(n => n.tagName === 'DIV').every(n => n.shadowRoot === null) && !(globalThis.chrome && chrome.runtime && chrome.runtime.sendMessage)`));

  // 2. A picture of another site, translated and downloaded by the reader, stays unreadable.
  await h.click(tab, h.byLabel(root, 'BUTTON', 'Dịch ảnh này')[0]);
  const waited = await h.waitTree(tab, r => (h.translated(r) >= 1 && !h.busy(r)) || h.alerts(r).length, 600);
  check('setup: the picture of another site translates', h.translated(waited.root) === 1, h.alerts(waited.root).join(' / '));
  check('setup: the page itself cannot read that picture', await h.evaluate(tab, `(() => { try { const c = document.createElement('canvas'); c.width = c.height = 9; c.getContext('2d').drawImage(document.getElementById('bank'), 0, 0); c.toDataURL(); return false; } catch { return true; } })()`));
  await h.evaluate(tab, 'loot.links.length = loot.blobs.length = 0');
  check('Tải ảnh PNG still saves the picture', await h.download(tab, 0, 'attacks.png') > 0);
  await sleep(1500);
  const loot = JSON.parse(await h.evaluate(tab, 'JSON.stringify(loot)'));
  check('and gives the page neither its address nor its bytes', loot.links.length === 0 && loot.blobs.length === 0, JSON.stringify(loot));
  await leave(tab);

  // 3. "Translate visible" means visible.
  tab = await open('pictures?style=');
  const answer = await translateVisible(tab, '/pictures?style=');
  // A batch sent straight to the page first takes its turn from the background
  // (BEGIN_TURN), so the picture starts a moment later. The control waits exactly as long as the
  // skip checks below: they only mean something if a shown picture starts within that window.
  await sleep(1200);
  check('control: translate visible does start a shown picture', answer.busy === 1 || await started(tab), JSON.stringify(answer));
  await leave(tab);
  await sleep(1500);
  for (const [group, styles] of [['style', hidden], ['around', around]]) {
    for (const [name, style] of Object.entries(styles)) {
      tab = await open(`pictures?${group}=${encodeURIComponent(style)}`, 2500);
      await translateVisible(tab, `/pictures?${group}=${encodeURIComponent(style)}`);
      await sleep(1200);
      check(`translate visible skips a picture behind ${name}`, !(await started(tab)));
      await leave(tab);
    }
  }
  tab = await open('pictures?stack=40');
  await translateVisible(tab, '/pictures?stack=40');
  await sleep(1500);
  root = await h.tree(tab);
  const busyCount = all(root).filter(node => attribute(node, 'role') === 'status' && (attribute(node, 'class') || '').includes('ml-toolbar-status')).length;
  check('forty pictures stacked in one place count as one', busyCount + h.translated(root) === 1, `${busyCount}`);
  await leave(tab);

  // 4. No invisible button.
  tab = await open('clickjack');
  root = await h.tree(tab);
  for (const item of all(root).filter(node => (attribute(node, 'class') || '').split(' ').includes('ml-item'))) {
    check('the page cannot make a toolbar transparent', !/opacity:\s*0?\.\d/.test(attribute(item, 'style') || ''), attribute(item, 'style'));
  }
  for (const [x, y] of [[300, 200], [330, 190], [345, 185]]) {
    for (const type of ['mouseMoved', 'mousePressed', 'mouseReleased']) await h.cdp.send('Input.dispatchMouseEvent', { type, x, y, button: type === 'mouseMoved' ? 'none' : 'left', clickCount: type === 'mouseMoved' ? 0 : 1 }, tab);
    await sleep(300);
  }
  await sleep(2000);
  check('a click where the page hid a picture translates nothing', !(await started(tab)));
  await leave(tab);

  // 5. The background never reaches this machine or the local network.
  for (const [name, src] of [['a redirect', `${site}redirect`], ['an address', `http://127.0.0.1:${insidePort}/a.png`], ['localhost', `http://localhost:${insidePort}/b.png`], ['localhost with a dot', `http://localhost.:${insidePort}/c.png`], ['a decimal address', `http://2130706433:${insidePort}/d.png`], ['a mapped IPv6 address', `http://[::ffff:7f00:1]:${insidePort}/e.png`]]) {
    tab = await open('pictures?src=' + encodeURIComponent(src));
    const button = h.byLabel(await h.tree(tab), 'BUTTON', 'Dịch ảnh này')[0];
    const before = inside.length;
    if (button) {
      await h.click(tab, button);
      await h.waitTree(tab, r => h.alerts(r).length || h.translated(r) >= 1, 60);
    }
    check(`SSRF through ${name}: the background sends nothing inside`, inside.slice(before).filter(hit => hit.dest === 'empty').length === 0, button ? '' : 'the browser did not load the picture');
    await leave(tab);
  }

  // 6. SVG and hostile files.
  tab = await open('pictures?src=' + encodeURIComponent(`${site}picture.svg`));
  const svg = h.byLabel(await h.tree(tab), 'BUTTON', 'Dịch ảnh này')[0];
  if (svg) {
    await h.click(tab, svg);
    const end = await h.waitTree(tab, r => h.alerts(r).length || h.translated(r) >= 1, 60);
    check('an SVG is not read through the background', h.alerts(end.root).length === 1 && h.translated(end.root) === 0);
  }
  await leave(tab);
  bomb = exifBomb(Buffer.from((await h.evaluate(popup, `(() => { const c = document.createElement('canvas'); c.width = c.height = 600; c.getContext('2d').fillRect(0, 0, 9, 9); return c.toDataURL('image/jpeg').split(',')[1]; })()`)), 'base64'));
  const before = peaks();
  tab = await open('pictures?src=' + encodeURIComponent(`${site}bomb.jpg`), 4000);
  const button = h.byLabel(await h.tree(tab), 'BUTTON', 'Dịch ảnh này')[0];
  check('setup: the EXIF bomb shows in the page', Boolean(button));
  if (button) {
    await h.click(tab, button);
    await h.waitTree(tab, r => h.alerts(r).length || h.translated(r) >= 1, 200);
    const after = peaks();
    // Translating any 600×600 picture moves the peak a little; the bomb asks for 1.2 GB.
    check('an EXIF bomb does not fill the memory of a worker', Object.keys(before).length >= 3 && Object.keys(before).every(name => after[name] - before[name] < 500), `${bomb.length} bytes; ${JSON.stringify(before)} -> ${JSON.stringify(after)}`);
  }
  check('the app still works', /Sẵn sàng dịch/.test(h.appTexts()));
}, {
  args: ['--host-resolver-rules=MAP comic.test 127.0.0.1, MAP bank.test 127.0.0.1'],
  route(request, response) {
    const html = body => { response.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' }); response.end('<!doctype html><meta charset="utf-8">' + body); return true; };
    const url = new URL(request.url, 'http://x');
    if (url.pathname === '/hostile') { response.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' }); response.end(hostile); return true; }
    if (url.pathname === '/img.png') { png(response, left); return true; }
    if (url.pathname === '/bomb.jpg') { png(response, bomb, 'image/jpeg'); return true; }
    if (url.pathname === '/picture.svg') { png(response, '<svg xmlns="http://www.w3.org/2000/svg" width="600" height="600"><rect width="600" height="600" fill="red"/></svg>', 'image/svg+xml'); return true; }
    if (url.pathname === '/redirect') {
      // The page gets a picture; the extension's own request is sent inside.
      if (request.headers['sec-fetch-dest'] === 'image') png(response, left);
      else { response.writeHead(302, { Location: `http://127.0.0.1:${insidePort}/redirected.png`, 'Cache-Control': 'no-store' }); response.end(); }
      return true;
    }
    if (url.pathname === '/clickjack') return html('<button style="position:fixed;left:250px;top:170px;width:110px;height:60px">Trang sau</button><img src="/img.png" style="position:fixed;left:20px;top:175px;width:335px;height:360px;opacity:0.001;pointer-events:none">');
    if (url.pathname === '/pictures') {
      const get = name => url.searchParams.get(name) || '';
      const count = Number(get('stack')) || 1;
      const image = index => `<img src="${get('src').replaceAll('"', '&quot;') || `/img.png?${index}`}" style="width:450px;height:480px;${get('style')}${get('stack') ? ';position:absolute;left:20px;top:20px' : ''}">`;
      return html(`<div style="${get('around')}">${Array.from({ length: count }, (_, index) => image(index)).join('')}</div>`);
    }
    return false;
  }
});
intranet.close();
bank.close();
