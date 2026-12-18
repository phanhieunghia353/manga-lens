// Firefox for the QA flows: headless, a throwaway profile, the extension
// installed as a temporary add-on, driven over WebDriver BiDi with Node's own
// WebSocket. Listens on 127.0.0.1 only.
import { spawn, execFileSync } from 'node:child_process';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { randomUUID } from 'node:crypto';

const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

/** Starts Firefox with `extension` installed, in a new profile folder made under
    `parent` (removed on close); `base` is the extension's moz-extension:// origin. */
export async function launchFirefox(exe, parent, extension) {
  const uuid = randomUUID();
  await mkdir(parent, { recursive: true });
  const profile = await mkdtemp(path.join(parent, 'firefox-profile-'));
  // The extension's internal UUID is set in advance so its pages have a known address.
  await writeFile(path.join(profile, 'user.js'), [
    `user_pref("extensions.webextensions.uuids", ${JSON.stringify(JSON.stringify({ 'manga-lens@local.invalid': uuid }))});`,
    'user_pref("browser.shell.checkDefaultBrowser", false);',
    'user_pref("datareporting.policy.dataSubmissionEnabled", false);',
    'user_pref("browser.aboutwelcome.enabled", false);'
  ].join('\n'));
  const child = spawn(exe, ['-headless', '-wait-for-browser', '-no-remote', '-profile', profile, '--remote-debugging-port', '0', '--remote-allow-system-access'],
    { stdio: ['ignore', 'ignore', 'pipe'], env: { ...process.env, MOZ_HEADLESS: '1', MOZ_REMOTE_ALLOW_SYSTEM_ACCESS: '1' } });
  // A spawn error (no such program) arrives as an event: without a listener it ends the whole run.
  const failed = new Promise((_, reject) => child.on('error', reject));
  failed.catch(() => {});
  const running = () => child.pid !== undefined && child.exitCode === null && child.signalCode === null;
  const stop = async () => {
    // Only while Node still holds it running (-wait-for-browser keeps the launcher until the
    // browser ends): a process id freed by an exit may already belong to another program.
    if (running()) {
      try { execFileSync('taskkill', ['/T', '/F', '/PID', String(child.pid)], { stdio: 'ignore', timeout: 30_000 }); } catch { /* exited */ }
    }
    for (let i = 0; i < 20 && running(); i++) await sleep(250);
    await rm(profile, { recursive: true, force: true }).catch(() => {});
  };
  let socket;
  try {
    const url = await Promise.race([
      new Promise((resolve, reject) => {
        let seen = '';
        child.stderr.on('data', chunk => {
          seen += chunk;
          const found = seen.match(/WebDriver BiDi listening on (ws:\/\/\S+)/);
          if (found) resolve(found[1]);
        });
        child.on('exit', () => reject(new Error('Firefox exited')));
      }),
      failed,
      sleep(30_000).then(() => { throw new Error('Firefox did not start'); })
    ]);
    socket = new WebSocket(`${url}/session`);
    await Promise.race([
      new Promise((resolve, reject) => {
        socket.addEventListener('open', resolve);
        socket.addEventListener('error', reject);
      }),
      sleep(30_000).then(() => { throw new Error('the WebDriver BiDi connection did not open'); })
    ]);
  } catch (error) {
    await stop();
    throw error;
  }
  let next = 0;
  const waiting = new Map();
  socket.addEventListener('message', event => {
    const data = JSON.parse(event.data), entry = waiting.get(data.id);
    if (!entry) return;
    waiting.delete(data.id);
    if (data.type === 'error') entry.reject(new Error(`${entry.method}: ${data.message}`));
    else entry.resolve(data.result);
  });
  // A closed connection answers nothing more: fail what still waits at once.
  socket.addEventListener('close', () => {
    for (const entry of waiting.values()) entry.reject(new Error(`${entry.method}: the connection closed`));
    waiting.clear();
  });
  const send = (method, params = {}) => new Promise((resolve, reject) => {
    const id = ++next;
    // A page that never answers must fail the flow, not stall it.
    const timer = setTimeout(() => {
      waiting.delete(id);
      reject(new Error(`${method}: no answer in 90 s`));
    }, 90_000);
    const done = fn => value => {
      clearTimeout(timer);
      fn(value);
    };
    waiting.set(id, { resolve: done(resolve), reject: done(reject), method });
    socket.send(JSON.stringify({ id, method, params }));
  });
  const firefox = {
    base: `moz-extension://${uuid}`,
    send,
    async evaluate(context, expression) {
      const answer = await send('script.evaluate', { expression, target: { context }, awaitPromise: true, resultOwnership: 'none' });
      if (answer.type === 'exception') throw new Error(answer.exceptionDetails.text);
      return answer.result.value;
    },
    /** The tab showing `url`, or null. */
    async find(url) {
      return (await send('browsingContext.getTree', {})).contexts.find(context => context.url === url)?.context ?? null;
    },
    /** One of the extension's own pages in a new tab (only Firefox's own code may open them). */
    async openExtensionPage(file) {
      const [chrome] = (await send('browsingContext.getTree', { 'moz:scope': 'chrome' })).contexts;
      await send('script.evaluate', { expression: `openTrustedLinkIn('${firefox.base}/${file}', 'tab')`, target: { context: chrome.context }, awaitPromise: false });
      for (let attempt = 0; attempt < 40; attempt++) {
        await sleep(250);
        const context = await firefox.find(`${firefox.base}/${file}`);
        if (context) return context;
      }
      throw new Error(`${file} did not open`);
    },
    async close() {
      try { socket.send(JSON.stringify({ id: ++next, method: 'browser.close', params: {} })); } catch { /* already gone */ }
      await sleep(1500);
      await stop();
    }
  };
  try {
    await send('session.new', { capabilities: {} });
    await send('webExtension.install', { extensionData: { type: 'path', path: extension } });
  } catch (error) {
    await firefox.close();
    throw error;
  }
  return firefox;
}
