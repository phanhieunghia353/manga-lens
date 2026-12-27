// Shared parts of the QA flows in tests/qa (see README.md there): a throwaway
// Edge/Chrome profile with the extension of a QA folder, a local comic page,
// DevTools over Node's own WebSocket, and the app driven through app.ps1.
// DevTools and the page listen on 127.0.0.1 only; the user's browser profile
// and any other Manga Lens are never touched.
import { spawn, execFileSync } from 'node:child_process';
import http from 'node:http';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

export const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const here = path.dirname(fileURLToPath(import.meta.url));

/** `--browser <exe> --app <Manga-Lens-Local> --out <folder> [--gguf <file>] [--images <folder>]` */
export function options() {
  const { values } = parseArgs({ options: { browser: { type: 'string' }, app: { type: 'string' }, out: { type: 'string' }, gguf: { type: 'string' }, images: { type: 'string' }, fault: { type: 'string' } } });
  for (const name of ['browser', 'app', 'out']) if (!values[name]) throw new Error(`--${name} is required (see tests/qa/README.md)`);
  // The browser resolves its profile and extension folders from its own
  // folder, not from here: every path is made absolute.
  const local = path.resolve(values.app);
  return {
    browser: values.browser,
    local,
    exe: path.join(local, 'MangaLens.exe'),
    appData: path.join(local, 'app'),
    extension: path.join(local, 'app', 'dist', 'chromium'),
    out: path.resolve(values.out),
    fault: values.fault,
    gguf: values.gguf && path.resolve(values.gguf),
    images: values.images && path.resolve(values.images)
  };
}

class Cdp {
  constructor(url) {
    this.socket = new WebSocket(url);
    this.next = 0;
    this.waiting = new Map();
    this.socket.addEventListener('message', event => {
      const data = JSON.parse(event.data);
      const entry = this.waiting.get(data.id);
      if (!entry) return;
      this.waiting.delete(data.id);
      if (data.error) entry.reject(new Error(`${entry.method}: ${data.error.message}`)); else entry.resolve(data.result);
    });
    this.open = new Promise((resolve, reject) => { this.socket.addEventListener('open', resolve); this.socket.addEventListener('error', reject); });
  }
  send(method, params = {}, sessionId) {
    const id = ++this.next;
    return new Promise((resolve, reject) => {
      // A page that never answers (a hung evaluate) must fail the flow, not stall it.
      const timer = setTimeout(() => { this.waiting.delete(id); reject(new Error(`${method}: no answer in 90 s`)); }, 90_000);
      const done = fn => value => { clearTimeout(timer); fn(value); };
      this.waiting.set(id, { resolve: done(resolve), reject: done(reject), method });
      this.socket.send(JSON.stringify({ id, method, params, ...(sessionId ? { sessionId } : {}) }));
    });
  }
}

/** Every node, closed shadow roots included (DevTools sees through them). */
export function* walk(node) {
  yield node;
  for (const child of [...(node.children || []), ...(node.shadowRoots || []), ...(node.contentDocument ? [node.contentDocument] : [])]) yield* walk(child);
}
export const all = root => [...walk(root)];
export const attribute = (node, name) => { const list = node.attributes || []; const index = list.indexOf(name); return index >= 0 ? list[index + 1] : undefined; };
export const text = node => [...walk(node)].filter(item => item.nodeType === 3).map(item => item.nodeValue).join('');
export const byLabel = (root, name, label) => all(root).filter(node => node.nodeName === name && attribute(node, 'aria-label') === label);

/** Runs app.ps1 on the app this run started: `start <exe>` first, then any other command. */
export function appRunner() {
  const appRun = (...args) => {
    // A new start forgets the app of an earlier one; a failed start ends the run
    // (every later call would have no app of its own to act on).
    if (args[0] === 'start') { delete process.env.MANGA_LENS_QA_PID; delete process.env.MANGA_LENS_QA_START; }
    let output;
    // `wait <pattern> <seconds>` may take its whole time; every other command is quick.
    const limit = args[0] === 'wait' ? ((Number(args[2]) || 60) + 60) * 1000 : 120_000;
    try { output = execFileSync('powershell', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', path.join(here, 'app.ps1'), ...args], { encoding: 'utf8', timeout: limit }).trim(); }
    catch (error) {
      const failure = 'app.ps1 failed: ' + String(error.stdout || error.message).split(/\r?\n/).filter(Boolean).slice(-3).join(' ');
      if (args[0] === 'start') throw new Error(failure);
      return failure;
    }
    // Every later app.ps1 call acts only on the app this run started (another
    // Manga Lens window, such as the user's own, may be open): its PID and its
    // start time, since Windows can reuse a PID once that process has ended.
    if (args[0] === 'start') {
      const started = /started pid (\d+) at (\d+)/.exec(output);
      if (!started) throw new Error('the app did not start: ' + output);
      process.env.MANGA_LENS_QA_PID = started[1];
      process.env.MANGA_LENS_QA_START = started[2];
    }
    return output;
  };
  return appRun;
}

/** The app in Vietnamese with its guide closed and its models running: the GGUF
    is picked and loaded when the app has none yet. */
export async function prepareApp(appRun, opts, check) {
  let texts = appRun('texts');
  if (/Bước 1 \/ 4|Step 1 of 4/.test(texts)) {
    console.log(appRun('press', 'Ti*ng Vi*t'));
    await sleep(800);
    console.log(appRun('press', 'B* qua h*ng d*n'));
  } else if (/\| Models \|/.test(texts)) {
    console.log(appRun('press', 'Language & theme'));
    console.log(appRun('press', 'Ti*ng Vi*t'));
  }
  await sleep(800);
  texts = appRun('texts');
  // No model yet: pick it and save. A saved model is loading already: wait.
  if (/Chọn model dịch để bắt đầu/.test(texts)) {
    if (!opts.gguf) throw new Error('--gguf is required: the app has no translation model yet');
    console.log(appRun('pick', opts.gguf).slice(0, 100));
    console.log(appRun('press', 'L*u v* n*p model'));
  }
  if (!/Sẵn sàng dịch/.test(texts)) console.log(appRun('wait', 'S*n s*ng d*ch', 600));
  check('setup: the app runs in Vietnamese with its models', /Sẵn sàng dịch/.test(appRun('texts')));
}

/** The code the app's pairing bar shows (12 letters in groups of four), or ''. */
export const pairingCode = texts => (texts.match(/(?:gõ mã|type the code) ([2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4})/) || [])[1] || '';

/** Starts the browser and the page; `run(h)` does the flow; results go to `<out>/results.json`.
    `extra.args`: more browser arguments; `extra.route(request, response)`: pages of the flow's own (true when answered). */
export async function harness(name, run, extra = {}) {
  const opts = options();
  // A folder of this run's own: nothing already in --out is ever removed.
  await mkdir(opts.out, { recursive: true });
  const profile = await mkdtemp(path.join(opts.out, 'profile-'));
  const results = [];
  // Each result carries its local time, to match a failure with what happened on
  // the machine then (charger, display, sleep) in the Windows event log.
  const check = (label, ok, detail = '') => {
    const at = new Date().toTimeString().slice(0, 8);
    results.push({ name: label, ok, detail, at });
    console.log(`${at} ${ok ? 'ok  ' : 'FAIL'} ${label}${detail ? ` — ${detail}` : ''}`);
  };

  // The comic page: tests/fixtures/reader.png, or full/left/right.png from --images
  // (one page and its two halves, for the image panel).
  const images = opts.images
    ? Object.fromEntries(await Promise.all(['full', 'left', 'right'].map(async file => [`/${file}.png`, await readFile(path.join(opts.images, `${file}.png`))])))
    : { '/full.png': await readFile(path.join(here, '..', 'fixtures', 'reader.png')) };
  const site = http.createServer((request, response) => {
    if (extra.route?.(request, response)) return;
    if (images[request.url]) { response.writeHead(200, { 'Content-Type': 'image/png' }); return response.end(images[request.url]); }
    response.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
    const tags = Object.keys(images).map((src, index) => `<img${index ? ' class="half"' : ''} src="${src}" alt="Trang ${index + 1}">`).join('');
    response.end(`<!doctype html><meta charset="utf-8"><title>Manga Lens QA</title><style>body{margin:24px;background:#e8e6e1;font:14px sans-serif}img{display:block;width:900px;height:auto;margin-bottom:24px}img.half{width:450px}</style>${tags}`);
  });
  await new Promise(resolve => site.listen(0, '127.0.0.1', resolve));
  const siteUrl = `http://127.0.0.1:${site.address().port}/`;

  const appRun = appRunner();

  // The app first, so that the welcome page finds it; closed again at the end.
  console.log(appRun('start', opts.exe));
  await sleep(4000);
  const child = spawn(opts.browser, [`--user-data-dir=${profile}`, '--headless=new', '--remote-debugging-address=127.0.0.1', '--remote-debugging-port=0',
    '--no-first-run', ...(extra.args || []), '--no-default-browser-check', '--disable-sync', `--load-extension=${opts.extension}`, '--window-size=1100,900', 'about:blank'], { stdio: 'ignore' });

  let cdp;
  try {
    let port;
    for (let attempt = 0; attempt < 50 && !port; attempt++) {
      await sleep(200);
      port = (await readFile(path.join(profile, 'DevToolsActivePort'), 'utf8').catch(() => '')).split('\n')[0];
    }
    if (!port) throw new Error('browser DevTools did not start');
    const version = await (await fetch(`http://127.0.0.1:${port}/json/version`)).json();
    cdp = new Cdp(version.webSocketDebuggerUrl);
    await cdp.open;
    await sleep(1500);
    // The ID of an unpacked extension comes from its folder: find the worker named Manga Lens.
    let ID = '';
    for (let attempt = 0; attempt < 20 && !ID; attempt++) {
      for (const target of (await cdp.send('Target.getTargets')).targetInfos.filter(info => info.type === 'service_worker' && info.url.endsWith('/background.js'))) {
        const { sessionId } = await cdp.send('Target.attachToTarget', { targetId: target.targetId, flatten: true });
        const value = (await cdp.send('Runtime.evaluate', { expression: 'chrome.runtime.getManifest().name', returnByValue: true }, sessionId)).result.value;
        if (value === 'Manga Lens') ID = new URL(target.url).host;
      }
      if (!ID) await sleep(250);
    }
    check('the extension loads', Boolean(ID), `${version.Browser} · ${ID}`);

    const h = {
      opts, cdp, ID, siteUrl, check, sleep, all, attribute, text, byLabel,
      async openTab(url, width, height) {
        const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' });
        const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });
        await cdp.send('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: 1, mobile: false }, sessionId);
        await cdp.send('Page.enable', {}, sessionId);
        await cdp.send('Page.navigate', { url }, sessionId);
        return sessionId;
      },
      /** The welcome page the extension opened on install, attached; and its target. */
      async welcome() {
        const target = (await cdp.send('Target.getTargets')).targetInfos.find(info => info.type === 'page' && info.url === `chrome-extension://${ID}/welcome.html`);
        if (!target) return { session: null, target: null, count: 0 };
        const { sessionId } = await cdp.send('Target.attachToTarget', { targetId: target.targetId, flatten: true });
        await cdp.send('Emulation.setDeviceMetricsOverride', { width: 900, height: 820, deviceScaleFactor: 1, mobile: false }, sessionId);
        await cdp.send('Page.enable', {}, sessionId);
        const count = (await cdp.send('Target.getTargets')).targetInfos.filter(info => info.url.endsWith('/welcome.html')).length;
        return { session: sessionId, target, count };
      },
      async front(targetId) { await cdp.send('Target.activateTarget', { targetId }); },
      evaluate: async (sessionId, expression) => (await cdp.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true }, sessionId)).result.value,
      async shot(sessionId, file) {
        // Headless Edge may never answer a capture of a tab that is not in front.
        const { targetInfo } = await cdp.send('Target.getTargetInfo', {}, sessionId);
        await cdp.send('Target.activateTarget', { targetId: targetInfo.targetId });
        await sleep(300);
        const { data } = await cdp.send('Page.captureScreenshot', { format: 'png' }, sessionId);
        await writeFile(path.join(opts.out, `${file}.png`), Buffer.from(data, 'base64'));
      },
      tree: async sessionId => (await cdp.send('DOM.getDocument', { depth: -1, pierce: true }, sessionId)).root,
      async click(sessionId, node) {
        const { model } = await cdp.send('DOM.getBoxModel', { backendNodeId: node.backendNodeId }, sessionId);
        const [x1, y1, , , x3, y3] = model.content;
        const at = { x: (x1 + x3) / 2, y: (y1 + y3) / 2, button: 'left', clickCount: 1 };
        // As a hand does: the pointer arrives first (an image's toolbar shows on hover).
        await cdp.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: at.x, y: at.y }, sessionId);
        await sleep(200);
        await cdp.send('Input.dispatchMouseEvent', { type: 'mousePressed', ...at }, sessionId);
        await cdp.send('Input.dispatchMouseEvent', { type: 'mouseReleased', ...at }, sessionId);
      },
      async setValue(sessionId, node, value, eventName) {
        const { object } = await cdp.send('DOM.resolveNode', { backendNodeId: node.backendNodeId }, sessionId);
        await cdp.send('Runtime.callFunctionOn', { objectId: object.objectId, functionDeclaration: 'function (value, name) { this.value = value; this.dispatchEvent(new Event(name, { bubbles: true })); }', arguments: [{ value }, { value: eventName }] }, sessionId);
      },
      async sortedByTop(sessionId, nodes) {
        const placed = await Promise.all(nodes.map(async node => [(await cdp.send('DOM.getBoxModel', { backendNodeId: node.backendNodeId }, sessionId)).model.content[1], node]));
        return placed.sort((a, b) => a[0] - b[0]).map(entry => entry[1]);
      },
      async waitTree(sessionId, predicate, seconds) {
        for (let i = 0; i < seconds * 2; i++) {
          const root = await h.tree(sessionId);
          const found = predicate(root);
          if (found) return { root, found };
          await sleep(500);
        }
        return { root: await h.tree(sessionId), found: null };
      },
      async waitFor(test, seconds) {
        for (let i = 0; i < seconds * 2; i++) { const value = await test(); if (value) return value; await sleep(500); }
        return null;
      },
      /** The ⋯ menu of the `index`-th translated image (top to bottom), then `item`. */
      async menu(sessionId, index, item) {
        const more = await h.sortedByTop(sessionId, byLabel(await h.tree(sessionId), 'BUTTON', 'Thêm thao tác'));
        await h.click(sessionId, more[index]);
        await sleep(500);
        const entry = all(await h.tree(sessionId)).find(node => attribute(node, 'role') === 'menuitem' && text(node).includes(item));
        if (!entry) throw new Error(`menu item ${item} missing`);
        await h.click(sessionId, entry);
        await sleep(800);
      },
      /** Xem chữ gốc và bản dịch of an image: its rows, then Đóng. */
      async readTexts(sessionId, index, file) {
        await h.menu(sessionId, index, 'Xem chữ gốc và bản dịch');
        const root = await h.tree(sessionId);
        const rows = all(root).filter(node => (attribute(node, 'class') || '').split(' ').includes('ml-dialog-row')).map(row => {
          const parts = (row.children || []).map(text);
          return { original: parts[1] || '', translated: parts[2] || '' };
        });
        await h.shot(sessionId, file);
        const close = all(root).find(node => node.nodeName === 'BUTTON' && text(node) === 'Đóng');
        if (close) await h.click(sessionId, close);
        await sleep(400);
        return rows;
      },
      /** Tải ảnh PNG of an image, kept as `<out>/<file>`; its size in bytes (0 if none came). */
      async download(sessionId, index, file) {
        // Each download lands in a new folder of its own, removed afterwards.
        const downloads = await mkdtemp(path.join(opts.out, 'download-'));
        await cdp.send('Browser.setDownloadBehavior', { behavior: 'allow', downloadPath: downloads, eventsEnabled: true });
        await h.menu(sessionId, index, 'Tải ảnh PNG');
        for (let i = 0; i < 40; i++) {
          const data = await readFile(path.join(downloads, 'manga-lens.png')).catch(() => null);
          if (data && data.length > 1000) { await writeFile(path.join(opts.out, file), data); await rm(downloads, { recursive: true, force: true }); return data.length; }
          await sleep(250);
        }
        await rm(downloads, { recursive: true, force: true });
        return 0;
      },
      /** Japanese, and Vietnamese letters, for checking the language of a text. */
      KANA: /[぀-ヿ一-鿿]/,
      VIET: /[ăâđêôơưàáạảãằắặẳẵầấậẩẫèéẹẻẽềếệểễìíịỉĩòóọỏõồốộổỗờớợởỡùúụủũừứựửữỳýỵỷỹ]/i,
      /** The page's images: translated (Gốc/Bản dịch shown), alerts, busy. */
      translated: root => all(root).filter(node => node.nodeName === 'DIV' && ['Hiển thị ảnh', 'Show image'].includes(attribute(node, 'aria-label'))).length,
      alerts: root => all(root).filter(node => attribute(node, 'role') === 'alert').map(text),
      busy: root => all(root).some(node => attribute(node, 'role') === 'status' && (attribute(node, 'class') || '').includes('ml-toolbar-status')),
      steps: sessionId => h.evaluate(sessionId, "[...document.querySelectorAll('.step')].map(step => step.dataset.state).join(',')"),
      /** The welcome page's step states once they read `wanted`, or as they are after `seconds`. */
      async waitSteps(sessionId, wanted, seconds) {
        return (await h.waitFor(async () => (await h.steps(sessionId)) === wanted && wanted, seconds)) || h.steps(sessionId);
      },
      app: appRun,
      appTexts: () => appRun('texts'),
      /** The code the app's pairing bar shows (12 letters in groups of four), or ''. */
      appCode: () => pairingCode(appRun('texts')),
      /** A well-formed code that is not `code`. */
      wrongCode: code => (code[0] === '2' ? '3' : '2') + code.slice(1),
      /** Types `code` into the pairing form of an extension page and sends it,
          as a person does; resolves to the page's text after it answered. */
      async typeCode(sessionId, code) {
        await h.evaluate(sessionId, `(() => { const input = document.getElementById('pair-input'); input.value = ${JSON.stringify(code)}; document.getElementById('pair-form').requestSubmit(); })()`);
        await sleep(1500);
        return h.evaluate(sessionId, 'document.body.innerText');
      },
      appShot: file => console.log(appRun('shot', path.join(opts.out, `${file}.png`))),
      /** The app's stored preferences: `preferences-v2.json` (the
          legacy `preferences.json` is only read when v2 is absent). */
      prefs: async () => {
        const read = name => readFile(path.join(opts.appData, '.runtime', name), 'utf8').catch(() => null);
        const text = (await read('preferences-v2.json')) ?? (await read('preferences.json')) ?? 'null';
        return JSON.parse(text.replace(/^﻿/, ''));
      },

      /** For the flows after the guide: the app in Vietnamese, its guide closed,
          the models running and this browser paired through the welcome page. */
      async ready() {
        await prepareApp(appRun, opts, check);
        const welcome = await h.welcome();
        // The welcome page asks; the app shows a code; the code is typed back.
        const code = await h.waitFor(async () => (await h.evaluate(welcome.session, "!document.getElementById('pair-form').hidden")) && h.appCode(), 20) || '';
        if (code) await h.typeCode(welcome.session, code);
        // This browser's own page must see the pairing: the app's count may be another profile's.
        const paired = await h.waitFor(async () => (await h.steps(welcome.session)).startsWith('done,done'), 20);
        check('setup: this browser is paired from the welcome page with the code from the app', Boolean(code && paired), code);
        await sleep(2000);
        return welcome;
      }
    };
    await run(h);
  } catch (error) {
    check('harness', false, error.stack || error.message);
  } finally {
    try { await cdp?.send('Browser.close'); } catch { /* already gone */ }
    child.kill();
    site.close();
    console.log(appRun('close'));
    await sleep(1000);
    await rm(profile, { recursive: true, force: true }).catch(() => {});
  }
  await writeFile(path.join(opts.out, 'results.json'), JSON.stringify({ flow: name, passed: results.filter(r => r.ok).length, total: results.length, results }, null, 2));
  console.log(`${name}: ${results.filter(r => r.ok).length}/${results.length}`);
  process.exitCode = results.every(result => result.ok) ? 0 : 1;
}
