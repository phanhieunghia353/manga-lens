// The overlay on the ways comic sites present page images (site-patterns.mjs),
// in Edge/Chrome and in Firefox, without the app: on each page the Translate
// button of the first picture must be in view on hover, and "translate visible"
// must take the pictures the page shows and leave the hidden or covered ones.
//   node tests/qa/patterns.mjs --out <folder> [--browser <msedge.exe>] [--firefox <firefox.exe>] [--dist <folder>]
// Runs on the built extension (dist/chromium, dist/firefox of the repo after
// `npm run build`, or of `--dist`, such as the app/dist of a delivered ZIP)
// copied to <out>, with two lines changed so the page can read the overlay: its
// shadow root is open and each item names the id of its picture. Throwaway
// profiles; every server listens on 127.0.0.1 only.
import { spawn, execFileSync } from 'node:child_process';
import { cp, mkdir, readFile, rm, writeFile } from 'node:fs/promises';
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
await mkdir(out, { recursive: true });

/** The built extension with an open shadow root and items that name their picture. */
async function debugCopy(kind) {
  const folder = path.join(out, `${kind}-extension`);
  await rm(folder, { recursive: true, force: true });
  await cp(path.join(dist, kind), folder, { recursive: true });
  const file = path.join(folder, 'content.js');
  let source = await readFile(file, 'utf8');
  for (const [from, to] of [
    ["host.attachShadow({ mode: 'closed' });", "host.attachShadow({ mode: 'open' }); host.dataset.mlDebug = '1';"],
    ["toolbar = overlay.el('div', 'ml-toolbar');", "toolbar = overlay.el('div', 'ml-toolbar'); item.dataset.target = img.element.id || '';"]
  ]) {
    if (source.split(from).length !== 2) throw new Error(`content.js changed: "${from}" is not there exactly once`);
    source = source.replace(from, to);
  }
  await writeFile(file, source);
  return folder;
}

/** In the page: each picture with an id, its overlay item, and where the toolbar is. */
const inspect = frame => `(() => {
  const doc = ${frame ? "document.getElementById('frame').contentDocument" : 'document'};
  const shift = ${frame ? "document.getElementById('frame').getBoundingClientRect()" : '{ left: 0, top: 0 }'};
  const roots = [doc, ...[...doc.querySelectorAll('*')].filter(e => e.shadowRoot && !e.dataset.mlDebug).map(e => e.shadowRoot)];
  const host = [...doc.documentElement.children].find(e => e.dataset && e.dataset.mlDebug);
  const items = host ? [...host.shadowRoot.querySelectorAll('.ml-item')] : [];
  const view = doc.defaultView;
  return JSON.stringify(roots.flatMap(root => [...root.querySelectorAll('[id]')]).filter(e => /^(t|t\\d|p\\d|thumb|blur)$/.test(e.id)).map(target => {
    const r = target.getBoundingClientRect(), item = items.find(i => i.dataset.target === target.id);
    if (!item) return { id: target.id, rect: [shift.left + r.left, shift.top + r.top, r.width, r.height], item: null };
    const box = item.getBoundingClientRect(), bar = item.querySelector('.ml-toolbar').getBoundingClientRect();
    const inset = (item.style.clipPath.match(/inset\\(([^)]*)\\)/)?.[1] || '0').split(/\\s+/).map(parseFloat);
    const [top, right = top, bottom = top, left = right] = inset;
    const shown = { left: box.left + left, top: box.top + top, right: box.right - right, bottom: box.bottom - bottom };
    const inView = !item.hidden && bar.width > 0 && bar.left >= shown.left - 1 && bar.right <= shown.right + 1
      && bar.top >= shown.top - 1 && bar.bottom <= shown.bottom + 1 && bar.top >= 0 && bar.bottom <= view.innerHeight;
    return { id: target.id, rect: [shift.left + r.left, shift.top + r.top, r.width, r.height], item: { inView,
      text: item.querySelector('.ml-toolbar').textContent.trim() } };
  }));
})()`;

/** Firefox over WebDriver BiDi. */
async function firefox(exe) {
  const browser = await launchFirefox(exe, path.join(out, 'firefox-profile'), await debugCopy('firefox'));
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

/** Edge or Chrome over DevTools. */
async function chromium(exe) {
  const profile = path.join(out, 'chromium-profile');
  await rm(profile, { recursive: true, force: true });
  await mkdir(profile, { recursive: true });
  const extension = await debugCopy('chromium');
  const child = spawn(exe, [`--user-data-dir=${profile}`, '--headless=new', '--remote-debugging-address=127.0.0.1',
    '--remote-debugging-port=0', '--no-first-run', '--no-default-browser-check', '--disable-sync',
    `--load-extension=${extension}`, '--window-size=1000,800', 'about:blank'], { stdio: 'ignore' });
  let port;
  for (let attempt = 0; attempt < 50 && !port; attempt++) {
    await sleep(200);
    port = (await readFile(path.join(profile, 'DevToolsActivePort'), 'utf8').catch(() => '')).split('\n')[0];
  }
  if (!port) throw new Error('browser DevTools did not start');
  const version = await (await fetch(`http://127.0.0.1:${port}/json/version`)).json();
  const socket = new WebSocket(version.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    socket.addEventListener('open', resolve);
    socket.addEventListener('error', reject);
  });
  let next = 0;
  const waiting = new Map();
  socket.addEventListener('message', event => {
    const data = JSON.parse(event.data), entry = waiting.get(data.id);
    if (!entry) return;
    waiting.delete(data.id);
    if (data.error) entry.reject(new Error(`${entry.method}: ${data.error.message}`));
    else entry.resolve(data.result);
  });
  const send = (method, params = {}, sessionId) => new Promise((resolve, reject) => {
    const id = ++next;
    waiting.set(id, { resolve, reject, method });
    socket.send(JSON.stringify({ id, method, params, ...(sessionId ? { sessionId } : {}) }));
  });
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
      if (await evaluate(sessionId, 'chrome.runtime.getManifest().name') === 'Manga Lens') id = new URL(worker.url).host;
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
    async close() {
      try { await send('Browser.close'); } catch { /* already gone */ }
      await sleep(1000);
      try { execFileSync('taskkill', ['/T', '/F', '/PID', String(child.pid)], { stdio: 'ignore' }); } catch { /* exited */ }
      await sleep(500);
      await rm(profile, { recursive: true, force: true }).catch(() => {});
    }
  };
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
        const target = `${site.origin}/${name}`;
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
        const before = JSON.parse(await browser.evaluate(inspect(page.frame)));
        const first = before.find(entry => entry.id === page.picked[0]);
        if (first) {
          const [left, top, width] = first.rect;
          await browser.hover(Math.round(left + Math.min(width, 600) / 2), Math.round(Math.max(top, 0) + 60));
          await sleep(700);
        }
        const hovered = JSON.parse(await browser.evaluate(inspect(page.frame)));
        const shown = hovered.find(entry => entry.id === page.picked[0]);
        check(`${browser.name} ${name}: Translate button in view on hover`, Boolean(shown?.item?.inView), JSON.stringify(shown?.item));
        const reply = await browser.translateVisible(target);
        await sleep(2500);
        const after = JSON.parse(await browser.evaluate(inspect(page.frame)));
        // Without the app, every picture taken leaves its first state (it says the app is not found).
        const changed = id => {
          const was = hovered.find(entry => entry.id === id)?.item?.text, now = after.find(entry => entry.id === id)?.item?.text;
          return Boolean(was && now && was !== now);
        };
        for (const id of page.picked) check(`${browser.name} ${name}: "translate visible" takes #${id}`, changed(id), reply);
        for (const id of page.skipped || []) check(`${browser.name} ${name}: "translate visible" leaves #${id}`, !changed(id), reply);
      }
    } finally {
      await browser.close();
    }
  }
} finally {
  site.server.close();
  other.server.close();
  await writeFile(path.join(out, 'results.json'), JSON.stringify(results, null, 1));
}
const passed = results.filter(result => result.ok).length;
console.log(`patterns: ${passed}/${results.length}`);
process.exitCode = passed === results.length ? 0 : 1;
