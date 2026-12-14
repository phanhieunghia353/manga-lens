import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import vm from 'node:vm';
import { createCipheriv, createDecipheriv, createHash, createHmac, randomBytes } from 'node:crypto';

const rawSource = file => readFile(new URL(`../extension/${file}`, import.meta.url), 'utf8');
const source = async file => file === 'common.js'
  ? (await Promise.all(['text/vi.js', 'text/en.js', 'common.js'].map(rawSource))).join('\n')
  : rawSource(file);

let nextAtCounter = Date.now();
const nextAt = () => ++nextAtCounter;

function gate() {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

async function flush(turns = 15) {
  for (let i = 0; i < turns; i += 1) await new Promise(setImmediate);
}

function storageArea(backing, hooks = {}) {
  return {
    async get(keys) {
      if (hooks.beforeGet) await hooks.beforeGet(keys);
      if (keys === null || keys === undefined) return structuredClone(backing);
      if (typeof keys === 'string') return { [keys]: backing[keys] === undefined ? undefined : structuredClone(backing[keys]) };
      if (Array.isArray(keys)) {
        const out = {};
        for (const key of keys) out[key] = backing[key] === undefined ? undefined : structuredClone(backing[key]);
        return out;
      }
      const out = {};
      for (const [key, fallback] of Object.entries(keys)) {
        out[key] = backing[key] === undefined ? structuredClone(fallback) : structuredClone(backing[key]);
      }
      return out;
    },
    async set(values) {
      if (hooks.beforeSet) await hooks.beforeSet(values);
      for (const [key, value] of Object.entries(values)) backing[key] = structuredClone(value);
    },
    async remove(keys) {
      for (const key of Array.isArray(keys) ? keys : [keys]) delete backing[key];
    }
  };
}

/** The background with a stub browser API, separate local and session storage,
    and optional async hooks on local storage to interleave concurrent turns. */
async function background({ apps = {}, stored = {}, sessionStored = {}, storageHooks = {} } = {}) {
  const listener = { addListener() {} };
  let onMessage;
  const local = storageArea(stored, storageHooks);
  const session = storageArea(sessionStored);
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
    storage: { local, session, onChanged: listener },
    declarativeNetRequest
  };
  const sent = [];
  const fetch = async (url, init = {}) => {
    const { port, pathname } = new URL(url);
    const headers = Object.fromEntries(Object.entries(init.headers || {}).map(([key, value]) => [key.toLowerCase(), value]));
    sent.push({ port: Number(port), path: pathname, method: init.method || 'GET', headers, body: init.body });
    const app = apps[port];
    if (!app) throw new TypeError('Failed to fetch');
    return app.handle(init.method || 'GET', pathname, headers, init.body);
  };
  const context = vm.createContext({ URL, Intl, chrome, AbortSignal, crypto, TextEncoder, TextDecoder, fetch, btoa });
  vm.runInContext(await source('common.js'), context);
  vm.runInContext(await source('background.js'), context);
  const receive = (message, sender) => new Promise(resolve => {
    assert.equal(onMessage(message, sender, resolve), true);
  });
  return { ...context.MangaLensBackground, stored, sessionStored, sent, sessionRules, receive };
}

// ---- Protocol helpers (matching tests/extension.test.mjs) ----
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

/** Fake app that handles GET /v5/health and PUT /v5/preferences with a revision
    counter matching crates/core/src/preferences.rs, plus async hooks to delay or
    override health and PUT replies. */
function fakeApp(port, { session = 'a'.repeat(32), paired = [], preferences = {} } = {}) {
  const app = {
    session,
    paired: [...paired],
    bodies: [],
    putBodies: [],
    inFlightPuts: 0,
    maxInFlightPuts: 0,
    translator: { mode: 'local' },
    preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'auto', revision: 1, ...preferences },
    onHealth: null,
    onPutPreferences: null
  };
  const json = (status, body, extra = {}) => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json', ...extra } });
  const sealed = (client, sessionId, tag, status, answer) => {
    const packet = sealNode(sealKeyOf(client, 'reply', sessionId), `reply\n${tag}\n${status}`, JSON.stringify(answer));
    return new Response(packet, { status, headers: { 'content-type': 'application/octet-stream' } });
  };
  const find = id => app.paired.find(client => hmac(client, 'manga-lens v4 id') === id);
  app.handle = async (method, path, headers, body) => {
    const sessionId = app.session;
    if (headers['x-manga-client'] !== 'extension-v5') return json(403, { code: 'client-version', error: 'version' });
    if (path === '/v5/hello') {
      const client = find(headers['x-manga-id']);
      const reply = { service: 'manga-lens', apiVersion: 5, sessionId, port, paired: Boolean(client) };
      if (client) reply.proof = hmac(hmac(client, 'manga-lens v4 app'), `hello\n${headers['x-manga-nonce']}\n${sessionId}\n${port}`);
      return json(200, reply);
    }
    const client = find(headers['x-manga-id']);
    const tag = client && tagOf(client, method, path, sessionId);
    if (!client || headers['x-manga-auth'] !== tag) return json(403, { code: 'auth', error: 'auth' });
    const plain = body === undefined ? null : openNode(sealKeyOf(client, 'request', sessionId), `${method}\n${path}\n${sessionId}`, body).toString();
    if (plain !== null) app.bodies.push(plain);
    if (path === '/v5/health') {
      const snapshot = structuredClone(app.preferences);
      if (app.onHealth) await app.onHealth(snapshot);
      return sealed(client, sessionId, tag, 200, {
        service: 'manga-lens', apiVersion: 5, version: '0.25.9',
        installationId: 'c'.repeat(32), sessionId, ready: true,
        queue: { pending: 0, limit: 12 }, preferences: snapshot, translator: app.translator
      });
    }
    // As the app (server.rs): GET /v5/preferences returns the current snapshot.
    if (method === 'GET' && path === '/v5/preferences') {
      return sealed(client, sessionId, tag, 200, structuredClone(app.preferences));
    }
    if (method === 'PUT' && path === '/v5/preferences') {
      const change = JSON.parse(plain);
      app.putBodies.push(change);
      app.inFlightPuts += 1;
      app.maxInFlightPuts = Math.max(app.maxInFlightPuts, app.inFlightPuts);
      try {
        const override = app.onPutPreferences ? await app.onPutPreferences(change) : null;
        if (override) return sealed(client, sessionId, tag, override.status ?? 400, override.body);
        let modified = false;
        for (const key of ['source', 'target', 'interface']) {
          if (change[key] !== undefined && app.preferences[key] !== change[key]) {
            app.preferences[key] = change[key];
            modified = true;
          }
        }
        if (modified) app.preferences.revision += 1;
        return sealed(client, sessionId, tag, 200, structuredClone(app.preferences));
      } finally {
        app.inFlightPuts -= 1;
      }
    }
    if (path === '/v5/jobs') {
      return sealed(client, sessionId, tag, 202, { id: '00000000-0000-4000-8000-0000000000aa', status: 'queued' });
    }
    return sealed(client, sessionId, tag, 200, { id: path.split('/').pop(), status: 'done', result: { regions: [] } });
  };
  return app;
}

const SECRET = '1'.repeat(64);
const CLIENT_KEY = sha(SECRET);
const EXT_SENDER = { id: 'id', url: 'chrome-extension://id/popup.html' };
const PAGE_SENDER = { id: 'id', tab: { id: 1 }, frameId: 0, url: 'https://comic.example/' };

function stubElement() {
  const children = [], attributes = new Map(), listeners = new Map();
  return {
    children, attributes, listeners, dataset: {}, textContent: '', value: '', checked: false, hidden: false, disabled: false,
    append(...nodes) { children.push(...nodes); },
    replaceChildren(...nodes) { children.splice(0, children.length, ...nodes); },
    setAttribute(key, value) { attributes.set(key, String(value)); },
    removeAttribute(key) { attributes.delete(key); },
    addEventListener(event, callback) { listeners.set(event, callback); }
  };
}

test('SET_LANGUAGES interleaved while STATUS adopts health keeps the new choice and pending flag until PUT succeeds', async () => {
  // App has theme: 'dark' (differs from stored 'auto') so STATUS's adopt writes settings.
  const app = fakeApp(8767, {
    paired: [CLIENT_KEY],
    preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'dark', revision: 1 }
  });
  const adoptPaused = gate(), adoptGate = gate();
  const health2Seen = gate(), health2Gate = gate();
  const putSeen = gate(), putGate = gate();
  let healthCalls = 0, heldAdopt = false;
  app.onHealth = async () => {
    healthCalls += 1;
    if (healthCalls === 2) {
      health2Seen.resolve();
      await health2Gate.promise;
    }
  };
  app.onPutPreferences = async () => {
    putSeen.resolve();
    await putGate.promise;
  };
  // Hold STATUS's adopt write by content (old targetLanguage + languagesPending false),
  // independent of how many storage reads the implementation performs.
  const storageHooks = {
    async beforeSet(values) {
      const s = values.settings;
      if (s && s.targetLanguage === 'vi' && s.languagesPending === false && !heldAdopt) {
        heldAdopt = true;
        adoptPaused.resolve();
        await adoptGate.promise;
      }
    }
  };
  const b = await background({
    stored: {
      secret: SECRET,
      settings: {
        enabled: true, sourceLanguage: 'ja', targetLanguage: 'vi', fontFamily: 'sans',
        minWidth: 240, minHeight: 240, interface: 'vi', theme: 'auto',
        languagesPending: false, interfacePending: false
      }
    },
    apps: { 8767: app },
    storageHooks
  });

  try {
    const statusPromise = b.receive({ type: 'STATUS' }, EXT_SENDER);
    await adoptPaused.promise;

    // User picks English while STATUS is in the middle of adopting old app preferences.
    const setPromise = b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: nextAt() }, EXT_SENDER);
    await flush();

    // Release STATUS's adopt write, then wait for SET_LANGUAGES to reach its health check.
    adoptGate.resolve();
    const statusReply = await statusPromise;
    await health2Seen.promise;

    assert.equal(statusReply.ok, true);
    assert.equal(statusReply.data.state, 'connected');
    assert.equal(b.stored.settings.targetLanguage, 'en', 'STATUS adopt must not overwrite SET_LANGUAGES');
    assert.equal(b.stored.settings.languagesPending, true, 'pending flag must survive STATUS adopt');
    assert.equal(b.stored.settings.theme, 'dark');

    // Let SET_LANGUAGES proceed to PUT, and hold PUT to verify pending stays set until it finishes.
    health2Gate.resolve();
    await putSeen.promise;
    assert.equal(b.stored.settings.targetLanguage, 'en');
    assert.equal(b.stored.settings.languagesPending, true, 'pending stays set until PUT succeeds');

    putGate.resolve();
    const setReply = await setPromise;
    assert.equal(setReply.ok, true);
    assert.equal(setReply.data.targetLanguage, 'en');
    assert.equal(setReply.data.languagesPending, false);
    assert.equal(b.stored.settings.targetLanguage, 'en');
    assert.equal(b.stored.settings.languagesPending, false);
    assert.equal(app.preferences.target, 'en');
    assert.equal(app.preferences.revision, 2);
  } finally {
    adoptGate.resolve();
    health2Gate.resolve();
    putGate.resolve();
  }
});

test('SET_LANGUAGES queued after STATUS reads settings is not overwritten by STATUS adopt', async () => {
  const app = fakeApp(8767, {
    paired: [CLIENT_KEY],
    preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'dark', revision: 1 }
  });
  const syncReadPaused = gate(), syncReadGate = gate();
  const health2Seen = gate(), health2Gate = gate();
  let healthCalls = 0, statusHealthDone = false, heldSyncRead = false;
  app.onHealth = async () => {
    healthCalls += 1;
    if (healthCalls === 1) statusHealthDone = true;
    if (healthCalls === 2) {
      health2Seen.resolve();
      await health2Gate.promise;
    }
  };
  // Hold syncPreferences's readSettings() after STATUS received health, before adopt queues on settingsTurn.
  const storageHooks = {
    async beforeGet(keys) {
      if (statusHealthDone && keys === 'settings' && !heldSyncRead) {
        heldSyncRead = true;
        syncReadPaused.resolve();
        await syncReadGate.promise;
      }
    }
  };
  const b = await background({
    stored: {
      secret: SECRET,
      settings: {
        enabled: true, sourceLanguage: 'ja', targetLanguage: 'vi', fontFamily: 'sans',
        minWidth: 240, minHeight: 240, interface: 'vi', theme: 'auto',
        languagesPending: false, interfacePending: false
      }
    },
    apps: { 8767: app },
    storageHooks
  });

  try {
    const statusPromise = b.receive({ type: 'STATUS' }, EXT_SENDER);
    await syncReadPaused.promise;

    // SET_LANGUAGES queues updateSettings on settingsTurn behind STATUS's readSettings, ahead of STATUS's adopt.
    const setPromise = b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: nextAt() }, EXT_SENDER);
    await flush();

    syncReadGate.resolve();
    const statusReply = await statusPromise;
    await health2Seen.promise;

    assert.equal(statusReply.ok, true);
    assert.equal(statusReply.data.state, 'connected');
    assert.equal(b.stored.settings.targetLanguage, 'en', 'STATUS adopt must not overwrite newer pending languages');
    assert.equal(b.stored.settings.languagesPending, true, 'languagesPending must survive STATUS adopt');
    assert.equal(b.stored.settings.theme, 'dark');

    health2Gate.resolve();
    const setReply = await setPromise;
    assert.equal(setReply.ok, true);
    assert.equal(setReply.data.targetLanguage, 'en');
    assert.equal(setReply.data.languagesPending, false);
    assert.equal(b.stored.settings.targetLanguage, 'en');
    assert.equal(b.stored.settings.languagesPending, false);
    assert.equal(app.preferences.target, 'en');
    assert.equal(app.preferences.revision, 2);
  } finally {
    syncReadGate.resolve();
    health2Gate.resolve();
  }
});

test('SET_INTERFACE queued after STATUS reads settings is not overwritten by STATUS adopt', async () => {
  const app = fakeApp(8767, {
    paired: [CLIENT_KEY],
    preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'dark', revision: 1 }
  });
  const syncReadPaused = gate(), syncReadGate = gate();
  const health2Seen = gate(), health2Gate = gate();
  let healthCalls = 0, statusHealthDone = false, heldSyncRead = false;
  app.onHealth = async () => {
    healthCalls += 1;
    if (healthCalls === 1) statusHealthDone = true;
    if (healthCalls === 2) {
      health2Seen.resolve();
      await health2Gate.promise;
    }
  };
  // Hold syncPreferences's readSettings() after STATUS received health, before adopt queues on settingsTurn.
  const storageHooks = {
    async beforeGet(keys) {
      if (statusHealthDone && keys === 'settings' && !heldSyncRead) {
        heldSyncRead = true;
        syncReadPaused.resolve();
        await syncReadGate.promise;
      }
    }
  };
  const b = await background({
    stored: {
      secret: SECRET,
      settings: {
        enabled: true, sourceLanguage: 'ja', targetLanguage: 'vi', fontFamily: 'sans',
        minWidth: 240, minHeight: 240, interface: 'vi', theme: 'auto',
        languagesPending: false, interfacePending: false
      }
    },
    apps: { 8767: app },
    storageHooks
  });

  try {
    const statusPromise = b.receive({ type: 'STATUS' }, EXT_SENDER);
    await syncReadPaused.promise;

    // SET_INTERFACE queues updateSettings on settingsTurn behind STATUS's readSettings, ahead of STATUS's adopt.
    const setPromise = b.receive({ type: 'SET_INTERFACE', interface: 'en', at: nextAt() }, EXT_SENDER);
    await flush();

    syncReadGate.resolve();
    const statusReply = await statusPromise;
    await health2Seen.promise;

    assert.equal(statusReply.ok, true);
    assert.equal(statusReply.data.state, 'connected');
    assert.equal(b.stored.settings.interface, 'en', 'STATUS adopt must not overwrite newer pending interface');
    assert.equal(b.stored.settings.interfacePending, true, 'interfacePending must survive STATUS adopt');
    assert.equal(b.stored.settings.theme, 'dark');

    health2Gate.resolve();
    const setReply = await setPromise;
    assert.equal(setReply.ok, true);
    assert.equal(setReply.data.interface, 'en');
    assert.equal(setReply.data.interfacePending, false);
    assert.equal(b.stored.settings.interface, 'en');
    assert.equal(b.stored.settings.interfacePending, false);
    assert.equal(app.preferences.interface, 'en');
    assert.equal(app.preferences.revision, 2);
  } finally {
    syncReadGate.resolve();
    health2Gate.resolve();
  }
});

test('two SYNC calls whose health replies return out of order keep the higher revision', async () => {
  const app = fakeApp(8767, {
    paired: [CLIENT_KEY],
    preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'auto', revision: 1 }
  });
  const health1Seen = gate(), health1Gate = gate();
  let healthCalls = 0;
  app.onHealth = async () => {
    healthCalls += 1;
    if (healthCalls === 1) {
      health1Seen.resolve();
      await health1Gate.promise;
    }
  };
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });

  try {
    // First SYNC captures revision 1 (vi / auto) and waits.
    const olderSync = b.receive({ type: 'SYNC' }, EXT_SENDER);
    await health1Seen.promise;

    // App advances to revision 2 (en / dark); second SYNC completes first.
    app.preferences = { source: 'ja', target: 'en', interface: 'en', theme: 'dark', revision: 2 };
    const newerSync = await b.receive({ type: 'SYNC' }, EXT_SENDER);
    assert.equal(newerSync.ok, true);
    assert.equal(b.stored.settings.targetLanguage, 'en');
    assert.equal(b.stored.settings.interface, 'en');
    assert.equal(b.stored.settings.theme, 'dark');

    // First SYNC's revision 1 health arrives late: must not overwrite revision 2.
    health1Gate.resolve();
    const olderReply = await olderSync;
    assert.equal(olderReply.ok, true);
    assert.equal(b.stored.settings.targetLanguage, 'en');
    assert.equal(b.stored.settings.interface, 'en');
    assert.equal(b.stored.settings.theme, 'dark');
  } finally {
    health1Gate.resolve();
  }
});

test('an older health arriving after a newer PUT reply does not overwrite settings, while a new app session is adopted', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const staleHealthSeen = gate(), staleHealthGate = gate();
  let healthCalls = 0;
  app.onHealth = async () => {
    healthCalls += 1;
    if (healthCalls === 1) {
      staleHealthSeen.resolve();
      await staleHealthGate.promise;
    }
  };
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });

  const staleStatus = b.receive({ type: 'STATUS' }, EXT_SENDER);
  await staleHealthSeen.promise;

  // SET_LANGUAGES completes first and advances the app to revision 2 (target: en).
  const updated = await b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: nextAt() }, EXT_SENDER);
  assert.equal(updated.ok, true);
  assert.equal(b.stored.settings.targetLanguage, 'en');
  assert.equal(b.stored.settings.languagesPending, false);
  assert.equal(app.preferences.revision, 2);

  // The earlier health snapshot (revision 1, target: vi) now arrives late.
  staleHealthGate.resolve();
  await staleStatus;
  assert.equal(b.stored.settings.targetLanguage, 'en', 'lower revision health does not overwrite newer PUT');
  assert.equal(b.stored.settings.languagesPending, false);

  // After an app restart (new sessionId, revision reset to 1) a newer seq is adopted.
  app.session = 'b'.repeat(32);
  app.preferences = { source: 'ja', target: 'ko', interface: 'en', theme: 'dark', revision: 1 };
  const afterRestart = await b.receive({ type: 'STATUS' }, EXT_SENDER);
  assert.equal(afterRestart.ok, true);
  assert.equal(b.stored.settings.targetLanguage, 'ko');
  assert.equal(b.stored.settings.interface, 'en');
  assert.equal(b.stored.settings.theme, 'dark');
});

test('late health from a previous app session with lower seq does not overwrite the restarted session', async () => {
  const app = fakeApp(8767, {
    paired: [CLIENT_KEY],
    preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'light', revision: 5 }
  });
  const oldHealthSeen = gate(), oldHealthGate = gate();
  let healthCalls = 0;
  app.onHealth = async () => {
    healthCalls += 1;
    if (healthCalls === 1) {
      oldHealthSeen.resolve();
      await oldHealthGate.promise;
    }
  };
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });

  try {
    const staleStatus = b.receive({ type: 'STATUS' }, EXT_SENDER);
    await oldHealthSeen.promise;

    // App restarts with a new sessionId and lower revision; a newer STATUS adopts it first.
    app.session = 'b'.repeat(32);
    app.preferences = { source: 'ja', target: 'ko', interface: 'en', theme: 'dark', revision: 1 };
    const afterRestart = await b.receive({ type: 'STATUS' }, EXT_SENDER);
    assert.equal(afterRestart.ok, true);
    assert.equal(afterRestart.data.state, 'connected');
    assert.equal(b.stored.settings.targetLanguage, 'ko');
    assert.equal(b.stored.settings.interface, 'en');
    assert.equal(b.stored.settings.theme, 'dark');

    // The earlier session's health (higher revision 5, but lower seq) arrives late: must not overwrite.
    oldHealthGate.resolve();
    const staleReply = await staleStatus;
    assert.equal(staleReply.ok, true);
    assert.equal(b.stored.settings.targetLanguage, 'ko', 'late health from earlier session must not overwrite newer session');
    assert.equal(b.stored.settings.interface, 'en');
    assert.equal(b.stored.settings.theme, 'dark');
  } finally {
    oldHealthGate.resolve();
  }
});

test('in-flight PUT reply does not overwrite a newer pending language choice or clear its pending flag', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const put1Seen = gate(), put1Gate = gate();
  const health2Seen = gate(), health2Gate = gate();
  let healthCalls = 0, putCalls = 0;
  app.onHealth = async () => {
    healthCalls += 1;
    if (healthCalls === 2) {
      health2Seen.resolve();
      await health2Gate.promise;
    }
  };
  app.onPutPreferences = async () => {
    putCalls += 1;
    if (putCalls === 1) {
      put1Seen.resolve();
      await put1Gate.promise;
    }
  };
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });

  try {
    const first = b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: nextAt() }, EXT_SENDER);
    await put1Seen.promise;

    // While PUT #1 ('en') is in flight, the user changes again to 'fr'.
    const second = b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'fr', at: nextAt() }, EXT_SENDER);
    await health2Seen.promise;
    assert.equal(b.stored.settings.targetLanguage, 'fr');
    assert.equal(b.stored.settings.languagesPending, true);

    // Release PUT #1 while second is paused at health so we check the exact state left by PUT #1's adopt.
    put1Gate.resolve();
    const firstReply = await first;
    assert.equal(firstReply.ok, true);
    assert.equal(b.stored.settings.targetLanguage, 'fr', 'PUT reply for older choice must not overwrite newer choice');
    assert.equal(b.stored.settings.languagesPending, true, 'PUT reply for older choice must not clear pending');
    assert.equal(firstReply.data.targetLanguage, 'fr');
    assert.equal(firstReply.data.languagesPending, true);
    assert.equal(app.preferences.target, 'en');
    assert.equal(app.preferences.revision, 2);

    // Next turn sends the newer choice ('fr').
    health2Gate.resolve();
    const secondReply = await second;
    assert.equal(secondReply.ok, true);
    assert.equal(app.putBodies.length, 2);
    assert.deepEqual(app.putBodies[1], { source: 'ja', target: 'fr' });
    assert.equal(app.preferences.target, 'fr');
    assert.equal(app.preferences.revision, 3);
    assert.equal(b.stored.settings.targetLanguage, 'fr');
    assert.equal(b.stored.settings.languagesPending, false);
  } finally {
    put1Gate.resolve();
    health2Gate.resolve();
  }
});

test('two rapid SET_LANGUAGES never fly PUT concurrently and the app ends with the latest choice', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const health2Seen = gate();
  const put1Seen = gate(), put1Gate = gate();
  const put2Seen = gate(), put2Gate = gate();
  let healthCount = 0, putCount = 0;
  app.onHealth = async () => {
    healthCount += 1;
    if (healthCount === 2) health2Seen.resolve();
  };
  app.onPutPreferences = async () => {
    putCount += 1;
    if (putCount === 1) { put1Seen.resolve(); await put1Gate.promise; }
    if (putCount === 2) { put2Seen.resolve(); await put2Gate.promise; }
  };
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });

  try {
    const first = b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: nextAt() }, EXT_SENDER);
    await put1Seen.promise;

    // Second choice arrives while the first PUT is still in flight.
    const second = b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'fr', at: nextAt() }, EXT_SENDER);
    // Wait until second finishes GET /v5/health, then give WebCrypto room to reach PUT if prefsTurn is absent.
    await health2Seen.promise;
    let timer;
    try {
      await Promise.race([put2Seen.promise, new Promise(resolve => { timer = setTimeout(resolve, 150); })]);
    } finally {
      clearTimeout(timer);
    }

    assert.equal(app.maxInFlightPuts, 1, 'two PUTs must never fly concurrently');
    assert.equal(app.putBodies.length, 1, 'second PUT waits until the first finishes');
    assert.equal(b.stored.settings.targetLanguage, 'fr');
    assert.equal(b.stored.settings.languagesPending, true);

    put1Gate.resolve();
    await Promise.race([put2Seen.promise, second]);

    // First PUT's reply ('en') must not overwrite the newer pending choice ('fr').
    assert.equal(b.stored.settings.targetLanguage, 'fr');
    assert.equal(b.stored.settings.languagesPending, true);
    assert.equal(app.putBodies.length, 2);
    assert.equal(app.putBodies[1].target, 'fr');
    assert.equal(app.maxInFlightPuts, 1);

    put2Gate.resolve();
    const [firstReply, secondReply] = await Promise.all([first, second]);
    assert.equal(firstReply.ok, true);
    assert.equal(secondReply.ok, true);
    assert.equal(app.maxInFlightPuts, 1);
    assert.equal(app.preferences.target, 'fr');
    assert.equal(app.preferences.revision, 3);
    assert.equal(b.stored.settings.targetLanguage, 'fr');
    assert.equal(b.stored.settings.languagesPending, false);
  } finally {
    put1Gate.resolve();
    put2Gate.resolve();
  }
});

test('PUT 500, 408 or network error keeps pending; PUT 400 language/preferences/input clears pending and adopts app values', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });

  // Sync once so the watermark is already at revision 1 before any refusal.
  assert.equal((await b.receive({ type: 'STATUS' }, EXT_SENDER)).data.state, 'connected');

  // HTTP 500 with code 'preferences' (as server.rs returns on PreferencesError::Write disk errors and join failures) is NOT a refusal.
  app.onPutPreferences = async () => ({ status: 500, body: { code: 'preferences', error: 'Không lưu được tùy chọn.' } });
  const after500 = await b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: nextAt() }, EXT_SENDER);
  assert.equal(after500.ok, true);
  assert.equal(b.stored.settings.targetLanguage, 'en');
  assert.equal(b.stored.settings.languagesPending, true, 'HTTP 500 keeps pending');

  // HTTP 408 timeout keeps pending.
  app.onPutPreferences = async () => ({ status: 408, body: { code: 'timeout', error: 'timeout' } });
  await b.receive({ type: 'STATUS' }, EXT_SENDER);
  assert.equal(b.stored.settings.targetLanguage, 'en');
  assert.equal(b.stored.settings.languagesPending, true, 'HTTP 408 keeps pending');

  // HTTP 400 with an unrelated code ('sealed') keeps pending.
  app.onPutPreferences = async () => ({ status: 400, body: { code: 'sealed', error: 'sealed' } });
  await b.receive({ type: 'STATUS' }, EXT_SENDER);
  assert.equal(b.stored.settings.targetLanguage, 'en');
  assert.equal(b.stored.settings.languagesPending, true, 'HTTP 400 sealed keeps pending');

  // Network error on PUT keeps pending and still propagates no-app to STATUS.
  app.onPutPreferences = async () => { throw new TypeError('Failed to fetch'); };
  const afterNet = await b.receive({ type: 'STATUS' }, EXT_SENDER);
  assert.equal(afterNet.ok, true);
  assert.equal(afterNet.data.state, 'no-app');
  assert.equal(b.stored.settings.targetLanguage, 'en');
  assert.equal(b.stored.settings.languagesPending, true, 'network error keeps pending');

  // HTTP 400 with language, preferences or input counts as a refusal: clears pending and takes app's copy.
  for (const code of ['language', 'preferences', 'input']) {
    app.onPutPreferences = async () => ({ status: 500, body: { code: 'http', error: 'busy' } });
    await b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: nextAt() }, EXT_SENDER);
    assert.equal(b.stored.settings.languagesPending, true);

    app.onPutPreferences = async () => ({ status: 400, body: { code, error: 'refused' } });
    await b.receive({ type: 'STATUS' }, EXT_SENDER);
    assert.equal(b.stored.settings.languagesPending, false, `400 ${code} clears pending`);
    assert.equal(b.stored.settings.targetLanguage, 'vi', `400 ${code} adopts app choice`);
  }

  // A no-op PUT (back to the value the app already has, unchanged revision) still clears pending.
  app.onPutPreferences = async () => ({ status: 500, body: { code: 'http', error: 'busy' } });
  await b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: nextAt() }, EXT_SENDER);
  app.onPutPreferences = null;
  await b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'vi', at: nextAt() }, EXT_SENDER);
  assert.equal(b.stored.settings.targetLanguage, 'vi');
  assert.equal(b.stored.settings.languagesPending, false);
});

test('SET_SETTINGS from extension page merges cleanly with concurrent adopt, clamps sizes, and rejects content scripts or bad input', async () => {
  const app = fakeApp(8767, {
    paired: [CLIENT_KEY],
    preferences: { source: 'ja', target: 'en', interface: 'en', theme: 'dark', revision: 2 }
  });
  const adoptWriting = gate(), adoptWriteGate = gate();
  let healthDone = false, heldAdoptWrite = false;
  app.onHealth = async () => { healthDone = true; };
  // Hold adopt's storage write right in flight, then fire SET_SETTINGS while it waits.
  const storageHooks = {
    async beforeSet(values) {
      if (healthDone && 'settings' in values && !heldAdoptWrite) {
        heldAdoptWrite = true;
        adoptWriting.resolve();
        await adoptWriteGate.promise;
      }
    }
  };
  const b = await background({
    stored: {
      secret: SECRET,
      settings: {
        enabled: true, sourceLanguage: 'ja', targetLanguage: 'vi', fontFamily: 'sans',
        minWidth: 240, minHeight: 240, interface: 'vi', theme: 'auto',
        languagesPending: false, interfacePending: false
      }
    },
    apps: { 8767: app },
    storageHooks
  });

  const statusPromise = b.receive({ type: 'STATUS' }, EXT_SENDER);
  await adoptWriting.promise;

  // Fire SET_SETTINGS calls while adopt is in the middle of writing settings.
  const enabledPromise = b.receive({ type: 'SET_SETTINGS', change: { enabled: false } }, EXT_SENDER);
  const fontPromise = b.receive({ type: 'SET_SETTINGS', change: { fontFamily: 'serif' } }, EXT_SENDER);
  const sizePromise = b.receive({ type: 'SET_SETTINGS', change: { minWidth: 10, minHeight: 99999 } }, EXT_SENDER);
  await flush();

  adoptWriteGate.resolve();
  const [statusReply, enabledReply, fontReply, sizeReply] = await Promise.all([statusPromise, enabledPromise, fontPromise, sizePromise]);
  for (const reply of [statusReply, enabledReply, fontReply, sizeReply]) assert.equal(reply.ok, true);

  // Every concurrent change survived.
  assert.equal(b.stored.settings.enabled, false);
  assert.equal(b.stored.settings.fontFamily, 'serif');
  assert.equal(b.stored.settings.minWidth, 64, 'clamped to MIN_SIDE');
  assert.equal(b.stored.settings.minHeight, 2000, 'clamped to MAX_SIDE');
  assert.equal(b.stored.settings.targetLanguage, 'en');
  assert.equal(b.stored.settings.interface, 'en');
  assert.equal(b.stored.settings.theme, 'dark');

  const snapshot = structuredClone(b.stored.settings);

  // Content scripts and foreign senders cannot call SET_SETTINGS.
  const fromPage = await b.receive({ type: 'SET_SETTINGS', change: { enabled: true } }, PAGE_SENDER);
  assert.equal(fromPage.ok, false);
  assert.equal(fromPage.code, 'type');

  const fromForeign = await b.receive({ type: 'SET_SETTINGS', change: { enabled: true } }, { id: 'other', url: EXT_SENDER.url });
  assert.equal(fromForeign.ok, false);
  assert.equal(fromForeign.code, 'sender');

  // Unknown keys or wrong types are refused with code 'action'.
  for (const bad of [
    undefined, null, [], 'enabled', 1,
    { enabled: 'false' }, { enabled: 1 },
    { minWidth: 100.5 }, { minWidth: '240' }, { minWidth: NaN }, { minHeight: Infinity },
    { fontFamily: 'wingdings' }, { fontFamily: 'toString' }, { fontFamily: 123 },
    { targetLanguage: 'vi' }, { sourceLanguage: 'ja' }, { interface: 'vi' }, { theme: 'light' },
    { languagesPending: true }, { interfacePending: true }, { secret: '0'.repeat(64) }, { unknown: 1 },
    JSON.parse('{"__proto__":1}')
  ]) {
    const reply = await b.receive({ type: 'SET_SETTINGS', change: bad }, EXT_SENDER);
    assert.equal(reply.ok, false, JSON.stringify(bad));
    assert.equal(reply.code, 'action', JSON.stringify(bad));
  }
  assert.deepEqual(b.stored.settings, snapshot, 'refused SET_SETTINGS leaves stored settings untouched');

  // Separate storage.session keeps job ownership out of storage.local.
  // A job needs the frame registered first (createJob refuses an unregistered frame).
  assert.equal((await b.receive({ type: 'FRAME', page: 'a'.repeat(32), since: 1000 }, PAGE_SENDER)).ok, true);
  const job = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUJD', translator: { mode: 'local' }, page: 'a'.repeat(32), stopGen: 0 }, PAGE_SENDER);
  assert.equal(job.ok, true);
  assert.ok(Object.keys(b.sessionStored).some(key => key.startsWith('job:')));
  assert.ok(!Object.keys(b.stored).some(key => key.startsWith('job:')));
});

test('popup.js and options.js send SET_SETTINGS instead of writing storage.local directly', async () => {
  const [common, popup, options] = await Promise.all([source('common.js'), source('popup.js'), source('options.js')]);

  // popup.js: toggling #enabled sends SET_SETTINGS and renders the returned settings.
  {
    const nodes = new Map();
    const get = id => { if (!nodes.has(id)) nodes.set(id, stubElement()); return nodes.get(id); };
    const document = { getElementById: get, createElement: stubElement, querySelectorAll: () => [], documentElement: stubElement(), title: 'Manga Lens' };
    const sent = [];
    const chrome = {
      storage: {
        local: {
          async get() { return { settings: { enabled: true, interface: 'vi', sourceLanguage: 'ja', targetLanguage: 'vi', theme: 'auto' } }; },
          async set() { assert.fail('popup.js must not write storage.local directly'); }
        },
        onChanged: { addListener() {} }
      },
      runtime: {
        async sendMessage(msg) {
          sent.push(structuredClone(msg));
          if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
          if (msg.type === 'SET_SETTINGS') return { ok: true, data: { enabled: msg.change.enabled, interface: 'vi', sourceLanguage: 'ja', targetLanguage: 'vi', theme: 'auto', languagesPending: false } };
          return { ok: true, data: { enabled: false, count: 1, busy: 0, done: 0, translatorRejections: 0 } };
        }
      }
    };
    const context = vm.createContext({ document, chrome, Intl, setInterval() {} });
    vm.runInContext(common, context);
    vm.runInContext(popup, context);
    await flush();

    get('enabled').checked = false;
    await get('enabled').listeners.get('change')();
    assert.ok(sent.some(m => m.type === 'SET_SETTINGS' && m.change?.enabled === false));
    assert.equal(get('enabled').checked, false);
  }

  // options.js: minWidth, minHeight and fontFamily send SET_SETTINGS and use returned settings.
  {
    const nodes = new Map();
    const get = id => {
      if (!nodes.has(id)) {
        const node = stubElement();
        if (id === 'preview') {
          node.width = 300;
          node.height = 120;
          node.getContext = () => ({ clearRect() {}, drawImage() {} });
        }
        nodes.set(id, node);
      }
      return nodes.get(id);
    };
    const document = { getElementById: get, createElement: stubElement, querySelectorAll: () => [], documentElement: stubElement(), title: 'Tùy chọn Manga Lens', hidden: false, addEventListener() {} };
    const sent = [];
    const previewed = [];
    let current = { enabled: true, sourceLanguage: 'ja', targetLanguage: 'vi', fontFamily: 'sans', minWidth: 240, minHeight: 240, interface: 'vi', theme: 'auto', languagesPending: false, interfacePending: false };
    const chrome = {
      storage: {
        local: {
          async get() { return { settings: structuredClone(current) }; },
          async set() { assert.fail('options.js must not write storage.local directly'); }
        },
        onChanged: { addListener() {} }
      },
      runtime: {
        async sendMessage(msg) {
          sent.push(structuredClone(msg));
          if (msg.type === 'SET_SETTINGS') {
            current = { ...current, ...msg.change };
            return { ok: true, data: structuredClone(current) };
          }
          return { ok: true, data: structuredClone(current) };
        }
      }
    };
    class OffscreenCanvas {
      constructor(width, height) { this.width = width; this.height = height; }
      getContext() { return { beginPath() {}, ellipse() {}, fill() {}, stroke() {} }; }
    }
    const context = vm.createContext({
      document, chrome, Intl, OffscreenCanvas,
      createImageBitmap: async () => ({ close() {} })
    });
    vm.runInContext(common, context);
    context.MangaLens.renderer = {
      render(bitmap, regions, opts) { previewed.push(opts.fontFamily); return { canvas: {} }; }
    };
    vm.runInContext(options, context);
    await flush();

    get('minWidth').value = '320';
    await get('minWidth').listeners.get('input')();
    get('minHeight').value = '180';
    await get('minHeight').listeners.get('input')();
    get('fontFamily').value = 'comic';
    await get('fontFamily').listeners.get('change')();

    assert.deepEqual(
      sent.filter(m => m.type === 'SET_SETTINGS').map(m => m.change),
      [{ minWidth: 320 }, { minHeight: 180 }, { fontFamily: 'comic' }]
    );
    assert.equal(previewed.at(-1), 'comic');
  }
});

test('options.js sizeInput reports SET_SETTINGS errors, reverts unchanged input, and ignores stale failures', async () => {
  const [common, options] = await Promise.all([source('common.js'), source('options.js')]);
  const stubElement = () => {
    const listeners = new Map();
    const attributes = new Map();
    return {
      listeners,
      value: '',
      checked: false,
      disabled: false,
      textContent: '',
      className: '',
      dataset: {},
      lang: 'vi',
      replaceChildren() {},
      addEventListener(type, fn) { listeners.set(type, fn); },
      setAttribute(name, value) { attributes.set(name, String(value)); },
      getAttribute(name) { return attributes.get(name) ?? null; }
    };
  };

  async function setupOptions(sendHandler) {
    const nodes = new Map();
    const get = id => {
      if (!nodes.has(id)) {
        const node = stubElement();
        if (id === 'preview') {
          node.width = 300;
          node.height = 120;
          node.getContext = () => ({ clearRect() {}, drawImage() {} });
        }
        nodes.set(id, node);
      }
      return nodes.get(id);
    };
    const document = { getElementById: get, createElement: stubElement, querySelectorAll: () => [], documentElement: stubElement(), title: 'Tùy chọn Manga Lens', hidden: false, addEventListener() {} };
    let current = { enabled: true, sourceLanguage: 'ja', targetLanguage: 'vi', fontFamily: 'sans', minWidth: 240, minHeight: 240, interface: 'vi', theme: 'auto', languagesPending: false, interfacePending: false };
    const chrome = {
      storage: {
        local: {
          async get() { return { settings: structuredClone(current) }; },
          async set() { assert.fail('options.js must not write storage.local directly'); }
        },
        onChanged: { addListener() {} }
      },
      runtime: {
        async sendMessage(msg) {
          if (msg.type === 'SET_SETTINGS') return sendHandler(msg, () => current, next => { current = { ...current, ...next }; return structuredClone(current); });
          return { ok: true, data: structuredClone(current) };
        }
      }
    };
    class OffscreenCanvas {
      constructor(width, height) { this.width = width; this.height = height; }
      getContext() { return { beginPath() {}, ellipse() {}, fill() {}, stroke() {} }; }
    }
    const context = vm.createContext({
      document, chrome, Intl, OffscreenCanvas,
      createImageBitmap: async () => ({ close() {} })
    });
    vm.runInContext(common, context);
    context.MangaLens.renderer = { render() { return { canvas: {} }; } };
    vm.runInContext(options, context);
    await flush();
    return { get, current: () => current };
  }

  // 1. SET_SETTINGS throws -> sizes-help shows is-alarm + error message, input reverts to saved value.
  {
    const { get } = await setupOptions(async () => ({ ok: false, error: 'offline', code: 'disconnected' }));
    get('minWidth').value = '320';
    await get('minWidth').listeners.get('input')();
    assert.ok(get('sizes-help').className.split(/\s+/).includes('is-alarm'));
    assert.equal(get('sizes-help').textContent, 'Chưa lưu được. Thử lại hoặc tải lại trang.');
    assert.equal(get('minWidth').value, '240');
  }

  // 2. User types another number while waiting for failing send -> input keeps newly typed number.
  {
    const firstGate = gate();
    const { get } = await setupOptions(async (msg) => {
      if (msg.change.minWidth === 320) {
        await firstGate.promise;
        return { ok: false, error: 'offline', code: 'disconnected' };
      }
      return { ok: false, error: 'offline', code: 'disconnected' };
    });
    get('minWidth').value = '320';
    const firstPending = get('minWidth').listeners.get('input')();
    await flush();
    get('minWidth').value = '350';
    firstGate.resolve();
    await firstPending;
    assert.equal(get('minWidth').value, '350');
  }

  // 3. Old send fails late after new send succeeded -> does not show error or overwrite input.
  {
    const oldGate = gate();
    const { get } = await setupOptions(async (msg, _get, update) => {
      if (msg.change.minWidth === 320) {
        await oldGate.promise;
        return { ok: false, error: 'offline', code: 'disconnected' };
      }
      return { ok: true, data: update(msg.change) };
    });
    get('minWidth').value = '320';
    const oldPending = get('minWidth').listeners.get('input')();
    await flush();

    get('minWidth').value = '400';
    await get('minWidth').listeners.get('input')();
    assert.equal(get('minWidth').value, '400');
    assert.equal(get('sizes-help').className.split(/\s+/).includes('is-alarm'), false);

    oldGate.resolve();
    await oldPending;
    assert.equal(get('minWidth').value, '400');
    assert.equal(get('sizes-help').className.split(/\s+/).includes('is-alarm'), false);
    assert.notEqual(get('sizes-help').textContent, 'Chưa lưu được. Thử lại hoặc tải lại trang.');
  }

  // 4. Valid minWidth fails late after invalid minHeight input -> sizes-help keeps minHeight's validation alarm, while minWidth reverts.
  {
    const widthGate = gate();
    const { get } = await setupOptions(async (msg) => {
      if (msg.change.minWidth === 320) {
        await widthGate.promise;
        return { ok: false, error: 'offline', code: 'disconnected' };
      }
      return { ok: false, error: 'offline', code: 'disconnected' };
    });
    get('minWidth').value = '320';
    const widthPending = get('minWidth').listeners.get('input')();
    await flush();

    get('minHeight').value = '10';
    await get('minHeight').listeners.get('input')();
    assert.ok(get('sizes-help').className.split(/\s+/).includes('is-alarm'));
    assert.equal(get('sizes-help').textContent, 'Nhập số nguyên từ 64 đến 2000.');

    widthGate.resolve();
    await widthPending;
    assert.ok(get('sizes-help').className.split(/\s+/).includes('is-alarm'));
    assert.equal(get('sizes-help').textContent, 'Nhập số nguyên từ 64 đến 2000.');
    assert.equal(get('minWidth').value, '240');
  }
});

test('options.js fontFamily rapid change keeps latest selection and skips stale preview draws', async () => {
  const [common, options] = await Promise.all([source('common.js'), source('options.js')]);
  const stubElement = () => {
    const listeners = new Map();
    const attributes = new Map();
    return {
      listeners,
      value: '',
      checked: false,
      disabled: false,
      textContent: '',
      className: '',
      dataset: {},
      lang: 'vi',
      replaceChildren() {},
      addEventListener(type, fn) { listeners.set(type, fn); },
      setAttribute(name, value) { attributes.set(name, String(value)); },
      getAttribute(name) { return attributes.get(name) ?? null; }
    };
  };

  async function setupFontOptions({ sendHandler, createBitmapHandler }) {
    const nodes = new Map();
    const drawnFonts = [];
    const drawnTexts = [];
    const renderedFonts = [];
    const onChangedListeners = [];
    const get = id => {
      if (!nodes.has(id)) {
        const node = stubElement();
        if (id === 'preview') {
          node.width = 300;
          node.height = 120;
          node.getContext = () => ({
            clearRect() {},
            drawImage(drawn) {
              drawnFonts.push(drawn.fontFamily);
              drawnTexts.push(drawn.text);
            }
          });
        }
        nodes.set(id, node);
      }
      return nodes.get(id);
    };
    const document = { getElementById: get, createElement: stubElement, querySelectorAll: () => [], documentElement: stubElement(), title: 'Tùy chọn Manga Lens', hidden: false, addEventListener() {} };
    document.documentElement.dataset.title = 'mangaLensOptions';
    let current = { enabled: true, sourceLanguage: 'ja', targetLanguage: 'vi', fontFamily: 'sans', minWidth: 240, minHeight: 240, interface: 'vi', theme: 'auto', languagesPending: false, interfacePending: false };
    const chrome = {
      storage: {
        local: {
          async get() { return { settings: structuredClone(current) }; },
          async set() { assert.fail('options.js must not write storage.local directly'); }
        },
        onChanged: { addListener(fn) { onChangedListeners.push(fn); } }
      },
      runtime: {
        async sendMessage(msg) {
          if (msg.type === 'SET_SETTINGS') return sendHandler(msg, () => current, next => { current = { ...current, ...next }; return structuredClone(current); });
          return { ok: true, data: structuredClone(current) };
        }
      }
    };
    function emitSettingsChange(patch) {
      const oldValue = structuredClone(current);
      current = { ...current, ...patch };
      const newValue = structuredClone(current);
      for (const listener of onChangedListeners) listener({ settings: { oldValue, newValue } }, 'local');
    }
    class OffscreenCanvas {
      constructor(width, height) { this.width = width; this.height = height; }
      getContext() { return { beginPath() {}, ellipse() {}, fill() {}, stroke() {} }; }
    }
    const context = vm.createContext({
      document, chrome, Intl, OffscreenCanvas,
      createImageBitmap: createBitmapHandler || (async () => ({ close() {} }))
    });
    vm.runInContext(common, context);
    context.MangaLens.renderer = {
      render(_bitmap, regions, opts) {
        renderedFonts.push(opts.fontFamily);
        return { canvas: { fontFamily: opts.fontFamily, text: regions[0]?.translated } };
      }
    };
    vm.runInContext(options, context);
    await flush();
    return { get, document, drawnFonts, drawnTexts, renderedFonts, emitSettingsChange };
  }

  // 1. Font A's SET_SETTINGS is held, font B returns immediately, then A resolves late -> keeps B and draws B last.
  {
    const gateA = gate();
    const { get, drawnFonts, renderedFonts } = await setupFontOptions({
      sendHandler: async (msg, _get, update) => {
        if (msg.change.fontFamily === 'serif') {
          await gateA.promise;
          return { ok: true, data: update(msg.change) };
        }
        return { ok: true, data: update(msg.change) };
      }
    });

    get('fontFamily').value = 'serif';
    const pendingA = get('fontFamily').listeners.get('change')();
    await flush();

    get('fontFamily').value = 'comic';
    await get('fontFamily').listeners.get('change')();
    assert.equal(get('fontFamily').value, 'comic');
    assert.equal(drawnFonts.at(-1), 'comic');

    const drawsBeforeRelease = drawnFonts.length;
    const rendersBeforeRelease = renderedFonts.length;
    gateA.resolve();
    await pendingA;
    await flush();

    assert.equal(get('fontFamily').value, 'comic');
    assert.equal(drawnFonts.length, drawsBeforeRelease, 'stale A response must not draw to canvas');
    assert.equal(renderedFonts.length, rendersBeforeRelease, 'stale A response must not call renderer');
    assert.equal(drawnFonts.at(-1), 'comic');
  }

  // 2. Font A's preview() awaits createImageBitmap while font B completes -> stale A preview closes bitmap and skips draw.
  {
    const bitmapGateA = gate();
    const bitmaps = [];
    let bitmapCalls = 0;
    const { get, drawnFonts, renderedFonts } = await setupFontOptions({
      sendHandler: async (msg, _get, update) => ({ ok: true, data: update(msg.change) }),
      createBitmapHandler: async () => {
        bitmapCalls += 1;
        const bmp = { closed: false, close() { this.closed = true; } };
        bitmaps.push(bmp);
        if (bitmapCalls === 2) await bitmapGateA.promise;
        return bmp;
      }
    });

    get('fontFamily').value = 'serif';
    const pendingA = get('fontFamily').listeners.get('change')();
    await flush();

    get('fontFamily').value = 'comic';
    await get('fontFamily').listeners.get('change')();
    assert.equal(get('fontFamily').value, 'comic');
    assert.equal(drawnFonts.at(-1), 'comic');

    const drawsBeforeRelease = drawnFonts.length;
    const rendersBeforeRelease = renderedFonts.length;
    bitmapGateA.resolve();
    await pendingA;
    await flush();

    assert.equal(get('fontFamily').value, 'comic');
    assert.equal(drawnFonts.length, drawsBeforeRelease, 'stale A preview must not draw after createImageBitmap');
    assert.equal(renderedFonts.length, rendersBeforeRelease, 'stale A preview must not render after createImageBitmap');
    assert.equal(bitmaps[1].closed, true, 'stale A bitmap must be closed');
  }

  // 3. Stale SET_SETTINGS snapshot (interface 'vi') arriving after storage.onChanged switched to 'en' keeps 'en' page & preview and keeps selected font.
  {
    const gateFont = gate();
    const { get, document, drawnFonts, drawnTexts, emitSettingsChange } = await setupFontOptions({
      sendHandler: async (msg, _get, update) => {
        if (msg.change.fontFamily === 'comic') {
          const snapshot = update(msg.change);
          await gateFont.promise;
          return { ok: true, data: snapshot };
        }
        return { ok: true, data: update(msg.change) };
      }
    });

    assert.equal(document.documentElement.lang, 'vi');
    assert.equal(document.title, 'Tùy chọn Manga Lens');

    get('fontFamily').value = 'comic';
    const pendingFont = get('fontFamily').listeners.get('change')();
    await flush();

    emitSettingsChange({ interface: 'en', theme: 'dark' });
    await flush();
    assert.equal(document.documentElement.lang, 'en');
    assert.equal(document.documentElement.dataset.theme, 'dark');
    assert.equal(document.title, 'Manga Lens options');
    assert.equal(drawnTexts.at(-1), 'You dare touch me? I will not let you go!');

    gateFont.resolve();
    await pendingFont;
    await flush();

    assert.equal(document.documentElement.lang, 'en', 'stale SET_SETTINGS snapshot must not revert interface to vi');
    assert.equal(document.documentElement.dataset.theme, 'dark', 'stale SET_SETTINGS snapshot must not revert theme');
    assert.equal(document.title, 'Manga Lens options', 'page title must stay English');
    assert.equal(get('fontFamily').value, 'comic', 'font select must keep the newly chosen font');
    assert.equal(drawnFonts.at(-1), 'comic', 'preview must draw the newly chosen font');
    assert.equal(drawnTexts.at(-1), 'You dare touch me? I will not let you go!', 'preview must draw in English');
  }
});

// After SET_SETTINGS finishes, the options page re-reads storage instead of using
// the reply, so page A picks up 'comic' saved last by page B.
test('options page shows the font read back from storage after its save completes, not the stale reply', async () => {
  const [common, options] = await Promise.all([source('common.js'), source('options.js')]);
  let current = { enabled: true, sourceLanguage: 'ja', targetLanguage: 'vi', fontFamily: 'sans', minWidth: 240, minHeight: 240, interface: 'vi', theme: 'auto', languagesPending: false, interfacePending: false };
  const update = change => { current = { ...current, ...change }; return structuredClone(current); };

  const element = () => {
    const listeners = new Map();
    const attributes = new Map();
    return {
      listeners, value: '', checked: false, disabled: false, textContent: '', className: '', dataset: {}, lang: 'vi',
      replaceChildren() {},
      addEventListener(type, fn) { listeners.set(type, fn); },
      setAttribute(name, value) { attributes.set(name, String(value)); },
      getAttribute(name) { return attributes.get(name) ?? null; }
    };
  };

  async function openPage(sendHandler) {
    const nodes = new Map();
    const drawnFonts = [];
    const get = id => {
      if (!nodes.has(id)) {
        const node = element();
        if (id === 'preview') {
          node.width = 300;
          node.height = 120;
          node.getContext = () => ({ clearRect() {}, drawImage(drawn) { drawnFonts.push(drawn.fontFamily); } });
        }
        nodes.set(id, node);
      }
      return nodes.get(id);
    };
    const document = { getElementById: get, createElement: element, querySelectorAll: () => [], documentElement: element(), title: 'Tùy chọn Manga Lens', hidden: false, addEventListener() {} };
    const chrome = {
      storage: {
        local: {
          async get() { return { settings: structuredClone(current) }; },
          async set() { assert.fail('options.js must not write storage.local directly'); }
        },
        onChanged: { addListener() {} }
      },
      runtime: {
        async sendMessage(msg) {
          if (msg.type === 'SET_SETTINGS') return sendHandler(msg);
          return { ok: true, data: structuredClone(current) };
        }
      }
    };
    class OffscreenCanvas {
      constructor(width, height) { this.width = width; this.height = height; }
      getContext() { return { beginPath() {}, ellipse() {}, fill() {}, stroke() {} }; }
    }
    const context = vm.createContext({ document, chrome, Intl, OffscreenCanvas, createImageBitmap: async () => ({ close() {} }) });
    vm.runInContext(common, context);
    context.MangaLens.renderer = {
      render(_bitmap, regions, opts) { return { canvas: { fontFamily: opts.fontFamily, text: regions[0]?.translated } }; }
    };
    vm.runInContext(options, context);
    await flush();
    return { get, drawnFonts };
  }

  const gateA = gate();
  const pageA = await openPage(async msg => {
    const snapshot = update(msg.change);
    await gateA.promise;
    return { ok: true, data: snapshot };
  });
  const pageB = await openPage(async msg => ({ ok: true, data: update(msg.change) }));

  try {
    pageA.get('fontFamily').value = 'serif';
    const pendingA = pageA.get('fontFamily').listeners.get('change')();
    await flush();

    pageB.get('fontFamily').value = 'comic';
    await pageB.get('fontFamily').listeners.get('change')();
    assert.equal(current.fontFamily, 'comic', 'page B saved last');

    gateA.resolve();
    await pendingA;
    await flush();

    assert.equal(pageA.get('fontFamily').value, 'comic', 'page A select shows the last saved font');
    assert.equal(pageA.drawnFonts.at(-1), 'comic', 'page A preview last drawn with the last saved font');
  } finally {
    gateA.resolve();
  }
});

// After its save completes, the options page reads back the stored size rather than
// using its own reply, so two pages agree on what is in use.
test('options page shows the size read back from storage after its save completes, not the stale reply', async () => {
  const [common, options] = await Promise.all([source('common.js'), source('options.js')]);
  let current = { enabled: true, sourceLanguage: 'ja', targetLanguage: 'vi', fontFamily: 'sans', minWidth: 240, minHeight: 240, interface: 'vi', theme: 'auto', languagesPending: false, interfacePending: false };
  const update = change => { current = { ...current, ...change }; return structuredClone(current); };

  const element = () => {
    const listeners = new Map();
    const attributes = new Map();
    return {
      listeners, value: '', checked: false, disabled: false, textContent: '', className: '', dataset: {}, lang: 'vi',
      replaceChildren() {},
      addEventListener(type, fn) { listeners.set(type, fn); },
      setAttribute(name, value) { attributes.set(name, String(value)); },
      getAttribute(name) { return attributes.get(name) ?? null; }
    };
  };

  async function openPage(sendHandler) {
    const nodes = new Map();
    const get = id => {
      if (!nodes.has(id)) {
        const node = element();
        if (id === 'preview') {
          node.width = 300;
          node.height = 120;
          node.getContext = () => ({ clearRect() {}, drawImage() {} });
        }
        nodes.set(id, node);
      }
      return nodes.get(id);
    };
    const document = { getElementById: get, createElement: element, querySelectorAll: () => [], documentElement: element(), title: 'Tùy chọn Manga Lens', hidden: false, addEventListener() {} };
    const chrome = {
      storage: {
        local: {
          async get() { return { settings: structuredClone(current) }; },
          async set() { assert.fail('options.js must not write storage.local directly'); }
        },
        onChanged: { addListener() {} }
      },
      runtime: {
        async sendMessage(msg) {
          if (msg.type === 'SET_SETTINGS') return sendHandler(msg);
          return { ok: true, data: structuredClone(current) };
        }
      }
    };
    class OffscreenCanvas {
      constructor(width, height) { this.width = width; this.height = height; }
      getContext() { return { beginPath() {}, ellipse() {}, fill() {}, stroke() {} }; }
    }
    const context = vm.createContext({ document, chrome, Intl, OffscreenCanvas, createImageBitmap: async () => ({ close() {} }) });
    vm.runInContext(common, context);
    context.MangaLens.renderer = { render() { return { canvas: {} }; } };
    vm.runInContext(options, context);
    await flush();
    return { get };
  }

  const gateA = gate();
  const pageA = await openPage(async msg => {
    const snapshot = update(msg.change);
    await gateA.promise;
    return { ok: true, data: snapshot };
  });
  const pageB = await openPage(async msg => ({ ok: true, data: update(msg.change) }));

  try {
    pageA.get('minWidth').value = '300';
    const pendingA = pageA.get('minWidth').listeners.get('input')();
    await flush();

    pageB.get('minWidth').value = '500';
    await pageB.get('minWidth').listeners.get('input')();
    assert.equal(current.minWidth, 500, 'page B saved last');

    gateA.resolve();
    await pendingA;
    await flush();

    assert.equal(pageA.get('minWidth').value, '500', 'page A shows the width stored last');
  } finally {
    gateA.resolve();
  }
});
