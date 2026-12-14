import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile, readdir } from 'node:fs/promises';
import vm from 'node:vm';
import { createCipheriv, createDecipheriv, createHash, createHmac, randomBytes } from 'node:crypto';

const rawSource = file => readFile(new URL(`../extension/${file}`, import.meta.url), 'utf8');
const source = async file => file === 'common.js'
  ? (await Promise.all(['text/vi.js', 'text/en.js', 'common.js'].map(rawSource))).join('\n')
  : rawSource(file);

/** An inline style with the CSSOM calls the content script uses on its host. */
function cssStyle() {
  const values = new Map();
  const style = {
    setProperty(name, value, priority = '') { values.set(String(name).toLowerCase(), { value: String(value), priority }); },
    getPropertyValue: name => values.get(String(name).toLowerCase())?.value ?? '',
    getPropertyPriority: name => values.get(String(name).toLowerCase())?.priority ?? '',
    removeProperty(name) {
      const key = String(name).toLowerCase();
      const old = values.get(key)?.value ?? '';
      values.delete(key);
      return old;
    },
    item: index => [...values.keys()][index] ?? ''
  };
  return new Proxy(style, {
    get(target, prop, receiver) {
      if (prop === 'length') return values.size;
      if (typeof prop === 'string' && /^(0|[1-9]\d*)$/.test(prop)) {
        const keys = [...values.keys()];
        return Number(prop) < keys.length ? keys[Number(prop)] : undefined;
      }
      return Reflect.get(target, prop, receiver);
    }
  });
}

async function shared() {
  const context = vm.createContext({ URL, Intl });
  vm.runInContext(await source('common.js'), context);
  vm.runInContext(await source('renderer.js'), context);
  return context.MangaLens;
}

/** The background with a stub browser API. `apps` maps a port to a fake
    app (see fakeApp); every request it sends is kept in `sent`. */
async function background({ apps = {}, stored = {}, now } = {}) {
  const listener = { addListener() {} };
  let onMessage;
  const local = {
    async get(key) { return { [key]: stored[key] === undefined ? undefined : structuredClone(stored[key]) }; },
    async set(values) { for (const [key, value] of Object.entries(values)) stored[key] = structuredClone(value); },
    async remove(key) { delete stored[key]; }
  };
  const sessionRules = [];
  const declarativeNetRequest = { async updateSessionRules(change) { sessionRules.push(structuredClone(change)); } };
  const chrome = { runtime: { getURL: () => 'chrome-extension://id/', id: 'id', onMessage: { addListener(handler) { onMessage = handler; } }, onInstalled: listener }, contextMenus: { onClicked: listener }, storage: { local, onChanged: listener }, declarativeNetRequest };
  const sent = [];
  const fetch = async (url, init = {}) => {
    const { port, pathname } = new URL(url);
    const headers = Object.fromEntries(Object.entries(init.headers || {}).map(([key, value]) => [key.toLowerCase(), value]));
    sent.push({ port: Number(port), path: pathname, method: init.method || 'GET', headers, body: init.body });
    const app = apps[port];
    if (!app) throw new TypeError('Failed to fetch');
    return app.handle(init.method || 'GET', pathname, headers, init.body);
  };
  const context = vm.createContext({ URL, Intl, chrome, AbortSignal, crypto, TextEncoder, TextDecoder, fetch, ...(now ? { Date: class extends Date { static now() { return now(); } } } : {}) });
  vm.runInContext(await source('common.js'), context);
  vm.runInContext(await source('background.js'), context);
  const receive = (message, sender) => new Promise(resolve => {
    assert.equal(onMessage(message, sender, resolve), true);
  });
  return { ...context.MangaLensBackground, stored, sent, sessionRules, receive };
}

// ---- The protocol in Node's own crypto (OpenSSL), independent of WebCrypto ----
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
const ALPHABET = '23456789ABCDEFGHJKLMNPQRSTUVWXYZ';
const newCode = () => [...randomBytes(12)].map(byte => ALPHABET[byte % 32]).join('');
const wrongCode = code => (code[0] === '2' ? '3' : '2') + code.slice(1);

/** An app on `port` that knows the client keys in `paired`; `honest: false`
    makes it a program posing as Manga Lens (it knows no key and no code). */
function fakeApp(port, { session = 'a'.repeat(32), paired = [], honest = true, now } = {}) {
  // `bodies`: every request body the app opened, as text.
  const app = { session, paired: [...paired], pending: null, code: null, request: null, pendingAt: null, bodies: [], translator: { mode: 'local' } };
  const json = (status, body, extra = {}) => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json', ...extra } });
  const find = id => app.paired.find(client => hmac(client, 'manga-lens v4 id') === id);
  app.handle = (method, path, headers, body) => {
    if (headers['x-manga-client'] !== 'extension-v5') return json(403, { code: 'client-version', error: 'version' });
    if (path === '/v5/hello') {
      const client = honest ? find(headers['x-manga-id']) : null;
      const body = { service: 'manga-lens', apiVersion: 5, sessionId: app.session, port, paired: Boolean(client) || !honest };
      if (client) body.proof = hmac(hmac(client, 'manga-lens v4 app'), `hello\n${headers['x-manga-nonce']}\n${app.session}\n${port}`);
      else if (!honest) body.proof = randomBytes(32).toString('hex');
      return json(200, body);
    }
    if (path === '/v5/pair/start') {
      // As pairing.rs: a paired key opens nothing; the same key keeps its code and request id.
      const key = headers['x-manga-key'];
      if (honest && app.paired.includes(key)) return json(200, { status: 'paired' });
      if (!honest && app.saysPaired) return json(200, { status: 'paired' });
      const expired = now && app.pendingAt !== null && now() - app.pendingAt >= 120_000;
      if (app.pending !== key || expired) {
        app.pending = key;
        app.code = newCode();
        app.request = randomBytes(8).toString('hex');
        app.pendingAt = now ? now() : null;
      }
      return json(202, { status: 'pending', expiresIn: 120, request: app.request });
    }
    if (path === '/v5/pair/confirm') {
      const key = headers['x-manga-key'], nonce = headers['x-manga-nonce'], req = headers['x-manga-pair-request'];
      if (!honest) return json(200, { status: 'paired', proof: randomBytes(32).toString('hex') });
      if (typeof req !== 'string' || !/^[a-f0-9]{16}$/.test(req)) return json(403, { code: 'client-version', error: 'version' });
      if (key !== app.pending) return json(410, { code: 'pair-stale', error: 'stale' });
      if (req !== app.request) return json(409, { code: 'pair-old-code', error: 'old code' });
      const pk = hmac(key, `manga-lens v4 pair\n${app.code}`);
      app.pending = null;
      app.request = null;
      if (headers['x-manga-pair-proof'] !== hmac(pk, `client\n${nonce}\n${app.session}`)) return json(403, { code: 'pair-code', error: 'wrong code' });
      app.paired.push(key);
      return json(200, { status: 'paired', proof: hmac(pk, `app\n${nonce}\n${app.session}`) });
    }
    const client = honest ? find(headers['x-manga-id']) : null;
    const tag = client && tagOf(client, method, path, app.session);
    if (!client || headers['x-manga-auth'] !== tag) return json(403, { code: 'auth', error: 'auth' });
    const plain = body === undefined ? null : openNode(sealKeyOf(client, 'request', app.session), `${method}\n${path}\n${app.session}`, body).toString();
    if (plain !== null) app.bodies.push(plain);
    const shown = path === '/v5/jobs' ? JSON.parse(plain)?.translator : null;
    const changed = path === '/v5/jobs' && (shown?.mode !== app.translator?.mode || shown?.host !== app.translator?.host);
    const answer = path === '/v5/health'
      ? { service: 'manga-lens', apiVersion: 5, version: '0.24.0', installationId: 'c'.repeat(32), sessionId: app.session, ready: true, queue: { pending: 0, limit: 12 }, preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'auto', revision: 1 }, translator: app.translator }
      : changed ? { code: 'translator-changed', error: 'Cách dịch trong app vừa đổi. Xem lại nhãn rồi bấm Dịch lần nữa.' }
      : path === '/v5/jobs' ? { id: '00000000-0000-4000-8000-0000000000aa', status: 'queued' }
      : { id: path.split('/').pop(), status: 'done', result: { regions: [] } };
    const status = changed ? 409 : path === '/v5/jobs' ? 202 : 200;
    const packet = sealNode(sealKeyOf(client, 'reply', app.session), `reply\n${tag}\n${status}`, JSON.stringify(answer));
    return new Response(packet, { status, headers: { 'content-type': 'application/octet-stream' } });
  };
  return app;
}

const SECRET = '1'.repeat(64);
const CLIENT_KEY = sha(SECRET);

test('settings keep known values only and drop unknown keys', async () => {
  const { settings, DEFAULTS } = await shared();
  const old = settings({ engineUrl: 'https://remote.invalid', pipelineMode: 'vision', autoConnect: false, targetLanguage: 'en' });
  assert.deepEqual(Object.keys(old).sort(), Object.keys(DEFAULTS).sort());
  assert.equal(old.targetLanguage, 'en');
  assert.equal(settings({ targetLanguage: 'auto', sourceLanguage: '__proto__' }).sourceLanguage, 'ja');
  assert.equal(settings({ targetLanguage: 'auto' }).targetLanguage, 'vi');
  // The app reads Japanese only and has no "auto" (crates/core/src/preferences.rs READABLE).
  assert.equal(settings({ sourceLanguage: 'auto' }).sourceLanguage, 'ja');
  assert.equal(settings({ sourceLanguage: 'ko' }).sourceLanguage, 'ja');
  assert.equal(settings({ targetLanguage: 'ja' }).targetLanguage, 'vi', 'never into the comic\'s own language');
  assert.equal(settings({ interface: 'fr', theme: 'sepia' }).interface, 'vi');
  assert.equal(settings({ theme: 'sepia' }).theme, 'auto');
  assert.equal(settings({ interface: 'en', theme: 'dark' }).theme, 'dark');
  assert.equal(settings({ languagesPending: 'yes' }).languagesPending, false);
  assert.equal(settings({ interfacePending: 1 }).interfacePending, false);
  // No browser in this test: the default interface is Vietnamese.
  assert.equal(settings({}).interface, 'vi');
  assert.equal(settings({ minWidth: 1, minHeight: 99999 }).minWidth, 64);
  assert.equal(settings({ minHeight: 99999 }).minHeight, 2000);
  assert.equal(settings({ fontFamily: 'wingdings' }).fontFamily, 'sans');
});

test('the languages are the ones the app accepts', async () => {
  const { LANGUAGES } = await shared();
  const rust = await readFile(new URL('../crates/core/src/language.rs', import.meta.url), 'utf8');
  const codes = [...rust.matchAll(/Self::\w+ => "([a-z]{2})"/g)].map(match => match[1]);
  assert.ok(codes.length >= 10, 'read the codes from language.rs');
  assert.deepEqual(Object.keys(LANGUAGES).sort(), [...new Set(codes)].sort());
});

test('the readable languages are the ones the app reads', async () => {
  const { READABLE } = await shared();
  const rust = await readFile(new URL('../crates/core/src/preferences.rs', import.meta.url), 'utf8');
  const line = rust.match(/pub const READABLE: \[Language; \d+\] = \[([^\]]*)\]/);
  assert.ok(line, 'read READABLE from preferences.rs');
  const names = { Ja: 'ja' };
  assert.deepEqual([...READABLE], line[1].split(',').map(name => names[name.trim().replace('Language::', '')]));
});

const VIETNAMESE = /[\u00c0-\u00d6\u00d8-\u00f6\u00f8-\u1ef9]/; // Latin letters with marks, not \u00d7 or \u00f7
const placeholders = text => [...text.matchAll(/\{(\w*)\}/g)].map(match => match[1]).sort();

test('the app window has English for every @tr, with the same placeholders', async () => {
  const slint = await readFile(new URL('../crates/ui/ui/app.slint', import.meta.url), 'utf8');
  const po = await readFile(new URL('../crates/ui/translations/en/LC_MESSAGES/manga-lens-ui.po', import.meta.url), 'utf8');
  const unquote = text => JSON.parse(`"${text}"`);
  const literal = '"((?:[^"\\\\]|\\\\.)*)"';
  const wanted = new Map();
  for (const match of slint.matchAll(new RegExp(`@tr\\(\\s*${literal}(?:\\s*\\|\\s*${literal}\\s*%)?`, 'g'))) {
    wanted.set(unquote(match[1]), match[2] === undefined ? null : unquote(match[2]));
  }
  assert.ok(wanted.size > 50, 'read the @tr strings of app.slint');
  const entries = new Map();
  for (const block of po.split(/\r?\n\r?\n/)) {
    const field = name => block.match(new RegExp(`^${name.replace(/[[\]]/g, '\\$&')} ${literal}$`, 'm'));
    const id = field('msgid');
    if (!id || !id[1]) continue;
    const plural = field('msgid_plural');
    entries.set(unquote(id[1]), plural
      ? { plural: unquote(plural[1]), forms: [unquote(field('msgstr[0]')[1]), unquote(field('msgstr[1]')[1])] }
      : { text: unquote(field('msgstr')[1]) });
  }
  for (const [id, plural] of wanted) {
    const entry = entries.get(id);
    assert.ok(entry, `English missing for: ${id}`);
    if (plural === null) {
      assert.ok(entry.text, `empty English for: ${id}`);
      assert.deepEqual(placeholders(entry.text), placeholders(id), id);
    } else {
      assert.equal(entry.plural, plural, id);
      for (const form of entry.forms) assert.ok(form, `empty plural English for: ${id}`);
      assert.deepEqual(placeholders(entry.forms[1]), placeholders(plural), plural);
    }
  }
  assert.deepEqual([...entries.keys()].filter(id => !wanted.has(id)), [], 'English for texts app.slint no longer has');
});

test('the app\'s preferences become the kept copy; anything malformed is ignored', async () => {
  const { isShared, fromApp } = await background();
  const shared = { source: 'ja', target: 'en', interface: 'en', theme: 'dark', revision: 3 };
  assert.ok(isShared(shared));
  assert.deepEqual({ ...fromApp(shared) }, { sourceLanguage: 'ja', targetLanguage: 'en', interface: 'en', theme: 'dark', languagesPending: false, interfacePending: false });
  for (const bad of [null, 'ja', { ...shared, source: 'auto' }, { ...shared, target: 'xx' }, { ...shared, interface: 'fr' }, { ...shared, theme: 'sepia' }]) {
    assert.ok(!isShared(bad), JSON.stringify(bad));
  }
});

test('restoration warnings stay visible', async () => {
  const { renderer } = await shared();
  const regions = [{ automatic: true, translated: 'Text' }];
  assert.match(renderer.translationNotice({ regions, warnings: ['Chưa phục hồi nền: chỉ hiển thị chữ có viền.'] }), /Chưa phục hồi nền/);
  assert.match(renderer.translationNotice({ regions, warnings: [] }), /chồng lên chữ gốc/);
  assert.equal(renderer.translationNotice({ regions, restoration: { patches: [{}] }, warnings: [] }), '');
  assert.match(renderer.translationNotice({ regions, restoration: { patches: [] }, warnings: [] }), /chữ gốc có thể vẫn còn/);
  assert.match(renderer.translationNotice({ regions, restoration: { patches: [] }, restorationEnabled: false }), /đang tắt/);
  assert.equal(renderer.translationNotice({ regions: [{ translated: 'Manual' }] }), '');
  assert.match(renderer.translationNotice({ regions }, 1), /Xem chữ gốc và bản dịch/);
});

/** renderer.js with stub image decoding and canvas: each decoded patch is a
    fake bitmap that records whether it was closed. */
async function rendererWithPatches() {
  const bitmaps = [];
  const drawn = [];
  const decoding = { failures: 0, calls: 0, active: 0, most: 0 };
  const context = vm.createContext({
    URL, Intl, atob, Blob,
    createImageBitmap: async blob => {
      decoding.calls += 1;
      decoding.active += 1;
      decoding.most = Math.max(decoding.most, decoding.active);
      await new Promise(setImmediate);
      decoding.active -= 1;
      if (decoding.failures > 0) { decoding.failures -= 1; throw new Error('decode'); }
      const bitmap = { width: 10, height: 10, closed: false, close() { this.closed = true; } };
      bitmaps.push(bitmap);
      return bitmap;
    },
    document: { createElement: () => ({ getContext: () => ({ drawImage: image => drawn.push(image) }) }) }
  });
  vm.runInContext(await source('common.js'), context);
  vm.runInContext(await source('renderer.js'), context);
  const { renderer } = context.MangaLens;
  const pngFor = name => {
    const ihdr = Buffer.alloc(33);
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]).copy(ihdr, 0);
    ihdr.writeUInt32BE(13, 8);
    ihdr.write('IHDR', 12, 'ascii');
    ihdr.writeUInt32BE(10, 16);
    ihdr.writeUInt32BE(10, 20);
    ihdr[24] = 8; ihdr[25] = 2;
    const iend = Buffer.from([0, 0, 0, 0, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82]);
    return `data:image/png;base64,${Buffer.concat([ihdr, iend, Buffer.from(name)]).toString('base64')}`;
  };
  const patch = name => ({ box: [0, 0, 10, 10], image: pngFor(name) });
  const result = (...names) => ({ regions: [], restoration: { patches: names.map(patch) } });
  const draw = value => renderer.render({ width: 10, height: 10 }, [], { restoration: value.restoration });
  // Fills the cache with patches nobody holds, pushing older ones out.
  const crowd = async (tag, count = 520) => {
    for (let index = 0; index < count; index += 1) (await renderer.prepareResult(result(`${tag}${index}`)))();
  };
  return { renderer, bitmaps, drawn, result, draw, crowd, decoding };
}

test('restoration patches stay decoded while a result that uses them is held, and leave the cache after', async () => {
  const { renderer, bitmaps, drawn, result, draw, crowd } = await rendererWithPatches();
  const page = result('A');
  const release = await renderer.prepareResult(page);
  const a = bitmaps.at(-1);
  await crowd('x');
  assert.doesNotThrow(() => draw(page), 'a held patch is never evicted');
  assert.equal(drawn.at(-1), a);
  assert.equal(a.closed, false);

  // The 512 counts held patches too: released, the patch is the oldest and
  // leaves the cache when the next result is prepared.
  release();
  assert.equal(bitmaps.filter(bitmap => !bitmap.closed).length, 512, 'the cache keeps at most 512 patches');
  await crowd('w', 1);
  assert.equal(a.closed, true, 'released, the oldest patch leaves the cache');
  assert.throws(() => draw(page), /Chưa nạp xong lớp phục hồi nền/);
  assert.equal(bitmaps.filter(bitmap => !bitmap.closed).length, 512);
});

test('releasing a held result twice does not let go of another hold on the same patch', async () => {
  const { renderer, bitmaps, result, draw, crowd } = await rendererWithPatches();
  const page = result('B');
  const first = await renderer.prepareResult(page);
  const second = await renderer.prepareResult(page);
  assert.equal(bitmaps.length, 1, 'one decode for both');
  first();
  first();
  await crowd('y');
  assert.doesNotThrow(() => draw(page), 'the second hold still keeps the patch');
  assert.equal(bitmaps[0].closed, false);
  second();
  await crowd('v', 1);
  assert.equal(bitmaps[0].closed, true);
});

test('a result whose patch cannot be decoded holds nothing, and the patch is decoded again next time', async () => {
  const { renderer, bitmaps, result, crowd } = await rendererWithPatches();
  const bad = { regions: [], restoration: { patches: [result('C').restoration.patches[0], { box: [0, 0, 10, 10], image: 'not an image' }] } };
  await assert.rejects(renderer.prepareResult(bad), /Dữ liệu ảnh không hợp lệ/);
  const c = bitmaps.at(-1);
  await crowd('z');
  assert.equal(c.closed, true, 'the patch that did decode is not left held');
  await assert.rejects(renderer.prepareResult(bad), /Dữ liệu ảnh không hợp lệ/);
});

test('a result\'s patches are decoded one at a time, and the first that fails stops the rest', async () => {
  const { renderer, bitmaps, result, decoding, crowd } = await rendererWithPatches();
  await (await renderer.prepareResult(result('H1', 'H2', 'H3', 'H4')))();
  assert.equal(decoding.most, 1, 'never two decodes of one result at once');
  // The second patch fails: the third is never decoded, the first is let go.
  const failing = result('J1', 'J2', 'J3');
  const before = bitmaps.length;
  (await renderer.prepareResult(result('J1')))();
  decoding.calls = 0;
  decoding.failures = 1;
  await assert.rejects(renderer.prepareResult(failing), /Không giải mã được ảnh/);
  assert.equal(decoding.calls, 1, 'J1 was cached, J2 failed, J3 was never started');
  assert.equal(bitmaps.length, before + 1);
  await crowd('k');
  assert.equal(bitmaps[before].closed, true, 'J1 is not left held');
});

test('a patch whose decode failed once is decoded again for the next result', async () => {
  const { renderer, bitmaps, result, draw, decoding } = await rendererWithPatches();
  const page = result('F');
  decoding.failures = 1;
  await assert.rejects(renderer.prepareResult(page), /Không giải mã được ảnh/);
  const release = await renderer.prepareResult(page);
  assert.equal(bitmaps.length, 1);
  assert.doesNotThrow(() => draw(page));
  release();
});

test('a result with more patches than the cache keeps is drawn whole, and the cache shrinks back when it is let go', async () => {
  const { renderer, bitmaps, result, draw } = await rendererWithPatches();
  const page = result(...Array.from({ length: 600 }, (_, index) => `G${index}`));
  const release = await renderer.prepareResult(page);
  assert.doesNotThrow(() => draw(page), 'every patch of a held result stays');
  assert.equal(bitmaps.filter(bitmap => !bitmap.closed).length, 600);
  release();
  assert.equal(bitmaps.filter(bitmap => !bitmap.closed).length, 512, 'trimmed as soon as nobody holds them');
});

test('two results prepared at once share one decode of a patch and both can draw it', async () => {
  const { renderer, bitmaps, result, draw } = await rendererWithPatches();
  const page = result('D');
  const [first, second] = await Promise.all([renderer.prepareResult(page), renderer.prepareResult(result('D', 'E'))]);
  assert.equal(bitmaps.length, 2);
  assert.doesNotThrow(() => draw(page));
  first(); second();
});

test('an English warning from the app about restoration is not doubled', async () => {
  const { renderer, setLanguage } = await shared();
  setLanguage('en');
  const regions = [{ automatic: true, translated: 'Text' }];
  const warning = 'No background restoration: only outlined text is shown, nothing is painted over.';
  assert.equal(renderer.translationNotice({ regions, warnings: [warning] }), warning);
  assert.match(renderer.translationNotice({ regions, warnings: [] }), /sits over the original text/);
});

test('renderer wraps Vietnamese and unbroken Japanese without dropping text', async () => {
  const { renderer } = await shared();
  const ctx = { measureText: text => ({ width: Array.from(text).length * 5 }) };
  for (const text of ['Xin chào bạn, hôm nay thế nào?', 'これは縦書きの文章です', 'Câu thứ nhất.\nCâu thứ hai.']) {
    const lines = renderer.wrapText(ctx, text, 50);
    assert.equal(lines.join('').replace(/\s/g, ''), text.replace(/\s/g, ''));
    assert.ok(lines.every(line => ctx.measureText(line).width <= 50));
  }
  assert.throws(() => renderer.checkSize(20000, 1000));
  assert.doesNotThrow(() => renderer.checkSize(1000, 2000));
});

test('images on this machine or the local network are private addresses', async () => {
  const { isPrivateHost } = await background();
  for (const host of ['localhost', 'app.localhost', '127.0.0.1', '10.1.2.3', '172.16.0.1', '172.31.255.255', '192.168.1.10', '169.254.1.1', '100.64.0.1', '0.0.0.0', '[::1]', '[fd00::1]', '[fe80::1]', '[::ffff:192.168.1.1]', 'localhost.', 'app.localhost.', '[::ffff:7f00:1]', '[::ffff:c0a8:101]', '[::ffff:a01:203]']) {
    assert.equal(isPrivateHost(host), true, host);
  }
  for (const host of ['example.com', '8.8.8.8', '172.32.0.1', '192.169.0.1', '[2606:4700::1111]', 'cdn.localhost.example.com', 'example.com.', '[::ffff:808:808]']) {
    assert.equal(isPrivateHost(host), false, host);
  }
});

test('only an API v5 health of Manga Lens counts as the app', async () => {
  const { isHealth } = await background();
  assert.equal(isHealth({ service: 'manga-lens', apiVersion: 3, installationId: 'a'.repeat(32), sessionId: 'b'.repeat(32), ready: false }), false, 'older API version');
  const health = { service: 'manga-lens', apiVersion: 5, installationId: 'a'.repeat(32), sessionId: 'b'.repeat(32), ready: false };
  assert.equal(isHealth(health), true);
  assert.equal(isHealth({ ...health, apiVersion: 2 }), false);
  assert.equal(isHealth({ ...health, sessionId: 'x' }), false);
  assert.equal(isHealth({ ...health, service: 'other' }), false);
});

test('the translator view accepts exactly a mode and the API host when applicable', async () => {
  const { validateTranslator } = await shared();
  for (const view of [{ mode: 'local' }, { mode: 'api', host: 'provider.example' }, { mode: 'api', host: 'a'.repeat(253) }, { mode: 'api', host: '[::1]' }]) {
    assert.equal(validateTranslator(view), view);
  }
  for (const view of [
    null, [], {}, { mode: 'other' }, { mode: 'local', host: 'provider.example' }, { mode: 'api', host: 'provider.example', key: 'extra' },
    { mode: 'api' }, ...['', 'provider.example/chat', 'provider.example:443', '[::1]:443', '[::1]/x', '[ ::1]', 'provider .example', 'a'.repeat(254)].map(host => ({ mode: 'api', host }))
  ]) {
    assert.equal(validateTranslator(view), null);
  }
});

test('the sealed job carries the translator shown at the click and does not resubmit after a change', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const sender = { id: 'id', tab: { id: 1 }, frameId: 0, url: 'https://comic.example/' };
  await b.receive({ type: 'FRAME', page: 'a'.repeat(32), since: 1000 }, sender);
  const submit = translator => b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUJD', translator, page: 'a'.repeat(32), stopGen: 0 }, sender);
  const before = await b.receive({ type: 'STATUS' }, sender);
  const apiView = { mode: 'api', host: 'provider.example' };
  app.translator = apiView;

  const refused = await submit(before.data.translator);
  assert.equal(refused.ok, false);
  assert.equal(refused.code, 'translator-changed');
  assert.equal(refused.error, 'Cách dịch trong app vừa đổi. Xem lại nhãn rồi bấm Dịch lần nữa.');
  assert.deepEqual(structuredClone(refused.translator), apiView);
  assert.equal(b.sent.filter(request => request.path === '/v5/health').length, 3, 'refreshes again after the refusal');
  assert.deepEqual(app.bodies.map(body => JSON.parse(body).translator), [{ mode: 'local' }]);
  assert.ok(!Object.keys(b.stored).some(key => key.startsWith('job:')));

  const accepted = await submit(refused.translator);
  assert.equal(accepted.ok, true);
  assert.deepEqual(app.bodies.map(body => JSON.parse(body).translator), [{ mode: 'local' }, apiView]);
  assert.ok(!JSON.stringify(b.stored).includes(apiView.host));
  assert.ok(!b.sent.some(request => request.method === 'PUT'));
});

test('an unknown translator refreshes health without posting a job', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const sender = { id: 'id', tab: { id: 1 }, frameId: 0, url: 'https://comic.example/' };
  await b.receive({ type: 'FRAME', page: 'a'.repeat(32), since: 1000 }, sender);
  const submit = translator => b.receive({ type: 'CREATE_JOB', image: 'x', translator, page: 'a'.repeat(32), stopGen: 0 }, sender);
  assert.equal((await submit(null)).code, 'translator-unknown');
  app.translator = { mode: 'api', host: 'provider.example/path' };
  const invalid = await submit({ mode: 'local' });
  assert.equal(invalid.code, 'translator-unknown');
  assert.equal(invalid.translator, null);
  assert.equal(b.sent.filter(request => request.path === '/v5/health').length, 2);
  assert.ok(!b.sent.some(request => request.path === '/v5/jobs'));
});

function stubElement() {
  const children = [], attributes = new Map(), listeners = new Map();
  return {
    children, attributes, listeners, dataset: {}, textContent: '',
    append(...nodes) { children.push(...nodes); },
    replaceChildren(...nodes) { children.splice(0, children.length, ...nodes); },
    setAttribute(key, value) { attributes.set(key, value); },
    removeAttribute(key) { attributes.delete(key); },
    addEventListener(event, callback) { listeners.set(event, callback); },
    set innerHTML(_) { assert.fail('translator label must use text'); }
  };
}

test('the popup shows the translator as text in both languages and hides it when disconnected', async () => {
  const host = '<b>provider.example';
  const cases = [
    ['vi', { mode: 'local' }, 'Dịch trên máy'],
    ['en', { mode: 'local' }, 'Translating on this computer'],
    ['vi', { mode: 'api', host }, 'Dịch qua API: ' + host],
    ['en', { mode: 'api', host }, 'Translating through the API: ' + host]
  ];
  assert.match(await source('popup.html'), /<p [^>]*id="translator" hidden><\/p>/);
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  for (const [language, translator, expected] of cases) {
    const nodes = new Map();
    const get = id => {
      if (!nodes.has(id)) nodes.set(id, stubElement());
      return nodes.get(id);
    };
    const document = {
      getElementById: get, createElement: stubElement, querySelectorAll: () => [],
      documentElement: stubElement(), title: 'Manga Lens'
    };
    let status = { state: 'connected', ready: true, translator };
    let activeTab = { id: 7 };
    const queries = [];
    const sent = [];
    const chrome = {
      storage: { local: { async get() { return { settings: { interface: language } }; } }, onChanged: { addListener() {} } },
      tabs: { async query(info) { queries.push(structuredClone(info)); return activeTab ? [activeTab] : []; } },
      runtime: { async sendMessage(message) {
        sent.push(structuredClone(message));
        return { ok: true, data: message.type === 'STATUS' ? status : { enabled: true, count: 1, busy: 0, done: 0, translatorRejections: 0 } };
      } }
    };
    const context = vm.createContext({ document, chrome, Intl, setInterval() {} });
    vm.runInContext(common, context);
    vm.runInContext(popup, context);
    await new Promise(setImmediate);
    assert.equal(sent[0].type, 'STATUS', 'opening the popup refreshes health');
    assert.deepEqual(queries, [{ active: true, currentWindow: true }], 'popup queries active tab once on open');
    assert.equal(get('translator').textContent, expected);
    assert.equal(get('translator').hidden, false);
    // Changing the active tab after popup opens must not retarget its commands.
    activeTab = { id: 99 };
    get('translate').listeners.get('click')();
    await new Promise(setImmediate);
    assert.deepEqual(sent.at(-1), { type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 7, translator });
    assert.equal(queries.length, 1, 'popup never re-queries active tab');
    status = { state: 'no-app' };
    get('retry').listeners.get('click')();
    await new Promise(setImmediate);
    assert.equal(get('translator').hidden, true);
    assert.equal(get('translator').textContent, '');
  }
});

test('popup without an active tab sends no PAGE command and only closes on OPEN_PANEL success', async () => {
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  // Subcase 1: no active tab -> shows no-page state without sending PAGE, panel click does not close.
  {
    const nodes = new Map();
    const get = id => { if (!nodes.has(id)) nodes.set(id, stubElement()); return nodes.get(id); };
    const document = { getElementById: get, createElement: stubElement, querySelectorAll: () => [], documentElement: stubElement(), title: 'Manga Lens' };
    const sent = [];
    let closed = 0;
    const chrome = {
      storage: { local: { async get() { return { settings: { interface: 'vi' } }; } }, onChanged: { addListener() {} } },
      tabs: { async query() { return []; } },
      runtime: { async sendMessage(msg) {
        sent.push(structuredClone(msg));
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        return { ok: true, data: {} };
      } }
    };
    const context = vm.createContext({ document, chrome, Intl, setInterval() {}, window: { close() { closed += 1; } } });
    vm.runInContext(common, context);
    vm.runInContext(popup, context);
    await new Promise(setImmediate);
    assert.deepEqual(sent.filter(m => m.type === 'PAGE'), [], 'no PAGE sent without a tab');
    assert.match(get('summary').textContent, /Trang này không dịch được/);
    assert.equal(get('page-actions').hidden, true);
    await get('panel').listeners.get('click')();
    assert.equal(closed, 0, 'popup stays open when OPEN_PANEL cannot run');
    assert.deepEqual(sent.filter(m => m.type === 'PAGE'), []);
  }
  // Subcase 2: OPEN_PANEL fails or returns opened:false -> stays open; OPEN_PANEL returns opened:true -> closes.
  {
    const nodes = new Map();
    const get = id => { if (!nodes.has(id)) nodes.set(id, stubElement()); return nodes.get(id); };
    const document = { getElementById: get, createElement: stubElement, querySelectorAll: () => [], documentElement: stubElement(), title: 'Manga Lens' };
    let panelMode = 'fail';
    let closed = 0;
    const sent = [];
    const chrome = {
      storage: { local: { async get() { return { settings: { interface: 'vi' } }; } }, onChanged: { addListener() {} } },
      tabs: { async query() { return [{ id: 12 }]; } },
      runtime: { async sendMessage(msg) {
        sent.push(structuredClone(msg));
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'PAGE' && msg.action === 'OPEN_PANEL') {
          if (panelMode === 'fail') return { ok: false, code: 'no-page', error: 'no page' };
          if (panelMode === 'disabled') return { ok: true, data: { enabled: false, count: 1, busy: 0, done: 0, translatorRejections: 0, opened: false } };
          return { ok: true, data: { enabled: true, count: 1, busy: 0, done: 0, translatorRejections: 0, opened: true } };
        }
        return { ok: true, data: { enabled: true, count: 1, busy: 0, done: 0, translatorRejections: 0 } };
      } }
    };
    const context = vm.createContext({ document, chrome, Intl, setInterval() {}, window: { close() { closed += 1; } } });
    vm.runInContext(common, context);
    vm.runInContext(popup, context);
    await new Promise(setImmediate);
    await get('panel').listeners.get('click')();
    assert.equal(closed, 0, 'failed OPEN_PANEL must not close popup');
    panelMode = 'disabled';
    await get('panel').listeners.get('click')();
    assert.equal(closed, 0, 'OPEN_PANEL with opened:false must not close popup');
    assert.equal(get('panel').disabled, true, 'popup reflects disabled page state');
    assert.equal(get('summary').textContent, 'Đang tắt nút Dịch trên ảnh.');
    panelMode = 'opened';
    await get('panel').listeners.get('click')();
    assert.equal(closed, 1, 'OPEN_PANEL with opened:true closes popup');
    assert.deepEqual(sent.filter(m => m.type === 'PAGE' && m.action === 'OPEN_PANEL'), [
      { type: 'PAGE', action: 'OPEN_PANEL', tabId: 12 },
      { type: 'PAGE', action: 'OPEN_PANEL', tabId: 12 },
      { type: 'PAGE', action: 'OPEN_PANEL', tabId: 12 }
    ]);
  }
});

test('popup shows Stop when ownedJobs > 0 even if busy is 0, and hides it after STOP_ALL clears ownedJobs', async () => {
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  const nodes = new Map();
  const get = id => { if (!nodes.has(id)) nodes.set(id, stubElement()); return nodes.get(id); };
  const document = { getElementById: get, createElement: stubElement, querySelectorAll: () => [], documentElement: stubElement(), title: 'Manga Lens' };
  let pageReply = { enabled: true, count: 2, busy: 0, done: 0, translatorRejections: 0, ownedJobs: 1 };
  let tick = null;
  const sent = [];
  const chrome = {
    storage: { local: { async get() { return { settings: { interface: 'vi' } }; } }, onChanged: { addListener() {} } },
    tabs: { async query() { return [{ id: 7 }]; } },
    runtime: { async sendMessage(msg) {
      sent.push(structuredClone(msg));
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
      if (msg.type === 'PAGE' && msg.action === 'STOP_ALL') {
        pageReply = { enabled: true, count: 2, busy: 0, done: 0, translatorRejections: 0, ownedJobs: 0 };
        return { ok: true, data: pageReply };
      }
      return { ok: true, data: pageReply };
    } }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval(fn) { tick = fn; } });
  vm.runInContext(common, context);
  vm.runInContext(popup, context);
  await new Promise(setImmediate);

  // Main frame busy: 0, hanging iframe owns 1 job -> Stop button container (#busy) is shown.
  assert.equal(get('busy').hidden, false, 'Stop stays visible when busy is 0 but ownedJobs > 0');
  assert.equal(get('busy-sep').hidden, false, '#busy-sep is shown when connected');
  assert.equal(get('busy-count').textContent, '1');

  // Clicking Stop sends STOP_ALL and hides #busy once ownedJobs drops to 0.
  get('stop').listeners.get('click')();
  await new Promise(setImmediate);
  assert.deepEqual(sent.at(-1), { type: 'PAGE', action: 'STOP_ALL', tabId: 7 });
  assert.equal(get('busy').hidden, true, 'Stop hides once busy and ownedJobs are both 0');

  // Polling updates: busy > ownedJobs uses busy; busy > 0 with ownedJobs 0 shows Stop; missing ownedJobs with busy 0 hides Stop.
  pageReply = { enabled: true, count: 3, busy: 2, done: 0, translatorRejections: 0, ownedJobs: 1 };
  tick();
  await new Promise(setImmediate);
  assert.equal(get('busy').hidden, false);
  assert.equal(get('busy-count').textContent, '2');

  pageReply = { enabled: true, count: 3, busy: 1, done: 0, translatorRejections: 0, ownedJobs: 0 };
  tick();
  await new Promise(setImmediate);
  assert.equal(get('busy').hidden, false);
  assert.equal(get('busy-sep').hidden, false, '#busy-sep is shown when connected with busy > 0');
  assert.equal(get('busy-count').textContent, '1');

  pageReply = { enabled: true, count: 3, busy: 0, done: 0, translatorRejections: 0 };
  tick();
  await new Promise(setImmediate);
  assert.equal(get('busy').hidden, true);
});

test('popup shows Stop and disables Translate and Panel when noFrames is true and ownedJobs > 0', async () => {
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  const nodes = new Map();
  const get = id => { if (!nodes.has(id)) nodes.set(id, stubElement()); return nodes.get(id); };
  const document = { getElementById: get, createElement: stubElement, querySelectorAll: () => [], documentElement: stubElement(), title: 'Manga Lens' };
  let pageReply = { count: 0, busy: 0, done: 0, enabled: false, translatorRejections: 0, ownedJobs: 1, noFrames: true };
  const sent = [];
  const chrome = {
    storage: { local: { async get() { return { settings: { interface: 'vi' } }; } }, onChanged: { addListener() {} } },
    tabs: { async query() { return [{ id: 7 }]; } },
    runtime: { async sendMessage(msg) {
      sent.push(structuredClone(msg));
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
      if (msg.type === 'PAGE' && msg.action === 'STOP_ALL') {
        pageReply = { count: 0, busy: 0, done: 0, enabled: false, translatorRejections: 0, ownedJobs: 0, noFrames: true };
        return { ok: true, data: pageReply };
      }
      return { ok: true, data: pageReply };
    } }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval() {} });
  vm.runInContext(common, context);
  vm.runInContext(popup, context);
  await new Promise(setImmediate);

  assert.equal(get('busy').hidden, false, 'Stop is shown when noFrames is true and ownedJobs > 0');
  assert.equal(get('busy-count').textContent, '1');
  assert.equal(get('translate').disabled, true, 'Translate visible is disabled when noFrames is true');
  assert.equal(get('panel').disabled, true, 'Open panel is disabled when noFrames is true');
  assert.match(get('summary').textContent, /Trang này không dịch được/);

  get('stop').listeners.get('click')();
  await new Promise(setImmediate);
  assert.deepEqual(sent.at(-1), { type: 'PAGE', action: 'STOP_ALL', tabId: 7 });
  assert.equal(get('busy').hidden, true, 'Stop hides after STOP_ALL clears ownedJobs');
  assert.equal(get('translate').disabled, true);
  assert.equal(get('panel').disabled, true);
});

test('popup shows Stop without page-actions when disconnected with active jobs, polls SUMMARY, and hides page when idle', async () => {
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  const runCase = async initialReply => {
    const nodes = new Map();
    const get = id => { if (!nodes.has(id)) nodes.set(id, stubElement()); return nodes.get(id); };
    const document = { getElementById: get, createElement: stubElement, querySelectorAll: () => [], documentElement: stubElement(), title: 'Manga Lens' };
    let pageReply = initialReply;
    let tick = null;
    const sent = [];
    const chrome = {
      storage: { local: { async get() { return { settings: { interface: 'vi' } }; } }, onChanged: { addListener() {} } },
      tabs: { async query() { return [{ id: 7 }]; } },
      runtime: { async sendMessage(msg) {
        sent.push(structuredClone(msg));
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'many', message: 'Nhiều app đang mở' } };
        if (msg.type === 'PAGE' && msg.action === 'STOP_ALL') {
          pageReply = { enabled: true, count: 2, busy: 0, done: 0, translatorRejections: 0, ownedJobs: 0 };
          return { ok: true, data: pageReply };
        }
        return { ok: true, data: pageReply };
      } }
    };
    const context = vm.createContext({ document, chrome, Intl, setInterval(fn) { tick = fn; } });
    vm.runInContext(common, context);
    vm.runInContext(popup, context);
    await new Promise(setImmediate);
    return { get, sent, tick };
  };

  // Disconnected ('many') with ownedJobs: 1, busy: 0 -> #page and #busy shown, #page-actions hidden, #summary empty.
  const active = await runCase({ enabled: true, count: 2, busy: 0, done: 0, translatorRejections: 0, ownedJobs: 1 });
  assert.equal(active.get('page').hidden, false, '#page is shown when disconnected but ownedJobs > 0');
  assert.equal(active.get('busy').hidden, false, '#busy (Stop) is shown when disconnected but ownedJobs > 0');
  assert.equal(active.get('busy-count').textContent, '1');
  assert.equal(active.get('summary').textContent, '');
  assert.equal(active.get('busy-sep').hidden, true, '#busy-sep is hidden when disconnected');
  assert.equal(active.get('page-actions').hidden, true, '#page-actions stays hidden when disconnected');

  // Polling interval still requests SUMMARY while disconnected.
  const beforePoll = active.sent.length;
  active.tick();
  await new Promise(setImmediate);
  assert.deepEqual(active.sent.slice(beforePoll), [{ type: 'PAGE', action: 'SUMMARY', tabId: 7 }]);

  // Clicking Stop sends PAGE STOP_ALL with tabId and hides #page once ownedJobs and busy drop to 0.
  active.get('stop').listeners.get('click')();
  await new Promise(setImmediate);
  assert.deepEqual(active.sent.at(-1), { type: 'PAGE', action: 'STOP_ALL', tabId: 7 });
  assert.equal(active.get('page').hidden, true, '#page hides once STOP_ALL clears active jobs while disconnected');

  // Disconnected ('many') with ownedJobs: 0, busy: 0 -> #page is hidden.
  const idle = await runCase({ enabled: true, count: 2, busy: 0, done: 0, translatorRejections: 0, ownedJobs: 0 });
  assert.equal(idle.get('page').hidden, true, '#page is hidden when disconnected with no active jobs');
});

test('a failed job shows its specific short label on the toolbar and falls back for unknown or malformed codes', async () => {
  const [common, overlay, content] = await Promise.all([source('common.js'), source('overlay.js'), source('content.js')]);
  for (const [pollReply, expectedLabel, expectedTitle] of [
    [{ status: 'error', error: 'Đã chạm trần 50000 token hôm nay.', code: 'token-cap' }, 'Chạm trần token', 'Đã chạm trần 50000 token hôm nay.'],
    [{ status: 'error', error: 'Không đọc được số token đã dùng, nên hôm nay tạm dừng gửi tới API.', code: 'token-ledger' }, 'Lỗi sổ token', 'Không đọc được số token đã dùng, nên hôm nay tạm dừng gửi tới API.'],
    [{ status: 'error', error: 'Bản dịch bị cắt vì hết token.', code: 'truncated' }, 'Hết token', 'Bản dịch bị cắt vì hết token.'],
    [{ status: 'error', error: 'Lỗi bất ngờ.', code: 'unknown-code' }, 'Không dịch được', 'Lỗi bất ngờ.'],
    [{ status: 'error', error: 'Lỗi mã xấu.', code: 'BAD_CODE!' }, 'Không dịch được', 'Lỗi mã xấu.'],
    [{ status: 'error', error: 'Lỗi mã dài.', code: 'a'.repeat(33) }, 'Không dịch được', 'Lỗi mã dài.'],
    // A well-formed code that names an Object.prototype member, not a label.
    [{ status: 'error', error: 'Lỗi mã lạ.', code: 'constructor' }, 'Không dịch được', 'Lỗi mã lạ.']
  ]) {
    let onMessage, shadow;
    const makeNode = (tag = 'div') => {
      const node = stubElement();
      node.tagName = tag.toUpperCase();
      node.style = cssStyle();
      node.hidden = false;
      node.className = '';
      node.classList = { toggle() {} };
      node.prepend = (...items) => node.children.unshift(...items);
      node.remove = () => {};
      node.contains = () => false;
      node.querySelector = () => null;
      node.querySelectorAll = () => [];
      node.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 600, width: 400, height: 600 });
      node.attachShadow = () => { shadow = makeNode('shadow'); return shadow; };
      return node;
    };
    const img = makeNode('img');
    img.src = 'data:image/png;base64,QUJD';
    img.currentSrc = img.src;
    img.isConnected = true;
    const docEl = makeNode('html');
    const docListeners = new Map();
    const document = {
      documentElement: docEl,
      images: [img],
      hidden: false,
      createElement: makeNode,
      createElementNS: (_, tag) => makeNode(tag),
      addEventListener(event, cb, options) {
        const capture = typeof options === 'boolean' ? options : Boolean(options?.capture);
        if (!docListeners.has(event)) docListeners.set(event, []);
        docListeners.get(event).push({ cb, capture });
      }
    };
    const chrome = {
      storage: { local: { async get() { return { settings: { interface: 'vi' } }; } }, onChanged: { addListener() {} } },
      runtime: {
        id: 'id',
        onMessage: { addListener(handler) { onMessage = handler; } },
        async sendMessage(msg) {
          if (msg.type === 'FRAME' || msg.type === 'LEAVE') return { ok: true, data: {} };
          if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 0 } };
          if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'api', host: 'provider.example' } } };
          if (msg.type === 'CREATE_JOB') return { ok: true, data: { id: '00000000-0000-4000-8000-000000000001', status: 'queued' } };
          if (msg.type === 'POLL_JOB') return { ok: true, data: pollReply };
          if (msg.type === 'CANCEL_JOB') return { ok: true, data: {} };
          return { ok: false, error: 'unexpected' };
        }
      }
    };
    const context = vm.createContext({
      document,
      chrome,
      crypto,
      Intl,
      URL,
      Node: { DOCUMENT_POSITION_FOLLOWING: 4 },
      // As in the DOM: an <img> is an HTMLImageElement (content.js checks the right-clicked element with instanceof).
    HTMLImageElement: class HTMLImageElement { static [Symbol.hasInstance](node) { return node?.tagName === 'IMG'; } },
      MutationObserver: class { observe() {} },
      ResizeObserver: class { observe() {} unobserve() {} },
      addEventListener() {},
      requestAnimationFrame() {},
      setTimeout,
      clearTimeout,
      getComputedStyle: () => ({ visibility: 'visible', display: 'block', opacity: '1', borderLeftWidth: '0', borderRightWidth: '0', borderTopWidth: '0', borderBottomWidth: '0', paddingLeft: '0', paddingRight: '0', paddingTop: '0', paddingBottom: '0', borderRadius: '0', objectFit: 'fill', objectPosition: '50% 50%' }),
      innerWidth: 1000,
      innerHeight: 1000
    });
    vm.runInContext(common, context);
    context.MangaLens.icons = {};
    context.MangaLens.overlayCss = '';
    context.MangaLens.renderer = { checkSize() {}, decodeImage: async () => ({ width: 400, height: 600, close() {} }) };
    context.MangaLens.imageSources = {
      ignore() {},
      scan: () => ({ sources: [], roots: [] }),
      of: el => ({ element: el, kind: 'image', valid: true, complete: true, naturalWidth: 400, naturalHeight: 600, currentSrc: el.src, src: el.src, isConnected: true, getBoundingClientRect: el.getBoundingClientRect })
    };
    vm.runInContext(overlay, context);
    vm.runInContext(content, context);
    await new Promise(setImmediate);
    await new Promise(setImmediate);
    for (const entry of [...(docListeners.get('contextmenu') || [])]) {
      entry.cb({ isTrusted: true, target: img, composedPath: () => [img] });
    }
    onMessage({ type: 'TRANSLATE_IMAGE', url: img.src }, { id: 'id' }, () => {});
    for (let i = 0; i < 10; i += 1) await new Promise(setImmediate);
    const root = shadow.children.find(node => node.className === 'ml ml-overlay');
    const item = root.children.find(node => node.className === 'ml-item');
    const toolbar = item.children[0];
    const [status] = toolbar.children;
    assert.equal(toolbar.className, 'ml-toolbar is-error');
    assert.equal(toolbar.title, expectedTitle);
    assert.equal(status.children[1], expectedLabel, JSON.stringify(pollReply));
  }
});

test('a batch stops submitting after token-cap or token-ledger without marking unsubmitted images as errors', async () => {
  const [common, overlay, content] = await Promise.all([source('common.js'), source('overlay.js'), source('content.js')]);
  for (const [code, error, expectedLabel] of [
    ['token-cap', 'Đã chạm trần 50000 token hôm nay.', 'Chạm trần token'],
    ['token-ledger', 'Không đọc được số token đã dùng, nên hôm nay tạm dừng gửi tới API.', 'Lỗi sổ token']
  ]) {
    let onMessage, shadow;
    const makeNode = (tag = 'div') => {
      const node = stubElement();
      node.tagName = tag.toUpperCase();
      node.style = cssStyle();
      node.hidden = false;
      node.className = '';
      node.classList = { toggle() {} };
      node.prepend = (...items) => node.children.unshift(...items);
      node.remove = () => {};
      node.contains = () => false;
      node.querySelector = () => null;
      node.querySelectorAll = () => [];
      node.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 600, width: 400, height: 600 });
      node.attachShadow = () => { shadow = makeNode('shadow'); return shadow; };
      return node;
    };
    const imgs = ['QUEx', 'QUIy', 'QUMz'].map((payload, index) => {
      const img = makeNode('img');
      img.getRootNode = () => document;
      img.getBoundingClientRect = () => ({ left: 0, top: index * 320, right: 400, bottom: index * 320 + 300, width: 400, height: 300 });
      img.src = `data:image/png;base64,${payload}`;
      img.currentSrc = img.src;
      img.isConnected = true;
      return img;
    });
    const document = {
      documentElement: makeNode('html'),
      images: imgs,
      hidden: false,
      createElement: makeNode,
      createElementNS: (_, tag) => makeNode(tag),
      addEventListener() {}
    };
    const translator = { mode: 'api', host: 'provider.example' };
    const submitted = [];
    // runBatch runs two concurrent workers: hold the second job until the first
    // failure has been observed so the stop-before-third check is deterministic.
    let releaseSecond;
    const secondGate = new Promise(resolve => { releaseSecond = resolve; });
    const chrome = {
      storage: { local: { async get() { return { settings: { interface: 'vi' } }; } }, onChanged: { addListener() {} } },
      runtime: {
        id: 'id',
        onMessage: { addListener(handler) { onMessage = handler; } },
        async sendMessage(msg) {
          if (msg.type === 'FRAME' || msg.type === 'LEAVE') return { ok: true, data: {} };
          if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 0 } };
          if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator } };
          if (msg.type === 'CREATE_JOB') {
            submitted.push(msg.image);
            return { ok: true, data: { id: `job-${submitted.length}`, status: 'queued' } };
          }
          if (msg.type === 'POLL_JOB') {
            if (msg.id === 'job-1') return { ok: true, data: { status: 'error', error, code } };
            await secondGate;
            return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', translated: 'ok' }] } } };
          }
          if (msg.type === 'CANCEL_JOB') return { ok: true, data: {} };
          return { ok: false, error: 'unexpected' };
        }
      }
    };
    const context = vm.createContext({
      document,
      chrome,
      crypto,
      Intl,
      URL,
      Node: { DOCUMENT_POSITION_FOLLOWING: 4 },
      // As in the DOM: an <img> is an HTMLImageElement (content.js checks the right-clicked element with instanceof).
    HTMLImageElement: class HTMLImageElement { static [Symbol.hasInstance](node) { return node?.tagName === 'IMG'; } },
      MutationObserver: class { observe() {} },
      ResizeObserver: class { observe() {} unobserve() {} },
      addEventListener() {},
      requestAnimationFrame() {},
      setTimeout,
      clearTimeout,
      getComputedStyle: () => ({ visibility: 'visible', display: 'block', opacity: '1', borderLeftWidth: '0', borderRightWidth: '0', borderTopWidth: '0', borderBottomWidth: '0', paddingLeft: '0', paddingRight: '0', paddingTop: '0', paddingBottom: '0', borderRadius: '0', objectFit: 'fill', objectPosition: '50% 50%' }),
      innerWidth: 1000,
      innerHeight: 1000
    });
    vm.runInContext(common, context);
    context.MangaLens.icons = {};
    context.MangaLens.overlayCss = '';
    context.MangaLens.renderer = {
      checkSize() {},
      decodeImage: async () => ({ width: 400, height: 600, close() {} }),
      prepareResult: async () => () => {},
      render: () => ({ canvas: makeNode('canvas') })
    };
    context.MangaLens.imageSources = {
      ignore() {},
      scan: () => ({ sources: imgs.map(element => ({ element })), roots: [] }),
      of: el => ({
        element: el,
        kind: 'image',
        valid: true,
        complete: true,
        naturalWidth: 400,
        naturalHeight: 600,
        currentSrc: el.src,
        src: el.src,
        isConnected: true,
        getBoundingClientRect: el.getBoundingClientRect,
        compareDocumentPosition: other => (imgs.indexOf(el) < imgs.indexOf(other.element) ? 4 : 2)
      })
    };
    vm.runInContext(overlay, context);
    vm.runInContext(content, context);
    await new Promise(setImmediate);
    await new Promise(setImmediate);
    onMessage({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', translator }, { id: 'id' }, () => {});
    for (let i = 0; i < 10; i += 1) await new Promise(setImmediate);
    releaseSecond();
    for (let i = 0; i < 10; i += 1) await new Promise(setImmediate);
    assert.deepEqual(submitted, [imgs[0].src, imgs[1].src], `${code}: third image must never be submitted`);
    const root = shadow.children.find(node => node.className === 'ml ml-overlay');
    const items = root.children.filter(node => node.className === 'ml-item');
    assert.equal(items.length, 3);
    const toolbars = items.map(item => item.children.find(node => node.className.startsWith('ml-toolbar')));
    assert.equal(toolbars[0].className, 'ml-toolbar is-error');
    assert.equal(toolbars[0].children[0].children[1], expectedLabel, code);
    assert.equal(toolbars[1].className, 'ml-toolbar', `${code}: second image is not marked as an error`);
    assert.equal(toolbars[2].className, 'ml-toolbar', `${code}: third image is not marked as an error`);
  }
});

test('the image toolbar names Translate for what it does, tells the translator in its tooltip, and submits that same view on click', async () => {
  const document = { createElement: stubElement, createElementNS: stubElement };
  const context = vm.createContext({ document, Intl });
  vm.runInContext(await source('common.js'), context);
  context.MangaLens.icons = {};
  vm.runInContext(await source('overlay.js'), context);
  const state = { mode: 'idle', toolbar: stubElement() };
  const apiView = { mode: 'api', host: '<b>provider.example' };
  const shown = [];
  const hooks = { translate: (image, translator) => { assert.equal(image, state); shown.push(translator); } };
  for (const [language, view, expected, name] of [
    ['vi', { mode: 'local' }, 'Dịch trên máy', 'Dịch ảnh này'],
    ['en', apiView, 'Translating through the API: ' + apiView.host, 'Translate this image']
  ]) {
    context.MangaLens.setLanguage(language);
    context.MangaLens.overlay.drawToolbar(state, hooks, view);
    const [button] = state.toolbar.children;
    assert.equal(button.title, expected);
    // The accessible name says what the button does, in every mode.
    assert.equal(button.attributes.get('aria-label'), name);
    button.listeners.get('click')({ preventDefault() {}, stopPropagation() {} });
    assert.equal(shown.at(-1), view);
  }
});

test('the proofs are the ones pairing.rs and Python hmac compute', async () => {
  const b = await background();
  const nonce = '9e'.repeat(32);
  assert.equal(CLIENT_KEY, '3138bb9bc78df27c473ecfd1410f7bd45ebac1f59cf3ff9cfe4db77aab7aedd3');
  assert.equal(await b.sha256(SECRET), CLIENT_KEY);
  assert.equal(await b.idOf(CLIENT_KEY), '3b37e1fe38b6673af55ec21cbc8aecf5af2b6ddb2ed6bd268e957687f524bfbc');
  assert.equal(await b.helloProof(CLIENT_KEY, nonce, 's1', 8767), 'f6b61e31261a4f6217e52f9b11da4a1d66b2185a9bcd59b5ea359d066887c715');
  const tag = await b.requestTag(CLIENT_KEY, 'GET', '/v4/health', 's1');
  assert.equal(tag, '03f3dd4d1f521aab3daacb02c40f8513589faad179b5c4f5a3350130bcc6e6a3');
  assert.equal(await b.pairClientProof(CLIENT_KEY, 'K7QM4XPA9RT2', nonce, 's1'), '4203de4c8efb05a1e969c79c134140e13d2a195ce8242427f82c20bebc5a5bd1');
  assert.equal(await b.pairAppProof(CLIENT_KEY, 'K7QM4XPA9RT2', nonce, 's1'), '21cbbc91920b3c83668ef73463b84f0a4349742540aee2c3d60eb8f9e35c30bd');
  // The packets of seal.rs (ring) and of Node's OpenSSL, from WebCrypto.
  const nonce7 = new Uint8Array(12).fill(7);
  const request = await b.sealPacket(await b.requestKey(CLIENT_KEY, 's1'), 'POST\n/v5/jobs\ns1', new TextEncoder().encode('{"image":"x"}'), nonce7);
  assert.equal(Buffer.from(request).toString('hex'), '07070707070707070707070764a48041f8a1ea8220f31d7a44234b5006966378d91038e3ee99d2a1f7');
  const reply = await b.sealPacket(await b.replyKey(CLIENT_KEY, 's1'), 'reply\nt\n202', new TextEncoder().encode('{}'), nonce7);
  assert.equal(Buffer.from(reply).toString('hex'), '0707070707070707070707071b56362314be550f912191c72d77fb83dbd5');
  assert.equal(Buffer.from(sealNode(sealKeyOf(CLIENT_KEY, 'request', 's1'), 'POST\n/v5/jobs\ns1', '{"image":"x"}', Buffer.from(nonce7))).toString('hex'), Buffer.from(request).toString('hex'));
});

test('a paired browser finds the app that proves itself, and never sends its secret or key', async () => {
  // A program posing as Manga Lens on the first port, the app on the second.
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: fakeApp(8767, { honest: false }), 8768: fakeApp(8768, { paired: [CLIENT_KEY] }) } });
  const app = await b.discover();
  assert.equal(app.base, 'http://127.0.0.1:8768');
  assert.equal(app.health.ready, true);
  const everything = JSON.stringify(b.sent);
  assert.ok(!everything.includes(SECRET) && !everything.includes(CLIENT_KEY), 'neither the secret nor the client key leaves the browser');
  assert.ok(b.sent.filter(request => request.port === 8767).every(request => request.path === '/v5/hello'), 'the impostor gets a nonce and nothing else');
});

test('an app that cannot prove itself gets no request and no image', async () => {
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: fakeApp(8767, { honest: false }) } });
  await assert.rejects(b.discover(), error => error.code === 'not-paired');
  assert.deepEqual([...new Set(b.sent.map(request => request.path))], ['/v5/hello']);
  // An answer without the app's proof counts for nothing, even from the right port.
  const unsigned = { handle: () => new Response(JSON.stringify({ status: 'done' }), { status: 200 }) };
  const c = await background({ stored: { secret: SECRET }, apps: { 8767: unsigned } });
  await assert.rejects(c.call({ base: 'http://127.0.0.1:8767', sessionId: 'a'.repeat(32), me: { client: CLIENT_KEY, id: 'x' } }, '/v5/jobs/1'), error => error.code === 'unverified');
});

test('pairing keeps a new secret, and only once the app has proved the code', async () => {
  const app = fakeApp(8767);
  const b = await background({ apps: { 8767: app } });
  const start = await b.pairStart({});
  assert.equal(start.status, 'pending');
  assert.match(start.request, /^[a-f0-9]{16}$/);
  assert.equal(b.stored.secret, undefined, 'nothing kept before the code is proved');
  await assert.rejects(b.pairConfirm({ code: '12a456', request: start.request }), error => error.code === 'pair-format');
  await b.pairConfirm({ code: app.code, request: start.request });
  assert.ok(/^[a-f0-9]{64}$/.test(b.stored.secret));
  assert.equal(sha(b.stored.secret), app.paired[0], 'the key the app keeps is the one the browser sent');
  assert.equal(b.stored.pairing, undefined);
  assert.equal((await b.discover()).health.ready, true, 'and the app now proves itself to this browser');
});

test('a wrong code, or a program that only says "paired", leaves the browser unpaired', async () => {
  const app = fakeApp(8767);
  const b = await background({ apps: { 8767: app } });
  const start = await b.pairStart({});
  const wrong = wrongCode(app.code);
  await assert.rejects(b.pairConfirm({ code: wrong, request: start.request }), error => error.code === 'pair-code' && /^Mã chưa đúng/.test(error.message), 'in the page language, not the app\'s');
  assert.equal(b.stored.secret, undefined);
  assert.equal(b.stored.pairing, undefined, 'the next attempt starts with a new secret');

  const impostor = fakeApp(8767, { honest: false });
  const c = await background({ apps: { 8767: impostor } });
  // It answers hello as an app this browser does not know yet.
  impostor.handle = ((handle) => (method, path, headers) => path === '/v5/hello'
    ? new Response(JSON.stringify({ service: 'manga-lens', apiVersion: 5, sessionId: 'f'.repeat(32), port: 8767, paired: false }), { status: 200 })
    : handle(method, path, headers))(impostor.handle);
  const start2 = await c.pairStart({});
  await assert.rejects(c.pairConfirm({ code: 'K7QM4XPA9RT2', request: start2.request }), error => error.code === 'pair-proof');
  assert.equal(c.stored.secret, undefined, 'its "paired" without the proof keeps nothing');
});

test('asking while the typed code is being sent waits, then finds the browser paired', async () => {
  // Race: the welcome page's check asked while the code was on its way.
  const app = fakeApp(8767);
  const b = await background({ apps: { 8767: app } });
  const start = await b.pairStart({});
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const handle = app.handle;
  app.handle = async (method, path, headers) => {
    if (path === '/v5/pair/confirm') await gate;
    return handle(method, path, headers);
  };
  const confirming = b.pairConfirm({ code: app.code, request: start.request });
  const asking = b.pairStart({});
  // Let every step that could run do so while the confirm is held.
  for (let i = 0; i < 20; i += 1) await new Promise(resolve => setImmediate(resolve));
  const starts = () => b.sent.filter(request => request.path === '/v5/pair/start').length;
  assert.equal(starts(), 1, 'nothing asked while the code is being sent');
  release();
  await confirming;
  assert.equal((await asking).status, 'paired');
  assert.equal(starts(), 1, 'and nothing after: the browser was paired');
  assert.equal(app.pending, null, 'the app shows no code');
  assert.deepEqual(app.paired, [sha(b.stored.secret)]);
});

test('a key the app paired but this browser never kept is dropped for a new one', async () => {
  const app = fakeApp(8767);
  const orphan = 'e'.repeat(64);
  app.paired.push(sha(orphan));
  const b = await background({ apps: { 8767: app }, stored: { pairing: { secret: orphan, session: app.session, base: 'http://127.0.0.1:8767', confirming: false } } });
  assert.equal((await b.pairStart({})).status, 'pending');
  assert.notEqual(b.stored.pairing.secret, orphan);
  assert.equal(app.pending, sha(b.stored.pairing.secret));
  assert.equal(b.stored.secret, undefined, 'nothing kept without the app proof');

  // A program that says "paired" to every key gets nowhere, and the queue goes on.
  const impostor = fakeApp(8767, { honest: false });
  impostor.saysPaired = true;
  impostor.handle = ((handle) => (method, path, headers) => path === '/v5/hello'
    ? new Response(JSON.stringify({ service: 'manga-lens', apiVersion: 5, sessionId: 'f'.repeat(32), port: 8767, paired: false }), { status: 200 })
    : handle(method, path, headers))(impostor.handle);
  const c = await background({ apps: { 8767: impostor } });
  await assert.rejects(c.pairStart({}), error => error.code === 'unverified');
  assert.equal(c.stored.secret, undefined);
  await assert.rejects(c.pairStart({}), error => error.code === 'unverified', 'a failed step does not stop the next');
});

test('a pairing secret sent to one app session is never offered to another', async () => {
  const app = fakeApp(8767);
  const b = await background({ apps: { 8767: app } });
  await b.pairStart({});
  const first = app.pending;
  await b.pairStart({});
  assert.equal(app.pending, first, 'the same request while the app runs');
  app.session = 'd'.repeat(32);
  await b.pairStart({});
  assert.notEqual(app.pending, first, 'a new secret for a new session');
});

test('a code is typed in any case, with spaces or dashes; anything else costs no try', async () => {
  const app = fakeApp(8767);
  const b = await background({ apps: { 8767: app } });
  assert.equal(b.normalCode(' k7qm-4xpa 9rt2 '), 'K7QM4XPA9RT2');
  const start = await b.pairStart({});
  for (const bad of ['', '123456', 'K7QM-4XPA-9RT', 'K7QM-4XPA-9RT22', 'O7QM-4XPA-9RT2', 'I7QM-4XPA-9RT2', '07QM-4XPA-9RT2', '17QM-4XPA-9RT2']) {
    await assert.rejects(b.pairConfirm({ code: bad, request: start.request }), error => error.code === 'pair-format', bad);
  }
  assert.equal(b.sent.filter(request => request.path === '/v5/pair/confirm').length, 0, 'none was sent');
  assert.ok(app.pending, 'the request still waits');
  const typed = app.code.toLowerCase().replace(/(.{4})(?=.)/g, '$1-');
  await b.pairConfirm({ code: typed, request: start.request });
  assert.deepEqual(app.paired, [sha(b.stored.secret)]);
});

test('candidate secret is kept across 130 s of re-asks on the same session and base', async () => {
  let clock = 1_700_000_000_000;
  const app = fakeApp(8767, { now: () => clock });
  const b = await background({ apps: { 8767: app }, now: () => clock });
  const first = await b.pairStart({});
  const firstSecret = b.stored.pairing?.secret;
  const firstKey = app.pending;
  assert.match(firstSecret, /^[a-f0-9]{64}$/);
  clock += 130_000;
  const second = await b.pairStart({});
  assert.equal(b.stored.pairing?.secret, firstSecret);
  assert.equal(app.pending, firstKey);
  const starts = b.sent.filter(r => r.path === '/v5/pair/start');
  assert.equal(starts.length, 2);
  assert.equal(starts[1].headers['x-manga-key'], firstKey);
  assert.notEqual(second.request, first.request);
});

test('candidate secret changes when another port answers hello with the same sessionId, and when session changes', async () => {
  const session = 'a'.repeat(32);
  const app1 = fakeApp(8767, { session });
  const app2 = fakeApp(8768, { session });
  const apps = { 8767: app1 };
  const b = await background({ apps });
  await b.pairStart({});
  const firstSecret = b.stored.pairing?.secret;
  const firstKey = app1.pending;
  assert.equal(b.stored.pairing?.base, 'http://127.0.0.1:8767');

  delete apps[8767];
  apps[8768] = app2;
  await b.pairStart({});
  const secondSecret = b.stored.pairing?.secret;
  assert.notEqual(secondSecret, firstSecret);
  assert.equal(b.stored.pairing?.base, 'http://127.0.0.1:8768');
  assert.equal(app2.pending, sha(secondSecret));
  assert.notEqual(app2.pending, firstKey);

  app2.session = 'b'.repeat(32);
  await b.pairStart({});
  assert.notEqual(b.stored.pairing?.secret, secondSecret);
  assert.equal(b.stored.pairing?.session, 'b'.repeat(32));
  assert.equal(app2.pending, sha(b.stored.pairing?.secret));
});

test('confirming is true in storage when /v5/pair/confirm arrives, and request id is sent as X-Manga-Pair-Request', async () => {
  const app = fakeApp(8767);
  const b = await background({ apps: { 8767: app } });
  const start = await b.pairStart({});
  let seenConfirming = null;
  const handle = app.handle;
  app.handle = (method, path, headers, body) => {
    if (path === '/v5/pair/confirm') seenConfirming = b.stored.pairing?.confirming;
    return handle(method, path, headers, body);
  };
  await b.pairConfirm({ code: app.code, request: start.request });
  assert.equal(seenConfirming, true);
  const confirmReq = b.sent.find(r => r.path === '/v5/pair/confirm');
  assert.equal(confirmReq?.headers['x-manga-pair-request'], start.request);
});

test('when confirm answer is lost after app pairs the key, another PAIR_CONFIRM is pair-stale locally and next PAIR_START uses a new key', async () => {
  const app = fakeApp(8767);
  const b = await background({ apps: { 8767: app } });
  const start1 = await b.pairStart({});
  const oldSecret = b.stored.pairing?.secret;
  const oldKey = sha(oldSecret);
  const handle = app.handle;
  app.handle = (method, path, headers, body) => {
    const res = handle(method, path, headers, body);
    if (path === '/v5/pair/confirm') throw new TypeError('Failed to fetch');
    return res;
  };
  await assert.rejects(b.pairConfirm({ code: app.code, request: start1.request }), error => error.code === 'no-app');
  assert.ok(app.paired.includes(oldKey), 'app paired the key before the answer was lost');
  assert.equal(b.stored.secret, undefined);
  assert.equal(b.stored.pairing?.confirming, true);

  app.handle = handle;
  const confirmsBefore = b.sent.filter(r => r.path === '/v5/pair/confirm').length;
  await assert.rejects(b.pairConfirm({ code: app.code, request: start1.request }), error => error.code === 'pair-stale');
  assert.equal(b.sent.filter(r => r.path === '/v5/pair/confirm').length, confirmsBefore, 'no /v5/pair/confirm sent');

  const start2 = await b.pairStart({});
  assert.equal(start2.status, 'pending');
  assert.notEqual(b.stored.pairing?.secret, oldSecret);
  assert.equal(b.stored.pairing?.confirming, false);
  const lastStart = b.sent.filter(r => r.path === '/v5/pair/start').at(-1);
  assert.notEqual(lastStart.headers['x-manga-key'], oldKey);
});

test('pair-old-code keeps the stored candidate with confirming false and returns pair-old-code', async () => {
  const app = fakeApp(8767);
  const b = await background({ apps: { 8767: app } });
  const start1 = await b.pairStart({});
  const keptSecret = b.stored.pairing?.secret;
  // Simulate the first request expiring on the app and a newer request opening for the same key.
  app.pending = null;
  const start2 = await b.pairStart({});
  assert.notEqual(start2.request, start1.request);

  await assert.rejects(
    b.pairConfirm({ code: app.code, request: start1.request }),
    error => error.code === 'pair-old-code'
  );
  assert.equal(b.stored.pairing?.secret, keptSecret);
  assert.equal(b.stored.pairing?.confirming, false);
});

test('PAIR_CONFIRM when stored candidate base differs from current app answers pair-stale without sending /v5/pair/confirm', async () => {
  const session = 'a'.repeat(32);
  const app1 = fakeApp(8767, { session });
  const app2 = fakeApp(8768, { session });
  const apps = { 8767: app1 };
  const b = await background({ apps });
  const start = await b.pairStart({});
  delete apps[8767];
  apps[8768] = app2;

  await assert.rejects(
    b.pairConfirm({ code: app1.code, request: start.request }),
    error => error.code === 'pair-stale'
  );
  assert.equal(b.sent.filter(r => r.path === '/v5/pair/confirm').length, 0);
});

test('pair-old-code with HTTP status other than 409 leaves confirming true so next PAIR_START uses a new secret', async () => {
  const app = fakeApp(8767);
  const handle = app.handle;
  app.handle = (method, path, headers, body) => path === '/v5/pair/confirm'
    ? new Response(JSON.stringify({ code: 'pair-old-code', error: 'old code' }), { status: 400, headers: { 'content-type': 'application/json' } })
    : handle(method, path, headers, body);
  const b = await background({ apps: { 8767: app } });
  const start1 = await b.pairStart({});
  const oldSecret = b.stored.pairing?.secret;
  const oldKey = sha(oldSecret);

  await assert.rejects(
    b.pairConfirm({ code: app.code, request: start1.request }),
    error => error.code === 'pair-old-code'
  );
  assert.equal(b.stored.pairing?.secret, oldSecret);
  assert.equal(b.stored.pairing?.confirming, true);

  const start2 = await b.pairStart({});
  assert.equal(start2.status, 'pending');
  assert.notEqual(b.stored.pairing?.secret, oldSecret);
  assert.equal(b.stored.pairing?.confirming, false);
  const lastStart = b.sent.filter(r => r.path === '/v5/pair/start').at(-1);
  assert.notEqual(lastStart.headers['x-manga-key'], oldKey);
});

test('PAIR_START rejects with client-version when /v5/pair/start returns pending without a 16-hex request', async () => {
  const app = fakeApp(8767);
  const handle = app.handle;
  app.handle = (method, path, headers, body) => path === '/v5/pair/start'
    ? new Response(JSON.stringify({ status: 'pending' }), { status: 202, headers: { 'content-type': 'application/json' } })
    : handle(method, path, headers, body);
  const b = await background({ apps: { 8767: app } });
  await assert.rejects(b.pairStart({}), error => error.code === 'client-version');
});

test('bodies and answers are sealed: nothing readable on the wire, nothing forged', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const found = await b.discover();
  const image = 'data:image/png;base64,' + 'QUJD'.repeat(50);
  const job = await b.call(found, '/v5/jobs', 'POST', { image, sourceLanguage: 'ja', targetLanguage: 'vi', translator: found.health.translator });
  assert.equal(job.status, 'queued');
  const posted = b.sent.find(request => request.path === '/v5/jobs');
  assert.equal(posted.headers['content-type'], 'application/octet-stream');
  assert.ok(!Buffer.from(posted.body).toString('latin1').includes('QUJD') && !Buffer.from(posted.body).toString('latin1').includes('image'), 'the image is not on the wire');
  assert.equal(JSON.parse(app.bodies.at(-1)).image, image, 'and the app opens it');
  // An answer that does not open for this request and status is not the app's.
  const handle = app.handle;
  for (const forge of [
    (method, path, headers) => new Response(JSON.stringify({ status: 'done' }), { status: 200 }),
    async (method, path, headers, body) => { const real = await handle(method, path, headers, body); return new Response(await real.arrayBuffer(), { status: 201 }); },
    async (method, path, headers, body) => { const real = new Uint8Array(await (await handle(method, path, headers, body)).arrayBuffer()); real[20] ^= 1; return new Response(real, { status: 200 }); }
  ]) {
    app.handle = (method, path, headers, body) => path === '/v5/jobs/1' ? forge(method, path, headers, body) : handle(method, path, headers, body);
    await assert.rejects(b.call(found, '/v5/jobs/1'), error => error.code === 'unverified');
  }
});

test('an app refusing to start pairing is said in the page language', async () => {
  const app = fakeApp(8767);
  const handle = app.handle;
  app.handle = (method, path, headers, body) => path === '/v5/pair/start'
    ? new Response(JSON.stringify({ code: 'pairing-locked', error: 'Pairing is paused' }), { status: 423, headers: { 'content-type': 'application/json' } })
    : handle(method, path, headers, body);
  const b = await background({ apps: { 8767: app } });
  await assert.rejects(b.pairStart({}), error => error.code === 'pairing-locked' && /^App đã tạm khóa ghép đôi/.test(error.message));
});

test('the browser blocks the background from this machine and the local network, except the app', async () => {
  const b = await background();
  assert.equal(await b.guarded, true);
  const [change] = b.sessionRules;
  assert.deepEqual(change.removeRuleIds, [1, 2]);
  const [block, allow] = change.addRules;
  assert.deepEqual([block.action.type, block.condition.tabIds, allow.action.type, allow.condition.tabIds, allow.priority > block.priority], ['block', [-1], 'allow', [-1], true]);
  const blocked = new RegExp(block.condition.regexFilter, 'i'), app = new RegExp(allow.condition.regexFilter, 'i');
  for (const url of ['http://127.0.0.1/x', 'http://127.1.2.3:9000/x', 'http://localhost/x', 'https://LOCALHOST:8443/x', 'http://nas.localhost/x', 'http://10.0.0.1/x', 'http://192.168.1.1/admin', 'http://172.16.0.1/x', 'http://172.31.255.1/x', 'http://169.254.169.254/latest', 'http://100.64.0.1/x', 'http://0.0.0.0/x', 'http://[::1]/x', 'http://[fd00::1]/x']) {
    assert.ok(blocked.test(url), url);
  }
  for (const url of ['https://example.com/a.png', 'https://172.15.0.1/x', 'https://172.32.0.1/x', 'https://100.128.0.1/x', 'https://11.0.0.1/x', 'https://cdn.example/10.0.0.1.png']) {
    assert.ok(!blocked.test(url), url);
  }
  for (const port of [8767, 8768, 8769, 8770]) assert.ok(app.test(`http://127.0.0.1:${port}/v5/hello`), String(port));
  for (const url of ['http://127.0.0.1:8766/', 'http://127.0.0.1:8771/', 'http://127.0.0.1:87670/', 'http://localhost:8767/']) assert.ok(!app.test(url), url);
  // The background itself never reads a local image, whatever the page.
  await assert.rejects(b.fetchImage('http://192.168.1.10/page.png'), error => error.code === 'image');
});

test('without its block of the local network the background reads no image', async () => {
  const listener = { addListener() {} };
  const declarativeNetRequest = { async updateSessionRules() { throw new Error('not allowed'); } };
  const chrome = { runtime: { getURL: () => 'chrome-extension://id/', id: 'id', onMessage: listener, onInstalled: listener }, contextMenus: { onClicked: listener }, storage: { local: { async get() { return {}; }, async set() {}, async remove() {} }, onChanged: listener }, declarativeNetRequest };
  let fetched = 0;
  const context = vm.createContext({ URL, Intl, chrome, AbortSignal, crypto, TextEncoder, TextDecoder, fetch: async () => { fetched += 1; throw new TypeError('no'); } });
  vm.runInContext(await source('common.js'), context);
  vm.runInContext(await source('background.js'), context);
  await assert.rejects(context.MangaLensBackground.fetchImage('https://example.com/a.png'), error => error.code === 'image-guard');
  assert.equal(fetched, 0);
});

const imageResponse = (mime, size, length) => ({
  ok: true, status: 200, url: 'https://example.com/a', headers: { get: name => ({ 'content-type': mime, 'content-length': length })[name] ?? null },
  body: {
    cancelled: 0, read: 0, async cancel() { this.cancelled += 1; },
    getReader() {
      const body = this;
      return { async read() { if (body.read >= size) return { done: true }; body.read += 1024 * 1024; return { done: false, value: new Uint8Array(1024 * 1024) }; }, async cancel() { body.cancelled += 1; } };
    }
  }
});
async function fetching(response) {
  const listener = { addListener() {} };
  const chrome = { runtime: { getURL: () => 'chrome-extension://id/', id: 'id', onMessage: listener, onInstalled: listener }, contextMenus: { onClicked: listener }, declarativeNetRequest: { async updateSessionRules() {} }, storage: { local: { async get() { return {}; }, async set() {}, async remove() {} }, onChanged: listener } };
  const context = vm.createContext({ URL, Intl, chrome, AbortSignal, crypto, TextEncoder, TextDecoder, btoa, fetch: async () => response });
  vm.runInContext(await source('common.js'), context);
  vm.runInContext(await source('background.js'), context);
  return context.MangaLensBackground.fetchImage('https://example.com/a');
}

test('the background hands a page pixels only, at most 20 MB, and never SVG or text', async () => {
  for (const mime of ['image/svg+xml', 'IMAGE/SVG+XML; charset=utf-8', 'text/html', 'application/json', 'image/', 'image/x-unknown', '']) {
    const response = imageResponse(mime, 10);
    await assert.rejects(fetching(response), error => error.code === 'image', mime);
    assert.equal(response.body.read, 0, `${mime}: the body is never read`);
  }
  assert.match((await fetching(imageResponse('image/png; x=y', 10))).image, /^data:image\/png;base64,/);
  const declared = imageResponse('image/png', 10, String(21 * 1024 * 1024));
  await assert.rejects(fetching(declared), error => error.code === 'image');
  assert.equal(declared.body.read, 0);
  const endless = imageResponse('image/jpeg', Number.MAX_SAFE_INTEGER);
  await assert.rejects(fetching(endless), error => error.code === 'image');
  assert.ok(endless.body.read <= 21 * 1024 * 1024 && endless.body.cancelled > 0, 'stopped at the limit');
});

test('a page cannot change the app preferences through SYNC, and a job stays with its document', async () => {
  const b = await background({ stored: { secret: SECRET } });
  const page = { id: 'id', tab: { id: 1 }, frameId: 0, url: 'https://comic.example/' };
  assert.equal((await b.receive({ type: 'SYNC' }, page)).code, 'type');
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const id = '00000000-0000-4000-8000-000000000001';
  const pageId = 'a'.repeat(32);
  const stored = { secret: SECRET, [`job:${id}`]: { tabId: 1, frameId: 0, documentId: 'A', page: pageId, base: 'http://127.0.0.1:8767', sessionId: app.session } };
  const c = await background({ stored, apps: { 8767: app } });
  await assert.rejects(c.pollJob({ id, page: pageId }, { tab: { id: 1 }, frameId: 0, documentId: 'B' }, false), error => error.code === 'job');
  assert.equal((await c.pollJob({ id, page: pageId }, { tab: { id: 1 }, frameId: 0, documentId: 'A' }, false)).status, 'done');
});

test('a program on the app ports cannot write its own text in the popup', async () => {
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: { handle: () => new Response(JSON.stringify({ code: 'client-version', error: 'Install evil.example' }), { status: 403 }) } } });
  const status = await b.discover().catch(error => error);
  assert.equal(status.code, 'client-version');
  assert.doesNotMatch(status.message, /evil/);
});

test('nothing with a blob or data address is put in the page', async () => {
  const overlay = await source('overlay.js');
  assert.doesNotMatch(overlay, /document\.(documentElement|body|head)\.(append|prepend|appendChild|insertBefore)/);
  assert.equal([...overlay.matchAll(/createObjectURL/g)].length, 1);
  const content = await source('content.js');
  // The overlay's own host is the only node the extension adds to the page.
  assert.deepEqual([...content.matchAll(/document\.(?:documentElement|body|head)\.append\((\w+)\)/g)].map(match => match[1]), ['host']);
  assert.doesNotMatch(content, /createObjectURL/);
});

// A second `async function open` silently replaced the first if declared
// twice; a function declared twice in one file is always a mistake.
test('no extension file declares the same function twice', async () => {
  for (const file of (await readdir(new URL('../extension/', import.meta.url))).filter(name => name.endsWith('.js'))) {
    const names = [...(await source(file)).matchAll(/(?:^|[^\w$.])function\s+([A-Za-z_$][\w$]*)\s*\(/g)].map(match => match[1]);
    const twice = names.filter((name, index) => names.indexOf(name) !== index);
    assert.deepEqual(twice, [], file);
  }
});

test('a job polled after the app restarted ends as restarted', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const id = '00000000-0000-4000-8000-000000000001';
  const pageId = 'a'.repeat(32);
  const stored = { secret: SECRET, [`job:${id}`]: { tabId: 1, frameId: 0, page: pageId, base: 'http://127.0.0.1:8767', sessionId: app.session } };
  const b = await background({ stored, apps: { 8767: app } });
  const sender = { tab: { id: 1 }, frameId: 0 };
  assert.equal((await b.pollJob({ id, page: pageId }, sender, false)).status, 'done');
  stored[`job:${id}`] = { tabId: 1, frameId: 0, page: pageId, base: 'http://127.0.0.1:8767', sessionId: app.session };
  app.session = 'e'.repeat(32);
  await assert.rejects(b.pollJob({ id, page: pageId }, sender, false), error => error.code === 'restarted');
  assert.equal(stored[`job:${id}`], undefined);
});

test('no page or model text can become HTML, and the overlay is closed', async () => {
  const files = (await readdir(new URL('../extension/', import.meta.url))).filter(name => name.endsWith('.js'));
  for (const file of files) {
    const text = await source(file);
    for (const banned of ['innerHTML', 'outerHTML', 'insertAdjacentHTML', 'document.write', 'DOMParser', 'eval(', 'new Function']) {
      assert.equal(text.includes(banned), false, `${file} uses ${banned}`);
    }
  }
  const content = await source('content.js');
  assert.match(content, /attachShadow\(\{ mode: 'closed' \}\)/);
  assert.doesNotMatch(content, /mode: 'open'/);
});

test('every overlay icon keeps all of its shapes', async () => {
  const context = vm.createContext({ MangaLens: {} });
  vm.runInContext(await readFile(new URL('../dist/chromium/icons.js', import.meta.url), 'utf8'), context);
  const alert = context.MangaLens.icons['circle-alert'];
  assert.equal(JSON.stringify(alert[1]), JSON.stringify(['line', { x1: '12', x2: '12', y1: '8', y2: '12' }]));
  for (const [name, shapes] of Object.entries(context.MangaLens.icons)) {
    for (const [tag, attributes] of shapes) assert.ok(Object.keys(attributes).length, `${name}: <${tag}> lost its attributes`);
  }
});

test('hidden overlay parts stay hidden: the image panel is closed until opened', async () => {
  const context = vm.createContext({ MangaLens: {} });
  vm.runInContext(await readFile(new URL('../dist/chromium/overlay-style.js', import.meta.url), 'utf8'), context);
  assert.match(context.MangaLens.overlayCss, /\[hidden\]\s*\{\s*display:\s*none\s*!important;?\s*\}/);
  // Panel, menu and dialogs stay above image layers added after them.
  const level = selector => Number(new RegExp(`${selector.replace('.', '\\.')}[^{]*\\{[^}]*z-index:\\s*(\\d+)`).exec(context.MangaLens.overlayCss)?.[1] || 0);
  assert.ok(level('.ml-panel') > 0 && level('.ml-menu') > level('.ml-panel') && level('.ml-editor') > level('.ml-menu') && level('.ml-backdrop') > level('.ml-menu'));
  assert.match(await source('overlay.js'), /panel\.hidden = true;/);
});

test('overlay CSS defines tokens on .ml-overlay inside the shadow tree rather than :host', async () => {
  for (const browser of ['chromium', 'firefox']) {
    const context = vm.createContext({ MangaLens: {} });
    vm.runInContext(await readFile(new URL(`../dist/${browser}/overlay-style.js`, import.meta.url), 'utf8'), context);
    const css = context.MangaLens.overlayCss;
    assert.doesNotMatch(css, /:host/, `${browser}: tokens must not be declared on :host`);
    assert.doesNotMatch(css, /:root/, `${browser}: :root must be replaced`);
    assert.match(css, /\.ml-overlay\s*\{[^}]*--font-family:[^}]*--paper:/, `${browser}: .ml-overlay must declare the tokens`);
    assert.match(css, /@media\s*\(prefers-color-scheme:\s*dark\)\s*\{\s*\.ml-overlay:not\(\[data-theme="light"\]\)\s*\{/, `${browser}: dark-mode media rule must target .ml-overlay:not([data-theme="light"])`);
  }
});

test('an image toolbar shows only on hover, while busy or failed, or under the keyboard', async () => {
  const context = vm.createContext({ MangaLens: {} });
  vm.runInContext(await readFile(new URL('../dist/chromium/overlay-style.js', import.meta.url), 'utf8'), context);
  const rule = /\.ml-item:not\(\.is-pointed\) \.ml-toolbar:not\(\.is-busy\):not\(\.is-error\):not\(:has\(:focus-visible\)\)\s*\{([^}]*)\}/.exec(context.MangaLens.overlayCss);
  assert.ok(rule, 'the hide rule is missing');
  // Hidden means invisible and click-through, never removed: Tab still reaches it.
  assert.match(rule[1], /opacity:\s*0/);
  assert.match(rule[1], /pointer-events:\s*none/);
  assert.doesNotMatch(rule[1], /display|visibility/);
  const content = await source('content.js');
  assert.match(content, /classList\.toggle\('is-pointed', inside\)/);
  assert.match(content, /addEventListener\('pointermove', pointAt/);
  assert.match(content, /addEventListener\('pointerdown', pointAt/);
});

test('builds keep CSP strict, expose nothing to pages and ship every script', async () => {
  for (const browser of ['chromium', 'firefox']) {
    const dist = file => new URL(`../dist/${browser}/${file}`, import.meta.url);
    const manifest = JSON.parse(await readFile(dist('manifest.json'), 'utf8'));
    assert.equal(manifest.manifest_version, 3);
    assert.equal(manifest.version, JSON.parse(await readFile(new URL('../package.json', import.meta.url), 'utf8')).version);
    assert.equal(manifest.default_locale, 'en');
    assert.equal(manifest.description, '__MSG_description__');
    const en = JSON.parse(await readFile(dist('_locales/en/messages.json'), 'utf8'));
    const vi = JSON.parse(await readFile(dist('_locales/vi/messages.json'), 'utf8'));
    assert.ok(en.description?.message);
    // The Chrome Web Store shows at most 132 characters.
    for (const text of [en.description.message, vi.description.message]) assert.ok([...text].length <= 132, text);
    assert.doesNotMatch(en.description.message, VIETNAMESE);
    assert.equal(vi.description?.message, 'Dịch chữ trong ảnh truyện bằng app Manga Lens chạy trên máy bạn. Chuyển ảnh gốc và bản dịch ngay trên trang.');
    assert.deepEqual(manifest.permissions, ['storage', 'contextMenus', 'declarativeNetRequestWithHostAccess'], 'the session rules that block the local network; no other power');
    assert.match(manifest.content_security_policy.extension_pages, /script-src 'self'; object-src 'none'; base-uri 'none';/);
    assert.equal(manifest.externally_connectable, undefined);
    assert.equal(manifest.web_accessible_resources, undefined, 'pages cannot probe for the extension');
    assert.equal(Boolean(manifest.background.service_worker), browser === 'chromium');
    assert.equal(Boolean(manifest.background.scripts), browser === 'firefox');
    for (const script of manifest.content_scripts[0].js) await readFile(dist(script));
    assert.doesNotMatch(await readFile(dist('options.html'), 'utf8'), /\{\{APP_VERSION\}\}/);
  }
});

async function setupFontHarness({ initialSettings = {}, initialImages = ['QUEx'] } = {}) {
  const [common, rendererSrc, overlay, content] = await Promise.all([
    source('common.js'),
    source('renderer.js'),
    source('overlay.js'),
    source('content.js')
  ]);

  let storedSettings = {
    interface: 'vi',
    enabled: true,
    sourceLanguage: 'ja',
    targetLanguage: 'vi',
    fontFamily: 'sans',
    minWidth: 240,
    minHeight: 240,
    theme: 'auto',
    ...initialSettings
  };

  let onMessage = null;
  let onStorageChanged = null;
  let shadow = null;
  const rafCallbacks = [];
  const windowListeners = new Map();

  const matchesSelector = (node, selector) => selector.split(',').some(part => {
    const token = part.trim();
    if (!token) return false;
    if (token.startsWith('.')) return node.classList.contains(token.slice(1));
    const attrMatch = /^\[data-([a-z-]+)="([^"]*)"\]$/.exec(token);
    if (attrMatch) {
      const key = attrMatch[1].replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
      return node.dataset?.[key] === attrMatch[2];
    }
    return node.tagName === token.toUpperCase();
  });

  const makeNode = (tag = 'div') => {
    const children = [];
    const attributes = new Map();
    const listeners = new Map();
    const node = {
      tagName: tag.toUpperCase(),
      children,
      attributes,
      listeners,
      parent: null,
      style: cssStyle(),
      dataset: {},
      hidden: false,
      disabled: false,
      checked: false,
      value: '',
      type: '',
      title: '',
      className: '',
      src: '',
      currentSrc: '',
      alt: '',
      width: 400,
      height: 600,
      isConnected: true,
      classList: {
        contains(name) { return node.className.split(/\s+/).filter(Boolean).includes(name); },
        add(...names) {
          const set = new Set(node.className.split(/\s+/).filter(Boolean));
          for (const name of names) set.add(name);
          node.className = [...set].join(' ');
        },
        remove(...names) {
          const set = new Set(node.className.split(/\s+/).filter(Boolean));
          for (const name of names) set.delete(name);
          node.className = [...set].join(' ');
        },
        toggle(name, force) {
          const has = this.contains(name);
          const next = force === undefined ? !has : Boolean(force);
          if (next) this.add(name); else this.remove(name);
          return next;
        }
      },
      append(...items) {
        for (const item of items) {
          if (item && typeof item === 'object' && 'parent' in item) {
            item.remove?.();
            item.parent = node;
          }
          children.push(item);
        }
      },
      prepend(...items) {
        for (let i = items.length - 1; i >= 0; i -= 1) {
          const item = items[i];
          if (item && typeof item === 'object' && 'parent' in item) {
            item.remove?.();
            item.parent = node;
          }
          children.unshift(item);
        }
      },
      replaceChildren(...items) {
        for (const child of children) {
          if (child && typeof child === 'object' && 'parent' in child) child.parent = null;
        }
        children.length = 0;
        node.append(...items);
      },
      remove() {
        if (!node.parent) return;
        const idx = node.parent.children.indexOf(node);
        if (idx >= 0) node.parent.children.splice(idx, 1);
        node.parent = null;
      },
      setAttribute(key, value) { attributes.set(key, String(value)); },
      getAttribute(key) { return attributes.get(key) ?? null; },
      removeAttribute(key) { attributes.delete(key); },
      addEventListener(event, callback) {
        if (!listeners.has(event)) listeners.set(event, []);
        listeners.get(event).push(callback);
      },
      removeEventListener(event, callback) {
        const list = listeners.get(event);
        if (!list) return;
        const idx = list.indexOf(callback);
        if (idx >= 0) list.splice(idx, 1);
      },
      dispatchEvent(event) {
        const ev = {
          isTrusted: true,
          preventDefault() {},
          stopPropagation() {},
          composedPath: () => [node],
          target: node,
          currentTarget: node,
          ...event
        };
        for (const cb of [...(listeners.get(ev.type) || [])]) cb(ev);
      },
      click() { node.dispatchEvent({ type: 'click' }); },
      focus() {
        const rootNode = node.getRootNode();
        if (rootNode && 'activeElement' in rootNode) rootNode.activeElement = node;
      },
      getRootNode() {
        let cur = node;
        while (cur.parent) cur = cur.parent;
        return cur === docEl ? document : cur;
      },
      closest(selector) {
        let cur = node;
        while (cur && typeof cur === 'object' && 'classList' in cur) {
          if (matchesSelector(cur, selector)) return cur;
          cur = cur.parent;
        }
        return null;
      },
      contains(other) {
        let cur = other;
        while (cur && typeof cur === 'object') {
          if (cur === node) return true;
          cur = cur.parent;
        }
        return false;
      },
      querySelectorAll(selector) {
        const out = [];
        const walk = parent => {
          for (const child of parent.children) {
            if (!child || typeof child !== 'object' || !('tagName' in child)) continue;
            if (matchesSelector(child, selector)) out.push(child);
            walk(child);
          }
        };
        walk(node);
        return out;
      },
      querySelector(selector) { return node.querySelectorAll(selector)[0] || null; },
      getBoundingClientRect: () => ({ left: 0, top: 0, right: 400, bottom: 600, width: 400, height: 600 }),
      getClientRects: () => [node.getBoundingClientRect()],
      setPointerCapture() {},
      scrollIntoView() {},
      attachShadow() {
        shadow = makeNode('shadow');
        shadow.activeElement = null;
        shadow.host = node;
        return shadow;
      }
    };
    // As in the DOM: the text of a node is the text of its children.
    let ownText = '';
    Object.defineProperty(node, 'textContent', {
      get() { return children.length ? children.map(child => (typeof child === 'string' ? child : child?.textContent ?? '')).join('') : ownText; },
      set(value) { children.length = 0; ownText = String(value); }
    });
    // As in the DOM: content.js checks that the overlay host sits directly under <html>.
    Object.defineProperty(node, 'parentElement', { get() { return node.parent; } });
    return node;
  };

  const docEl = makeNode('html');
  const imgs = initialImages.map((payload, index) => {
    const img = makeNode('img');
    img.src = payload.startsWith('data:') ? payload : `data:image/png;base64,${payload}`;
    img.currentSrc = img.src;
    img.getBoundingClientRect = () => ({ left: 0, top: index * 620, right: 400, bottom: index * 620 + 600, width: 400, height: 600 });
    return img;
  });

  const docListeners = new Map();
  const document = {
    documentElement: docEl,
    images: imgs,
    hidden: false,
    createElement: makeNode,
    createElementNS: (_, tag) => makeNode(tag),
    addEventListener(event, cb, options) {
      const capture = typeof options === 'boolean' ? options : Boolean(options?.capture);
      if (!docListeners.has(event)) docListeners.set(event, []);
      docListeners.get(event).push({ cb, capture });
    },
    removeEventListener(event, cb, options) {
      const capture = typeof options === 'boolean' ? options : Boolean(options?.capture);
      const list = docListeners.get(event);
      if (!list) return;
      const idx = list.findIndex(entry => entry.cb === cb && entry.capture === capture);
      if (idx >= 0) list.splice(idx, 1);
    }
  };

  const sentMessages = [];
  let nextJobSeq = 0;
  const jobMap = new Map();
  let createJobHandler = null;
  let pollHandler = async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Đã dịch' }] } });

  const chrome = {
    storage: {
      local: {
        async get(key) {
          if (key === 'settings') return { settings: structuredClone(storedSettings) };
          return {};
        }
      },
      onChanged: {
        addListener(fn) { onStorageChanged = fn; }
      }
    },
    runtime: {
      id: 'id',
      onMessage: { addListener(fn) { onMessage = fn; } },
      async sendMessage(msg) {
        sentMessages.push(structuredClone(msg));
        if (msg.type === 'FRAME' || msg.type === 'LEAVE') {
          return { ok: true, data: {} };
        }
        if (msg.type === 'BEGIN_TURN') {
          return { ok: true, data: { stopGen: 0 } };
        }
        if (msg.type === 'STATUS') {
          return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        }
        if (msg.type === 'CREATE_JOB') {
          if (createJobHandler) return createJobHandler(msg);
          nextJobSeq += 1;
          const id = `00000000-0000-4000-8000-${String(nextJobSeq).padStart(12, '0')}`;
          jobMap.set(id, msg.image);
          return { ok: true, data: { id, status: 'queued' } };
        }
        if (msg.type === 'POLL_JOB') {
          return { ok: true, data: await pollHandler(msg.id, jobMap.get(msg.id)) };
        }
        if (msg.type === 'CANCEL_JOB') {
          return { ok: true, data: {} };
        }
        return { ok: false, error: 'unexpected' };
      }
    }
  };

  const decodedBitmaps = [];
  const preparedResults = [];
  const renderCalls = [];
  // Holds taken by prepareResult and not yet released; every release call counts.
  const patchHolds = { held: 0 };
  let prepareHandler = null;
  let renderFailure = null;
  let decodeHandler = async () => ({ width: 400, height: 600, closed: false, close() { this.closed = true; } });

  const context = vm.createContext({
    document,
    chrome,
    crypto,
    Intl,
    URL,
    structuredClone,
    Node: { DOCUMENT_POSITION_FOLLOWING: 4 },
    // As in the DOM: an <img> is an HTMLImageElement (content.js checks the right-clicked element with instanceof).
    HTMLImageElement: class HTMLImageElement { static [Symbol.hasInstance](node) { return node?.tagName === 'IMG'; } },
    MutationObserver: class { observe() {} },
    ResizeObserver: class { observe() {} unobserve() {} },
    addEventListener(event, cb) {
      if (!windowListeners.has(event)) windowListeners.set(event, []);
      windowListeners.get(event).push(cb);
    },
    removeEventListener(event, cb) {
      const list = windowListeners.get(event);
      if (!list) return;
      const idx = list.indexOf(cb);
      if (idx >= 0) list.splice(idx, 1);
    },
    requestAnimationFrame(cb) { rafCallbacks.push(cb); },
    setTimeout,
    clearTimeout,
    getComputedStyle: () => ({
      visibility: 'visible', display: 'block', opacity: '1',
      borderLeftWidth: '0', borderRightWidth: '0', borderTopWidth: '0', borderBottomWidth: '0',
      paddingLeft: '0', paddingRight: '0', paddingTop: '0', paddingBottom: '0',
      borderRadius: '0', objectFit: 'fill', objectPosition: '50% 50%'
    }),
    innerWidth: 1000,
    innerHeight: 2000
  });

  vm.runInContext(common, context);
  vm.runInContext(rendererSrc, context);
  const realTranslationNotice = context.MangaLens.renderer.translationNotice;
  context.MangaLens.icons = {};
  context.MangaLens.overlayCss = '';
  context.MangaLens.renderer = {
    checkSize() {},
    translationNotice: realTranslationNotice,
    async decodeImage(image) {
      const bmp = await decodeHandler(image);
      decodedBitmaps.push(bmp);
      return bmp;
    },
    async prepareResult(result) {
      preparedResults.push(structuredClone(result));
      if (prepareHandler) await prepareHandler(result);
      patchHolds.held += 1;
      return () => { patchHolds.held -= 1; };
    },
    render(bitmap, regions, options) {
      if (renderFailure) throw renderFailure;
      const canvas = makeNode('canvas');
      renderCalls.push({ regions: structuredClone(regions), options: structuredClone(options), canvas, held: patchHolds.held });
      return { canvas, smallText: 0 };
    }
  };
  context.MangaLens.imageSources = {
    ignore() {},
    scan: () => ({ sources: imgs.map(element => ({ element })), roots: [] }),
    of: el => ({
      element: el,
      // An element given `pixels` stands for a canvas: its name stays, its content may not.
      get kind() { return el.pixels ? 'canvas' : 'image'; },
      pixels: () => el.pixels(),
      valid: true,
      complete: true,
      naturalWidth: 400,
      naturalHeight: 600,
      // Live, as the real ImageSource: a page that changes src is seen at the next layout.
      get currentSrc() { return el.currentSrc || el.src; },
      get src() { return el.currentSrc || el.src; },
      get isConnected() { return el.isConnected; },
      getBoundingClientRect: el.getBoundingClientRect,
      compareDocumentPosition: other => (imgs.indexOf(el) < imgs.indexOf(other.element) ? 4 : 2)
    })
  };

  vm.runInContext(overlay, context);
  vm.runInContext(content, context);

  const flush = async (turns = 12) => {
    for (let i = 0; i < turns; i += 1) await new Promise(setImmediate);
  };
  await flush();

  const root = shadow.children.find(node => node.className === 'ml ml-overlay');
  const sendPage = (action, extra = {}) => {
    let reply;
    onMessage({ type: 'PAGE', action, ...extra }, { id: 'id' }, res => { reply = res; });
    return reply;
  };
  const summary = () => sendPage('SUMMARY');
  const items = () => root.querySelectorAll('.ml-item');
  const translateImage = img => {
    const event = { isTrusted: true, target: img, composedPath: () => [img] };
    for (const entry of [...(docListeners.get('contextmenu') || [])]) entry.cb(event);
    onMessage({ type: 'TRANSLATE_IMAGE', url: img.src }, { id: 'id' }, () => {});
  };
  const fireSettingsChange = (patch = {}, area = 'local', changes = { settings: {} }) => {
    if (patch && area === 'local' && changes.settings) {
      storedSettings = { ...storedSettings, ...patch };
    }
    return onStorageChanged(changes, area);
  };
  const runLayout = () => {
    for (const cb of windowListeners.get('resize') || []) cb();
    while (rafCallbacks.length) rafCallbacks.shift()();
  };
  const gate = () => {
    let resolve;
    const promise = new Promise(res => { resolve = res; });
    return { promise, resolve };
  };

  return {
    root, shadow, imgs, sentMessages, decodedBitmaps, preparedResults, renderCalls,
    get storedSettings() { return storedSettings; },
    set storedSettings(next) { storedSettings = next; },
    setPollHandler(fn) { pollHandler = fn; },
    setCreateJobHandler(fn) { createJobHandler = fn; },
    setDecodeHandler(fn) { decodeHandler = fn; },
    setPrepareHandler(fn) { prepareHandler = fn; },
    failRender(error) { renderFailure = error; },
    holds: () => patchHolds.held,
    flush, sendPage, summary, items, translateImage, fireSettingsChange, runLayout, gate
  };
}

test('changing fontFamily preserves manual edits, restoration toggle, and Original view without re-translating', async () => {
  const h = await setupFontHarness();
  h.setPollHandler(async () => ({
    status: 'done',
    result: {
      regions: [{ id: 'r1', box: [0, 0, 100, 100], original: '原文', translated: 'Bản gốc máy', automatic: true }],
      restoration: { method: 'lama', patches: [{ box: [0, 0, 10, 10], image: 'data:image/png;base64,AA==' }] }
    }
  }));

  h.translateImage(h.imgs[0]);
  await h.flush();
  assert.equal(h.summary().done, 1);
  assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1);

  const item = h.items()[0];
  const moreBtn = item.querySelector('.ml-toolbar').querySelector('.ml-icon-button');
  moreBtn.click();
  const editMenuItem = h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Sửa vùng chữ'));
  editMenuItem.click();
  await h.flush();

  const editor = h.root.querySelector('.ml-editor');
  assert.ok(editor, 'editor must open');
  const textareas = editor.querySelectorAll('textarea');
  textareas[1].value = 'Bản sửa tay';
  textareas[1].dispatchEvent({ type: 'input' });
  const checkboxes = editor.querySelectorAll('input').filter(i => i.type === 'checkbox');
  const restoredCheckbox = checkboxes.at(-1);
  restoredCheckbox.checked = false;
  restoredCheckbox.dispatchEvent({ type: 'change' });
  const doneBtn = editor.querySelectorAll('button').find(b => b.textContent === 'Xong');
  doneBtn.click();
  await h.flush();

  const oldCanvas = item.children.find(c => c.className === 'ml-picture');
  assert.ok(oldCanvas);
  const prevPrepareCount = h.preparedResults.length;
  const prevRenderCount = h.renderCalls.length;
  const prevDecodeCount = h.decodedBitmaps.length;

  await h.fireSettingsChange({ fontFamily: 'serif' });
  await h.flush();

  assert.equal(h.summary().done, 1);
  assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1, 'must not re-submit job');
  assert.ok(item.querySelector('.ml-toolbar').querySelector('.ml-segmented'), 'toolbar stays in done mode');
  assert.equal(h.preparedResults.length, prevPrepareCount + 1);
  assert.equal(h.renderCalls.length, prevRenderCount + 1);
  const redraw = h.renderCalls.at(-1);
  assert.equal(redraw.regions[0].translated, 'Bản sửa tay');
  assert.equal(redraw.options.fontFamily, 'serif');
  assert.equal(redraw.options.restorationEnabled, false);
  assert.ok(!item.children.includes(oldCanvas), 'old canvas removed');
  assert.equal(item.children[0], redraw.canvas, 'new canvas prepended');
  assert.equal(item.children[0].className, 'ml-picture');
  assert.equal(h.decodedBitmaps.length, prevDecodeCount + 1);
  assert.equal(h.decodedBitmaps.at(-1).closed, true, 'temporary bitmap must be closed');

  // Sub-assertion: Original toggle preserved across font change.
  const originalBtn = item.querySelector('.ml-segmented').querySelectorAll('button')[0];
  originalBtn.click();
  assert.equal(redraw.canvas.hidden, true);
  await h.fireSettingsChange({ fontFamily: 'comic' });
  await h.flush();
  const comicCanvas = item.children.find(c => c.className === 'ml-picture');
  assert.equal(h.renderCalls.at(-1).options.fontFamily, 'comic');
  assert.equal(comicCanvas.hidden, true);
});

test('changing fontFamily while an image is busy (first translation or re-translate) does not cancel and uses new font', async () => {
  // Subcase 1: first translation
  const h1 = await setupFontHarness();
  const poll1 = h1.gate();
  h1.setPollHandler(async () => {
    await poll1.promise;
    return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Chào' }] } };
  });
  h1.translateImage(h1.imgs[0]);
  await h1.flush();
  assert.equal(h1.summary().busy, 1);

  await h1.fireSettingsChange({ fontFamily: 'serif' });
  await h1.flush();
  assert.equal(h1.sentMessages.filter(m => m.type === 'CANCEL_JOB').length, 0, 'must not cancel busy job');

  poll1.resolve();
  await h1.flush();
  assert.equal(h1.summary().done, 1);
  assert.equal(h1.renderCalls.at(-1).options.fontFamily, 'serif');
  assert.equal(h1.renderCalls.at(-1).regions[0].translated, 'Chào');

  // Subcase 2: re-translate while already done
  const h2 = await setupFontHarness();
  h2.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Cũ' }] } }));
  h2.translateImage(h2.imgs[0]);
  await h2.flush();
  assert.equal(h2.summary().done, 1);

  const poll2 = h2.gate();
  h2.setPollHandler(async () => {
    await poll2.promise;
    return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Mới' }] } };
  });
  h2.items()[0].querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
  h2.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Dịch lại từ ảnh gốc')).click();
  await h2.flush();
  assert.equal(h2.summary().busy, 1);

  await h2.fireSettingsChange({ fontFamily: 'comic' });
  await h2.flush();
  assert.equal(h2.sentMessages.filter(m => m.type === 'CANCEL_JOB').length, 0);

  poll2.resolve();
  await h2.flush();
  assert.equal(h2.summary().done, 1);
  assert.equal(h2.renderCalls.at(-1).options.fontFamily, 'comic');
  assert.equal(h2.renderCalls.at(-1).regions[0].translated, 'Mới');
  assert.equal(h2.items()[0].children.find(c => c.className === 'ml-picture'), h2.renderCalls.at(-1).canvas);
});

test('rapid font changes keep the latest canvas and close all temporary bitmaps', async () => {
  const h = await setupFontHarness();
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Bản sửa tay' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();

  const gate1 = h.gate();
  const gate2 = h.gate();
  let decodeCount = 0;
  h.setDecodeHandler(async () => {
    decodeCount += 1;
    const bmp = { width: 400, height: 600, closed: false, close() { this.closed = true; } };
    if (decodeCount === 1) await gate1.promise;
    else await gate2.promise;
    return bmp;
  });

  const baseBitmaps = h.decodedBitmaps.length;
  const baseRenders = h.renderCalls.length;
  void h.fireSettingsChange({ fontFamily: 'serif' });
  await h.flush();
  void h.fireSettingsChange({ fontFamily: 'comic' });
  await h.flush();

  gate2.resolve();
  await h.flush();
  gate1.resolve();
  await h.flush();

  assert.equal(h.summary().done, 1);
  const comicRender = h.renderCalls.findLast(c => c.options.fontFamily === 'comic');
  assert.ok(comicRender, 'comic redraw must run');
  assert.equal(h.items()[0].children.find(c => c.className === 'ml-picture'), comicRender.canvas, 'late serif redraw must not overwrite comic canvas');
  assert.equal(h.renderCalls.length, baseRenders + 1, 'the late, superseded redraw renders nothing');
  assert.equal(h.decodedBitmaps[baseBitmaps].closed, true);
  assert.equal(h.decodedBitmaps[baseBitmaps + 1].closed, true);
});

test('changing fontFamily and targetLanguage together resets both done and busy images without redrawing', async () => {
  const h = await setupFontHarness({ initialImages: ['QUEx', 'QUIy'] });
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Bản sửa tay' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();

  const poll2 = h.gate();
  h.setPollHandler(async () => {
    await poll2.promise;
    return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'x' }] } };
  });
  h.translateImage(h.imgs[1]);
  await h.flush();
  assert.equal(h.summary().done, 1);
  assert.equal(h.summary().busy, 1);

  const prevRenderCount = h.renderCalls.length;
  await h.fireSettingsChange({ fontFamily: 'serif', targetLanguage: 'en' });
  await h.flush();
  poll2.resolve();
  await h.flush();

  assert.equal(h.summary().done, 0);
  assert.equal(h.summary().busy, 0);
  assert.equal(h.sentMessages.filter(m => m.type === 'CANCEL_JOB').length, 1);
  assert.equal(h.items()[0].children.find(c => c.className === 'ml-picture'), undefined);
  assert.equal(h.renderCalls.length, prevRenderCount, 'must not render during reset');
});

test('in-flight font redraw bails out and closes bitmap if raced with disable, targetLanguage change, or src change', async () => {
  for (const race of ['disable', 'language', 'source']) {
    const h = await setupFontHarness();
    h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
    h.translateImage(h.imgs[0]);
    await h.flush();

    const decodeGate = h.gate();
    h.setDecodeHandler(async () => {
      await decodeGate.promise;
      return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
    });

    const baseBitmaps = h.decodedBitmaps.length;
    void h.fireSettingsChange({ fontFamily: 'serif' });
    await h.flush();

    if (race === 'disable') await h.fireSettingsChange({ enabled: false });
    else if (race === 'language') await h.fireSettingsChange({ targetLanguage: 'en' });
    else {
      h.imgs[0].src = 'data:image/png;base64,TkVX';
      h.imgs[0].currentSrc = h.imgs[0].src;
      h.runLayout();
    }
    await h.flush();

    decodeGate.resolve();
    await h.flush();

    assert.equal(h.summary().done, 0, `${race}: must stay reset`);
    assert.equal(h.items()[0].children.find(c => c.className === 'ml-picture'), undefined, `${race}: no canvas`);
    assert.ok(h.decodedBitmaps.length > baseBitmaps, `${race}: the font change must have started a redraw`);
    assert.equal(h.decodedBitmaps[baseBitmaps].closed, true, `${race}: late bitmap closed`);
  }
});

test('font change keeps open editor, idle, and error states intact while redrawing other done images', async () => {
  const h = await setupFontHarness({ initialImages: ['QUEx', 'QUIy', 'QUMz', 'UVQ0'] });
  h.setPollHandler(async (_, image) => {
    if (image === h.imgs[3].src) return { status: 'error', error: 'Lỗi dịch', code: 'job' };
    return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } };
  });

  h.translateImage(h.imgs[0]);
  h.translateImage(h.imgs[1]);
  h.translateImage(h.imgs[3]);
  await h.flush();

  // Open editor on img1 and type unsaved text.
  h.items()[0].querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
  h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Sửa vùng chữ')).click();
  await h.flush();

  const editor = h.root.querySelector('.ml-editor');
  assert.ok(editor);
  const translatedBox = editor.querySelectorAll('textarea')[1];
  translatedBox.value = 'Đang gõ';
  translatedBox.dispatchEvent({ type: 'input' });

  const prevDecodeCount = h.decodedBitmaps.length;
  await h.fireSettingsChange({ fontFamily: 'comic' });
  await h.flush();

  assert.equal(h.root.querySelector('.ml-editor'), editor, 'open editor must remain mounted');
  assert.equal(translatedBox.value, 'Đang gõ');
  assert.ok(h.renderCalls.some(c => c.regions[0].translated === 'Đang gõ' && c.options.fontFamily === 'comic'), 'the open editor preview follows the font');
  assert.equal(h.decodedBitmaps.length, prevDecodeCount + 1, 'only img2 redraws');
  assert.equal(h.renderCalls.at(-1).options.fontFamily, 'comic');
  assert.equal(h.items()[2].children.find(c => c.className === 'ml-picture'), undefined, 'img3 stays idle');
  assert.equal(h.items()[3].querySelector('.ml-toolbar').className, 'ml-toolbar is-error', 'img4 stays error');

  editor.querySelectorAll('button').find(b => b.textContent === 'Xong').click();
  await h.flush();
  assert.equal(h.renderCalls.at(-1).regions[0].translated, 'Đang gõ');
  assert.equal(h.renderCalls.at(-1).options.fontFamily, 'comic');
});

test('decodeImage failure during font redraw preserves existing canvas and edits without unhandled rejection', async () => {
  // Subcase 1: all fail
  const h1 = await setupFontHarness({ initialImages: ['QUEx', 'QUIy'] });
  h1.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Sửa 1' }] } }));
  h1.translateImage(h1.imgs[0]);
  h1.translateImage(h1.imgs[1]);
  await h1.flush();
  const c1a = h1.items()[0].children.find(c => c.className === 'ml-picture');
  const c1b = h1.items()[1].children.find(c => c.className === 'ml-picture');

  h1.setDecodeHandler(async () => { throw new Error('decode failed'); });
  await h1.fireSettingsChange({ fontFamily: 'serif' });
  await h1.flush();

  assert.equal(h1.summary().done, 2);
  assert.equal(h1.items()[0].children.find(c => c.className === 'ml-picture'), c1a);
  assert.equal(h1.items()[1].children.find(c => c.className === 'ml-picture'), c1b);

  // Subcase 2: img1 fails, img2 succeeds
  const h2 = await setupFontHarness({ initialImages: ['QUEx', 'QUIy'] });
  h2.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Sửa 2' }] } }));
  h2.translateImage(h2.imgs[0]);
  h2.translateImage(h2.imgs[1]);
  await h2.flush();
  const c2a = h2.items()[0].children.find(c => c.className === 'ml-picture');
  const c2b = h2.items()[1].children.find(c => c.className === 'ml-picture');

  h2.setDecodeHandler(async image => {
    if (image === h2.imgs[0].src) throw new Error('decode failed');
    return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
  });
  await h2.fireSettingsChange({ fontFamily: 'serif' });
  await h2.flush();

  assert.equal(h2.summary().done, 2);
  assert.equal(h2.items()[0].children.find(c => c.className === 'ml-picture'), c2a);
  assert.notEqual(h2.items()[1].children.find(c => c.className === 'ml-picture'), c2b);
  assert.equal(h2.renderCalls.at(-1).options.fontFamily, 'serif');
});

test('targetLanguage change alone and enabled:false still reset all images and close panel on disable', async () => {
  const h = await setupFontHarness({ initialImages: ['QUEx', 'QUIy'] });
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();

  let poll2 = h.gate();
  h.setPollHandler(async () => {
    await poll2.promise;
    return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch 2' }] } };
  });
  h.translateImage(h.imgs[1]);
  h.sendPage('OPEN_PANEL');
  await h.flush();
  assert.equal(h.root.querySelector('.ml-panel').hidden, false);

  await h.fireSettingsChange({ targetLanguage: 'en' });
  await h.flush();
  poll2.resolve();
  await h.flush();
  assert.equal(h.summary().done, 0);
  assert.equal(h.summary().busy, 0);
  assert.equal(h.sentMessages.filter(m => m.type === 'CANCEL_JOB').length, 1);
  assert.equal(h.items()[0].children.find(c => c.className === 'ml-picture'), undefined);

  // Re-translate and disable.
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();
  poll2 = h.gate();
  h.setPollHandler(async () => {
    await poll2.promise;
    return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch 2' }] } };
  });
  h.translateImage(h.imgs[1]);
  await h.flush();

  await h.fireSettingsChange({ enabled: false });
  await h.flush();
  poll2.resolve();
  await h.flush();
  assert.equal(h.summary().done, 0);
  assert.equal(h.summary().busy, 0);
  assert.equal(h.root.querySelector('.ml-panel').hidden, true);
  assert.equal(h.items()[0].children.find(c => c.className === 'ml-picture'), undefined);
});

test('unrelated settings and non-local/non-settings storage events do not reset or redraw, and interface relabels toolbar', async () => {
  const h = await setupFontHarness();
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();

  const canvas = h.items()[0].children.find(c => c.className === 'ml-picture');
  const prevRenders = h.renderCalls.length;
  const prevDecodes = h.decodedBitmaps.length;

  await h.fireSettingsChange({ fontFamily: 'serif' }, 'sync', { settings: {} });
  await h.fireSettingsChange({}, 'local', { other: {} });
  await h.fireSettingsChange({ interface: 'en', theme: 'dark', minWidth: 300 });
  await h.flush();

  assert.equal(h.summary().done, 1);
  assert.equal(h.items()[0].children.find(c => c.className === 'ml-picture'), canvas);
  assert.equal(h.renderCalls.length, prevRenders);
  assert.equal(h.decodedBitmaps.length, prevDecodes);
  const labels = h.items()[0].querySelector('.ml-segmented').querySelectorAll('button').map(b => b.textContent);
  assert.deepEqual(labels, ['Original', 'Translation']);
});

test('a redraw that ends after the editor applied hand edits does not draw the older result over them', async () => {
  const h = await setupFontHarness();
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], original: '原文', translated: 'Máy dịch' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();

  // The font redraw waits on its image; the editor's read of the image does not.
  const gate = h.gate();
  let reads = 0;
  h.setDecodeHandler(async () => {
    reads += 1;
    if (reads === 1) await gate.promise;
    return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
  });
  void h.fireSettingsChange({ fontFamily: 'serif' });
  await h.flush();

  const item = h.items()[0];
  item.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
  h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Sửa vùng chữ')).click();
  await h.flush();
  const editor = h.root.querySelector('.ml-editor');
  assert.ok(editor, 'the editor opens while the redraw waits');
  const translated = editor.querySelectorAll('textarea')[1];
  translated.value = 'Sửa tay';
  translated.dispatchEvent({ type: 'input' });
  editor.querySelectorAll('button').find(b => b.textContent === 'Xong').click();
  await h.flush();
  const edited = item.children.find(c => c.className === 'ml-picture');
  assert.equal(h.renderCalls.at(-1).regions[0].translated, 'Sửa tay');
  assert.equal(h.renderCalls.at(-1).options.fontFamily, 'serif');
  const renders = h.renderCalls.length;

  gate.resolve();
  await h.flush();
  assert.equal(h.renderCalls.length, renders, 'the late redraw draws nothing');
  assert.equal(item.children.find(c => c.className === 'ml-picture'), edited, 'the edited picture stays');
  assert.equal(h.decodedBitmaps.at(-1).closed, true, 'the late redraw closes its bitmap');
  assert.equal(h.summary().done, 1);
});

test('a redraw that ends after the image changed source, before the next layout, draws nothing', async () => {
  const h = await setupFontHarness();
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();

  const gate = h.gate();
  h.setDecodeHandler(async () => {
    await gate.promise;
    return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
  });
  void h.fireSettingsChange({ fontFamily: 'serif' });
  await h.flush();

  // The page swaps the picture; no layout has run yet.
  h.imgs[0].src = 'data:image/png;base64,TkVX';
  h.imgs[0].currentSrc = h.imgs[0].src;
  const renders = h.renderCalls.length;
  gate.resolve();
  await h.flush();
  assert.equal(h.renderCalls.length, renders, 'the old translation is not drawn over the new picture');
  assert.equal(h.decodedBitmaps.at(-1).closed, true);

  h.runLayout();
  assert.equal(h.summary().done, 0, 'the next layout resets the image');
  assert.equal(h.items()[0].children.find(c => c.className === 'ml-picture'), undefined);
});

test('stopping a re-translation that began before a font change redraws the kept picture in the new font', async () => {
  const h = await setupFontHarness();
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Cũ' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();

  const poll = h.gate();
  h.setPollHandler(async () => { await poll.promise; return { status: 'running', label: 'x' }; });
  const item = h.items()[0];
  item.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
  h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Dịch lại từ ảnh gốc')).click();
  await h.flush();
  assert.equal(h.summary().busy, 1);

  const renders = h.renderCalls.length;
  await h.fireSettingsChange({ fontFamily: 'comic' });
  await h.flush();
  assert.equal(h.renderCalls.length, renders, 'a busy image is not redrawn');

  item.querySelector('.ml-toolbar').querySelectorAll('button').find(b => b.textContent === 'Dừng').click();
  await h.flush();
  assert.equal(h.summary().done, 1);
  assert.equal(h.sentMessages.filter(m => m.type === 'CANCEL_JOB').length, 1);
  assert.equal(h.renderCalls.length, renders + 1);
  assert.equal(h.renderCalls.at(-1).options.fontFamily, 'comic');
  assert.equal(h.renderCalls.at(-1).regions[0].translated, 'Cũ');
  assert.equal(item.children.find(c => c.className === 'ml-picture'), h.renderCalls.at(-1).canvas);
  poll.resolve();
  await h.flush();
});

test('font redraws read one image at a time and skip the ones no longer needed at their turn', async () => {
  const translatedPage = async () => {
    const h = await setupFontHarness({ initialImages: ['QUEx', 'QUIy'] });
    h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
    h.translateImage(h.imgs[0]);
    h.translateImage(h.imgs[1]);
    await h.flush();
    assert.equal(h.summary().done, 2);
    // The first read waits; `reads` counts reads started, finished or not.
    const gate = h.gate();
    const counter = { reads: 0 };
    h.setDecodeHandler(async () => {
      counter.reads += 1;
      if (counter.reads === 1) await gate.promise;
      return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
    });
    return { h, gate, counter };
  };

  // Two pictures, two font changes in a row: one read at a time, and the
  // redraws the second change replaced are skipped without reading.
  {
    const { h, gate, counter } = await translatedPage();
    const renders = h.renderCalls.length;
    await h.fireSettingsChange({ fontFamily: 'serif' });
    await h.flush();
    assert.equal(counter.reads, 1, 'the second picture waits for the first one\'s read');
    await h.fireSettingsChange({ fontFamily: 'comic' });
    await h.flush();
    assert.equal(counter.reads, 1);
    gate.resolve();
    await h.flush();
    assert.equal(counter.reads, 3, 'the waiting read, then one per picture in the latest font');
    assert.equal(h.renderCalls.length, renders + 2);
    assert.deepEqual(h.renderCalls.slice(renders).map(call => call.options.fontFamily), ['comic', 'comic']);
  }

  // The font goes back before a queued redraw's turn: it reads nothing.
  {
    const { h, gate, counter } = await translatedPage();
    await h.fireSettingsChange({ fontFamily: 'serif' });
    await h.flush();
    await h.fireSettingsChange({ fontFamily: 'sans' });
    await h.flush();
    gate.resolve();
    await h.flush();
    assert.equal(counter.reads, 1, 'the second picture is already in the chosen font');
  }
});

test('a queued redraw whose image changed source before its turn reads and draws nothing', async () => {
  const h = await setupFontHarness({ initialImages: ['QUEx', 'QUIy'] });
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
  h.translateImage(h.imgs[0]);
  h.translateImage(h.imgs[1]);
  await h.flush();
  assert.equal(h.summary().done, 2);

  const gate = h.gate();
  const counter = { reads: 0 };
  h.setDecodeHandler(async () => {
    counter.reads += 1;
    if (counter.reads === 1) await gate.promise;
    return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
  });
  const renders = h.renderCalls.length;
  await h.fireSettingsChange({ fontFamily: 'serif' });
  await h.flush();
  assert.equal(counter.reads, 1, 'the second picture waits for its turn');

  // The page swaps the second picture while its redraw waits; no layout yet.
  h.imgs[1].src = 'data:image/png;base64,TkVX';
  h.imgs[1].currentSrc = h.imgs[1].src;
  gate.resolve();
  await h.flush();
  assert.equal(counter.reads, 1, 'the new picture is not read for the old translation');
  assert.equal(h.renderCalls.length, renders + 1, 'only the first picture is redrawn');
  assert.equal(h.renderCalls.at(-1).options.fontFamily, 'serif');

  h.runLayout();
  assert.equal(h.summary().done, 1, 'the next layout resets the swapped picture');
});

test('restoration patches are held while a picture is drawn or edited, and let go after', async () => {
  const h = await setupFontHarness();
  h.setPollHandler(async () => ({ status: 'done', result: {
    regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch', automatic: true }],
    restoration: { method: 'lama', patches: [{ box: [0, 0, 10, 10], image: 'data:image/png;base64,AA==' }] }
  } }));
  h.translateImage(h.imgs[0]);
  await h.flush();
  assert.equal(h.summary().done, 1);
  assert.equal(h.renderCalls.at(-1).held, 1, 'the translation is drawn while its patches are held');
  assert.equal(h.holds(), 0, 'released once the translation is drawn');

  await h.fireSettingsChange({ fontFamily: 'serif' });
  await h.flush();
  assert.equal(h.renderCalls.at(-1).options.fontFamily, 'serif');
  assert.equal(h.renderCalls.at(-1).held, 1, 'the redraw is drawn while its patches are held');
  assert.equal(h.holds(), 0, 'released once the redraw is drawn');

  const item = h.items()[0];
  const openEditor = () => {
    item.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
    h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Sửa vùng chữ')).click();
  };
  openEditor();
  await h.flush();
  assert.ok(h.root.querySelector('.ml-editor'));
  assert.equal(h.holds(), 1, 'held while the editor is open');
  const editorBitmap = h.decodedBitmaps.at(-1);
  h.root.querySelector('.ml-editor').querySelectorAll('button').find(b => b.textContent === 'Xong').click();
  await h.flush();
  assert.equal(h.holds(), 0, 'released when the editor closes');
  assert.equal(editorBitmap.closed, true);

  // The picture changes while the editor is being opened: it does not open,
  // and neither the image nor the patches stay held.
  const gate = h.gate();
  h.setPrepareHandler(() => gate.promise);
  openEditor();
  await h.flush();
  h.imgs[0].src = 'data:image/png;base64,TkVX';
  h.imgs[0].currentSrc = h.imgs[0].src;
  gate.resolve();
  await h.flush();
  assert.equal(h.root.querySelector('.ml-editor'), null);
  assert.equal(h.holds(), 0);
  assert.equal(h.decodedBitmaps.at(-1).closed, true);
});

test('when the patches cannot be prepared, the editor does not open and the image read for it is closed', async () => {
  const h = await setupFontHarness();
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();
  h.setPrepareHandler(async () => { throw new Error('Không giải mã được ảnh.'); });
  const item = h.items()[0];
  item.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
  h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Sửa vùng chữ')).click();
  await h.flush();
  assert.equal(h.root.querySelector('.ml-editor'), null);
  assert.equal(h.decodedBitmaps.at(-1).closed, true);
  assert.equal(h.holds(), 0);
  assert.equal(h.summary().done, 0);
  assert.match(item.querySelector('.ml-toolbar').title, /Không giải mã được ảnh/, 'the image shows why');
});

test('an editor that cannot draw the image when it opens leaves nothing behind and does not block later redraws', async () => {
  const h = await setupFontHarness();
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();
  const item = h.items()[0];
  const openEditor = () => {
    item.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
    h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Sửa vùng chữ')).click();
  };
  h.failRender(new Error('Ảnh quá lớn.'));
  openEditor();
  await h.flush();
  h.failRender(null);
  assert.equal(h.root.querySelector('.ml-editor'), null, 'no half-built editor stays on the page');
  assert.equal(h.decodedBitmaps.at(-1).closed, true);
  assert.equal(h.holds(), 0);
  assert.match(item.querySelector('.ml-toolbar').title, /Ảnh quá lớn/);

  // The failed editor is not counted as open: the next font change redraws
  // the kept picture.
  const renders = h.renderCalls.length;
  await h.fireSettingsChange({ fontFamily: 'serif' });
  await h.flush();
  assert.equal(h.renderCalls.length, renders + 1, 'the kept picture is redrawn: the failed editor is not open');
  assert.equal(h.renderCalls.at(-1).options.fontFamily, 'serif');
  assert.equal(h.holds(), 0);
});

test('an image that kept its name but shows other content becomes stale at the next font change and replaces only when re-translated', async () => {
  const h = await setupFontHarness();
  // A reader canvas: its name stays while the page paints other content into it.
  let content = 'data:image/png;base64,UEFHRTE=';
  h.imgs[0].pixels = () => content;
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Trang 1' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();
  assert.equal(h.summary().done, 1);

  // The same content: the redraw goes ahead.
  await h.fireSettingsChange({ fontFamily: 'comic' });
  await h.flush();
  assert.equal(h.renderCalls.at(-1).options.fontFamily, 'comic');

  content = 'data:image/png;base64,UEFHRTI=';
  const renders = h.renderCalls.length;
  await h.fireSettingsChange({ fontFamily: 'serif' });
  await h.flush();
  assert.equal(h.renderCalls.length, renders, 'page 1 is not drawn over page 2');
  assert.equal(h.decodedBitmaps.at(-1).closed, true);
  const item = h.items()[0];
  const picture = item.children.find(c => c.className === 'ml-picture');
  assert.equal(picture?.hidden, true, 'the old picture is hidden over the new page');
  assert.equal(h.summary().done, 1, 'stale picture keeps its result');
  assert.match(item.querySelector('.ml-toolbar').title, /Ảnh đã đổi từ lần dịch trước/);
  assert.match(item.querySelector('.ml-toolbar').textContent, /Ảnh đã đổi/, 'the short label says why');
  const retranslateBtn = item.querySelector('.ml-toolbar').querySelectorAll('button').find(b => b.textContent === 'Dịch lại');
  assert.ok(retranslateBtn, 'stale toolbar offers Dịch lại');

  // Result is replaced only when the user translates again.
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r2', box: [0, 0, 100, 100], translated: 'Trang 2' }] } }));
  retranslateBtn.click();
  await h.flush();
  assert.equal(h.renderCalls.at(-1).regions[0].translated, 'Trang 2');
  assert.equal(item.children.find(c => c.className === 'ml-picture')?.hidden, false);
});

test('an editor that fails to open after a re-translation started leaves the running job as it is', async () => {
  const h = await setupFontHarness();
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Cũ' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();

  const gate = h.gate();
  const counter = { reads: 0 };
  h.setDecodeHandler(async () => {
    counter.reads += 1;
    if (counter.reads === 1) { await gate.promise; throw new Error('Không giải mã được ảnh.'); }
    return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
  });
  const poll = h.gate();
  h.setPollHandler(async () => { await poll.promise; return { status: 'running', label: 'x' }; });
  const item = h.items()[0];
  const menu = text => {
    item.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
    h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes(text)).click();
  };
  menu('Sửa vùng chữ');
  await h.flush();
  menu('Dịch lại từ ảnh gốc');
  await h.flush();
  assert.equal(h.summary().busy, 1);

  gate.resolve();
  await h.flush();
  assert.equal(h.summary().busy, 1, 'the editor\'s failure does not replace the running job');
  assert.ok(item.querySelector('.ml-toolbar').querySelectorAll('button').some(b => b.textContent === 'Dừng'), 'Stop is still there');
  assert.equal(h.root.querySelector('.ml-editor'), null);
  item.querySelector('.ml-toolbar').querySelectorAll('button').find(b => b.textContent === 'Dừng').click();
  poll.resolve();
  await h.flush();
  assert.equal(h.summary().done, 1, 'stopped, the kept picture stays');
});

test('when an image now shows other content, the editor opens on the kept original bytes and marks the picture stale', async () => {
  const h = await setupFontHarness();
  h.setDecodeHandler(async image => ({ width: 400, height: 600, image, closed: false, close() { this.closed = true; } }));
  let content = 'data:image/png;base64,UEFHRTE=';
  h.imgs[0].pixels = () => content;
  h.setPollHandler(async () => ({ status: 'done', result: {
    regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }],
    restoration: { method: 'lama', patches: [{ box: [0, 0, 10, 10], image: 'data:image/png;base64,AA==' }] }
  } }));
  h.translateImage(h.imgs[0]);
  await h.flush();

  // The page repaints, then the editor is asked for.
  content = 'data:image/png;base64,UEFHRTI=';
  const item = h.items()[0];
  item.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
  h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Sửa vùng chữ')).click();
  await h.flush();
  const editor = h.root.querySelector('.ml-editor');
  assert.ok(editor, 'editor opens on the kept original bytes');
  assert.equal(h.summary().done, 1, 'result is kept');
  assert.equal(item.children.find(c => c.className === 'ml-picture')?.hidden, true, 'stale overlay is hidden');
  assert.match(item.querySelector('.ml-toolbar').title, /Ảnh đã đổi/);
  assert.match(item.querySelector('.ml-toolbar').textContent, /Ảnh đã đổi/);
  assert.equal(h.decodedBitmaps.at(-2).image, 'data:image/png;base64,UEFHRTI=');
  assert.equal(h.decodedBitmaps.at(-2).closed, true);
  assert.equal(h.decodedBitmaps.at(-1).image, 'data:image/png;base64,UEFHRTE=');
  assert.equal(h.decodedBitmaps.at(-1).closed, false);

  editor.querySelectorAll('button').find(b => b.textContent === 'Xong').click();
  await h.flush();
  assert.equal(h.root.querySelector('.ml-editor'), null);
  assert.equal(h.decodedBitmaps.every(bitmap => bitmap.closed), true);
  assert.equal(h.holds(), 0);
  assert.equal(h.summary().done, 1);

  // The same content: the editor opens.
  const fresh = await setupFontHarness();
  let same = 'data:image/png;base64,UEFHRTE=';
  fresh.imgs[0].pixels = () => same;
  fresh.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
  fresh.translateImage(fresh.imgs[0]);
  await fresh.flush();
  const freshItem = fresh.items()[0];
  freshItem.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
  fresh.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Sửa vùng chữ')).click();
  await fresh.flush();
  assert.ok(fresh.root.querySelector('.ml-editor'));
  fresh.root.querySelector('.ml-editor').querySelectorAll('button').find(b => b.textContent === 'Xong').click();
  await fresh.flush();
  assert.equal(fresh.summary().done, 1);
});

test('of two requests to open the editor, only the latest opens it or reports a failure', async () => {
  const h = await setupFontHarness();
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();
  const item = h.items()[0];
  const edit = () => {
    item.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
    h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Sửa vùng chữ')).click();
  };

  // The first read waits and then fails; the second opens, and is finished.
  const gate = h.gate();
  const counter = { reads: 0 };
  h.setDecodeHandler(async () => {
    counter.reads += 1;
    if (counter.reads === 1) { await gate.promise; throw new Error('Không giải mã được ảnh.'); }
    return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
  });
  edit();
  await h.flush();
  edit();
  await h.flush();
  assert.ok(h.root.querySelector('.ml-editor'), 'the second request opens the editor');
  h.root.querySelector('.ml-editor').querySelectorAll('button').find(b => b.textContent === 'Xong').click();
  await h.flush();
  gate.resolve();
  await h.flush();
  assert.equal(h.summary().done, 1, 'the first request\'s failure does not mark the finished image');
  assert.doesNotMatch(String(item.querySelector('.ml-toolbar').title ?? ''), /Không giải mã/);

  // Both reads wait; the older ends first and opens nothing, the latest opens the editor.
  const older = h.gate(), latest = h.gate();
  counter.reads = 0;
  h.setDecodeHandler(async () => {
    counter.reads += 1;
    await (counter.reads === 1 ? older : latest).promise;
    return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
  });
  edit();
  await h.flush();
  edit();
  await h.flush();
  older.resolve();
  await h.flush();
  assert.equal(h.root.querySelector('.ml-editor'), null, 'the older request does not open the editor');
  latest.resolve();
  await h.flush();
  assert.equal(h.root.querySelectorAll('.ml-editor').length, 1, 'the latest request opens it');
  h.root.querySelector('.ml-editor').querySelectorAll('button').find(b => b.textContent === 'Xong').click();
  await h.flush();
  assert.equal(h.decodedBitmaps.filter(bitmap => !bitmap.closed).length, 0, 'every image read for it is closed');
  assert.equal(h.holds(), 0);
});

test('a font redraw waiting for its image does not cancel a re-translation started meanwhile', async () => {
  const h = await setupFontHarness();
  let content = 'data:image/png;base64,UEFHRTE=';
  h.imgs[0].pixels = () => content;
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Cũ' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();

  // The page repaints; a font redraw reads the new content and waits on its decode.
  content = 'data:image/png;base64,UEFHRTI=';
  const gate = h.gate();
  const counter = { reads: 0 };
  h.setDecodeHandler(async () => {
    counter.reads += 1;
    if (counter.reads === 1) await gate.promise;
    return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
  });
  await h.fireSettingsChange({ fontFamily: 'serif' });
  await h.flush();

  // Meanwhile the reader asks for a new translation of what is shown.
  const poll = h.gate();
  h.setPollHandler(async () => { await poll.promise; return { status: 'running', label: 'x' }; });
  const item = h.items()[0];
  item.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
  h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Dịch lại từ ảnh gốc')).click();
  await h.flush();
  assert.equal(h.summary().busy, 1);
  const cancels = h.sentMessages.filter(m => m.type === 'CANCEL_JOB').length;

  gate.resolve();
  await h.flush();
  assert.equal(h.summary().busy, 1, 'the job goes on');
  assert.equal(h.sentMessages.filter(m => m.type === 'CANCEL_JOB').length, cancels, 'nothing cancels it');
  assert.ok(item.querySelector('.ml-toolbar').querySelectorAll('button').some(b => b.textContent === 'Dừng'));
  item.querySelector('.ml-toolbar').querySelectorAll('button').find(b => b.textContent === 'Dừng').click();
  poll.resolve();
  await h.flush();
});

test('a changed image is noticed even when its restoration patches cannot be prepared', async () => {
  const h = await setupFontHarness();
  let content = 'data:image/png;base64,UEFHRTE=';
  h.imgs[0].pixels = () => content;
  h.setPollHandler(async () => ({ status: 'done', result: {
    regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }],
    restoration: { method: 'lama', patches: [{ box: [0, 0, 10, 10], image: 'data:image/png;base64,AA==' }] }
  } }));
  h.translateImage(h.imgs[0]);
  await h.flush();
  content = 'data:image/png;base64,UEFHRTI=';
  h.setPrepareHandler(async () => { throw new Error('Không giải mã được ảnh.'); });
  await h.fireSettingsChange({ fontFamily: 'serif' });
  await h.flush();
  const item = h.items()[0];
  assert.equal(h.summary().done, 1, 'stale picture keeps its result');
  assert.match(item.querySelector('.ml-toolbar').title, /Ảnh đã đổi/);
  assert.match(item.querySelector('.ml-toolbar').textContent, /Ảnh đã đổi/);
  assert.ok(item.querySelector('.ml-toolbar').querySelectorAll('button').some(b => b.textContent === 'Dịch lại'));
  assert.equal(item.children.find(c => c.className === 'ml-picture')?.hidden, true);
});

test('a menu opened on a translated picture still opens Xem chữ / editor and exports kept source once content changes', async () => {
  const h = await setupFontHarness();
  let content = 'data:image/png;base64,UEFHRTE=';
  h.imgs[0].pixels = () => content;
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();
  const item = h.items()[0];
  item.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
  const menu = h.root.querySelector('.ml-menu');
  const entry = text => menu.querySelectorAll('button').find(b => b.textContent.includes(text));
  const [editBtn, textBtn, exportBtn] = ['Sửa vùng chữ', 'Xem chữ gốc và bản dịch', 'Tải ảnh PNG'].map(entry);

  // Content changes before an automatic font redraw -> state becomes stale (overlay hidden, result kept).
  content = 'data:image/png;base64,UEFHRTI=';
  await h.fireSettingsChange({ fontFamily: 'serif' });
  await h.flush();
  assert.equal(h.summary().done, 1);
  assert.equal(item.children.find(c => c.className === 'ml-picture')?.hidden, true);

  // Kept result is still reachable via Xem chữ, editor, and Tải ảnh PNG (from kept sourceImage).
  assert.doesNotThrow(() => textBtn.click());
  await h.flush();
  assert.ok(h.root.querySelector('.ml-dialog'), 'text dialog opens for the kept result');
  assert.doesNotThrow(() => editBtn.click());
  await h.flush();
  assert.ok(h.root.querySelector('.ml-editor'), 'editor opens for the kept result');
  const rendersBeforeExport = h.renderCalls.length;
  assert.doesNotThrow(() => exportBtn.click());
  await h.flush();
  assert.ok(h.renderCalls.length > rendersBeforeExport, 'Tải ảnh PNG renders from kept source bytes');
  assert.equal(h.summary().done, 1, 'export keeps the stale result');
});

test('a font redraw preparing its patches does not draw over a re-translation started meanwhile', async () => {
  const h = await setupFontHarness();
  h.setPollHandler(async () => ({ status: 'done', result: {
    regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Cũ' }],
    restoration: { method: 'lama', patches: [{ box: [0, 0, 10, 10], image: 'data:image/png;base64,AA==' }] }
  } }));
  h.translateImage(h.imgs[0]);
  await h.flush();

  const gate = h.gate();
  h.setPrepareHandler(() => gate.promise);
  await h.fireSettingsChange({ fontFamily: 'serif' });
  await h.flush();

  const poll = h.gate();
  h.setPollHandler(async () => { await poll.promise; return { status: 'running', label: 'x' }; });
  const item = h.items()[0];
  item.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
  h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Dịch lại từ ảnh gốc')).click();
  await h.flush();
  assert.equal(h.summary().busy, 1);
  const renders = h.renderCalls.length;

  gate.resolve();
  await h.flush();
  assert.equal(h.renderCalls.length, renders, 'nothing is drawn while the image is being translated again');
  assert.equal(h.summary().busy, 1);
  assert.equal(h.holds(), 0, 'the redraw let go of its patches');
  h.setPrepareHandler(null);
  item.querySelector('.ml-toolbar').querySelectorAll('button').find(b => b.textContent === 'Dừng').click();
  poll.resolve();
  await h.flush();
});

test('a re-translation started and stopped while a redraw waits makes that redraw\'s reading stale', async () => {
  const h = await setupFontHarness();
  let content = 'data:image/png;base64,UEFHRTE=';
  h.imgs[0].pixels = () => content;
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();
  const src = h.imgs[0].src;

  // The page briefly shows other content; a font redraw reads it and waits.
  content = 'data:image/png;base64,UEFHRTI=';
  const gate = h.gate();
  const counter = { reads: 0 };
  h.setDecodeHandler(async () => {
    counter.reads += 1;
    if (counter.reads === 1) await gate.promise;
    return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
  });
  await h.fireSettingsChange({ fontFamily: 'serif' });
  await h.flush();

  // A re-translation starts; the page resizes the canvas (another source) and
  // the reader stops the job, so no newer redraw can be queued; then the page
  // shows the translated content again, before any layout.
  const poll = h.gate();
  h.setPollHandler(async () => { await poll.promise; return { status: 'running', label: 'x' }; });
  const item = h.items()[0];
  item.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
  h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Dịch lại từ ảnh gốc')).click();
  await h.flush();
  h.imgs[0].src = 'data:image/png;base64,UkVTSVpF';
  h.imgs[0].currentSrc = h.imgs[0].src;
  item.querySelector('.ml-toolbar').querySelectorAll('button').find(b => b.textContent === 'Dừng').click();
  poll.resolve();
  await h.flush();
  h.imgs[0].src = src;
  h.imgs[0].currentSrc = src;
  content = 'data:image/png;base64,UEFHRTE=';

  gate.resolve();
  await h.flush();
  assert.equal(h.summary().done, 1, 'the translation of what is shown is kept');
  assert.doesNotMatch(String(item.querySelector('.ml-toolbar').title ?? ''), /Ảnh đã đổi/);
});

test('CREATE_JOB returning stopped restores the image to idle without error and halts the remaining batch', async () => {
  // Single image: CREATE_JOB returns code 'stopped' -> returns to idle, no error class or title.
  const h1 = await setupFontHarness();
  h1.setCreateJobHandler(async () => ({ ok: false, code: 'stopped', error: 'Đã dừng.' }));
  h1.translateImage(h1.imgs[0]);
  await h1.flush();

  assert.equal(h1.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1);
  assert.equal(h1.summary().busy, 0);
  assert.equal(h1.summary().done, 0);
  const toolbar1 = h1.items()[0].querySelector('.ml-toolbar');
  assert.equal(toolbar1.className, 'ml-toolbar', 'stopped image must not enter error mode');
  assert.equal(toolbar1.title, '', 'stopped image must not show an error message');
  assert.ok(toolbar1.querySelectorAll('button').some(b => b.textContent === 'Dịch'), 'stopped image returns to idle');

  // Batch via PAGE TRANSLATE_VISIBLE: after 'stopped' on the first image, remaining queued images send no CREATE_JOB.
  const h2 = await setupFontHarness({ initialImages: ['QUEx', 'QUIy', 'QUMz'] });
  const secondDecode = h2.gate();
  let decodes = 0;
  h2.setDecodeHandler(async () => {
    decodes += 1;
    if (decodes === 2) await secondDecode.promise;
    return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
  });
  h2.setCreateJobHandler(async () => ({ ok: false, code: 'stopped', error: 'Đã dừng.' }));

  h2.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } });
  await h2.flush();
  secondDecode.resolve();
  await h2.flush();

  const created = h2.sentMessages.filter(m => m.type === 'CREATE_JOB').map(m => m.image);
  assert.deepEqual(created, [h2.imgs[0].src, h2.imgs[1].src], 'third image must not send CREATE_JOB after stopped');
  assert.equal(h2.summary().busy, 0);
  assert.equal(h2.summary().done, 0);
  for (const [index, item] of h2.items().entries()) {
    const toolbar = item.querySelector('.ml-toolbar');
    assert.equal(toolbar.className, 'ml-toolbar', `image ${index} must not be in error mode`);
    assert.equal(toolbar.title, '', `image ${index} must not have an error title`);
    assert.ok(toolbar.querySelectorAll('button').some(b => b.textContent === 'Dịch'), `image ${index} stays idle`);
  }
});

test('menu position compensates for a shifted overlay host origin', async () => {
  const h = await setupFontHarness();
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Dịch' }] } }));
  h.translateImage(h.imgs[0]);
  await h.flush();

  const moreBtn = h.items()[0].querySelector('.ml-toolbar').querySelector('.ml-icon-button');
  h.shadow.host.getBoundingClientRect = () => ({ left: 0, top: 0, right: 1000, bottom: 2000, width: 1000, height: 2000 });
  moreBtn.click();
  const atViewport = h.root.querySelector('.ml-menu');
  assert.equal(atViewport.style.top, '606px');
  assert.equal(atViewport.style.right, '600px');

  h.shadow.host.getBoundingClientRect = () => ({ left: 0, top: -500, right: 1000, bottom: 1500, width: 1000, height: 2000 });
  moreBtn.click();
  const shifted = h.root.querySelector('.ml-menu');
  assert.equal(shifted.style.top, '1106px');
  assert.equal(shifted.style.right, '600px');
});

// A late SUMMARY reply does not repaint the popup, so an older
// "busy 0" cannot hide the Stop button a newer reply had shown.
test('popup applies only the newest page read, so a late older SUMMARY cannot hide Stop', async () => {
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  const nodes = new Map();
  const get = id => { if (!nodes.has(id)) nodes.set(id, stubElement()); return nodes.get(id); };
  const document = { getElementById: get, createElement: stubElement, querySelectorAll: () => [], documentElement: stubElement(), title: 'Manga Lens' };
  let releaseFirst;
  const firstGate = { promise: new Promise(resolve => { releaseFirst = resolve; }), resolve: () => releaseFirst() };
  let summaries = 0;
  let tick = null;
  const chrome = {
    storage: { local: { async get() { return { settings: { interface: 'vi' } }; } }, onChanged: { addListener() {} } },
    tabs: { async query() { return [{ id: 7 }]; } },
    runtime: { async sendMessage(msg) {
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
      if (msg.type === 'PAGE' && msg.action === 'SUMMARY') {
        summaries += 1;
        if (summaries === 1) {
          await firstGate.promise;
          return { ok: true, data: { enabled: true, count: 1, busy: 0, done: 0, translatorRejections: 0, ownedJobs: 0 } };
        }
        return { ok: true, data: { enabled: true, count: 1, busy: 1, done: 0, translatorRejections: 0, ownedJobs: 0 } };
      }
      return { ok: true, data: {} };
    } }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval(fn) { tick = fn; } });
  vm.runInContext(common, context);
  vm.runInContext(popup, context);
  try {
    for (let i = 0; i < 20 && summaries < 1; i += 1) await new Promise(setImmediate);
    assert.equal(summaries, 1, 'the first page read is in flight');
    // A user action starts the newer read (poll ticks do not supersede a read in flight).
    get('retry').listeners.get('click')();
    for (let i = 0; i < 20 && get('busy').hidden !== false; i += 1) await new Promise(setImmediate);
    assert.equal(get('busy').hidden, false, 'the newer read shows Stop');

    firstGate.resolve();
    for (let i = 0; i < 20; i += 1) await new Promise(setImmediate);
    assert.equal(get('busy').hidden, false, 'the late older read does not hide Stop');
    assert.equal(get('busy-count').textContent, '1');
  } finally {
    firstGate.resolve();
  }
});

// Poll ticks do not drop an in-flight SUMMARY, so when a SUMMARY is slower
// than the tick (a hung iframe), its result still arrives and Stop still shows.
test('a slow SUMMARY is not superseded by poll ticks, so Stop shows; Stop is still sent at once', async () => {
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  const nodes = new Map();
  const get = id => { if (!nodes.has(id)) nodes.set(id, stubElement()); return nodes.get(id); };
  const document = { getElementById: get, createElement: stubElement, querySelectorAll: () => [], documentElement: stubElement(), title: 'Manga Lens' };
  const releases = [];
  const sent = [];
  let inFlight = 0, maxInFlight = 0;
  let tick = null;
  const chrome = {
    storage: { local: { async get() { return { settings: { interface: 'vi' } }; } }, onChanged: { addListener() {} } },
    tabs: { async query() { return [{ id: 7 }]; } },
    runtime: { async sendMessage(msg) {
      sent.push(structuredClone(msg));
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
      if (msg.type === 'PAGE' && msg.action === 'SUMMARY') {
        inFlight += 1;
        maxInFlight = Math.max(maxInFlight, inFlight);
        await new Promise(resolve => releases.push(resolve));
        inFlight -= 1;
        return { ok: true, data: { enabled: true, count: 1, busy: 0, done: 0, translatorRejections: 0, ownedJobs: 1 } };
      }
      if (msg.type === 'PAGE' && msg.action === 'STOP_ALL') return { ok: true, data: { enabled: true, count: 1, busy: 0, done: 0, translatorRejections: 0, ownedJobs: 0 } };
      return { ok: true, data: {} };
    } }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval(fn) { tick = fn; } });
  vm.runInContext(common, context);
  vm.runInContext(popup, context);
  const settle = async () => { for (let i = 0; i < 20; i += 1) await new Promise(setImmediate); };
  try {
    await settle();
    assert.equal(releases.length, 1, 'the first SUMMARY is in flight');
    // The poll ticks several times while the slow SUMMARY is still in flight.
    tick(); await settle();
    tick(); await settle();
    tick(); await settle();
    assert.equal(maxInFlight, 1, 'no new poll SUMMARY while one is in flight');

    // A user action is sent at once even while the SUMMARY is in flight.
    get('stop').listeners.get('click')();
    await settle();
    assert.ok(sent.some(m => m.type === 'PAGE' && m.action === 'STOP_ALL'), 'Stop is sent at once');
  } finally {
    while (releases.length) releases.shift()();
  }
});

test('the result of a slow poll SUMMARY is drawn when it arrives (Stop shows for ownedJobs)', async () => {
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  const nodes = new Map();
  const get = id => { if (!nodes.has(id)) nodes.set(id, stubElement()); return nodes.get(id); };
  const document = { getElementById: get, createElement: stubElement, querySelectorAll: () => [], documentElement: stubElement(), title: 'Manga Lens' };
  const releases = [];
  let tick = null;
  const chrome = {
    storage: { local: { async get() { return { settings: { interface: 'vi' } }; } }, onChanged: { addListener() {} } },
    tabs: { async query() { return [{ id: 7 }]; } },
    runtime: { async sendMessage(msg) {
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
      if (msg.type === 'PAGE' && msg.action === 'SUMMARY') {
        await new Promise(resolve => releases.push(resolve));
        return { ok: true, data: { enabled: true, count: 1, busy: 0, done: 0, translatorRejections: 0, ownedJobs: 1 } };
      }
      return { ok: true, data: {} };
    } }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval(fn) { tick = fn; } });
  vm.runInContext(common, context);
  vm.runInContext(popup, context);
  const settle = async () => { for (let i = 0; i < 20; i += 1) await new Promise(setImmediate); };
  try {
    await settle();
    tick(); await settle();
    tick(); await settle();
    // Release every SUMMARY that was sent, oldest first, as a slow frame would.
    while (releases.length) { releases.shift()(); await settle(); }
    assert.equal(get('busy').hidden, false, 'Stop shows once a slow SUMMARY reports ownedJobs');
    assert.equal(get('busy-count').textContent, '1');
  } finally {
    while (releases.length) releases.shift()();
  }
});

function pageDom() {
  const nodes = new Map();
  const get = id => {
    if (!nodes.has(id)) {
      const el = stubElement();
      el.hidden = false;
      el.disabled = false;
      el.value = '';
      el.focus = () => {};
      el.querySelector = () => stubElement();
      nodes.set(id, el);
    }
    return nodes.get(id);
  };
  const document = {
    hidden: false,
    title: 'Manga Lens',
    documentElement: stubElement(),
    getElementById: get,
    createElement: stubElement,
    querySelectorAll: () => [],
    addEventListener() {}
  };
  return { get, document };
}

test('welcome page stops automatic asking after pairing-conflict and clears code input when request id changes', async () => {
  const [common, welcome] = await Promise.all([source('common.js'), source('welcome.js')]);
  const { get, document } = pageDom();
  let pairReply = { ok: false, code: 'pairing-conflict', error: 'Hai extension cùng xin kết nối.' };
  let tick = null;
  const sent = [];
  const chrome = {
    storage: { local: { async get(key) { return key === 'settings' ? { settings: { interface: 'vi' } } : {}; } }, onChanged: { addListener() {} } },
    runtime: { async sendMessage(msg) {
      sent.push(structuredClone(msg));
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'unpaired' } };
      if (msg.type === 'PAIR_START') return pairReply;
      return { ok: true, data: {} };
    } }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval(fn) { tick = fn; }, window: { close() {} } });
  vm.runInContext(common, context);
  vm.runInContext(welcome, context);
  const settle = async () => { for (let i = 0; i < 20; i += 1) await new Promise(setImmediate); };
  await settle();

  const startsAfterConflict = sent.filter(m => m.type === 'PAIR_START').length;
  assert.ok(startsAfterConflict >= 1);
  tick(); await settle();
  tick(); await settle();
  assert.equal(sent.filter(m => m.type === 'PAIR_START').length, startsAfterConflict, 'automatic 2s polling stops after pairing-conflict');

  // Pressing Thử lại asks again; same request id keeps typed input, new request id clears it.
  pairReply = { ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } };
  get('retry').listeners.get('click')();
  await settle();
  assert.ok(sent.filter(m => m.type === 'PAIR_START').length > startsAfterConflict);
  get('pair-input').value = 'K7QM';
  tick(); await settle();
  assert.equal(get('pair-input').value, 'K7QM', 'same request id keeps typed input');
  pairReply = { ok: true, data: { status: 'pending', expiresIn: 120, request: '2'.repeat(16) } };
  tick(); await settle();
  assert.equal(get('pair-input').value, '', 'changed request id clears code input');
});

test('popup form stays open on pair-old-code and clears code input when request id changes', async () => {
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  const { get, document } = pageDom();
  let reqId = '1'.repeat(16);
  const sent = [];
  const chrome = {
    storage: { local: { async get() { return { settings: { interface: 'vi' } }; } }, onChanged: { addListener() {} } },
    tabs: { async query() { return [{ id: 7 }]; } },
    runtime: { async sendMessage(msg) {
      sent.push(structuredClone(msg));
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'unpaired' } };
      if (msg.type === 'PAIR_START') return { ok: true, data: { status: 'pending', expiresIn: 120, request: reqId } };
      if (msg.type === 'PAIR_CONFIRM') return { ok: false, code: 'pair-old-code', error: 'Mã này thuộc yêu cầu cũ. Gõ mã đang hiện trong app.' };
      return { ok: true, data: {} };
    } }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval() {} });
  vm.runInContext(common, context);
  vm.runInContext(popup, context);
  const settle = async () => { for (let i = 0; i < 20; i += 1) await new Promise(setImmediate); };
  await settle();

  assert.equal(get('pair-form').hidden, false);
  get('pair-input').value = 'K7QM-4XPA-9RT2';
  await get('pair-form').listeners.get('submit')({ preventDefault() {} });
  await settle();
  assert.equal(get('pair-form').hidden, false, 'popup form stays open on pair-old-code');
  assert.equal(get('pair-input').value, '', 'code input is cleared on pair-old-code');

  get('pair-input').value = 'ABCD';
  reqId = '2'.repeat(16);
  get('retry').listeners.get('click')();
  await settle();
  assert.equal(get('pair-input').value, '', 'code input is cleared when request id changes');
});

test('welcome page sends no PAIR_START if document becomes hidden while STATUS is awaited', async () => {
  const [common, welcome] = await Promise.all([source('common.js'), source('welcome.js')]);
  const { document } = pageDom();
  let releaseStatus;
  const statusGate = new Promise(resolve => { releaseStatus = resolve; });
  const sent = [];
  const chrome = {
    storage: { local: { async get(key) { return key === 'settings' ? { settings: { interface: 'vi' } } : {}; } }, onChanged: { addListener() {} } },
    runtime: { async sendMessage(msg) {
      sent.push(structuredClone(msg));
      if (msg.type === 'STATUS') {
        await statusGate;
        return { ok: true, data: { state: 'unpaired' } };
      }
      if (msg.type === 'PAIR_START') return { ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } };
      return { ok: true, data: {} };
    } }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval() {}, window: { close() {} } });
  vm.runInContext(common, context);
  vm.runInContext(welcome, context);
  const settle = async () => { for (let i = 0; i < 20; i += 1) await new Promise(setImmediate); };
  await settle();
  assert.equal(sent.filter(m => m.type === 'STATUS').length, 1, 'STATUS is in flight');

  document.hidden = true;
  releaseStatus();
  await settle();
  assert.equal(sent.filter(m => m.type === 'PAIR_START').length, 0, 'no PAIR_START sent when hidden');
});

test('popup refresh does not call PAIR_START while PAIR_CONFIRM is in flight', async () => {
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  const { get, document } = pageDom();
  let releaseConfirm;
  const confirmGate = new Promise(resolve => { releaseConfirm = resolve; });
  const sent = [];
  const chrome = {
    storage: { local: { async get() { return { settings: { interface: 'vi' } }; } }, onChanged: { addListener() {} } },
    tabs: { async query() { return [{ id: 7 }]; } },
    runtime: { async sendMessage(msg) {
      sent.push(structuredClone(msg));
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'unpaired' } };
      if (msg.type === 'PAIR_START') return { ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } };
      if (msg.type === 'PAIR_CONFIRM') {
        await confirmGate;
        return { ok: true, data: { status: 'paired' } };
      }
      return { ok: true, data: {} };
    } }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval() {} });
  vm.runInContext(common, context);
  vm.runInContext(popup, context);
  const settle = async () => { for (let i = 0; i < 20; i += 1) await new Promise(setImmediate); };
  await settle();

  const startsBefore = sent.filter(m => m.type === 'PAIR_START').length;
  assert.equal(startsBefore, 1);
  get('pair-input').value = 'K7QM-4XPA-9RT2';
  const confirming = get('pair-form').listeners.get('submit')({ preventDefault() {} });
  await settle();
  assert.equal(sent.filter(m => m.type === 'PAIR_CONFIRM').length, 1, 'PAIR_CONFIRM is in flight');

  const statusesBefore = sent.filter(m => m.type === 'STATUS').length;
  get('retry').listeners.get('click')();
  await settle();
  assert.equal(sent.filter(m => m.type === 'STATUS').length, statusesBefore + 1, 'refresh ran');
  assert.equal(sent.filter(m => m.type === 'PAIR_START').length, startsBefore, 'no PAIR_START while PAIR_CONFIRM is in flight');

  releaseConfirm();
  await confirming;
  await settle();
});

test('popup and welcome redraw the pairing-conflict notice in the new language when interface switches vi -> en', async () => {
  const expectedEn = 'Two extensions asked to connect at the same time, so the app refused both. Check your installed extensions; then press Got it in the app and press Try again here.';
  const settle = async () => { for (let i = 0; i < 20; i += 1) await new Promise(setImmediate); };

  // Popup
  {
    const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
    const { get, document } = pageDom();
    let currentSettings = { interface: 'vi' };
    let onStorageChanged = null;
    const chrome = {
      storage: {
        local: { async get() { return { settings: currentSettings }; } },
        onChanged: { addListener(fn) { onStorageChanged = fn; } }
      },
      tabs: { async query() { return [{ id: 7 }]; } },
      runtime: { async sendMessage(msg) {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'unpaired' } };
        if (msg.type === 'PAIR_START') return { ok: false, code: 'pairing-conflict', error: 'Hai extension cùng xin kết nối.' };
        return { ok: true, data: {} };
      } }
    };
    const context = vm.createContext({ document, chrome, Intl, setInterval() {} });
    vm.runInContext(common, context);
    vm.runInContext(popup, context);
    await settle();
    assert.match(get('notice-text').textContent, /^Hai extension cùng xin kết nối/);

    currentSettings = { interface: 'en' };
    onStorageChanged({ settings: {} }, 'local');
    await settle();
    assert.equal(get('notice-text').textContent, expectedEn);
  }

  // Welcome
  {
    const [common, welcome] = await Promise.all([source('common.js'), source('welcome.js')]);
    const { get, document } = pageDom();
    let currentSettings = { interface: 'vi' };
    let onStorageChanged = null;
    const chrome = {
      storage: {
        local: { async get(key) { return key === 'settings' ? { settings: currentSettings } : {}; } },
        onChanged: { addListener(fn) { onStorageChanged = fn; } }
      },
      runtime: { async sendMessage(msg) {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'unpaired' } };
        if (msg.type === 'PAIR_START') return { ok: false, code: 'pairing-conflict', error: 'Hai extension cùng xin kết nối.' };
        return { ok: true, data: {} };
      } }
    };
    const context = vm.createContext({ document, chrome, Intl, setInterval() {}, window: { close() {} } });
    vm.runInContext(common, context);
    vm.runInContext(welcome, context);
    await settle();
    assert.match(get('pair-text').textContent, /^Hai extension cùng xin kết nối/);

    currentSettings = { interface: 'en' };
    onStorageChanged({ settings: {} }, 'local');
    await settle();
    assert.equal(get('pair-text').textContent, expectedEn);
  }
});

test('popup still shows PAIR_CONFIRM pair-code error when a refresh ran while confirm was in flight', async () => {
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  const { get, document } = pageDom();
  let releaseConfirm;
  const confirmGate = new Promise(resolve => { releaseConfirm = resolve; });
  const sent = [];
  const chrome = {
    storage: { local: { async get() { return { settings: { interface: 'vi' } }; } }, onChanged: { addListener() {} } },
    tabs: { async query() { return [{ id: 7 }]; } },
    runtime: { async sendMessage(msg) {
      sent.push(structuredClone(msg));
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'unpaired' } };
      if (msg.type === 'PAIR_START') return { ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } };
      if (msg.type === 'PAIR_CONFIRM') {
        await confirmGate;
        return { ok: false, code: 'pair-code', error: 'X' };
      }
      return { ok: true, data: {} };
    } }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval() {} });
  vm.runInContext(common, context);
  vm.runInContext(popup, context);
  const settle = async () => { for (let i = 0; i < 20; i += 1) await new Promise(setImmediate); };
  try {
    await settle();
    assert.equal(get('pair-form').hidden, false);

    get('pair-input').value = 'K7QM-4XPA-9RT2';
    const confirming = get('pair-form').listeners.get('submit')({ preventDefault() {} });
    await settle();
    assert.equal(sent.filter(m => m.type === 'PAIR_CONFIRM').length, 1, 'PAIR_CONFIRM is in flight');

    const statusesBefore = sent.filter(m => m.type === 'STATUS').length;
    get('retry').listeners.get('click')();
    await settle();
    assert.equal(sent.filter(m => m.type === 'STATUS').length, statusesBefore + 1, 'refresh ran');

    releaseConfirm();
    await confirming;
    await settle();

    assert.equal(get('notice').hidden, false);
    // A known code is drawn from its key (the popup no longer shows the sent text).
    assert.equal(get('notice-text').textContent, context.MangaLensTexts.vi[context.MangaLens.PAIR_TEXT['pair-code']]);
    assert.equal(get('notice-actions').hidden, false, 'retry button is visible');
    assert.equal(get('pair-form').hidden, true, 'pair form is hidden');
    assert.equal(get('pair-input').value, '', 'code input is cleared');
  } finally {
    releaseConfirm();
  }
});

test('welcome runs one more check when interface switches vi -> en while STATUS is in flight', async () => {
  const [common, welcome] = await Promise.all([source('common.js'), source('welcome.js')]);
  const { get, document } = pageDom();
  let currentSettings = { interface: 'vi' };
  let onStorageChanged = null;
  let releaseStatus;
  const statusGate = new Promise(resolve => { releaseStatus = resolve; });
  let statusCalls = 0;
  const sent = [];
  const chrome = {
    storage: {
      local: { async get(key) { return key === 'settings' ? { settings: currentSettings } : {}; } },
      onChanged: { addListener(fn) { onStorageChanged = fn; } }
    },
    runtime: { async sendMessage(msg) {
      sent.push(structuredClone(msg));
      if (msg.type === 'STATUS') {
        statusCalls += 1;
        if (statusCalls === 1) await statusGate;
        return { ok: true, data: { state: 'unpaired' } };
      }
      if (msg.type === 'PAIR_START') return { ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } };
      return { ok: true, data: {} };
    } }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval() {}, window: { close() {} } });
  vm.runInContext(common, context);
  vm.runInContext(welcome, context);
  const settle = async () => { for (let i = 0; i < 20; i += 1) await new Promise(setImmediate); };
  try {
    await settle();
    assert.equal(statusCalls, 1, 'first STATUS is in flight');

    currentSettings = { interface: 'en' };
    onStorageChanged({ settings: {} }, 'local');
    await settle();

    releaseStatus();
    await settle();

    const expectedEn = 'The app now shows “A browser wants to connect” with a 12-character code. Type it here. If the app shows no code, do not type one.';
    assert.equal(statusCalls, 2, 'one more check ran after STATUS settled');
    assert.equal(get('pair-text').textContent, expectedEn);
    assert.doesNotMatch(get('pair-text').textContent, /App vừa hiện thanh|Mỗi hồ sơ trình duyệt|Đang xin ghép đôi/);
  } finally {
    releaseStatus();
  }
});
