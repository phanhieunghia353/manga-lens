import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import vm from 'node:vm';
import { createCipheriv, createDecipheriv, createHash, createHmac, randomBytes } from 'node:crypto';

const rawSource = file => readFile(new URL(`../extension/${file}`, import.meta.url), 'utf8');
const source = async file => file === 'common.js'
  ? (await Promise.all(['text/vi.js', 'text/en.js', 'common.js'].map(rawSource))).join('\n')
  : rawSource(file);

async function background({ apps = {}, stored = {} } = {}) {
  const listener = { addListener() {} };
  let onMessage;
  const local = {
    async get(key) { return { [key]: stored[key] === undefined ? undefined : structuredClone(stored[key]) }; },
    async set(values) { for (const [key, value] of Object.entries(values)) stored[key] = structuredClone(value); },
    async remove(key) { delete stored[key]; }
  };
  const sessionRules = [];
  const declarativeNetRequest = { async updateSessionRules(change) { sessionRules.push(structuredClone(change)); } };
  const chrome = {
    runtime: {
      getURL: () => 'chrome-extension://id/',
      id: 'id',
      onMessage: { addListener(handler) { onMessage = handler; } },
      onInstalled: listener
    },
    contextMenus: { onClicked: listener },
    storage: { local, onChanged: listener },
    declarativeNetRequest
  };
  const sent = [];
  const fetch = async (url, init = {}) => {
    const parsed = new URL(url);
    const headers = Object.fromEntries(Object.entries(init.headers || {}).map(([key, value]) => [key.toLowerCase(), value]));
    sent.push({ hostname: parsed.hostname, port: Number(parsed.port), path: parsed.pathname, method: init.method || 'GET', headers, body: init.body });
    const app = apps[parsed.port];
    if (!app) throw new TypeError('Failed to fetch');
    return app.handle(init.method || 'GET', parsed.pathname, headers, init.body);
  };
  const context = vm.createContext({ URL, Intl, chrome, AbortSignal, crypto, TextEncoder, TextDecoder, fetch });
  vm.runInContext(await source('common.js'), context);
  vm.runInContext(await source('background.js'), context);
  const receive = (message, sender) => new Promise(resolve => {
    assert.equal(onMessage(message, sender, resolve), true);
  });
  return { ...context.MangaLensBackground, stored, sent, receive };
}

const hmac = (key, message) => createHmac('sha256', key).update(message).digest('hex');
const sha = data => createHash('sha256').update(data).digest('hex');
const tagOf = (client, method, path, session) => hmac(hmac(client, 'manga-lens v4 request'), `${method}\n${path}\n${session}`);
const sealKeyOf = (client, label, session) => Buffer.from(hmac(client, `manga-lens v5 seal ${label}\n${session}`), 'hex');
function sealNode(key, aad, plain, nonce = randomBytes(12)) {
  const cipher = createCipheriv('aes-256-gcm', key, nonce);
  cipher.setAAD(Buffer.from(aad));
  return Buffer.concat([nonce, cipher.update(Buffer.from(plain)), cipher.final(), cipher.getAuthTag()]);
}
function openNode(key, aad, packet) {
  const bytes = Buffer.from(packet);
  const decipher = createDecipheriv('aes-256-gcm', key, bytes.subarray(0, 12));
  decipher.setAAD(Buffer.from(aad));
  decipher.setAuthTag(bytes.subarray(bytes.length - 16));
  return Buffer.concat([decipher.update(bytes.subarray(12, bytes.length - 16)), decipher.final()]);
}

function fakeApp(port, { session = 'a'.repeat(32), paired = [], interfaceLang = 'vi' } = {}) {
  const app = { session, paired: [...paired], pending: null, code: null, request: null };
  const json = (status, body) => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });
  const find = id => app.paired.find(client => hmac(client, 'manga-lens v4 id') === id);
  app.handle = (method, path, headers, body) => {
    if (headers['x-manga-client'] !== 'extension-v5') return json(403, { code: 'client-version', error: 'version' });
    if (path === '/v5/hello') {
      const client = find(headers['x-manga-id']);
      const reply = { service: 'manga-lens', apiVersion: 5, sessionId: app.session, port, paired: Boolean(client) };
      if (client) reply.proof = hmac(hmac(client, 'manga-lens v4 app'), `hello\n${headers['x-manga-nonce']}\n${app.session}\n${port}`);
      return json(200, reply);
    }
    if (path === '/v5/pair/start') {
      app.pending = headers['x-manga-key'];
      app.code = '23456789ABCD';
      app.request = '0123456789abcdef';
      return json(202, { status: 'pending', expiresIn: 120, request: app.request });
    }
    if (path === '/v5/pair/confirm') {
      const key = headers['x-manga-key'], nonce = headers['x-manga-nonce'];
      const pk = hmac(key, `manga-lens v4 pair\n${app.code}`);
      app.paired.push(key);
      return json(200, { status: 'paired', proof: hmac(pk, `app\n${nonce}\n${app.session}`) });
    }
    const client = find(headers['x-manga-id']);
    const tag = client && tagOf(client, method, path, app.session);
    if (!client || headers['x-manga-auth'] !== tag) return json(403, { code: 'auth', error: 'auth' });
    if (body !== undefined) openNode(sealKeyOf(client, 'request', app.session), `${method}\n${path}\n${app.session}`, body);
    const answer = path === '/v5/health'
      ? { service: 'manga-lens', apiVersion: 5, version: '0.25.21', installationId: 'c'.repeat(32), sessionId: app.session, ready: true, queue: { pending: 0, limit: 12 }, preferences: { source: 'ja', target: 'vi', interface: interfaceLang, theme: 'auto', revision: 1 }, translator: { mode: 'local' } }
      : {};
    const packet = sealNode(sealKeyOf(client, 'reply', app.session), `reply\n${tag}\n200`, JSON.stringify(answer));
    return new Response(packet, { status: 200, headers: { 'content-type': 'application/octet-stream' } });
  };
  return app;
}

const SECRET = '1'.repeat(64);
const CLIENT_KEY = sha(SECRET);
const EXT_SENDER = { id: 'id', url: 'chrome-extension://id/popup.html' };

for (const lang of ['en', 'vi']) {
  test(`hello probe, pairing call and authenticated call send X-Manga-Language: ${lang}`, async () => {
    const app = fakeApp(8767, { interfaceLang: lang });
    const b = await background({
      stored: {
        settings: {
          enabled: true, sourceLanguage: 'ja', targetLanguage: 'vi', fontFamily: 'sans',
          minWidth: 240, minHeight: 240, interface: lang, theme: 'auto',
          languagesPending: false, interfacePending: false
        }
      },
      apps: { 8767: app }
    });

    const startReply = await b.receive({ type: 'PAIR_START' }, EXT_SENDER);
    assert.equal(startReply.ok, true);
    assert.equal(startReply.data.status, 'pending');

    const confirmReply = await b.receive({ type: 'PAIR_CONFIRM', code: '2345-6789-ABCD', request: startReply.data.request }, EXT_SENDER);
    assert.equal(confirmReply.ok, true);
    assert.equal(confirmReply.data.status, 'paired');

    const statusReply = await b.receive({ type: 'STATUS' }, EXT_SENDER);
    assert.equal(statusReply.ok, true);
    assert.equal(statusReply.data.state, 'connected');

    const loopback = b.sent.filter(req => req.hostname === '127.0.0.1');
    assert.ok(loopback.some(req => req.path === '/v5/hello'), 'expected hello probe');
    assert.ok(loopback.some(req => req.path === '/v5/pair/start'), 'expected pairing start call');
    assert.ok(loopback.some(req => req.path === '/v5/pair/confirm'), 'expected pairing confirm call');
    assert.ok(loopback.some(req => req.path === '/v5/health'), 'expected authenticated health call');
    for (const req of loopback) {
      assert.equal(req.headers['x-manga-language'], lang, `${req.method} ${req.path} must carry X-Manga-Language: ${lang}`);
    }
  });

  test(`direct call() sends X-Manga-Language: ${lang} for paired app`, async () => {
    const app = fakeApp(8767, { paired: [CLIENT_KEY], interfaceLang: lang });
    const b = await background({
      stored: {
        secret: SECRET,
        settings: {
          enabled: true, sourceLanguage: 'ja', targetLanguage: 'vi', fontFamily: 'sans',
          minWidth: 240, minHeight: 240, interface: lang, theme: 'auto',
          languagesPending: false, interfacePending: false
        }
      },
      apps: { 8767: app }
    });

    const discovered = await b.discover();
    assert.equal(discovered.port, 8767);
    const loopback = b.sent.filter(req => req.hostname === '127.0.0.1');
    assert.ok(loopback.some(req => req.path === '/v5/hello'));
    assert.ok(loopback.some(req => req.path === '/v5/health'));
    for (const req of loopback) {
      assert.equal(req.headers['x-manga-language'], lang, `${req.method} ${req.path} must carry X-Manga-Language: ${lang}`);
    }
  });
}
