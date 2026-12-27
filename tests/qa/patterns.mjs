// The overlay on the ways comic sites present page images (site-patterns.mjs),
// in Edge/Chrome and in Firefox, without the app: on each page the Translate
// button of the first picture must be in view on hover, and "translate visible"
// must take the pictures the page shows and leave the hidden or covered ones.
//   node tests/qa/patterns.mjs --out <folder> [--browser <msedge.exe>] [--firefox <firefox.exe>] [--dist <folder>]
// Runs on the built extension (dist/chromium, dist/firefox of the repo after
// `npm run build`, or of `--dist`, such as the app/dist of a delivered ZIP)
// copied into a new folder under <out>, with three lines changed so the page
// can read the overlay: its shadow root is open, each item names the id of its
// picture, and a press of "translate visible" names the pictures it queued.
// Everything of a run (copies, profiles) is in its own new folder, removed at
// the end; only results.json stays. Every server listens on 127.0.0.1 only.
import { spawn, execFileSync } from 'node:child_process';
import { cp, lstat, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { launchFirefox } from './firefox-bidi.mjs';
import { start } from './site-patterns.mjs';

const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const project = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const { values: opts } = parseArgs({ options: {
  browser: { type: 'string' }, firefox: { type: 'string' }, out: { type: 'string' }, dist: { type: 'string' }
} });
if (!opts.out || (!opts.browser && !opts.firefox)) throw new Error('usage: --out <folder> and --browser <exe> and/or --firefox <exe>');
const out = path.resolve(opts.out), dist = path.resolve(opts.dist || path.join(project, 'dist'));
// The extension finds a running Manga Lens on this machine by itself and asks it to pair:
// a run beside one (the user's own, or a QA flow's) would put pairing requests in it.
const apps = execFileSync('tasklist', ['/FI', 'IMAGENAME eq MangaLens.exe', '/NH'], { encoding: 'utf8', timeout: 30_000 });
if (/MangaLens\.exe/i.test(apps)) throw new Error('close every Manga Lens first: the test extension would ask it to pair');
await mkdir(out, { recursive: true });
const run = await mkdtemp(path.join(out, 'run-'));

/** The built extension, copied (links followed, so the original is never written) with
    an open shadow root, items that name their picture, and the ids a press queued. */
async function debugCopy(kind) {
  const folder = path.join(run, `${kind}-extension`);
  await cp(path.join(dist, kind), folder, { recursive: true, dereference: true });
  const file = path.join(folder, 'content.js');
  if (!(await lstat(file)).isFile()) throw new Error(`${file} is not a plain file`);
  let source = await readFile(file, 'utf8');
  for (const [from, to] of [
    ["host.attachShadow({ mode: 'closed' });", "host.attachShadow({ mode: 'open' }); host.dataset.mlDebug = '1';"],
    ["toolbar = overlay.el('div', 'ml-toolbar');", "toolbar = overlay.el('div', 'ml-toolbar'); item.dataset.target = img.element.id || '';"],
    ['    const queued = queue.length;', "    const queued = queue.length; host.dataset.mlQueued = queue.map(entry => entry.state.img.element.id || '?').join(',');"]
  ]) {
    if (source.split(from).length !== 2) throw new Error(`content.js changed: "${from}" is not there exactly once`);
    source = source.replace(from, to);
  }
  await writeFile(file, source);
  return folder;
}

/** In the page: the ids the last press queued, each picture with an id, its overlay item,
    and whether its toolbar is in view, drawn and the first thing under the pointer at its button. */
const inspect = frame => `(() => {
  const doc = ${frame ? "document.getElementById('frame').contentDocument" : 'document'};
  const shift = ${frame ? "document.getElementById('frame').getBoundingClientRect()" : '{ left: 0, top: 0 }'};
  const roots = [doc, ...[...doc.querySelectorAll('*')].filter(e => e.shadowRoot && !e.dataset.mlDebug).map(e => e.shadowRoot)];
  // Under <html>, or inside an open modal dialog or the fullscreen element.
  const host = doc.querySelector('[data-ml-debug]');
  const items = host ? [...host.shadowRoot.querySelectorAll('.ml-item')] : [];
  const view = doc.defaultView;
  return JSON.stringify({ queued: host ? (host.dataset.mlQueued ?? null) : null, targets: roots.flatMap(root => [...root.querySelectorAll('[id]')]).filter(e => /^(t|t\\d|p\\d|thumb|blur)$/.test(e.id)).map(target => {
    const r = target.getBoundingClientRect(), item = items.find(i => i.dataset.target === target.id);
    if (!item) return { id: target.id, rect: [shift.left + r.left, shift.top + r.top, r.width, r.height], item: null };
    const toolbar = item.querySelector('.ml-toolbar'), button = toolbar.querySelector('button');
    const box = item.getBoundingClientRect(), bar = toolbar.getBoundingClientRect();
    const inset = (item.style.clipPath.match(/inset\\(([^)]*)\\)/)?.[1] || '0').split(/\\s+/).map(parseFloat);
    const [top, right = top, bottom = top, left = right] = inset;
    const shown = { left: box.left + left, top: box.top + top, right: box.right - right, bottom: box.bottom - bottom };
    const inView = !item.hidden && bar.width > 0 && bar.left >= shown.left - 1 && bar.right <= shown.right + 1
      && bar.top >= shown.top - 1 && bar.bottom <= shown.bottom + 1 && bar.top >= 0 && bar.bottom <= view.innerHeight;
    const css = view.getComputedStyle(toolbar), b = button ? button.getBoundingClientRect() : null;
    const drawn = css.visibility === 'visible' && Number(css.opacity) >= 0.5;
    // The page answers with the overlay's host for any point on the overlay (the shadow root hides the rest).
    const hit = Boolean(b) && doc.elementFromPoint(b.left + b.width / 2, b.top + b.height / 2) === host;
    return { id: target.id, rect: [shift.left + r.left, shift.top + r.top, r.width, r.height], item: { inView, drawn, hit,
      text: toolbar.textContent.trim() } };
  }) });
})()`;

/** Firefox over WebDriver BiDi. */
async function firefox(exe) {
  const browser = await launchFirefox(exe, run, await debugCopy('firefox'));
  try {
    const popup = await browser.openExtensionPage('popup.html');
    const { context: page } = await browser.send('browsingContext.create', { type: 'tab' });
    await browser.send('browsingContext.setViewport', { context: page, viewport: { width: 1000, height: 800 } });
    return {
      name: 'firefox',
      open: target => browser.send('browsingContext.navigate', { context: page, url: target, wait: 'complete' }),
      evaluate: expression => browser.evaluate(page, expression),
      hover: (x, y) => browser.send('input.performActions', { context: page, actions: [{ type: 'pointer', id: 'mouse', actions: [
        { type: 'pointerMove', x, y }, { type: 'pause', duration: 200 }, { type: 'pointerMove', x: x + 5, y: y + 5 }] }] }),
      translateVisible: target => browser.evaluate(popup, `(async () => {
        const tab = (await browser.tabs.query({})).find(tab => (tab.url || '').startsWith('${target}'));
        return JSON.stringify(await browser.tabs.sendMessage(tab.id, { type: 'PAGE', action: 'TRANSLATE_VISIBLE', limit: 40 }));
      })()`),
      close: () => browser.close()
    };
  } catch (error) {
    await browser.close();
    throw error;
  }
}

/** Edge or Chrome over DevTools. Every wait has a deadline; on any failure the browser is stopped. */
async function chromium(exe) {
  const extension = await debugCopy('chromium');
  const profile = await mkdtemp(path.join(run, 'chromium-profile-'));
  const child = spawn(exe, [`--user-data-dir=${profile}`, '--headless=new', '--remote-debugging-address=127.0.0.1',
    '--remote-debugging-port=0', '--no-first-run', '--no-default-browser-check', '--disable-sync',
    `--load-extension=${extension}`, '--window-size=1000,800', 'about:blank'], { stdio: 'ignore' });
  // A spawn error (no such program) arrives as an event: without a listener it ends the whole run.
  const failed = new Promise((_, reject) => child.on('error', reject));
  failed.catch(() => {});
  const running = () => child.pid !== undefined && child.exitCode === null && child.signalCode === null;
  let socket;
  const stop = async () => {
    // Asked over its own DevTools connection, the browser this run started closes, even
    // when the process Node started was only a launcher that has exited since.
    if (socket?.readyState === WebSocket.OPEN) {
      const closed = new Promise(resolve => socket.addEventListener('close', resolve));
      try { socket.send(JSON.stringify({ id: 0, method: 'Browser.close' })); } catch { /* closing */ }
      await Promise.race([closed, sleep(10_000)]);
    }
    try { socket?.close(); } catch { /* already closed */ }
    // Only while Node still holds it running: a process id freed by an exit may belong to another program.
    if (running()) {
      try { execFileSync('taskkill', ['/T', '/F', '/PID', String(child.pid)], { stdio: 'ignore', timeout: 30_000 }); } catch { /* exited */ }
    }
    for (let i = 0; i < 20 && running(); i++) await sleep(250);
  };
  const within = (promise, ms, what) => Promise.race([promise, failed,
    sleep(ms).then(() => { throw new Error(`${what}: no answer in ${ms / 1000} s`); })]);
  try {
    let port;
    for (let attempt = 0; attempt < 50 && !port; attempt++) {
      await sleep(200);
      port = (await readFile(path.join(profile, 'DevToolsActivePort'), 'utf8').catch(() => '')).split('\n')[0];
    }
    if (!port) throw new Error('browser DevTools did not start');
    const version = await (await fetch(`http://127.0.0.1:${port}/json/version`, { signal: AbortSignal.timeout(10_000) })).json();
    socket = new WebSocket(version.webSocketDebuggerUrl);
    await within(new Promise((resolve, reject) => {
      socket.addEventListener('open', resolve);
      socket.addEventListener('error', reject);
    }), 30_000, 'DevTools connection');
    let next = 0;
    const waiting = new Map();
    socket.addEventListener('message', event => {
      const data = JSON.parse(event.data), entry = waiting.get(data.id);
      if (!entry) return;
      waiting.delete(data.id);
      if (data.error) entry.reject(new Error(`${entry.method}: ${data.error.message}`));
      else entry.resolve(data.result);
    });
    socket.addEventListener('close', () => {
      for (const entry of waiting.values()) entry.reject(new Error(`${entry.method}: the connection closed`));
      waiting.clear();
    });
    const send = (method, params = {}, sessionId) => within(new Promise((resolve, reject) => {
      const id = ++next;
      waiting.set(id, { resolve, reject, method });
      socket.send(JSON.stringify({ id, method, params, ...(sessionId ? { sessionId } : {}) }));
    }), 90_000, method);
    const evaluate = async (sessionId, expression) => {
      const answer = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true }, sessionId);
      if (answer.exceptionDetails) throw new Error(answer.exceptionDetails.text);
      return answer.result.value;
    };
    const openTab = async url => {
      const { targetId } = await send('Target.createTarget', { url: 'about:blank' });
      const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
      await send('Emulation.setDeviceMetricsOverride', { width: 1000, height: 800, deviceScaleFactor: 1, mobile: false }, sessionId);
      await send('Page.enable', {}, sessionId);
      await send('Page.navigate', { url }, sessionId);
      return sessionId;
    };
    // The ID of an unpacked extension comes from its folder; the browser has extensions
    // of its own too: find the worker named Manga Lens.
    let id;
    for (let attempt = 0; attempt < 50 && !id; attempt++) {
      await sleep(200);
      const workers = (await send('Target.getTargets')).targetInfos
        .filter(info => info.type === 'service_worker' && info.url.endsWith('/background.js'));
      for (const worker of workers) {
        const { sessionId } = await send('Target.attachToTarget', { targetId: worker.targetId, flatten: true });
        // A worker of the browser's own may not answer this: it is not ours then.
        const name = await evaluate(sessionId, 'chrome.runtime.getManifest().name').catch(() => null);
        if (name === 'Manga Lens') id = new URL(worker.url).host;
      }
    }
    if (!id) throw new Error('the extension did not load');
    const popup = await openTab(`chrome-extension://${id}/popup.html`);
    for (let attempt = 0; attempt < 50; attempt++) {
      if (await evaluate(popup, "typeof chrome === 'object' && typeof chrome.tabs === 'object'")) break;
      await sleep(200);
    }
    const page = await openTab('about:blank');
    return {
      name: 'chromium',
      async open(target) {
        await send('Page.navigate', { url: target }, page);
        for (let attempt = 0; attempt < 50; attempt++) {
          await sleep(200);
          if (await evaluate(page, `location.href.startsWith('${target}') && document.readyState === 'complete'`)) return;
        }
      },
      evaluate: expression => evaluate(page, expression),
      async hover(x, y) {
        await send('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y }, page);
        await sleep(200);
        await send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: x + 5, y: y + 5 }, page);
      },
      translateVisible: target => evaluate(popup, `(async () => {
        const tab = (await chrome.tabs.query({})).find(tab => (tab.url || '').startsWith('${target}'));
        return JSON.stringify(await chrome.tabs.sendMessage(tab.id, { type: 'PAGE', action: 'TRANSLATE_VISIBLE', limit: 40 }));
      })()`),
      close: stop
    };
  } catch (error) {
    await stop();
    throw error;
  }
}

const results = [];
const check = (label, ok, detail = '') => {
  results.push({ name: label, ok, detail });
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${label}${detail ? ` — ${detail}` : ''}`);
};

const site = await start(), other = await start();
site.setOther(other.origin);
other.setOther(site.origin);
const list = Object.entries((await import('./site-patterns.mjs')).pages(other.origin));
try {
  for (const [kind, exe] of [['chromium', opts.browser], ['firefox', opts.firefox]]) {
    if (!exe) continue;
    const browser = kind === 'firefox' ? await firefox(exe) : await chromium(exe);
    try {
      for (const [name, page] of list) {
        const target = `${site.origin}/${name}`, began = Date.now();
        await browser.open(target);
        await sleep(1200);
        // The first picture in view (a lazy page loads it then); the page's own scripts run meanwhile.
        await browser.evaluate(`(() => {
          const roots = [document, ...[...document.querySelectorAll('*')].filter(e => e.shadowRoot).map(e => e.shadowRoot)];
          const first = roots.map(r => r.querySelector('#t, #t1, #p1, #frame')).find(Boolean);
          if (first && !document.querySelector('dialog[open]')) { first.scrollIntoView({ block: 'start' }); window.scrollBy(0, -20); }
          return 1;
        })()`);
        await sleep(1500);
        const before = JSON.parse(await browser.evaluate(inspect(page.frame))).targets;
        const first = before.find(entry => entry.id === page.picked[0]);
        if (first) {
          const [left, top, width] = first.rect;
          await browser.hover(Math.round(left + Math.min(width, 600) / 2), Math.round(Math.max(top, 0) + 60));
          await sleep(700);
        }
        const hovered = JSON.parse(await browser.evaluate(inspect(page.frame))).targets;
        const shown = hovered.find(entry => entry.id === page.picked[0])?.item;
        check(`${browser.name} ${name}: Translate button in view, drawn and clickable on hover`,
          Boolean(shown?.inView && shown.drawn && shown.hit), JSON.stringify(shown));
        const reply = await browser.translateVisible(target);
        await sleep(1500);
        // The ids the press queued, as the content script wrote them (the frame's own, on the iframe page).
        const queued = (JSON.parse(await browser.evaluate(inspect(page.frame))).queued ?? '').split(',').filter(Boolean);
        for (const id of page.picked) check(`${browser.name} ${name}: "translate visible" takes #${id}`, queued.includes(id), `${queued} ${reply}`);
        for (const id of page.skipped || []) check(`${browser.name} ${name}: "translate visible" leaves #${id}`, !queued.includes(id), `${queued}`);
        // A page takes about 6 s here; much more means a slowed machine (battery saver) or a stuck browser.
        console.log(`     ${browser.name} ${name}: ${Math.round((Date.now() - began) / 1000)} s`);
      }
    } finally {
      await browser.close();
    }
  }
} finally {
  site.server.close();
  other.server.close();
  await writeFile(path.join(out, 'results.json'), JSON.stringify(results, null, 1));
  await rm(run, { recursive: true, force: true }).catch(() => {});
}
const passed = results.filter(result => result.ok).length;
console.log(`patterns: ${passed}/${results.length}`);
process.exitCode = passed === results.length ? 0 : 1;
