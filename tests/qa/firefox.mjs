// The extension in Firefox with the real app: pairing from the welcome page with
// the code the app shows, then "translate visible" on a comic page and on the
// same page inside an inline link with overflow: hidden (as image galleries do).
//   node tests/qa/firefox.mjs --browser <firefox.exe> --app <Manga-Lens-Local> --out <folder> [--gguf <file>] [--images <folder>]
// Uses the QA folder's own app/dist/firefox. Throwaway profile; the page and
// Firefox's remote port listen on 127.0.0.1 only. Close every Manga Lens first.
import http from 'node:http';
import { readFile, writeFile, mkdir } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { appRunner, options, pairingCode, prepareApp, sleep } from './harness.mjs';
import { launchFirefox } from './firefox-bidi.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const opts = options();
await mkdir(opts.out, { recursive: true });
const results = [];
const check = (label, ok, detail = '') => {
  const at = new Date().toTimeString().slice(0, 8);
  results.push({ name: label, ok, detail, at });
  console.log(`${at} ${ok ? 'ok  ' : 'FAIL'} ${label}${detail ? ` — ${detail}` : ''}`);
};
const waitFor = async (test, seconds) => {
  for (let i = 0; i < seconds * 2; i++) {
    const value = await test();
    if (value) return value;
    await sleep(500);
  }
  return null;
};

const page = await readFile(opts.images ? path.join(opts.images, 'full.png') : path.join(here, '..', 'fixtures', 'reader.png'));
const site = http.createServer((request, response) => {
  if (request.url === '/page.png') {
    response.writeHead(200, { 'Content-Type': 'image/png' });
    return response.end(page);
  }
  const body = request.url === '/inline'
    ? '<a href="/page.png" style="overflow:hidden"><img src="/page.png" style="display:inline;width:800px" alt="Trang"></a>'
    : '<img src="/page.png" style="display:block;width:800px" alt="Trang">';
  response.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
  response.end(`<!doctype html><meta charset="utf-8"><title>Manga Lens QA</title><style>body{margin:24px;background:#e8e6e1}</style>${body}`);
});
await new Promise(resolve => site.listen(0, '127.0.0.1', resolve));
const siteUrl = `http://127.0.0.1:${site.address().port}`;

const appRun = appRunner();
let firefox;
try {
  console.log(appRun('start', opts.exe));
  await sleep(4000);
  await prepareApp(appRun, opts, check);
  firefox = await launchFirefox(opts.browser, path.join(opts.out, 'profile'), path.join(opts.appData, 'dist', 'firefox'));
  check('the extension installs in Firefox', true);

  // The welcome page opens on install; it asks the app, the app shows a code, the code is typed back.
  const welcome = await waitFor(() => firefox.find(`${firefox.base}/welcome.html`), 20)
    || await firefox.openExtensionPage('welcome.html');
  const code = await waitFor(async () => (await firefox.evaluate(welcome, "!document.getElementById('pair-form').hidden"))
    && pairingCode(appRun('texts')), 30) || '';
  if (code) {
    await firefox.evaluate(welcome, `(() => {
      document.getElementById('pair-input').value = ${JSON.stringify(code)};
      document.getElementById('pair-form').requestSubmit();
      return 1;
    })()`);
  }
  const steps = () => firefox.evaluate(welcome, "[...document.querySelectorAll('.step')].map(step => step.dataset.state).join(',')");
  const paired = await waitFor(async () => /Đã ghép đôi|1 hồ sơ|Một hồ sơ/.test(appRun('texts')) || (await steps()).startsWith('done,done'), 30);
  check('Firefox pairs from the welcome page with the code from the app', Boolean(code && paired), code);

  const popup = await firefox.openExtensionPage('popup.html');
  const { context: tab } = await firefox.send('browsingContext.create', { type: 'tab' });
  await firefox.send('browsingContext.setViewport', { context: tab, viewport: { width: 1100, height: 1400 } });
  const ask = (url, action) => firefox.evaluate(popup, `(async () => {
    const tab = (await browser.tabs.query({})).find(tab => tab.url === '${url}');
    return JSON.stringify(await browser.tabs.sendMessage(tab.id, {
      type: 'PAGE', action: '${action}', limit: 40, translator: { mode: 'local' }
    }, { frameId: 0 }));
  })()`).then(JSON.parse);

  for (const [name, url] of [['a comic page', `${siteUrl}/`], ['a page inside an inline link with overflow: hidden', `${siteUrl}/inline`]]) {
    await firefox.send('browsingContext.navigate', { context: tab, url, wait: 'complete' });
    await sleep(2500);
    const reply = await ask(url, 'TRANSLATE_VISIBLE');
    check(`${name}: "translate visible" takes the picture`, reply.queued === 1, JSON.stringify(reply));
    const started = Date.now();
    // Done, or stopped working without a result (an error or a refusal): no need to wait longer.
    const ended = await waitFor(async () => {
      const summary = await ask(url, 'SUMMARY');
      return summary.busy === 0 && (summary.done >= 1 || Date.now() - started > 10_000) && summary;
    }, 600);
    check(`${name}: it translates`, ended?.done >= 1, `${Math.round((Date.now() - started) / 1000)} s ${JSON.stringify(ended || await ask(url, 'SUMMARY'))}`);
    await writeFile(path.join(opts.out, `firefox-${url.endsWith('inline') ? 'inline' : 'page'}.png`),
      Buffer.from((await firefox.send('browsingContext.captureScreenshot', { context: tab })).data, 'base64'));
  }
} catch (error) {
  check('flow', false, error.stack || error.message);
} finally {
  await firefox?.close();
  site.close();
  console.log(appRun('close'));
  await writeFile(path.join(opts.out, 'results.json'), JSON.stringify({ flow: 'firefox', passed: results.filter(r => r.ok).length, total: results.length, results }, null, 2));
  console.log(`firefox: ${results.filter(r => r.ok).length}/${results.length}`);
  process.exitCode = results.every(result => result.ok) ? 0 : 1;
}
