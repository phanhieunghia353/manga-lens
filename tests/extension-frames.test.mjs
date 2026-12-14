import test, { afterEach } from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import vm from 'node:vm';
import { createCipheriv, createDecipheriv, createHash, createHmac, randomBytes } from 'node:crypto';

const rawSource = file => readFile(new URL(`../extension/${file}`, import.meta.url), 'utf8');
const source = async file => file === 'common.js'
  ? (await Promise.all(['text/vi.js', 'text/en.js', 'common.js'].map(rawSource))).join('\n')
  : rawSource(file);

function gate() {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

async function flush(turns = 15) {
  for (let i = 0; i < turns; i += 1) await new Promise(setImmediate);
}

async function waitFor(check, label = 'condition', timeoutMs = 2000) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    if (check()) return;
    if (Date.now() >= deadline) assert.fail(`timed out waiting for ${label}`);
    await new Promise(resolve => setTimeout(resolve, 10));
  }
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
      if (hooks.beforeRemove) await hooks.beforeRemove(keys);
      for (const key of Array.isArray(keys) ? keys : [keys]) delete backing[key];
    }
  };
}

/** Background harness with separate storage.session, tabs.onRemoved and frame message routing. */
async function background({ apps = {}, stored = {}, sessionStored = {}, localHooks = {}, sessionHooks = {}, subtleHooks = {}, activeTab = { id: 1 }, frameHandler = null, queryHandler = null, tabGet = undefined, withTabs = true, now = null } = {}) {
  const listener = { addListener() {} };
  let onMessage;
  const tabRemovedListeners = [];
  const menuClickListeners = [];
  const local = storageArea(stored, localHooks);
  const session = storageArea(sessionStored, sessionHooks);
  const tabMessages = [];
  const tabQueries = [];
  const tabs = withTabs ? {
    async query(queryInfo) {
      tabQueries.push(structuredClone(queryInfo));
      if (queryHandler) return queryHandler(queryInfo);
      return activeTab ? [activeTab] : [];
    },
    ...(tabGet === null ? {} : {
      async get(tabId) {
        if (typeof tabGet === 'function') return tabGet(tabId);
        return { id: tabId };
      }
    }),
    async sendMessage(tabId, payload, options = {}) {
      tabMessages.push({ tabId, frameId: options.frameId, payload: structuredClone(payload) });
      if (!frameHandler) throw new Error('no receiver');
      return frameHandler(tabId, options.frameId, payload);
    },
    onRemoved: { addListener(fn) { tabRemovedListeners.push(fn); } }
  } : undefined;
  const chrome = {
    runtime: {
      getURL: () => 'chrome-extension://id/',
      id: 'id',
      onMessage: { addListener(handler) { onMessage = handler; } },
      onInstalled: listener
    },
    contextMenus: { onClicked: { addListener(fn) { menuClickListeners.push(fn); } } },
    storage: { local, session, onChanged: listener },
    declarativeNetRequest: { async updateSessionRules() {} },
    ...(tabs ? { tabs } : {})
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
  const vmCrypto = (subtleHooks.beforeEncrypt || subtleHooks.beforeSign) ? {
    getRandomValues: arr => crypto.getRandomValues(arr),
    subtle: {
      digest: (...args) => crypto.subtle.digest(...args),
      importKey: (...args) => crypto.subtle.importKey(...args),
      decrypt: (...args) => crypto.subtle.decrypt(...args),
      async sign(...args) {
        if (subtleHooks.beforeSign) await subtleHooks.beforeSign(...args);
        return crypto.subtle.sign(...args);
      },
      async encrypt(...args) {
        if (subtleHooks.beforeEncrypt) await subtleHooks.beforeEncrypt(...args);
        return crypto.subtle.encrypt(...args);
      }
    }
  } : crypto;
  const context = vm.createContext({
    URL, Intl, chrome, AbortSignal, crypto: vmCrypto, TextEncoder, TextDecoder, fetch, btoa,
    setTimeout(fn, ms, ...args) {
      const handle = globalThis.setTimeout((...cbArgs) => {
        liveTimers.delete(handle);
        fn(...cbArgs);
      }, ms, ...args);
      liveTimers.add(handle);
      return handle;
    },
    clearTimeout(handle) {
      liveTimers.delete(handle);
      globalThis.clearTimeout(handle);
    }
  });
  if (typeof now === 'function') {
    vm.runInContext('fn => { Date.now = fn; }', context)(now);
  }
  vm.runInContext(await source('common.js'), context);
  vm.runInContext(await source('background.js'), context);
  const receive = (message, sender) => new Promise(resolve => {
    assert.equal(onMessage(message, sender, resolve), true);
  });
  const fireTabRemoved = tabId => {
    for (const fn of tabRemovedListeners) fn(tabId);
  };
  const setActiveTab = tab => { activeTab = tab; };
  const setFrameHandler = fn => { frameHandler = fn; };
  const setQueryHandler = fn => { queryHandler = fn; };
  const clickMenu = (info, tab) => {
    for (const fn of menuClickListeners) fn(info, tab);
  };
  return { ...context.MangaLensBackground, stored, sessionStored, sent, tabMessages, tabQueries, receive, fireTabRemoved, setActiveTab, setFrameHandler, setQueryHandler, clickMenu };
}

// ---- Protocol helpers ----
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

function fakeApp(port, { session = 'a'.repeat(32), paired = [] } = {}) {
  let seq = 0;
  const app = {
    session,
    paired: [...paired],
    translator: { mode: 'local' },
    posted: [],
    deleted: [],
    onHealth: null,
    onPostJob: null,
    onDeleteJob: null
  };
  const json = (status, body) => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });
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
    if (path === '/v5/health') {
      if (app.onHealth) await app.onHealth();
      return sealed(client, sessionId, tag, 200, {
        service: 'manga-lens', apiVersion: 5, version: '0.25.9',
        installationId: 'c'.repeat(32), sessionId, ready: true,
        queue: { pending: 0, limit: 12 },
        preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'auto', revision: 1 },
        translator: app.translator
      });
    }
    if (method === 'POST' && path === '/v5/jobs') {
      seq += 1;
      const id = `00000000-0000-4000-8000-${String(seq).padStart(12, '0')}`;
      const payload = JSON.parse(plain);
      app.posted.push({ id, payload });
      if (app.onPostJob) await app.onPostJob(id, payload);
      return sealed(client, sessionId, tag, 202, { id, status: 'queued' });
    }
    if (method === 'DELETE' && path.startsWith('/v5/jobs/')) {
      const id = path.slice('/v5/jobs/'.length);
      app.deleted.push(id);
      if (app.onDeleteJob) {
        const override = await app.onDeleteJob(id);
        if (override) return override;
      }
      return sealed(client, sessionId, tag, 200, { id, status: 'cancelled' });
    }
    return sealed(client, sessionId, tag, 200, { id: path.split('/').pop(), status: 'done', result: { regions: [] } });
  };
  return app;
}

const SECRET = '1'.repeat(64);
const CLIENT_KEY = sha(SECRET);
const EXT_SENDER = { id: 'id', url: 'chrome-extension://id/popup.html' };
const pageSender = (tabId = 1, frameId = 0, url = 'https://comic.example/') => ({ id: 'id', tab: { id: tabId }, frameId, url });
const PAGE_A = 'a'.repeat(32);
const PAGE_B = 'b'.repeat(32);
const PAGE_C = 'c'.repeat(32);
const PAGE_D = 'd'.repeat(32);

const liveTimers = new Set();
const activeHarnesses = [];

afterEach(() => {
  for (const h of activeHarnesses) h.closed = true;
  activeHarnesses.length = 0;
  for (const h of liveTimers) clearTimeout(h);
  liveTimers.clear();
});

/** Content script harness (based on setupFontHarness) with crypto.getRandomValues
    only (no randomUUID), pagehide/pageshow dispatch, and optional subframe IO. */
async function setupContentHarness({
  initialImages = ['QUEx'],
  initialSettings = {},
  subframe = false,
  withIntersectionObserver = subframe,
  panelIntersection = subframe ? { isIntersecting: true, intersectionRatio: 1 } : undefined,
  sendMessageHandler = null
} = {}) {
  const harnessState = { closed: false };
  activeHarnesses.push(harnessState);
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
  let shadow = null;
  const rafCallbacks = [];
  const windowListeners = new Map();
  const focusCalls = [];
  let randomCalls = 0;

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
      get parentElement() { return node.parent; },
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
      click(extra = {}) {
        const ev = {
          type: 'click',
          isTrusted: true,
          target: node,
          currentTarget: node,
          preventDefault() {},
          stopPropagation() {},
          ...extra
        };
        for (const cb of [...(listeners.get('click') || [])]) cb(ev);
      },
      focus(options) {
        focusCalls.push({ node, options: options === undefined ? undefined : structuredClone(options) });
        const rootNode = node.getRootNode();
        if (rootNode && 'activeElement' in rootNode) rootNode.activeElement = node;
      },
      getRootNode() {
        let cur = node;
        while (cur.parent) cur = cur.parent;
        return cur === docEl ? document : cur;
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
      getBoundingClientRect: () => ({ left: 0, top: 0, right: 200, bottom: 200, width: 200, height: 200 }),
      getClientRects: () => [node.getBoundingClientRect()],
      scrollIntoView() {},
      attachShadow() {
        shadow = makeNode('shadow');
        shadow.activeElement = null;
        shadow.host = node;
        return shadow;
      }
    };
    let ownText = '';
    Object.defineProperty(node, 'textContent', {
      get() { return children.length ? children.map(child => (typeof child === 'string' ? child : child?.textContent ?? '')).join('') : ownText; },
      set(value) { children.length = 0; ownText = String(value); }
    });
    return node;
  };

  const docEl = makeNode('html');
  const imgs = initialImages.map((payload, index) => {
    const img = makeNode('img');
    img.src = payload.startsWith('data:') ? payload : `data:image/png;base64,${payload}`;
    img.currentSrc = img.src;
    img.getBoundingClientRect = () => ({ left: 0, top: index * 220, right: 200, bottom: index * 220 + 200, width: 200, height: 200 });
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
      onChanged: { addListener() {} }
    },
    runtime: {
      id: 'id',
      onMessage: { addListener(fn) { onMessage = fn; } },
      async sendMessage(msg) {
        sentMessages.push(structuredClone(msg));
        if (sendMessageHandler) return sendMessageHandler(msg);
        if (msg.type === 'FRAME' || msg.type === 'LEAVE' || msg.type === 'CANCEL_JOB') {
          return { ok: true, data: {} };
        }
        if (msg.type === 'BEGIN_TURN') {
          return { ok: true, data: { stopGen: 0 } };
        }
        if (msg.type === 'STATUS') {
          return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        }
        if (msg.type === 'CREATE_JOB') {
          nextJobSeq += 1;
          const id = `00000000-0000-4000-8000-${String(nextJobSeq).padStart(12, '0')}`;
          if (createJobHandler) await createJobHandler(id, msg);
          return { ok: true, data: { id, status: 'queued' } };
        }
        if (msg.type === 'POLL_JOB') {
          return { ok: true, data: await pollHandler(msg.id, msg) };
        }
        return { ok: false, error: 'unexpected' };
      }
    }
  };

  const ratioOf = entry => {
    if (typeof entry.intersectionRatio === 'number') return entry.intersectionRatio;
    if (!entry.isIntersecting || !entry.intersectionRect) return 0;
    const interArea = Math.max(0, entry.intersectionRect.width || 0) * Math.max(0, entry.intersectionRect.height || 0);
    const br = entry.target?.getBoundingClientRect?.();
    const targetArea = br ? Math.max(0, br.width || 0) * Math.max(0, br.height || 0) : 0;
    return targetArea > 0 ? Math.min(1, interArea / targetArea) : (interArea > 0 ? 1 : 0);
  };

  // Subframe IntersectionObserver stub: supports multiple observer instances
  // (image visibility and panel visibility), disconnect(), and threshold bands.
  const ioInstances = [];
  class FakeIntersectionObserver {
    constructor(callback, options = {}) {
      const raw = options?.threshold;
      const list = raw === undefined ? [0] : Array.isArray(raw) ? [...raw] : [raw];
      this.state = {
        options,
        thresholds: list.sort((a, b) => a - b),
        observed: new Set(),
        observedHistory: [],
        unobserved: [],
        prev: new Map(),
        callback,
        deliveries: 0,
        disconnected: false
      };
      ioInstances.push(this.state);
    }
    observe(target) {
      this.state.observed.add(target);
      this.state.observedHistory.push(target);
      this.state.prev.delete(target);
      if (panelIntersection !== undefined && target?.classList?.contains('ml-panel')) {
        const entry = typeof panelIntersection === 'function' ? panelIntersection(target, this.state) : panelIntersection;
        if (entry) {
          queueMicrotask(() => {
            if (!this.state.observed.has(target) || this.state.disconnected) return;
            const isIntersecting = Boolean(entry.isIntersecting);
            const ratio = ratioOf({ target, ...entry });
            this.state.deliveries += 1;
            this.state.callback([{ target, ...entry, isIntersecting, intersectionRatio: ratio }]);
          });
        }
      }
    }
    unobserve(target) {
      this.state.observed.delete(target);
      this.state.prev.delete(target);
      this.state.unobserved.push(target);
    }
    disconnect() {
      this.state.disconnected = true;
      this.state.observed.clear();
      this.state.prev.clear();
    }
  }

  // Expose getRandomValues only (never randomUUID, which is missing on http: pages).
  const pageCrypto = {
    getRandomValues(arr) {
      randomCalls += 1;
      return globalThis.crypto.getRandomValues(arr);
    }
  };

  const selfWin = {}, topWin = subframe ? {} : selfWin;
  const context = vm.createContext({
    document,
    chrome,
    crypto: pageCrypto,
    Intl,
    URL,
    structuredClone,
    Node: { DOCUMENT_POSITION_FOLLOWING: 4 },
    // As in the DOM: an <img> is an HTMLImageElement (content.js checks the right-clicked element with instanceof).
    HTMLImageElement: class HTMLImageElement { static [Symbol.hasInstance](node) { return node?.tagName === 'IMG'; } },
    MutationObserver: class { observe() {} },
    ResizeObserver: class { observe() {} unobserve() {} },
    ...(withIntersectionObserver ? { self: selfWin, top: topWin, IntersectionObserver: FakeIntersectionObserver } : {}),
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
    setTimeout(fn, ms, ...args) {
      if (harnessState.closed) return 0;
      const handle = globalThis.setTimeout((...cbArgs) => {
        liveTimers.delete(handle);
        fn(...cbArgs);
      }, ms, ...args);
      liveTimers.add(handle);
      return handle;
    },
    clearTimeout(handle) {
      liveTimers.delete(handle);
      globalThis.clearTimeout(handle);
    },
    getComputedStyle: () => ({
      visibility: 'visible', display: 'block', opacity: '1',
      borderLeftWidth: '0', borderRightWidth: '0', borderTopWidth: '0', borderBottomWidth: '0',
      paddingLeft: '0', paddingRight: '0', paddingTop: '0', paddingBottom: '0',
      borderRadius: '0', objectFit: 'fill', objectPosition: '50% 50%'
    }),
    innerWidth: 1000,
    innerHeight: 20000
  });

  let decodeHandler = async () => ({ width: 400, height: 600, closed: false, close() { this.closed = true; } });
  vm.runInContext(common, context);
  vm.runInContext(rendererSrc, context);
  const realTranslationNotice = context.MangaLens.renderer.translationNotice;
  context.MangaLens.icons = {};
  context.MangaLens.overlayCss = '';
  context.MangaLens.renderer = {
    checkSize() {},
    translationNotice: realTranslationNotice,
    decodeImage: async image => decodeHandler(image),
    prepareResult: async () => () => {},
    render: () => ({ canvas: makeNode('canvas'), smallText: 0 })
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
      get currentSrc() { return el.currentSrc || el.src; },
      get src() { return el.currentSrc || el.src; },
      get isConnected() { return el.isConnected; },
      getBoundingClientRect: () => el.getBoundingClientRect(),
      compareDocumentPosition: other => (imgs.indexOf(el) < imgs.indexOf(other.element) ? 4 : 2)
    })
  };

  vm.runInContext(overlay, context);
  // vm contexts look up globals such as Math through an interceptor, about 50x slower than a
  // browser; the image fingerprint loops over every character, so bind Math as a parameter.
  vm.runInContext(`(Math => {\n${content}\n})(globalThis.Math);`, context);
  await flush();

  const root = shadow.children.find(node => node.className === 'ml ml-overlay');
  const deliver = payload => {
    let reply, settled = false, resolveAsync;
    const asyncPromise = new Promise(resolve => { resolveAsync = resolve; });
    const keepOpen = onMessage(payload, { id: 'id' }, res => {
      reply = res;
      settled = true;
      resolveAsync(res);
    });
    return keepOpen === true && !settled ? asyncPromise : reply;
  };
  const sendPage = (action, extra = {}) => deliver({ type: 'PAGE', action, ...extra });
  const contextMenu = img => {
    const event = { isTrusted: true, target: img, composedPath: () => [img] };
    for (const entry of [...(docListeners.get('contextmenu') || [])]) entry.cb(event);
  };
  const translateImage = img => {
    contextMenu(img);
    onMessage({ type: 'TRANSLATE_IMAGE', url: img.src }, { id: 'id' }, () => {});
  };
  const dispatchWindow = (type, event = {}) => {
    for (const cb of [...(windowListeners.get(type) || [])]) cb(event);
  };
  const runLayout = () => {
    dispatchWindow('resize');
    while (rafCallbacks.length) rafCallbacks.shift()();
  };
  const thresholdIndexOf = (thresholds, isIntersecting, ratio) => {
    if (!isIntersecting) return 0;
    let count = 0;
    for (const t of thresholds) if (t <= ratio) count += 1;
    return count;
  };
  const fireIntersection = (entries, instance = ioInstances[0]) => {
    assert.ok(instance?.callback, 'IntersectionObserver must be constructed in a subframe');
    const changed = [];
    for (const entry of entries) {
      if (!instance.observed.has(entry.target)) continue;
      const isIntersecting = Boolean(entry.isIntersecting);
      const ratio = ratioOf(entry);
      const thresholdIndex = thresholdIndexOf(instance.thresholds, isIntersecting, ratio);
      const prev = instance.prev.get(entry.target);
      if (!prev || prev.isIntersecting !== isIntersecting || prev.thresholdIndex !== thresholdIndex) {
        instance.prev.set(entry.target, { isIntersecting, thresholdIndex });
        changed.push({ ...entry, isIntersecting, intersectionRatio: ratio });
      }
    }
    if (changed.length) {
      instance.deliveries += 1;
      instance.callback(changed);
    }
  };

  return {
    host: shadow.host, root, imgs, sentMessages, ioInstances, focusCalls,
    get ioState() { return ioInstances[0] || null; },
    get randomCalls() { return randomCalls; },
    setCreateJobHandler(fn) { createJobHandler = fn; },
    setPollHandler(fn) { pollHandler = fn; },
    setDecodeHandler(fn) { decodeHandler = fn; },
    sendPage, deliver, contextMenu, translateImage, dispatchWindow, runLayout, fireIntersection
  };
}

// =============================================================================
// Leave / tab close / replaced frame cancel in-flight and owned jobs
// =============================================================================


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

test('LEAVE during in-flight POST /v5/jobs DELETEs the job on arrival, and LEAVE after ownership DELETEs all jobs even if one DELETE fails', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const sender = pageSender(1, 0);

  // --- Subcase 1: LEAVE arrives while POST /v5/jobs is in flight ---
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender)).ok, true);
  assert.equal(b.sessionStored['frame:1:0'].page, PAGE_A);

  const postSeen = gate(), postGate = gate();
  let inFlightId = null;
  app.onPostJob = async id => {
    inFlightId = id;
    postSeen.resolve();
    await postGate.promise;
  };

  const createPromise = b.receive(
    { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
    sender
  );
  await postSeen.promise;

  // Page leaves while POST is still held in flight.
  const leaveReply = await b.receive({ type: 'LEAVE', page: PAGE_A }, sender);
  assert.equal(leaveReply.ok, true);
  assert.equal(b.sessionStored['frame:1:0'], undefined, 'frame entry cleared on LEAVE');

  // Release POST: createJob writes owner, re-checks leave mark, DELETEs job and removes owner.
  postGate.resolve();
  const createReply = await createPromise;
  assert.equal(createReply.ok, false);
  assert.equal(createReply.code, 'page-left');
  assert.deepEqual(app.deleted, [inFlightId], 'in-flight job must be DELETEd as soon as the app accepts it');
  assert.equal(b.sessionStored[`job:${inFlightId}`], undefined, 'owner record removed after cancel');

  // --- Subcase 2: LEAVE after two jobs are already owned (first DELETE fails, second still DELETEd, both owners removed) ---
  app.onPostJob = null;
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_B, since: 2000 }, sender)).ok, true);
  const job1 = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUIx', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 }, sender);
  const job2 = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 }, sender);
  assert.equal(job1.ok, true);
  assert.equal(job2.ok, true);
  assert.equal(b.sessionStored[`job:${job1.data.id}`].page, PAGE_B);
  assert.equal(b.sessionStored[`job:${job2.data.id}`].page, PAGE_B);

  app.onDeleteJob = async id => {
    if (id === job1.data.id) throw new TypeError('Failed to fetch');
    return null;
  };
  const leave2 = await b.receive({ type: 'LEAVE', page: PAGE_B }, sender);
  assert.equal(leave2.ok, true);
  assert.ok(app.deleted.includes(job1.data.id), 'attempted DELETE on first job');
  assert.ok(app.deleted.includes(job2.data.id), 'second job still DELETEd when first DELETE fails');
  assert.equal(b.sessionStored[`job:${job1.data.id}`], undefined, 'first owner removed despite DELETE error');
  assert.equal(b.sessionStored[`job:${job2.data.id}`], undefined, 'second owner removed');
  assert.equal(b.sessionStored['frame:1:0'], undefined);
});

test('tabs.onRemoved DELETEs both in-flight and owned jobs of that tab without touching other tabs (including tab 10 vs tab 1)', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const tab1Main = pageSender(1, 0);
  const tab1Sub = pageSender(1, 2);
  const tab10Main = pageSender(10, 0);

  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, tab1Main);
  await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, tab1Sub);
  await b.receive({ type: 'FRAME', page: PAGE_C, since: 1000 }, tab10Main);

  // Owned jobs in tab 1 (subframe) and tab 10 (must survive tab 1 closing).
  const ownedTab1 = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 }, tab1Sub);
  const ownedTab10 = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_C, stopGen: 0 }, tab10Main);
  assert.equal(ownedTab1.ok, true);
  assert.equal(ownedTab10.ok, true);

  // In-flight POST in tab 1 main frame when tab 1 closes.
  const postSeen = gate(), postGate = gate();
  let inFlightId = null;
  app.onPostJob = async id => {
    inFlightId = id;
    postSeen.resolve();
    await postGate.promise;
  };
  const inFlight = b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUMz', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, tab1Main);
  await postSeen.promise;

  b.fireTabRemoved(1);
  await waitFor(() => app.deleted.includes(ownedTab1.data.id) && b.sessionStored['frame:1:0'] === undefined && b.sessionStored['frame:1:2'] === undefined, 'tab 1 cleanup');

  // Tab 10 is untouched even though 'frame:10:0' shares prefix 'frame:1'.
  assert.ok(!app.deleted.includes(ownedTab10.data.id), 'tab 10 job must not be cancelled');
  assert.ok(b.sessionStored[`job:${ownedTab10.data.id}`], 'tab 10 job owner stays');
  assert.equal(b.sessionStored['frame:10:0'].page, PAGE_C, 'tab 10 frame stays');

  // Release in-flight POST for tab 1: must be DELETEd immediately.
  postGate.resolve();
  const inFlightReply = await inFlight;
  assert.equal(inFlightReply.ok, false);
  assert.equal(inFlightReply.code, 'page-left');
  assert.ok(app.deleted.includes(inFlightId), 'in-flight job of closed tab must be DELETEd');
  assert.equal(b.sessionStored[`job:${inFlightId}`], undefined, 'in-flight owner removed');
  assert.ok(b.sessionStored['closed:1'], 'closed mark recorded');

  // Background also loads cleanly when api.tabs is absent (Node harnesses).
  const noTabs = await background({ stored: { secret: SECRET }, apps: { 8767: app }, withTabs: false });
  assert.equal((await noTabs.receive({ type: 'STATUS' }, EXT_SENDER)).data.state, 'connected');
});

test('FRAME with a new page token for the same (tab, frame) DELETEs old owned and in-flight jobs when pagehide dropped', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const sender = pageSender(1, 0);

  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);
  const owned = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
  assert.equal(owned.ok, true);

  const postSeen = gate(), postGate = gate();
  let inFlightId = null;
  app.onPostJob = async id => {
    inFlightId = id;
    postSeen.resolve();
    await postGate.promise;
  };
  const inFlight = b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
  await postSeen.promise;

  // No LEAVE was sent (pagehide dropped), and the new document in (tab 1, frame 0) announces PAGE_B.
  const frameReply = await b.receive({ type: 'FRAME', page: PAGE_B, since: 2000 }, sender);
  assert.equal(frameReply.ok, true);
  assert.equal(b.sessionStored['frame:1:0'].page, PAGE_B);
  assert.ok(app.deleted.includes(owned.data.id), 'old owned job DELETEd on new FRAME');
  assert.equal(b.sessionStored[`job:${owned.data.id}`], undefined);

  // In-flight job from PAGE_A finishes POST after FRAME(PAGE_B): must be DELETEd.
  postGate.resolve();
  const inFlightReply = await inFlight;
  assert.equal(inFlightReply.ok, false);
  assert.equal(inFlightReply.code, 'page-left');
  assert.ok(app.deleted.includes(inFlightId), 'old in-flight job DELETEd after FRAME(PAGE_B)');
  assert.equal(b.sessionStored[`job:${inFlightId}`], undefined);

  // New page PAGE_B can create and poll its own job; wrong page token cannot poll it.
  app.onPostJob = null;
  const fresh = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUMz', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 }, sender);
  assert.equal(fresh.ok, true);
  const wrongPoll = await b.receive({ type: 'POLL_JOB', id: fresh.data.id, page: PAGE_A }, sender);
  assert.equal(wrongPoll.ok, false);
  assert.equal(wrongPoll.code, 'job');
  const rightPoll = await b.receive({ type: 'POLL_JOB', id: fresh.data.id, page: PAGE_B }, sender);
  assert.equal(rightPoll.ok, true);
});

test('a late LEAVE of the earlier page in a frame does not cancel the jobs of the page that replaced it', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const sender = pageSender(1, 0);

  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);
  // The next document of the frame registers and starts a job before the old page's LEAVE arrives.
  await b.receive({ type: 'FRAME', page: PAGE_B, since: 2000 }, sender);
  const fresh = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 }, sender);
  assert.equal(fresh.ok, true);

  const late = await b.receive({ type: 'LEAVE', page: PAGE_A }, sender);
  assert.equal(late.ok, true);
  assert.ok(!app.deleted.includes(fresh.data.id), 'the new page keeps its job');
  assert.ok(b.sessionStored[`job:${fresh.data.id}`], 'and its owner record');
  assert.equal(b.sessionStored['frame:1:0'].page, PAGE_B, 'and its frame registration');
  assert.equal((await b.receive({ type: 'POLL_JOB', id: fresh.data.id, page: PAGE_B }, sender)).ok, true);
});

test('a late FRAME of A after B registered and started a job keeps B and its job while cancelling A\'s job', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({
    stored: { secret: SECRET },
    apps: { 8767: app },
    frameHandler: async (tabId, frameId, payload) => {
      if (payload.action === 'WHO') return { page: PAGE_B };
      throw new Error('unexpected');
    }
  });
  const sender = pageSender(1, 0);

  // Register A and create jobA, then simulate B already holding frame:1:0 (e.g. A's job survived a worker stop)
  // and B starting its own job before A's late FRAME arrives.
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender)).ok, true);
  const jobA = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
  assert.equal(jobA.ok, true);
  b.sessionStored['frame:1:0'] = { page: PAGE_B, since: 2000 };
  const jobB = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 }, sender);
  assert.equal(jobB.ok, true);

  // Late FRAME of A (since 1000 <= 2000) arrives after B is active -> rejected with 'page-left'.
  const lateA = await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);
  assert.equal(lateA.ok, false);
  assert.equal(lateA.code, 'page-left');
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_B, since: 2000 }, 'B stays registered');
  assert.equal(b.sessionStored[`left:1:0:${PAGE_B}`], undefined, 'B is not marked left');
  assert.ok(b.sessionStored[`left:1:0:${PAGE_A}`], 'stale A is marked left');
  assert.ok(!app.deleted.includes(jobB.data.id), 'B\'s job is not cancelled');
  assert.ok(b.sessionStored[`job:${jobB.data.id}`], 'B\'s job owner stays');
  assert.ok(app.deleted.includes(jobA.data.id), 'A\'s own leftover job is cancelled');
  assert.equal(b.sessionStored[`job:${jobA.data.id}`], undefined, 'A\'s job owner removed');

  // Equal since (2000 <= 2000) for another page is also treated as stale -> rejected with 'page-left'.
  const staleEqual = await b.receive({ type: 'FRAME', page: PAGE_C, since: 2000 }, sender);
  assert.equal(staleEqual.ok, false);
  assert.equal(staleEqual.code, 'page-left');
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_B, since: 2000 });
  assert.ok(b.sessionStored[`left:1:0:${PAGE_C}`]);
  assert.ok(!app.deleted.includes(jobB.data.id));

  // Duplicate FRAME of B itself leaves B and its job intact.
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_B, since: 2000 }, sender)).ok, true);
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_B, since: 2000 });
  assert.equal(b.sessionStored[`left:1:0:${PAGE_B}`], undefined);
  assert.equal((await b.receive({ type: 'POLL_JOB', id: jobB.data.id, page: PAGE_B }, sender)).ok, true);
});

test('failed sendToFrame leaves the registered page (marks left, removes frame, DELETEs its jobs) without touching a newer page B', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });

  // Subcase 1: iframe A has an owned job; SUMMARY fails on frame 1 → left mark written, frame cleared, job A DELETEd.
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 1));
  const jobA = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, pageSender(1, 1));
  assert.equal(jobA.ok, true);
  assert.ok(b.sessionStored[`job:${jobA.data.id}`]);

  b.setFrameHandler(async (tabId, frameId) => {
    if (frameId === 1) throw new Error('Receiving end does not exist');
    return { count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 };
  });
  const sum = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  assert.equal(sum.ok, true);
  assert.ok(app.deleted.includes(jobA.data.id), 'app receives DELETE for unresponsive iframe job');
  assert.equal(b.sessionStored[`job:${jobA.data.id}`], undefined, 'job owner removed');
  assert.ok(b.sessionStored[`left:1:1:${PAGE_A}`], 'left mark written for unresponsive page A');
  assert.equal(b.sessionStored['frame:1:1'], undefined, 'frame registration removed for page A');

  // Subcase 2: frame switches registration from A to B (with job B) between framesOf and sendToFrame cleanup → B and job B untouched.
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(2, 1));
  const jobA2 = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, pageSender(2, 1));
  assert.equal(jobA2.ok, true);
  let jobB2 = null;
  b.setFrameHandler(async (tabId, frameId, payload) => {
    if (frameId === 1) {
      if (payload.action === 'WHO') return { page: PAGE_B };
      await b.receive({ type: 'FRAME', page: PAGE_B, since: 2000 }, pageSender(2, 1));
      jobB2 = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 }, pageSender(2, 1));
      assert.equal(jobB2.ok, true);
      throw new Error('old page unloaded');
    }
    return { count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 };
  });
  const sum2 = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 2 }, EXT_SENDER);
  assert.equal(sum2.ok, true);
  assert.ok(app.deleted.includes(jobA2.data.id), 'old page A job cancelled when B replaced A');
  assert.deepEqual(b.sessionStored['frame:2:1'], { page: PAGE_B, since: 2000 }, 'new page B stays registered');
  assert.equal(b.sessionStored[`left:2:1:${PAGE_B}`], undefined, 'new page B is not marked left');
  assert.ok(!app.deleted.includes(jobB2.data.id), 'new page B job is not deleted');
  assert.ok(b.sessionStored[`job:${jobB2.data.id}`], 'new page B job owner stays');
  assert.equal((await b.receive({ type: 'POLL_JOB', id: jobB2.data.id, page: PAGE_B }, pageSender(2, 1))).ok, true);
});

test('FRAME of B arriving between read and remove of leavePage preserves B\'s registration', async () => {
  const removePaused = gate(), removeGate = gate();
  let heldRemove = false;
  const b = await background({
    stored: { secret: SECRET },
    sessionHooks: {
      async beforeRemove(keys) {
        if (keys === 'frame:1:1' && !heldRemove) {
          heldRemove = true;
          removePaused.resolve();
          await removeGate.promise;
        }
      }
    }
  });
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 1));
  b.setFrameHandler(async (tabId, frameId) => {
    if (frameId === 1) throw new Error('Receiving end does not exist');
    return { count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 };
  });

  try {
    // SUMMARY hits dead frame 1 -> leavePage reads PAGE_A, writes left mark, then pauses right before storage.remove.
    const sumPromise = b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
    await removePaused.promise;

    // While leavePage is between get and remove, B registers on the same (tab 1, frame 1).
    const regB = b.receive({ type: 'FRAME', page: PAGE_B, since: 2000 }, pageSender(1, 1));
    await flush();

    removeGate.resolve();
    const [sumReply, regReply] = await Promise.all([sumPromise, regB]);
    assert.equal(sumReply.ok, true);
    assert.equal(regReply.ok, true);
    assert.ok(b.sessionStored[`left:1:1:${PAGE_A}`], 'dead A marked left');
    assert.deepEqual(b.sessionStored['frame:1:1'], { page: PAGE_B, since: 2000 }, 'serialized frameTurn keeps B registered');
  } finally {
    removeGate.resolve();
  }
});

test('LEAVE from another frame or tab cannot cancel jobs or poison in-flight POST, bad page formats and wrong senders are rejected, and stale marks expire after 5 minutes', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const expiredAt = Date.now() - 5 * 60 * 1000 - 1000;
  const b = await background({
    stored: { secret: SECRET },
    sessionStored: {
      [`left:1:0:${PAGE_D}`]: { at: expiredAt },
      'closed:99': { at: expiredAt },
      unrelated: { keep: true }
    },
    apps: { 8767: app }
  });
  const victim = pageSender(1, 0);
  const otherFrame = pageSender(1, 1);
  const otherTab = pageSender(2, 0);

  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, victim);
  const owned = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, victim);
  assert.equal(owned.ok, true);

  const postSeen = gate(), postGate = gate();
  app.onPostJob = async () => {
    postSeen.resolve();
    await postGate.promise;
  };
  const inFlight = b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, victim);
  await postSeen.promise;

  // Another frame and another tab send LEAVE with victim's exact page token.
  assert.equal((await b.receive({ type: 'LEAVE', page: PAGE_A }, otherFrame)).ok, true);
  assert.equal((await b.receive({ type: 'LEAVE', page: PAGE_A }, otherTab)).ok, true);

  // Victim's owned job, frame record and in-flight POST must all survive.
  assert.deepEqual(app.deleted, []);
  assert.ok(b.sessionStored[`job:${owned.data.id}`]);
  assert.equal(b.sessionStored['frame:1:0'].page, PAGE_A);

  postGate.resolve();
  const inFlightReply = await inFlight;
  assert.equal(inFlightReply.ok, true, 'other frame/tab LEAVE must not poison victim in-flight POST');
  assert.deepEqual(app.deleted, []);

  // Expired left:/closed: marks were pruned when writing new marks, while unrelated keys stayed.
  assert.equal(b.sessionStored[`left:1:0:${PAGE_D}`], undefined, 'expired left mark pruned');
  assert.equal(b.sessionStored['closed:99'], undefined, 'expired closed mark pruned');
  assert.deepEqual(b.sessionStored.unrelated, { keep: true }, 'unrelated session key untouched');

  // Invalid page formats (including undefined and null) are rejected on LEAVE, FRAME, CREATE_JOB, POLL_JOB and CANCEL_JOB.
  app.onPostJob = null;
  for (const bad of [undefined, null, '', 'abc', 'A'.repeat(32), 'g'.repeat(32), 'a'.repeat(31), 'a'.repeat(33), 123, {}, '../x']) {
    const leaveBad = await b.receive({ type: 'LEAVE', page: bad }, victim);
    assert.equal(leaveBad.ok, false, `LEAVE ${JSON.stringify(bad)}`);
    assert.equal(leaveBad.code, 'action', `LEAVE ${JSON.stringify(bad)}`);

    const frameBad = await b.receive({ type: 'FRAME', page: bad, since: 1000 }, victim);
    assert.equal(frameBad.ok, false, `FRAME ${JSON.stringify(bad)}`);
    assert.equal(frameBad.code, 'action', `FRAME ${JSON.stringify(bad)}`);

    const createBad = await b.receive({ type: 'CREATE_JOB', image: 'x', translator: { mode: 'local' }, page: bad, stopGen: 0 }, victim);
    assert.equal(createBad.ok, false, `CREATE_JOB ${JSON.stringify(bad)}`);
    assert.equal(createBad.code, 'action', `CREATE_JOB ${JSON.stringify(bad)}`);

    const pollBad = await b.receive({ type: 'POLL_JOB', id: owned.data.id, page: bad }, victim);
    assert.equal(pollBad.ok, false, `POLL_JOB ${JSON.stringify(bad)}`);
    assert.equal(pollBad.code, 'action', `POLL_JOB ${JSON.stringify(bad)}`);

    const cancelBad = await b.receive({ type: 'CANCEL_JOB', id: owned.data.id, page: bad }, victim);
    assert.equal(cancelBad.ok, false, `CANCEL_JOB ${JSON.stringify(bad)}`);
    assert.equal(cancelBad.code, 'action', `CANCEL_JOB ${JSON.stringify(bad)}`);
  }

  // Invalid `stopGen` values on CREATE_JOB are rejected with code 'action'.
  for (const badGen of [undefined, null, -1, -100, 1.5, NaN, Infinity, -Infinity, Number.MAX_SAFE_INTEGER + 1, '0', {}]) {
    const reply = await b.receive({ type: 'CREATE_JOB', image: 'x', translator: { mode: 'local' }, page: PAGE_A, stopGen: badGen }, victim);
    assert.equal(reply.ok, false, `CREATE_JOB stopGen ${String(badGen)}`);
    assert.equal(reply.code, 'action', `CREATE_JOB stopGen ${String(badGen)}`);
  }

  // Invalid `since` values on FRAME are rejected with code 'action'.
  for (const badSince of [undefined, null, 0, -1, -100, NaN, Infinity, -Infinity, '1000', {}]) {
    const reply = await b.receive({ type: 'FRAME', page: PAGE_B, since: badSince }, victim);
    assert.equal(reply.ok, false, `FRAME since ${String(badSince)}`);
    assert.equal(reply.code, 'action', `FRAME since ${String(badSince)}`);
  }

  // Sender boundaries: FRAME/LEAVE only from web pages; PAGE only from extension pages.
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, EXT_SENDER)).code, 'type');
  assert.equal((await b.receive({ type: 'LEAVE', page: PAGE_B }, EXT_SENDER)).code, 'type');
  assert.equal((await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, victim)).code, 'type');
});

test('a page that left or a tab that closed before CREATE_JOB never POSTs the image to the app', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });

  // Left page
  await b.receive({ type: 'LEAVE', page: PAGE_A }, pageSender(1, 0));
  const leftJob = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, pageSender(1, 0));
  assert.equal(leftJob.ok, false);
  assert.equal(leftJob.code, 'page-left');

  // Closed tab
  b.fireTabRemoved(2);
  await waitFor(() => Boolean(b.sessionStored['closed:2']), 'closed:2 mark');
  const closedJob = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 }, pageSender(2, 0));
  assert.equal(closedJob.ok, false);
  assert.equal(closedJob.code, 'page-left');

  // Replaced frame
  await b.receive({ type: 'FRAME', page: PAGE_C, since: 1000 }, pageSender(3, 0));
  await b.receive({ type: 'FRAME', page: PAGE_D, since: 2000 }, pageSender(3, 0));
  const staleFrameJob = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUMz', translator: { mode: 'local' }, page: PAGE_C, stopGen: 0 }, pageSender(3, 0));
  assert.equal(staleFrameJob.ok, false);
  assert.equal(staleFrameJob.code, 'page-left');

  assert.equal(app.posted.length, 0, 'app must never receive POST /v5/jobs for a page that already left');
});

// =============================================================================
// Multi-frame PAGE commands, budget 40, OPEN/CLOSE_PANEL, subframe IO
// =============================================================================

test('SUMMARY aggregates frames, STOP_ALL reaches all frames, TRANSLATE_VISIBLE caps at 40 across frames while keeping full summary, OPEN_PANEL picks most images with CLOSE_PANEL on others, and dead frames are cleaned up', async () => {
  const b = await background({ stored: { secret: SECRET } });

  // Wire real content scripts for frame 0 (30 images), frame 1 (30 images) and frame 2 (5 images).
  const frame0 = await setupContentHarness({ initialImages: Array.from({ length: 30 }, (_, i) => `QUEx${i}`) });
  const frame1 = await setupContentHarness({ initialImages: Array.from({ length: 30 }, (_, i) => `QUIy${i}`) });
  const frame2 = await setupContentHarness({ initialImages: Array.from({ length: 5 }, (_, i) => `QUMz${i}`) });
  const pollHold = gate();
  frame0.setPollHandler(async () => { await pollHold.promise; return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'ok' }] } }; });
  frame1.setPollHandler(async () => { await pollHold.promise; return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'ok' }] } }; });
  frame2.setPollHandler(async () => { await pollHold.promise; return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'ok' }] } }; });

  // Register frames 0, 1, 2 plus one dead frame 3.
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
  await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));
  await b.receive({ type: 'FRAME', page: PAGE_C, since: 1000 }, pageSender(1, 2));
  await b.receive({ type: 'FRAME', page: PAGE_D, since: 1000 }, pageSender(1, 3));

  const frames = new Map([[0, frame0], [1, frame1], [2, frame2]]);
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (frameId === undefined) {
      let first = null;
      for (const target of frames.values()) {
        const reply = target.deliver(payload);
        if (first === null) first = reply;
      }
      if (first === null) throw new Error('Receiving end does not exist');
      return first;
    }
    const target = frames.get(frameId);
    if (!target) throw new Error('Receiving end does not exist');
    return target.deliver(payload);
  });

  // SUMMARY sums counts across frames 0, 1, 2 and cleans up dead frame 3.
  const sum = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  assert.equal(sum.ok, true);
  assert.deepEqual(structuredClone(sum.data), { count: 65, busy: 0, done: 0, enabled: true, translatorRejections: 0, ownedJobs: 0 });
  assert.equal(b.sessionStored['frame:1:3'], undefined, 'unresponsive frame key removed');
  assert.equal(b.sessionStored['frame:1:1'].page, PAGE_B, 'live iframe key stays');

  // TRANSLATE_VISIBLE shares budget 40 sequentially: frame 0 queues 30, frame 1 queues 10, frame 2 gets SUMMARY only.
  b.tabMessages.length = 0;
  const tv = await b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
  assert.equal(tv.ok, true);
  assert.equal(tv.data.count, 65, 'total summary still includes frame 2');
  assert.equal(tv.data.enabled, true);

  const f0Msg = b.tabMessages.find(m => m.frameId === 0);
  const f1Msg = b.tabMessages.find(m => m.frameId === 1);
  const f2Msg = b.tabMessages.find(m => m.frameId === 2);
  assert.equal(f0Msg.payload.action, 'TRANSLATE_VISIBLE');
  assert.equal(f0Msg.payload.limit, 40);
  assert.equal(f1Msg.payload.action, 'TRANSLATE_VISIBLE');
  assert.equal(f1Msg.payload.limit, 10);
  assert.equal(f2Msg.payload.action, 'SUMMARY', 'once budget hits 0, remaining frames receive SUMMARY only');

  await flush();
  // Two workers per active frame started jobs; frame 2 never started any job.
  assert.equal(frame2.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0);

  // STOP_ALL reaches both frame 0 and frame 1 (and frame 2) and stops all busy jobs.
  const stopped = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
  assert.equal(stopped.ok, true);
  assert.equal(stopped.data.busy, 0);
  assert.equal(stopped.data.count, 65);
  assert.ok(frame0.sentMessages.some(m => m.type === 'CANCEL_JOB'));
  assert.ok(frame1.sentMessages.some(m => m.type === 'CANCEL_JOB'));

  // Release pollHold and check that no more than 40 jobs total can ever be queued in a fresh run.
  pollHold.resolve();
  await flush();
  const countBefore0 = frame0.sentMessages.filter(m => m.type === 'CREATE_JOB').length;
  const countBefore1 = frame1.sentMessages.filter(m => m.type === 'CREATE_JOB').length;
  const countBefore2 = frame2.sentMessages.filter(m => m.type === 'CREATE_JOB').length;
  const tvFull = await b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
  assert.equal(tvFull.ok, true);
  await waitFor(() =>
    (frame0.sentMessages.filter(m => m.type === 'CREATE_JOB').length - countBefore0) === 30 &&
    (frame1.sentMessages.filter(m => m.type === 'CREATE_JOB').length - countBefore1) === 10 &&
    frame0.sendPage('SUMMARY').done === 30 &&
    frame1.sendPage('SUMMARY').done === 10,
    'all 40 budgeted jobs to finish'
  );
  await flush();
  assert.equal(frame0.sentMessages.filter(m => m.type === 'CREATE_JOB').length - countBefore0, 30);
  assert.equal(frame1.sentMessages.filter(m => m.type === 'CREATE_JOB').length - countBefore1, 10);
  assert.equal(frame2.sentMessages.filter(m => m.type === 'CREATE_JOB').length - countBefore2, 0);
  const afterSum = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  assert.equal(afterSum.data.done, 40, 'exactly 40 images translated across the whole tab');
  assert.equal(afterSum.data.count, 65);

  // OPEN_PANEL: frame 0 and frame 1 tie at 30 visible / 30 count → frame 0 opens, frame 1 and frame 2 get CLOSE_PANEL.
  frame1.sendPage('OPEN_PANEL');
  assert.equal(frame1.root.querySelector('.ml-panel').hidden, false);
  await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(frame0.root.querySelector('.ml-panel').hidden, false, 'frame 0 wins ties');
  assert.equal(frame1.root.querySelector('.ml-panel').hidden, true, 'frame 1 panel closed by CLOSE_PANEL');
  assert.equal(frame2.root.querySelector('.ml-panel').hidden, true);

  // OPEN_PANEL when an on-screen iframe has strictly more visible images than frame 0 → iframe opens, frame 0 closes.
  const smallMain = await setupContentHarness({ initialImages: ['QUEx'] });
  frames.set(0, smallMain);
  smallMain.sendPage('OPEN_PANEL');
  assert.equal(smallMain.root.querySelector('.ml-panel').hidden, false);
  await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(frame1.root.querySelector('.ml-panel').hidden, false, 'on-screen iframe with more visible images opens');
  assert.equal(smallMain.root.querySelector('.ml-panel').hidden, true, 'main frame panel closed');

  // OPEN_PANEL never picks an off-screen iframe (visible 0) over frame 0, even when the iframe has far more images.
  const offscreenIframe = await setupContentHarness({
    initialImages: Array.from({ length: 30 }, (_, i) => `T0ZG${i}`),
    subframe: true
  });
  assert.equal(offscreenIframe.sendPage('SUMMARY').count, 30);
  assert.equal(offscreenIframe.sendPage('SUMMARY').visible, 0);
  frames.set(1, offscreenIframe);
  frames.delete(2);
  offscreenIframe.sendPage('OPEN_PANEL');
  assert.equal(offscreenIframe.root.querySelector('.ml-panel').hidden, false);
  await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(smallMain.root.querySelector('.ml-panel').hidden, false, 'visible main frame beats off-screen iframe with more count');
  assert.equal(offscreenIframe.root.querySelector('.ml-panel').hidden, true, 'off-screen iframe panel closed');

  // When NO frame has visible > 0 and frame 0 has count 0, OPEN_PANEL picks the iframe with images instead of an empty panel.
  const emptyMain = await setupContentHarness({ initialImages: [] });
  assert.equal(emptyMain.sendPage('SUMMARY').visible, 0);
  assert.equal(emptyMain.sendPage('SUMMARY').count, 0);
  frames.set(0, emptyMain);
  emptyMain.sendPage('OPEN_PANEL');
  await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(offscreenIframe.root.querySelector('.ml-panel').hidden, false, 'iframe with images beats empty frame 0 when all visible are 0');
  assert.equal(emptyMain.root.querySelector('.ml-panel').hidden, true);

  // Once the subframe scrolls into view (visible > 0), it beats frame 0 with visible 0 (and breaks visible ties by count).
  offscreenIframe.fireIntersection([
    { target: offscreenIframe.imgs[0], isIntersecting: true, intersectionRect: { width: 200, height: 200 } }
  ]);
  assert.equal(offscreenIframe.sendPage('SUMMARY').visible, 1);
  frames.set(0, smallMain); // smallMain: visible 1, count 1; offscreenIframe: visible 1, count 30
  smallMain.sendPage('OPEN_PANEL');
  await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(offscreenIframe.root.querySelector('.ml-panel').hidden, false, 'same visible > 0 breaks tie by higher count');
  assert.equal(smallMain.root.querySelector('.ml-panel').hidden, true);

  // If no frame answers at all → no-page error.
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(9, 1));
  b.setFrameHandler(async () => { throw new Error('Receiving end does not exist'); });
  const noPageReply = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 9 }, EXT_SENDER);
  assert.equal(noPageReply.ok, false);
  assert.equal(noPageReply.code, 'no-page');
  assert.equal(b.sessionStored['frame:9:1'], undefined, 'dead frame cleaned up on no-page');

  // Unresponsive frame key is NOT deleted if the frame re-registered with a newer page while sendMessage failed.
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(11, 1));
  b.setFrameHandler(async (tabId, frameId, payload) => {
    if (frameId === 1) {
      if (payload.action === 'WHO') return { page: PAGE_B };
      await b.receive({ type: 'FRAME', page: PAGE_B, since: 2000 }, pageSender(11, 1));
      throw new Error('old page unloaded');
    }
    return { count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 };
  });
  const racingSum = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 11 }, EXT_SENDER);
  assert.equal(racingSum.ok, true);
  assert.equal(b.sessionStored['frame:11:1'].page, PAGE_B, 'newer frame registration is preserved');
});

test('STOP_ALL queued while TRANSLATE_VISIBLE awaits frame 0: frame 0 gets Translate then Stop, frame 1 only Stop, while SUMMARY bypasses pageTurn', async () => {
  const b = await background({ stored: { secret: SECRET } });
  const frame0 = await setupContentHarness({ initialImages: ['QUEx', 'QUIy'] });
  const frame1 = await setupContentHarness({ initialImages: ['QUMz', 'UVQ0'] });
  const pollHold = gate();
  frame0.setPollHandler(async () => { await pollHold.promise; return { status: 'running', label: 'working' }; });
  frame1.setPollHandler(async () => { await pollHold.promise; return { status: 'running', label: 'working' }; });

  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
  await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));

  const f0Seen = gate(), f0Gate = gate();
  const frames = new Map([[0, frame0], [1, frame1]]);
  const delivered = [];
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (frameId === undefined) {
      let first = null;
      for (const [id, target] of frames) {
        delivered.push({ frameId: id, action: payload.action });
        const reply = target.deliver(payload);
        if (first === null) first = reply;
      }
      return first;
    }
    delivered.push({ frameId, action: payload.action });
    const reply = frames.get(frameId).deliver(payload);
    if (frameId === 0 && payload.action === 'TRANSLATE_VISIBLE') {
      f0Seen.resolve();
      await f0Gate.promise;
    }
    return reply;
  });

  try {
    b.tabMessages.length = 0;
    const tvPromise = b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
    await f0Seen.promise;

    // User presses Stop while frame 0's TRANSLATE_VISIBLE reply is still in flight.
    const stopPromise = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await flush();

    // SUMMARY is not queued on pageTurn and completes while TRANSLATE_VISIBLE is held.
    const midSum = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
    assert.equal(midSum.ok, true);
    assert.equal(midSum.data.count, 4);
    assert.equal(b.tabMessages.filter(m => m.payload.action === 'STOP_ALL').length, 0, 'STOP_ALL waits for TRANSLATE_VISIBLE turn');

    // Release frame 0's reply. STOP_ALL was received before TRANSLATE_VISIBLE reached frame 1, so
    // frame 1 never gets Translate; STOP_ALL then runs on both frames.
    f0Gate.resolve();
    const [tvReply, stopReply] = await Promise.all([tvPromise, stopPromise]);
    assert.equal(tvReply.ok, true);
    assert.equal(tvReply.data.count, 4);
    assert.equal(stopReply.ok, true);
    assert.equal(stopReply.data.busy, 0, 'every batch started by TRANSLATE_VISIBLE is stopped');

    const stateActions = frameId => delivered
      .filter(m => m.frameId === frameId && (m.action === 'TRANSLATE_VISIBLE' || m.action === 'STOP_ALL'))
      .map(m => m.action);
    assert.deepEqual(stateActions(0), ['TRANSLATE_VISIBLE', 'STOP_ALL'], 'frame 0 receives Translate then Stop in order');
    assert.deepEqual(stateActions(1), ['STOP_ALL'], 'iframe gets no Translate after STOP_ALL was received, only Stop');
    assert.ok(b.tabMessages.some(m => m.frameId === undefined && m.payload.action === 'STOP_ALL'), 'STOP_ALL is broadcast without frameId');
    assert.equal(frame0.sendPage('SUMMARY').busy, 0);
    assert.equal(frame1.sendPage('SUMMARY').busy, 0);
  } finally {
    f0Gate.resolve();
    pollHold.resolve();
  }
});

test('(content): TRANSLATE_VISIBLE filters busy/done before slicing to limit, limit 0 starts no batch, and subframes require IntersectionObserver onScreen', async () => {
  // --- Filtering busy/done before limit & limit === 0 ---
  const h = await setupContentHarness({ initialImages: ['QUEx', 'QUIy', 'QUMz', 'UVQ0', 'UVU1'] });
  h.translateImage(h.imgs[0]);
  h.translateImage(h.imgs[1]);
  await flush();
  assert.equal(h.sendPage('SUMMARY').done, 2);

  const zero = h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' }, limit: 0 });
  assert.equal(zero.queued, 0);
  await flush();
  assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 2, 'limit 0 must not start any job');

  const two = h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' }, limit: 2 });
  assert.equal(two.queued, 2, 'limit 2 applies AFTER filtering out the 2 already-done images');
  await flush();
  assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 4);
  assert.equal(h.sendPage('SUMMARY').done, 4, 'images 3 and 4 translated, image 5 left idle');

  // --- Subframe IntersectionObserver ---
  const sub = await setupContentHarness({ initialImages: ['QUEx', 'QUIy'], subframe: true });
  assert.deepEqual(structuredClone(sub.ioState.options), { root: null, threshold: [0.01] }, 'subframe observes against root viewport with [0.01] threshold');
  assert.equal(sub.ioState.observed.has(sub.imgs[0]), true);
  assert.equal(sub.ioState.observed.has(sub.imgs[1]), true);

  // Default state.onScreen is false before the first IO callback.
  const beforeIo = sub.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' }, limit: 40 });
  assert.equal(beforeIo.queued, 0, 'subframe images are not visible before IO reports them');

  // Zero-width or non-intersecting rect still counts as off-screen.
  sub.fireIntersection([
    { target: sub.imgs[0], isIntersecting: true, intersectionRect: { width: 0, height: 200 } },
    { target: sub.imgs[1], isIntersecting: false, intersectionRect: { width: 200, height: 200 } }
  ]);
  assert.equal(sub.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' }, limit: 40 }).queued, 0);

  // Only img 0 becomes visibly intersecting with positive width and height.
  sub.fireIntersection([
    { target: sub.imgs[0], isIntersecting: true, intersectionRect: { width: 150, height: 200 } }
  ]);
  const afterIo = sub.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' }, limit: 40 });
  assert.equal(afterIo.queued, 1, 'only the intersecting subframe image is queued');
  await flush();
  assert.equal(sub.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1);

  // Removing an image unobserves it in IntersectionObserver.
  sub.imgs[0].isConnected = false;
  sub.runLayout();
  assert.ok(sub.ioState.unobserved.includes(sub.imgs[0]), 'removed image is unobserved');
});

// =============================================================================
// Content: pagehide sends one LEAVE and zero CANCEL_JOB; pageshow persisted rotates page
// =============================================================================

test('(content): pagehide stops locally with one LEAVE and no CANCEL_JOB; pageshow persisted rotates 32-hex page token and re-announces FRAME', async () => {
  const h = await setupContentHarness({ initialImages: ['QUEx', 'QUIy'] });
  assert.ok(h.randomCalls >= 1, 'page token comes from crypto.getRandomValues');

  const firstFrame = h.sentMessages.find(m => m.type === 'FRAME');
  assert.ok(firstFrame, 'startup announces FRAME');
  assert.match(firstFrame.page, /^[a-f0-9]{32}$/);
  assert.ok(typeof firstFrame.since === 'number' && Number.isFinite(firstFrame.since) && firstFrame.since > 0, 'FRAME carries positive finite since');
  const page1 = firstFrame.page;

  // Image 0 is waiting in POLL_JOB (already has a jobId); image 1 is waiting in CREATE_JOB (no jobId yet).
  const pollHold = gate();
  const createHold = gate();
  let createCalls = 0;
  h.setCreateJobHandler(async () => {
    createCalls += 1;
    if (createCalls === 2) await createHold.promise;
  });
  h.setPollHandler(async () => {
    await pollHold.promise;
    return { status: 'running', label: 'working' };
  });

  h.translateImage(h.imgs[0]);
  await flush();
  h.translateImage(h.imgs[1]);
  await flush();
  assert.equal(h.sendPage('SUMMARY').busy, 2);
  assert.equal(h.root.querySelectorAll('.ml-item').filter(el => el.classList.contains('is-busy')).length, 2);
  const created = h.sentMessages.filter(m => m.type === 'CREATE_JOB');
  assert.equal(created.length, 2);
  assert.equal(created[0].page, page1);
  assert.equal(created[1].page, page1);

  // Forged (isTrusted: false) pagehide and pageshow from page scripts are ignored:
  // no LEAVE, no FRAME / token rotation, and running jobs keep running.
  h.dispatchWindow('pagehide', { isTrusted: false, persisted: true });
  h.dispatchWindow('pageshow', { isTrusted: false, persisted: true });
  await flush();
  assert.equal(h.sendPage('SUMMARY').busy, 2, 'forged pagehide must not stop running jobs');
  assert.equal(h.sentMessages.filter(m => m.type === 'LEAVE').length, 0, 'forged pagehide must not send LEAVE');
  assert.equal(h.sentMessages.filter(m => m.type === 'FRAME').length, 1, 'forged pageshow must not rotate page or send FRAME');

  // Trusted pagehide: stops locally without sending CANCEL_JOB, sends exactly one LEAVE { page }.
  h.dispatchWindow('pagehide', { isTrusted: true, persisted: true });
  // A second trusted pagehide for the same page sends no duplicate LEAVE.
  h.dispatchWindow('pagehide', { isTrusted: true, persisted: true });
  // Even if the in-flight CREATE_JOB and POLL_JOB settle right after pagehide, no CANCEL_JOB is sent.
  createHold.resolve();
  pollHold.resolve();
  await flush();

  assert.equal(h.root.querySelectorAll('.ml-item').filter(el => el.classList.contains('is-busy')).length, 0);
  assert.equal(h.sentMessages.filter(m => m.type === 'CANCEL_JOB').length, 0, 'pagehide must not send per-job CANCEL_JOB');
  const leaves = h.sentMessages.filter(m => m.type === 'LEAVE');
  assert.equal(leaves.length, 1, 'pagehide sends at most one LEAVE per page token');
  assert.equal(leaves[0].page, page1);

  // Non-persisted trusted pageshow does NOT rotate page or resend FRAME.
  h.dispatchWindow('pageshow', { isTrusted: true, persisted: false });
  await flush();
  assert.equal(h.sentMessages.filter(m => m.type === 'FRAME').length, 1);

  // Persisted trusted pageshow (bfcache restore) rotates to a new 32-hex page token and sends FRAME with newer since.
  h.dispatchWindow('pageshow', { isTrusted: true, persisted: true });
  await flush();
  const frames = h.sentMessages.filter(m => m.type === 'FRAME');
  assert.equal(frames.length, 2, 'pageshow persisted announces FRAME again');
  const page2 = frames[1].page;
  assert.match(page2, /^[a-f0-9]{32}$/);
  assert.notEqual(page2, page1, 'bfcache restore gets a fresh page token');
  assert.ok(frames[1].since > firstFrame.since, 'bfcache restore advances since');

  // New translation after bfcache restore uses the new page token.
  h.setCreateJobHandler(null);
  h.setPollHandler(async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'ok' }] } }));
  h.translateImage(h.imgs[0]);
  await flush();
  const afterRestore = h.sentMessages.filter(m => m.type === 'CREATE_JOB').at(-1);
  assert.equal(afterRestore.page, page2);
  assert.equal(h.sendPage('SUMMARY').done, 1);
});

// =============================================================================
// Orphan sweep on restart, equal-since WHO, receipt-ordered STOP_ALL,
// subframe IO threshold [0, 0.01], and OPEN_PANEL visible-priority checks
// =============================================================================

test('service worker restart sweeps orphaned jobs from left/closed marks and missing tabs without touching live pages or malformed records', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const stored = { secret: SECRET };
  const sessionStored = {};

  // Worker 1 records a leave mark, then stalls forever on the first full-owners read
  // (simulating worker termination between writing the mark and scanning job:*).
  let leftMarked = false;
  let stalledOnce = false;
  const w1Stalled = gate();
  const w1 = await background({
    stored,
    sessionStored,
    apps: { 8767: app },
    sessionHooks: {
      async beforeSet(values) {
        if (Object.keys(values).some(key => key.startsWith('left:'))) leftMarked = true;
      },
      async beforeGet(keys) {
        if (leftMarked && keys === null && !stalledOnce) {
          stalledOnce = true;
          w1Stalled.resolve();
          await new Promise(() => {});
        }
      }
    }
  });

  // Tab 1: job whose LEAVE stalls mid-cleanup.
  await w1.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
  const leftJob = await w1.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, pageSender(1, 0));
  assert.equal(leftJob.ok, true);

  // Tab 2: live page whose job must survive restart.
  await w1.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(2, 0));
  const liveJob = await w1.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 }, pageSender(2, 0));
  assert.equal(liveJob.ok, true);

  // Tab 3: job with no left/closed mark, whose tab vanishes while worker is down.
  await w1.receive({ type: 'FRAME', page: PAGE_C, since: 1000 }, pageSender(3, 0));
  const deadTabJob = await w1.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUMz', translator: { mode: 'local' }, page: PAGE_C, stopGen: 0 }, pageSender(3, 0));
  assert.equal(deadTabJob.ok, true);

  // Tab 4: job with an active closed mark written before worker died.
  await w1.receive({ type: 'FRAME', page: PAGE_D, since: 1000 }, pageSender(4, 0));
  const closedMarkJob = await w1.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,UVQ0', translator: { mode: 'local' }, page: PAGE_D, stopGen: 0 }, pageSender(4, 0));
  assert.equal(closedMarkJob.ok, true);
  sessionStored['closed:4'] = { at: Date.now() };

  // Malformed job records with non-integer tabId/frameId must be ignored (neither DELETEd nor removed).
  const badTabIdJob = '00000000-0000-4000-8000-000000000098';
  const badFrameIdJob = '00000000-0000-4000-8000-000000000099';
  sessionStored[`job:${badTabIdJob}`] = { tabId: '1', frameId: 0, page: PAGE_A, base: 'http://127.0.0.1:8767', sessionId: app.session };
  sessionStored[`job:${badFrameIdJob}`] = { tabId: 1, frameId: 1.5, page: PAGE_A, base: 'http://127.0.0.1:8767', sessionId: app.session };

  // Trigger LEAVE on worker 1; it writes left:1:0:PAGE_A and then "dies" before sweeping jobs.
  void w1.receive({ type: 'LEAVE', page: PAGE_A }, pageSender(1, 0));
  await w1Stalled.promise;
  assert.ok(sessionStored[`left:1:0:${PAGE_A}`], 'worker 1 wrote the leave mark before dying');
  assert.ok(sessionStored[`job:${leftJob.data.id}`], 'worker 1 did not yet remove the job owner');
  assert.deepEqual(app.deleted, [], 'worker 1 did not yet send DELETE');

  // Worker 2 starts up sharing storage.session; tab 3 no longer exists.
  const w2 = await background({
    stored,
    sessionStored,
    apps: { 8767: app },
    tabGet: async tabId => {
      if (tabId === 3) throw new Error('No tab with id: 3');
      return { id: tabId };
    }
  });

  await waitFor(() =>
    app.deleted.includes(leftJob.data.id) &&
    app.deleted.includes(deadTabJob.data.id) &&
    app.deleted.includes(closedMarkJob.data.id) &&
    sessionStored[`job:${leftJob.data.id}`] === undefined &&
    sessionStored[`job:${deadTabJob.data.id}`] === undefined &&
    sessionStored[`job:${closedMarkJob.data.id}`] === undefined,
    'worker 2 startup sweep of orphaned jobs'
  );
  await flush();

  // Live page's job is untouched and still pollable.
  assert.ok(!app.deleted.includes(liveJob.data.id), 'live job must not be DELETEd');
  assert.ok(sessionStored[`job:${liveJob.data.id}`], 'live job owner stays');
  assert.equal((await w2.receive({ type: 'POLL_JOB', id: liveJob.data.id, page: PAGE_B }, pageSender(2, 0))).ok, true);

  // Malformed records are untouched.
  assert.ok(!app.deleted.includes(badTabIdJob), 'non-integer tabId record not DELETEd');
  assert.ok(!app.deleted.includes(badFrameIdJob), 'non-integer frameId record not DELETEd');
  assert.ok(sessionStored[`job:${badTabIdJob}`], 'non-integer tabId record not removed');
  assert.ok(sessionStored[`job:${badFrameIdJob}`], 'non-integer frameId record not removed');

  // When api.tabs.get is absent, the tab condition is skipped while left/closed marks still sweep.
  const app2 = fakeApp(8767, { paired: [CLIENT_KEY] });
  const jobNoTabsKeep = '00000000-0000-4000-8000-000000000101';
  const jobNoTabsLeft = '00000000-0000-4000-8000-000000000102';
  const noGetSession = {
    'frame:5:0': { page: PAGE_A, since: 1000 },
    [`job:${jobNoTabsKeep}`]: { tabId: 5, frameId: 0, page: PAGE_A, base: 'http://127.0.0.1:8767', sessionId: app2.session },
    [`job:${jobNoTabsLeft}`]: { tabId: 6, frameId: 0, page: PAGE_B, base: 'http://127.0.0.1:8767', sessionId: app2.session },
    [`left:6:0:${PAGE_B}`]: { at: Date.now() }
  };
  await background({ stored, sessionStored: noGetSession, apps: { 8767: app2 }, tabGet: null });
  await waitFor(() => app2.deleted.includes(jobNoTabsLeft) && noGetSession[`job:${jobNoTabsLeft}`] === undefined, 'sweep without tabs.get');
  await flush();
  assert.ok(!app2.deleted.includes(jobNoTabsKeep), 'without tabs.get, unmarked job is not cancelled');
  assert.ok(noGetSession[`job:${jobNoTabsKeep}`], 'without tabs.get, unmarked job owner stays');

  // Concurrent LEAVE / CREATE_JOB / POLL_JOB during startup sweep are harmless.
  const app3 = fakeApp(8767, { paired: [CLIENT_KEY] });
  const raceOrphanId = '00000000-0000-4000-8000-000000000201';
  const raceSession = {
    [`job:${raceOrphanId}`]: { tabId: 7, frameId: 0, page: PAGE_A, base: 'http://127.0.0.1:8767', sessionId: app3.session },
    [`left:7:0:${PAGE_A}`]: { at: Date.now() },
    'frame:8:0': { page: PAGE_B, since: 1000 }
  };
  const w4 = await background({ stored, sessionStored: raceSession, apps: { 8767: app3 } });
  const [raceLeave, raceCreate] = await Promise.all([
    w4.receive({ type: 'LEAVE', page: PAGE_A }, pageSender(7, 0)),
    w4.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 }, pageSender(8, 0))
  ]);
  assert.equal(raceLeave.ok, true);
  assert.equal(raceCreate.ok, true);
  await waitFor(() => app3.deleted.includes(raceOrphanId) && raceSession[`job:${raceOrphanId}`] === undefined, 'concurrent sweep + LEAVE');
  assert.ok(!app3.deleted.includes(raceCreate.data.id), 'concurrently created live job survives sweep');
  assert.equal((await w4.receive({ type: 'POLL_JOB', id: raceCreate.data.id, page: PAGE_B }, pageSender(8, 0))).ok, true);
});

test('worker dying immediately after the first storage write of FRAME replacement (A -> B) keeps B able to create jobs while startup sweep cancels A\'s job', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const stored = { secret: SECRET };
  const sessionStored = {};
  const sender = pageSender(1, 0);

  let armKill = false;
  let killed = false;
  const w1Dead = gate();
  const stallIfKilled = async () => {
    if (!killed) return;
    w1Dead.resolve();
    await new Promise(() => {});
  };
  const w1 = await background({
    stored,
    sessionStored,
    apps: { 8767: app },
    frameHandler: async (tabId, frameId, payload) => {
      if (payload.action === 'WHO') return { page: PAGE_B };
      throw new Error('unexpected');
    },
    sessionHooks: {
      beforeGet: stallIfKilled,
      beforeRemove: stallIfKilled,
      async beforeSet() {
        await stallIfKilled();
        if (armKill) killed = true;
      }
    }
  });

  assert.equal((await w1.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender)).ok, true);
  const jobA = await w1.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
  assert.equal(jobA.ok, true);

  // Arm death right after the very first owners.set of the A -> B replacement turn.
  armKill = true;
  void w1.receive({ type: 'FRAME', page: PAGE_B, since: 2000 }, sender);
  await w1Dead.promise;

  assert.ok(sessionStored[`left:1:0:${PAGE_A}`], 'first write recorded leave mark for A');
  assert.deepEqual(sessionStored['frame:1:0'], { page: PAGE_B, since: 2000 }, 'same write registered B atomically');
  assert.deepEqual(app.deleted, [], 'worker 1 died before cancelling job A');

  // Worker 2 starts sharing storage.session: sweeps job A and accepts CREATE_JOB from B.
  const w2 = await background({ stored, sessionStored, apps: { 8767: app } });
  await waitFor(
    () => app.deleted.includes(jobA.data.id) && sessionStored[`job:${jobA.data.id}`] === undefined,
    'worker 2 startup sweep cancels job A'
  );

  const jobB = await w2.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 }, sender);
  assert.equal(jobB.ok, true, 'B is not treated as left after worker 1 died mid-replacement');
  assert.ok(!app.deleted.includes(jobB.data.id));
  assert.equal((await w2.receive({ type: 'POLL_JOB', id: jobB.data.id, page: PAGE_B }, sender)).ok, true);
});

test('FRAME with another page always asks WHO, trusts WHO over since (clock backwards or late FRAME), falls back to since when WHO has no valid reply, and bounds unresponsive WHO to 2000 ms', async () => {
  const PAGE_E = 'e'.repeat(32);
  const PAGE_F = 'f'.repeat(32);
  const PAGE_0 = '0'.repeat(32);
  const PAGE_1 = '1'.repeat(32);
  const PAGE_2 = '2'.repeat(32);
  const PAGE_3 = '3'.repeat(32);
  const PAGE_4 = '4'.repeat(32);
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const sender = pageSender(1, 0);

  // Register A at since 2000 and give it an owned job.
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_A, since: 2000 }, sender)).ok, true);
  const jobA = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
  assert.equal(jobA.ok, true);

  // Equal since (2000 === 2000): frame answers WHO with B → B replaces A and A's job is cancelled.
  b.tabMessages.length = 0;
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    assert.equal(frameId, 0);
    assert.deepEqual(structuredClone(payload), { type: 'PAGE', action: 'WHO' });
    return { page: PAGE_B };
  });
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_B, since: 2000 }, sender)).ok, true);
  assert.equal(b.tabMessages.filter(m => m.payload.action === 'WHO').length, 1, 'equal since queries WHO once');
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_B, since: 2000 }, 'B replaces A');
  assert.ok(b.sessionStored[`left:1:0:${PAGE_A}`], 'replaced A marked left');
  assert.equal(b.sessionStored[`left:1:0:${PAGE_B}`], undefined, 'active B not marked left');
  assert.ok(app.deleted.includes(jobA.data.id), 'A job DELETEd when B replaces A');
  assert.equal(b.sessionStored[`job:${jobA.data.id}`], undefined);

  const jobB = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 }, sender);
  assert.equal(jobB.ok, true);

  // Equal since (2000 === 2000): frame answers WHO with old page B → incoming C is treated as stale ('page-left').
  b.setFrameHandler(async () => ({ page: PAGE_B }));
  const staleC = await b.receive({ type: 'FRAME', page: PAGE_C, since: 2000 }, sender);
  assert.equal(staleC.ok, false);
  assert.equal(staleC.code, 'page-left');
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_B, since: 2000 }, 'B stays registered');
  assert.ok(b.sessionStored[`left:1:0:${PAGE_C}`], 'stale C marked left');
  assert.ok(!app.deleted.includes(jobB.data.id), 'B job stays intact');

  // Equal since with invalid or unrelated WHO reply → falls back to since (2000 <= 2000), treated as stale ('page-left').
  b.setFrameHandler(async () => ({ page: 'invalid' }));
  const staleD = await b.receive({ type: 'FRAME', page: PAGE_D, since: 2000 }, sender);
  assert.equal(staleD.ok, false);
  assert.equal(staleD.code, 'page-left');
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_B, since: 2000 });
  assert.ok(b.sessionStored[`left:1:0:${PAGE_D}`]);

  b.setFrameHandler(async () => ({ page: PAGE_0 }));
  const stale1 = await b.receive({ type: 'FRAME', page: PAGE_1, since: 2000 }, sender);
  assert.equal(stale1.ok, false);
  assert.equal(stale1.code, 'page-left');
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_B, since: 2000 });
  assert.ok(b.sessionStored[`left:1:0:${PAGE_1}`]);

  // Smaller since (1999 < 2000) and WHO answers prevPage (B) → WHO is asked and incoming E is stale ('page-left').
  b.tabMessages.length = 0;
  b.setFrameHandler(async () => ({ page: PAGE_B }));
  const staleE = await b.receive({ type: 'FRAME', page: PAGE_E, since: 1999 }, sender);
  assert.equal(staleE.ok, false);
  assert.equal(staleE.code, 'page-left');
  assert.equal(b.tabMessages.filter(m => m.payload.action === 'WHO').length, 1, 'since < prevSince still queries WHO');
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_B, since: 2000 }, 'B stays when WHO confirms B');
  assert.ok(b.sessionStored[`left:1:0:${PAGE_E}`], 'stale E marked left');
  assert.ok(!app.deleted.includes(jobB.data.id), 'B job intact');

  // Smaller since (1999 < 2000) but WHO answers sender (F) → clock stepped backwards, F replaces B.
  b.tabMessages.length = 0;
  b.setFrameHandler(async () => ({ page: PAGE_F }));
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_F, since: 1999 }, sender)).ok, true);
  assert.equal(b.tabMessages.filter(m => m.payload.action === 'WHO').length, 1, 'since < prevSince queries WHO');
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_F, since: 1999 }, 'F replaces B when WHO confirms F');
  assert.ok(b.sessionStored[`left:1:0:${PAGE_B}`], 'replaced B marked left');
  assert.equal(b.sessionStored[`left:1:0:${PAGE_F}`], undefined, 'active F not marked left');
  assert.ok(app.deleted.includes(jobB.data.id), 'B job DELETEd when F replaces B');

  const jobF = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUMz', translator: { mode: 'local' }, page: PAGE_F, stopGen: 0 }, sender);
  assert.equal(jobF.ok, true);

  // Larger since (5000 > 1999) but WHO answers prevPage (F) → late FRAME cannot beat the live document ('page-left').
  b.tabMessages.length = 0;
  b.setFrameHandler(async () => ({ page: PAGE_F }));
  const stale2 = await b.receive({ type: 'FRAME', page: PAGE_2, since: 5000 }, sender);
  assert.equal(stale2.ok, false);
  assert.equal(stale2.code, 'page-left');
  assert.equal(b.tabMessages.filter(m => m.payload.action === 'WHO').length, 1, 'since > prevSince queries WHO');
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_F, since: 1999 }, 'F stays when WHO confirms F');
  assert.ok(b.sessionStored[`left:1:0:${PAGE_2}`], 'stale late FRAME marked left despite higher since');
  assert.ok(!app.deleted.includes(jobF.data.id), 'F job intact');

  // Larger since (5000 > 1999) and WHO fails / has no valid reply → falls back to since > prevSince and replaces F.
  b.tabMessages.length = 0;
  b.setFrameHandler(async () => { throw new Error('Receiving end does not exist'); });
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_3, since: 5000 }, sender)).ok, true);
  assert.equal(b.tabMessages.filter(m => m.payload.action === 'WHO').length, 1, 'since > prevSince queries WHO before fallback');
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_3, since: 5000 }, 'fallback since > prevSince replaces F');
  assert.ok(b.sessionStored[`left:1:0:${PAGE_F}`], 'replaced F marked left');
  assert.ok(app.deleted.includes(jobF.data.id), 'F job DELETEd on fallback replace');

  const job3 = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,UVQ0', translator: { mode: 'local' }, page: PAGE_3, stopGen: 0 }, sender);
  assert.equal(job3.ok, true);

  // WHO timeout (equal or higher since) = unverified: changes nothing, marks no leave, cancels no job, returns 'unverified-frame'.
  b.setFrameHandler(() => new Promise(() => {}));
  const started = Date.now();
  const timedOutEqual = await b.receive({ type: 'FRAME', page: PAGE_4, since: 5000 }, sender);
  const elapsed = Date.now() - started;
  assert.equal(timedOutEqual.ok, false);
  assert.equal(timedOutEqual.code, 'unverified-frame');
  assert.ok(elapsed >= 1800 && elapsed < 4000, `unresponsive WHO bounded near 2000 ms (got ${elapsed} ms)`);
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_3, since: 5000 }, 'PAGE_3 stays registered after WHO timeout');
  assert.equal(b.sessionStored[`left:1:0:${PAGE_4}`], undefined, 'timed-out PAGE_4 is NOT marked left');
  assert.equal(b.sessionStored[`left:1:0:${PAGE_3}`], undefined, 'PAGE_3 is NOT marked left');
  assert.ok(!app.deleted.includes(job3.data.id), 'PAGE_3 job intact after WHO timeout');
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_3, since: 5001 }, sender)).ok, true, 'frameTurn remains unblocked');

  // Even with strictly higher since, WHO timeout is still unverified and changes nothing.
  const timedOutHigher = await b.receive({ type: 'FRAME', page: PAGE_4, since: 6000 }, sender);
  assert.equal(timedOutHigher.ok, false);
  assert.equal(timedOutHigher.code, 'unverified-frame');
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_3, since: 5001 }, 'PAGE_3 stays registered on higher-since WHO timeout');
  assert.equal(b.sessionStored[`left:1:0:${PAGE_4}`], undefined, 'PAGE_4 still NOT marked left');
  assert.ok(!app.deleted.includes(job3.data.id), 'PAGE_3 job still intact');

  // Once the frame answers WHO with PAGE_4, retrying FRAME succeeds, replaces PAGE_3, cancels job3, and allows CREATE_JOB.
  b.setFrameHandler(async () => ({ page: PAGE_4 }));
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_4, since: 5000 }, sender)).ok, true);
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_4, since: 5000 }, 'PAGE_4 registers once WHO confirms it');
  assert.ok(b.sessionStored[`left:1:0:${PAGE_3}`], 'replaced PAGE_3 marked left');
  assert.ok(app.deleted.includes(job3.data.id), 'PAGE_3 job cancelled on verified replacement');
  const job4 = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,UVQ0', translator: { mode: 'local' }, page: PAGE_4, stopGen: 0 }, sender);
  assert.equal(job4.ok, true, 'PAGE_4 can create jobs after verified re-registration');

  // Content script answers WHO with { page: pageId } only (no summary), updated on bfcache restore.
  const h = await setupContentHarness({ initialImages: ['QUEx'] });
  const firstFrame = h.sentMessages.find(m => m.type === 'FRAME');
  assert.deepEqual(structuredClone(h.sendPage('WHO')), { page: firstFrame.page });
  h.dispatchWindow('pageshow', { isTrusted: true, persisted: true });
  await flush();
  const secondFrame = h.sentMessages.filter(m => m.type === 'FRAME')[1];
  assert.deepEqual(structuredClone(h.sendPage('WHO')), { page: secondFrame.page });
});

test('per-tab queue serializes TRANSLATE_VISIBLE and STOP_ALL in receipt order (across loadSettings, framesOf and errors) without stopping a later Translate', async () => {
  const pollHold = gate();
  const frame0 = await setupContentHarness({ initialImages: ['QUEx', 'QUIy'] });
  const frame1 = await setupContentHarness({ initialImages: ['QUMz', 'UVQ0'] });
  frame0.setPollHandler(async () => { await pollHold.promise; return { status: 'running', label: 'working' }; });
  frame1.setPollHandler(async () => { await pollHold.promise; return { status: 'running', label: 'working' }; });

  let holdFramesRead = false;
  let holdSettingsPhase = 'none';
  const settings1Seen = gate(), settings1Gate = gate();
  const settings2Seen = gate(), settings2Gate = gate();
  const framesReadSeen = gate(), framesReadGate = gate();
  const b = await background({
    stored: { secret: SECRET },
    localHooks: {
      async beforeGet(keys) {
        if (keys !== 'settings') return;
        if (holdSettingsPhase === 'hold-tv') {
          holdSettingsPhase = 'none';
          settings1Seen.resolve();
          await settings1Gate.promise;
        } else if (holdSettingsPhase === 'hold-stop') {
          holdSettingsPhase = 'none';
          settings2Seen.resolve();
          await settings2Gate.promise;
        }
      }
    },
    sessionHooks: {
      async beforeGet(keys) {
        if (holdFramesRead && keys === null) {
          holdFramesRead = false;
          framesReadSeen.resolve();
          await framesReadGate.promise;
        }
      }
    }
  });
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
  await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));

  const frames = new Map([[0, frame0], [1, frame1]]);
  const delivered = [];
  let failFramesOnce = false;
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (failFramesOnce) throw new Error('Receiving end does not exist');
    if (frameId === undefined) {
      let first = null;
      for (const [id, target] of frames) {
        delivered.push({ frameId: id, action: payload.action });
        const reply = target.deliver(payload);
        if (first === null) first = reply;
      }
      return first;
    }
    delivered.push({ frameId, action: payload.action });
    return frames.get(frameId).deliver(payload);
  });

  const stateActions = frameId => delivered
    .filter(m => m.frameId === frameId && (m.action === 'TRANSLATE_VISIBLE' || m.action === 'STOP_ALL'))
    .map(m => m.action);

  try {
    // (a) TRANSLATE_VISIBLE held in handle()'s loadSettings, STOP_ALL arrives after → STOP_ALL was received
    // before any frame got Translate, so no frame gets Translate; no batch left running.
    b.tabMessages.length = 0;
    delivered.length = 0;
    holdSettingsPhase = 'hold-tv';
    const tvPromise = b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
    await settings1Seen.promise;

    const stopPromise = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await flush();
    assert.equal(b.tabMessages.length, 0, 'STOP_ALL waits in per-tab queue behind TRANSLATE_VISIBLE');

    settings1Gate.resolve();
    const [tvReply, stopReply] = await Promise.all([tvPromise, stopPromise]);
    assert.equal(tvReply.ok, true);
    assert.equal(stopReply.ok, true);
    assert.equal(stopReply.data.busy, 0, 'no batch remains running once STOP_ALL completes');
    assert.deepEqual(stateActions(0), ['STOP_ALL']);
    assert.deepEqual(stateActions(1), ['STOP_ALL']);
    assert.equal(frame0.sendPage('SUMMARY').busy, 0);
    assert.equal(frame1.sendPage('SUMMARY').busy, 0);

    // (b1) STOP_ALL held in handle()'s loadSettings, TRANSLATE_VISIBLE arrives after → Stop finishes first, new Translate batch keeps running.
    b.tabMessages.length = 0;
    delivered.length = 0;
    holdSettingsPhase = 'hold-stop';
    const stopFirst = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await settings2Seen.promise;

    const tvSecond = b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
    await flush();
    assert.equal(b.tabMessages.length, 0, 'TRANSLATE_VISIBLE waits in per-tab queue behind earlier STOP_ALL');

    settings2Gate.resolve();
    const [stopFirstReply, tvSecondReply] = await Promise.all([stopFirst, tvSecond]);
    assert.equal(stopFirstReply.ok, true);
    assert.equal(tvSecondReply.ok, true);
    assert.deepEqual(stateActions(0), ['STOP_ALL', 'TRANSLATE_VISIBLE']);
    assert.deepEqual(stateActions(1), ['STOP_ALL', 'TRANSLATE_VISIBLE']);
    assert.ok(frame0.sendPage('SUMMARY').busy > 0, 'earlier STOP_ALL does not stop later TRANSLATE_VISIBLE on frame 0');
    assert.ok(frame1.sendPage('SUMMARY').busy > 0, 'earlier STOP_ALL does not stop later TRANSLATE_VISIBLE on frame 1');

    // (b2) STOP_ALL held in session scan (cancelMatchingJobs/framesOf), TRANSLATE_VISIBLE arrives after → Stop still runs first and does not stop new batch.
    b.tabMessages.length = 0;
    delivered.length = 0;
    holdFramesRead = true;
    const stopFrames = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await framesReadSeen.promise;

    const tvAfterFrames = b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
    await flush();
    assert.equal(b.tabMessages.filter(m => m.payload.action === 'TRANSLATE_VISIBLE').length, 0, 'TRANSLATE_VISIBLE waits while STOP_ALL is in session scan');

    framesReadGate.resolve();
    const [stopFramesReply, tvAfterFramesReply] = await Promise.all([stopFrames, tvAfterFrames]);
    assert.equal(stopFramesReply.ok, true);
    assert.equal(tvAfterFramesReply.ok, true);
    assert.deepEqual(stateActions(0), ['STOP_ALL', 'TRANSLATE_VISIBLE']);
    assert.deepEqual(stateActions(1), ['STOP_ALL', 'TRANSLATE_VISIBLE']);
    assert.ok(frame0.sendPage('SUMMARY').busy > 0, 'frame 0 new batch survives earlier STOP_ALL held in framesOf');
    assert.ok(frame1.sendPage('SUMMARY').busy > 0, 'frame 1 new batch survives earlier STOP_ALL held in framesOf');

    // A failed turn in the per-tab queue never stalls subsequent commands.
    failFramesOnce = true;
    const failedTurn = await b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
    failFramesOnce = false;
    assert.equal(failedTurn.ok, false);
    assert.equal(failedTurn.code, 'no-page');

    await b.receive({ type: 'FRAME', page: PAGE_C, since: 2000 }, pageSender(1, 0));
    await b.receive({ type: 'FRAME', page: PAGE_D, since: 2000 }, pageSender(1, 1));
    const cleanupStop = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    assert.equal(cleanupStop.ok, true);
    assert.equal(cleanupStop.data.busy, 0);
  } finally {
    settings1Gate.resolve();
    settings2Gate.resolve();
    framesReadGate.resolve();
    pollHold.resolve();
  }
});

test('(content): subframe IntersectionObserver threshold [0.01] matches intersectionRatio >= 0.01 across edge-touch, 0.005, 0.02, 0.005 and 0.5', async () => {
  const sub = await setupContentHarness({ initialImages: ['QUEx'], subframe: true });
  assert.deepEqual(structuredClone(sub.ioState.options), { root: null, threshold: [0.01] });

  // Touching the viewport edge: ratio 0 → not visible.
  sub.fireIntersection([
    { target: sub.imgs[0], isIntersecting: true, intersectionRatio: 0, intersectionRect: { width: 0, height: 200 } }
  ]);
  assert.equal(sub.sendPage('SUMMARY').visible, 0, 'edge-touch (ratio 0) is not visible');

  // 0 → 0.005 (still below 0.01 threshold) → remains not visible.
  sub.fireIntersection([
    { target: sub.imgs[0], isIntersecting: true, intersectionRatio: 0.005, intersectionRect: { width: 1, height: 200 } }
  ]);
  assert.equal(sub.sendPage('SUMMARY').visible, 0, 'ratio 0.005 stays not visible');

  // 0.005 → 0.02 (crosses 0.01 upward) → visible.
  sub.fireIntersection([
    { target: sub.imgs[0], isIntersecting: true, intersectionRatio: 0.02, intersectionRect: { width: 4, height: 200 } }
  ]);
  assert.equal(sub.sendPage('SUMMARY').visible, 1, 'ratio 0.02 becomes visible');

  // 0.02 → 0.005 (crosses 0.01 downward) → no longer visible.
  sub.fireIntersection([
    { target: sub.imgs[0], isIntersecting: true, intersectionRatio: 0.005, intersectionRect: { width: 1, height: 200 } }
  ]);
  assert.equal(sub.sendPage('SUMMARY').visible, 0, 'ratio 0.005 clears visible');

  // 0.005 → 0.5 (crosses 0.01 upward) → visible again.
  sub.fireIntersection([
    { target: sub.imgs[0], isIntersecting: true, intersectionRatio: 0.5, intersectionRect: { width: 100, height: 200 } }
  ]);
  assert.equal(sub.sendPage('SUMMARY').visible, 1, 'ratio 0.5 becomes visible');

  // Staying above threshold (0.5 → 0.8) does not re-fire callback; stays visible.
  const deliveriesBefore = sub.ioState.deliveries;
  sub.fireIntersection([
    { target: sub.imgs[0], isIntersecting: true, intersectionRatio: 0.8, intersectionRect: { width: 160, height: 200 } }
  ]);
  assert.equal(sub.ioState.deliveries, deliveriesBefore, 'same threshold band does not fire callback');
  assert.equal(sub.sendPage('SUMMARY').visible, 1);

  // Scrolling back to touching the edge (0.8 → 0 crosses 0.01 downward) → not visible.
  sub.fireIntersection([
    { target: sub.imgs[0], isIntersecting: true, intersectionRatio: 0, intersectionRect: { width: 0, height: 200 } }
  ]);
  assert.equal(sub.sendPage('SUMMARY').visible, 0, 'scrolling back to edge-touch clears visible');
});

test('OPEN_PANEL ranks strictly by visible count over total count and main-frame preference', async () => {
  const b = await background({ stored: { secret: SECRET } });
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
  await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));

  // Case 1: frame 0 has count 3, visible 0; frame 1 has count 2, visible 2 → frame 1 opens, frame 0 closes.
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    const extra = payload.action === 'OPEN_PANEL' ? { opened: true } : {};
    if (frameId === 0) return { count: 3, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    if (frameId === 1) return { count: 2, visible: 2, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    throw new Error('unexpected frame');
  });
  b.tabMessages.length = 0;
  const res1 = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(res1.ok, true);
  assert.equal(res1.data.opened, true);
  assert.deepEqual(b.tabMessages.filter(m => m.payload.action === 'OPEN_PANEL').map(m => m.frameId), [1]);
  assert.deepEqual(b.tabMessages.filter(m => m.payload.action === 'CLOSE_PANEL').map(m => m.frameId), [0]);

  // Case 2: frame 1 has visible 1, count 10; frame 2 has visible 4, count 4 → frame 2 opens.
  await b.receive({ type: 'FRAME', page: PAGE_C, since: 1000 }, pageSender(1, 2));
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    const extra = payload.action === 'OPEN_PANEL' ? { opened: true } : {};
    if (frameId === 0) return { count: 0, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    if (frameId === 1) return { count: 10, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    if (frameId === 2) return { count: 4, visible: 4, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    throw new Error('unexpected frame');
  });
  b.tabMessages.length = 0;
  const res2 = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(res2.ok, true);
  assert.equal(res2.data.opened, true);
  assert.deepEqual(b.tabMessages.filter(m => m.payload.action === 'OPEN_PANEL').map(m => m.frameId), [2]);
  assert.deepEqual(b.tabMessages.filter(m => m.payload.action === 'CLOSE_PANEL').map(m => m.frameId).sort((a, c) => a - c), [0, 1]);

  // Case 3: all visible 0, frame 0 has count 0, iframe 1 has count 3 → iframe 1 opens.
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    const extra = payload.action === 'OPEN_PANEL' ? { opened: true } : {};
    if (frameId === 0) return { count: 0, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    if (frameId === 1) return { count: 3, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    if (frameId === 2) return { count: 0, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    throw new Error('unexpected frame');
  });
  b.tabMessages.length = 0;
  const res3 = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(res3.ok, true);
  assert.equal(res3.data.opened, true);
  assert.deepEqual(b.tabMessages.filter(m => m.payload.action === 'OPEN_PANEL').map(m => m.frameId), [1], 'iframe with count 3 beats empty frame 0 when all visible are 0');
  assert.deepEqual(b.tabMessages.filter(m => m.payload.action === 'CLOSE_PANEL').map(m => m.frameId).sort((a, c) => a - c), [0, 2]);

  // Case 4: all visible 0, frame 0 has count 2 (> 0), iframe 1 has count 5 → frame 0 opens.
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    const extra = payload.action === 'OPEN_PANEL' ? { opened: true } : {};
    if (frameId === 0) return { count: 2, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    if (frameId === 1) return { count: 5, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    if (frameId === 2) return { count: 10, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    throw new Error('unexpected frame');
  });
  b.tabMessages.length = 0;
  const res4 = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(res4.ok, true);
  assert.equal(res4.data.opened, true);
  assert.deepEqual(b.tabMessages.filter(m => m.payload.action === 'OPEN_PANEL').map(m => m.frameId), [0], 'frame 0 with count > 0 wins when all visible are 0');
  assert.deepEqual(b.tabMessages.filter(m => m.payload.action === 'CLOSE_PANEL').map(m => m.frameId).sort((a, c) => a - c), [1, 2]);

  // Case 5: all visible 0, frame 0 has count 0, iframe 1 count 2 vs iframe 2 count 5 → iframe 2 opens; ties break by frameId.
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    const extra = payload.action === 'OPEN_PANEL' ? { opened: true } : {};
    if (frameId === 0) return { count: 0, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    if (frameId === 1) return { count: 2, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    if (frameId === 2) return { count: 5, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    throw new Error('unexpected frame');
  });
  b.tabMessages.length = 0;
  const res5 = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(res5.ok, true);
  assert.deepEqual(b.tabMessages.filter(m => m.payload.action === 'OPEN_PANEL').map(m => m.frameId), [2]);

  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    const extra = payload.action === 'OPEN_PANEL' ? { opened: true } : {};
    if (frameId === 0) return { count: 0, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    if (frameId === 1) return { count: 3, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    if (frameId === 2) return { count: 3, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
    throw new Error('unexpected frame');
  });
  b.tabMessages.length = 0;
  const res6 = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(res6.ok, true);
  assert.deepEqual(b.tabMessages.filter(m => m.payload.action === 'OPEN_PANEL').map(m => m.frameId), [1], 'equal count with visible 0 breaks tie by lower frameId');

  // Case 6: all visible 0 and all count 0 → frame 0 still wins.
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    const extra = payload.action === 'OPEN_PANEL' ? { opened: true } : {};
    return { count: 0, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0, ...extra };
  });
  b.tabMessages.length = 0;
  const res7 = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(res7.ok, true);
  assert.deepEqual(b.tabMessages.filter(m => m.payload.action === 'OPEN_PANEL').map(m => m.frameId), [0]);
});

test('hanging subframe bounds TRANSLATE_VISIBLE (without leaving or cancelling) and STOP_ALL (cancels owned jobs without leaving)', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
  await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));

  const job1 = await b.receive(
    { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 },
    pageSender(1, 1)
  );
  assert.equal(job1.ok, true);

  b.setFrameHandler((tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (frameId === undefined && payload.action === 'STOP_ALL') {
      return Promise.resolve({ count: 2, busy: 0, done: 1, enabled: true, translatorRejections: 0 });
    }
    if (frameId === 1) return new Promise(() => {});
    if (frameId === 0) {
      if (payload.action === 'SUMMARY') {
        return Promise.resolve({ count: 2, busy: 0, done: 1, enabled: true, translatorRejections: 0 });
      }
      if (payload.action === 'TRANSLATE_VISIBLE') {
        return Promise.resolve({ count: 2, busy: 1, done: 1, queued: 1, enabled: true, translatorRejections: 0 });
      }
    }
    throw new Error(`unexpected frame ${frameId} action ${payload.action}`);
  });

  // TRANSLATE_VISIBLE with hanging subframe 1 finishes within bounded time without leaving frame 1 or cancelling job1.
  b.tabMessages.length = 0;
  const startedTv = Date.now();
  const tvReply = await b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
  const tvElapsed = Date.now() - startedTv;
  assert.equal(tvReply.ok, true);
  assert.equal(tvReply.data.ownedJobs, 1, 'TRANSLATE_VISIBLE reports ownedJobs including hanging subframe job');
  assert.ok(tvElapsed < 7000, `TRANSLATE_VISIBLE finishes within 7000 ms (got ${tvElapsed} ms)`);
  assert.deepEqual(b.sessionStored['frame:1:1'], { page: PAGE_B, since: 1000 });
  assert.equal(b.sessionStored[`left:1:1:${PAGE_B}`], undefined);
  assert.deepEqual(app.deleted, [], 'TRANSLATE_VISIBLE must not cancel hanging subframe job');
  assert.ok(b.sessionStored[`job:${job1.data.id}`]);

  // STOP_ALL with hanging subframe 1 cancels job1 on the app without marking frame 1 left or removing its registration.
  b.tabMessages.length = 0;
  const startedStop = Date.now();
  const stopReply = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
  const stopElapsed = Date.now() - startedStop;
  assert.equal(stopReply.ok, true);
  assert.equal(stopReply.data.ownedJobs, 0, 'STOP_ALL counts ownedJobs after cancelling');
  assert.ok(stopElapsed < 7000, `STOP_ALL finishes within 7000 ms (got ${stopElapsed} ms)`);
  assert.deepEqual(
    b.tabMessages.map(m => ({ frameId: m.frameId, action: m.payload.action })),
    [
      { frameId: undefined, action: 'STOP_ALL' },
      { frameId: 0, action: 'SUMMARY' },
      { frameId: 1, action: 'SUMMARY' }
    ]
  );
  assert.deepEqual(app.deleted, [job1.data.id], 'STOP_ALL must DELETE owned job of hanging subframe');
  assert.equal(b.sessionStored[`job:${job1.data.id}`], undefined, 'cancelled job owner removed');
  assert.deepEqual(b.sessionStored['frame:1:1'], { page: PAGE_B, since: 1000 }, 'hanging subframe stays registered');
  assert.equal(b.sessionStored[`left:1:1:${PAGE_B}`], undefined, 'hanging subframe is not marked left');
});

test('SUMMARY when a subframe hangs returns the summary from responsive frames within bounded time without leaving or cancelling its job', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
  await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));
  const job1 = await b.receive(
    { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 },
    pageSender(1, 1)
  );
  assert.equal(job1.ok, true);

  b.setFrameHandler((tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (frameId === 1) return new Promise(() => {});
    if (frameId === 0 && payload.action === 'SUMMARY') {
      return Promise.resolve({ count: 3, busy: 1, done: 2, enabled: false, translatorRejections: 4 });
    }
    throw new Error(`unexpected frame ${frameId} action ${payload.action}`);
  });

  const started = Date.now();
  const res = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  const elapsed = Date.now() - started;

  assert.equal(res.ok, true);
  assert.ok(elapsed < 7000, `SUMMARY finishes within 7000 ms (got ${elapsed} ms)`);
  assert.deepEqual(structuredClone(res.data), { count: 3, busy: 1, done: 2, enabled: false, translatorRejections: 4, ownedJobs: 1 });
  assert.deepEqual(b.sessionStored['frame:1:1'], { page: PAGE_B, since: 1000 });
  assert.equal(b.sessionStored[`left:1:1:${PAGE_B}`], undefined);
  assert.deepEqual(app.deleted, [], 'SUMMARY must not cancel hanging subframe job');
  assert.ok(b.sessionStored[`job:${job1.data.id}`]);
});

test('PAGE commands report tab-scoped ownedJobs even when main frame reports busy 0 and iframe with owned job hangs, dropping to 0 after STOP_ALL', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
  await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));
  await b.receive({ type: 'FRAME', page: PAGE_C, since: 1000 }, pageSender(2, 0));

  const hangingJob = await b.receive(
    { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 },
    pageSender(1, 1)
  );
  const otherTabJob = await b.receive(
    { type: 'CREATE_JOB', image: 'data:image/png;base64,QUMz', translator: { mode: 'local' }, page: PAGE_C, stopGen: 0 },
    pageSender(2, 0)
  );
  assert.equal(hangingJob.ok, true);
  assert.equal(otherTabJob.ok, true);

  let hangSubframe = true;
  let openPanelOk = true;
  b.setFrameHandler((tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (frameId === undefined && payload.action === 'STOP_ALL') {
      return Promise.resolve({ count: 2, busy: 0, done: 0, enabled: true, translatorRejections: 0 });
    }
    if (frameId === 1 && hangSubframe) return new Promise(() => {});
    if (payload.action === 'OPEN_PANEL') {
      return Promise.resolve({ count: frameId === 0 ? 2 : 0, visible: frameId === 0 ? 2 : 0, busy: 0, done: 0, enabled: openPanelOk, translatorRejections: 0, opened: openPanelOk });
    }
    if (payload.action === 'TRANSLATE_VISIBLE') {
      return Promise.resolve({ count: frameId === 0 ? 2 : 0, visible: frameId === 0 ? 2 : 0, busy: 0, done: 0, queued: 0, enabled: true, translatorRejections: 0 });
    }
    return Promise.resolve({ count: frameId === 0 ? 2 : 0, visible: frameId === 0 ? 2 : 0, busy: 0, done: 0, enabled: openPanelOk, translatorRejections: 0 });
  });

  // Main frame reports busy 0 while hanging iframe holds an owned job -> SUMMARY reports ownedJobs 1 (excluding tab 2's job).
  const sum = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  assert.equal(sum.ok, true);
  assert.equal(sum.data.busy, 0);
  assert.equal(sum.data.ownedJobs, 1);

  // STOP_ALL cancels the hanging iframe's owned job and reports ownedJobs 0 afterwards; tab 2's job stays untouched.
  const stopped = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
  assert.equal(stopped.ok, true);
  assert.equal(stopped.data.busy, 0);
  assert.equal(stopped.data.ownedJobs, 0);
  assert.deepEqual(app.deleted, [hangingJob.data.id]);
  assert.ok(b.sessionStored[`job:${otherTabJob.data.id}`], 'other tab job stays owned');

  // Verify TRANSLATE_VISIBLE and both OPEN_PANEL outcomes (opened:true and opened:false) report ownedJobs.
  hangSubframe = false;
  const afterStop = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  assert.equal(afterStop.ok, true);
  assert.equal(afterStop.data.ownedJobs, 0);

  const job2 = await b.receive(
    { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 1 },
    pageSender(1, 0)
  );
  assert.equal(job2.ok, true);

  const tv = await b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
  assert.equal(tv.ok, true);
  assert.equal(tv.data.ownedJobs, 1);

  const opened = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(opened.ok, true);
  assert.equal(opened.data.opened, true);
  assert.equal(opened.data.ownedJobs, 1);

  openPanelOk = false;
  const declined = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(declined.ok, true);
  assert.equal(declined.data.opened, false);
  assert.equal(declined.data.ownedJobs, 1);

  const stopped2 = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
  assert.equal(stopped2.ok, true);
  assert.equal(stopped2.data.ownedJobs, 0);
});

// =============================================================================
// Per-tab PAGE targeting/queues, required frame registration,
// WHO timeout unverified (covered above), and slow-frame budget deduction
// =============================================================================

test('PAGE commands target message.tabId across active-tab switches, isolate per-tab queues, serialize OPEN_PANEL, and reject bad tabId', async () => {
  const b = await background({ stored: { secret: SECRET }, activeTab: { id: 1 } });
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
  await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(2, 0));

  // (d) Missing or invalid tabId is rejected with code 'action' without queueing or messaging any tab; tabId 0 is accepted.
  b.tabMessages.length = 0;
  for (const action of ['SUMMARY', 'TRANSLATE_VISIBLE', 'STOP_ALL', 'OPEN_PANEL']) {
    for (const badTabId of [undefined, null, -1, -100, 1.5, NaN, Infinity, -Infinity, Number.MAX_SAFE_INTEGER + 1, '1', {}, []]) {
      const reply = await b.receive({ type: 'PAGE', action, tabId: badTabId, translator: { mode: 'local' } }, EXT_SENDER);
      assert.equal(reply.ok, false, `${action} with tabId=${String(badTabId)}`);
      assert.equal(reply.code, 'action', `${action} with tabId=${String(badTabId)}`);
    }
  }
  assert.equal(b.tabMessages.length, 0, 'invalid tabId must never send messages to any tab');

  b.setFrameHandler(async tabId => {
    if (tabId === 0) return { count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 };
    throw new Error('unexpected tab');
  });
  const tab0Sum = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 0 }, EXT_SENDER);
  assert.equal(tab0Sum.ok, true, 'tabId 0 is a valid non-negative safe integer');

  // (a) TRANSLATE_VISIBLE for tab 1 queued behind a slow command on tab 1 still runs on tab 1 after active tab switches to tab 2.
  const slowSeen = gate(), slowGate = gate();
  b.setFrameHandler(async (tabId, frameId, payload) => {
    if (tabId === 1 && payload.action === 'STOP_ALL') {
      slowSeen.resolve();
      await slowGate.promise;
    }
    return { count: 2, visible: 2, busy: 0, done: 0, queued: payload.action === 'TRANSLATE_VISIBLE' ? 2 : 0, enabled: true, translatorRejections: 0 };
  });
  b.tabMessages.length = 0;
  b.tabQueries.length = 0;
  try {
    const firstCmd = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await slowSeen.promise;

    const queuedTv = b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
    await flush();

    // User switches the active tab to tab 2 while tab 1's TRANSLATE_VISIBLE is waiting in the queue.
    b.setActiveTab({ id: 2 });
    slowGate.resolve();
    const [firstReply, tvReply] = await Promise.all([firstCmd, queuedTv]);
    assert.equal(firstReply.ok, true);
    assert.equal(tvReply.ok, true);
    assert.equal(b.tabQueries.length, 0, 'background must not query the active tab');
    assert.deepEqual(
      b.tabMessages.filter(m => m.payload.action === 'TRANSLATE_VISIBLE').map(m => m.tabId),
      [1],
      'queued TRANSLATE_VISIBLE still targets tab 1'
    );
    assert.equal(b.tabMessages.filter(m => m.tabId === 2).length, 0, 'tab 2 must receive nothing');
  } finally {
    slowGate.resolve();
  }

  // (b) A hanging frame on tab 1 does not delay STOP_ALL on tab 2.
  const tab1HangSeen = gate(), tab1HangGate = gate();
  b.setFrameHandler(async (tabId, frameId, payload) => {
    if (tabId === 1 && payload.action === 'TRANSLATE_VISIBLE') {
      tab1HangSeen.resolve();
      await tab1HangGate.promise;
    }
    return { count: 1, visible: 1, busy: 0, done: 0, queued: 0, enabled: true, translatorRejections: 0 };
  });
  b.tabMessages.length = 0;
  try {
    const tab1Pending = b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
    await tab1HangSeen.promise;

    let tab1Done = false;
    void tab1Pending.then(() => { tab1Done = true; });
    const started = Date.now();
    const tab2Stop = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 2 }, EXT_SENDER);
    const elapsed = Date.now() - started;

    assert.equal(tab2Stop.ok, true);
    assert.ok(elapsed < 1000, `tab 2 STOP_ALL must not wait on tab 1 (got ${elapsed} ms)`);
    assert.equal(tab1Done, false, 'tab 1 command is still pending when tab 2 finishes');
    assert.deepEqual(b.tabMessages.filter(m => m.tabId === 2).map(m => m.payload.action), ['STOP_ALL', 'SUMMARY']);

    // Closing tab 1 drops its Map entry while its in-flight turn still finishes cleanly.
    b.fireTabRemoved(1);
    tab1HangGate.resolve();
    const tab1Reply = await tab1Pending;
    assert.equal(tab1Reply.ok, true);
  } finally {
    tab1HangGate.resolve();
  }

  // (c) Two consecutive OPEN_PANEL commands for the same tab run sequentially:
  //     exactly one frame ends open, and the last OPEN_PANEL winner never gets a late CLOSE_PANEL.
  const bPanel = await background({ stored: { secret: SECRET } });
  const frame0 = await setupContentHarness({ initialImages: ['QUEx', 'QUIy'] });
  const frame1 = await setupContentHarness({ initialImages: ['QUMz', 'UVQ0', 'UVU1'], subframe: true });
  // Initially frame 1 has 1 visible image (< frame 0's 2 visible) so OPEN_PANEL #1 picks frame 0.
  frame1.fireIntersection([
    { target: frame1.imgs[0], isIntersecting: true, intersectionRect: { width: 200, height: 200 } }
  ]);
  await bPanel.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(3, 0));
  await bPanel.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(3, 1));

  const close1Seen = gate(), close1Gate = gate();
  let holdFirstClose = true;
  const frames = new Map([[0, frame0], [1, frame1]]);
  const delivered = [];
  bPanel.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 3);
    if (frameId === 1 && payload.action === 'CLOSE_PANEL' && holdFirstClose) {
      holdFirstClose = false;
      close1Seen.resolve();
      await close1Gate.promise;
    }
    delivered.push({ frameId, action: payload.action });
    return frames.get(frameId).deliver(payload);
  });

  try {
    const open1 = bPanel.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 3 }, EXT_SENDER);
    await close1Seen.promise;

    // Frame 1 scrolls all 3 images into view (beating frame 0's 2) right before the second OPEN_PANEL click.
    frame1.fireIntersection([
      { target: frame1.imgs[1], isIntersecting: true, intersectionRect: { width: 200, height: 200 } },
      { target: frame1.imgs[2], isIntersecting: true, intersectionRect: { width: 200, height: 200 } }
    ]);
    const countBeforeSecond = delivered.length;
    const open2 = bPanel.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 3 }, EXT_SENDER);
    await flush();
    assert.equal(delivered.length, countBeforeSecond, 'second OPEN_PANEL must wait until first OPEN_PANEL finishes');

    close1Gate.resolve();
    const [r1, r2] = await Promise.all([open1, open2]);
    assert.equal(r1.ok, true);
    assert.equal(r2.ok, true);

    assert.equal(frame1.root.querySelector('.ml-panel').hidden, false, 'second OPEN_PANEL winner (frame 1) stays open');
    assert.equal(frame0.root.querySelector('.ml-panel').hidden, true, 'first OPEN_PANEL winner (frame 0) is closed');
    const lastOpenIdx = delivered.findLastIndex(e => e.action === 'OPEN_PANEL');
    assert.equal(delivered[lastOpenIdx].frameId, 1);
    assert.equal(
      delivered.slice(lastOpenIdx + 1).some(e => e.frameId === 1 && e.action === 'CLOSE_PANEL'),
      false,
      'last OPEN_PANEL winner must not receive a later CLOSE_PANEL'
    );
  } finally {
    close1Gate.resolve();
  }
});

test('CREATE_JOB requires frame registration, content script re-registers once on unregistered or failed FRAME, and recovers after A -> B lost FRAME', async () => {
  // Part (a): Worker 1 "dies" BEFORE the first storage write of FRAME -> Worker 2 rejects CREATE_JOB with 'unregistered' and never POSTs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const stored = { secret: SECRET };
    const sessionStored = {};
    const sender = pageSender(1, 1);
    const setBlocked = gate();

    const w1 = await background({
      stored,
      sessionStored,
      apps: { 8767: app },
      sessionHooks: {
        async beforeSet(values) {
          if ('frame:1:1' in values) {
            setBlocked.resolve();
            await new Promise(() => {});
          }
        }
      }
    });

    void w1.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);
    await setBlocked.promise;
    assert.equal(sessionStored['frame:1:1'], undefined, 'worker 1 died before writing frame:1:1');

    const w2 = await background({ stored, sessionStored, apps: { 8767: app } });
    const res = await w2.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
    assert.equal(res.ok, false);
    assert.equal(res.code, 'unregistered');
    assert.equal(app.posted.length, 0, 'app must not receive POST for unregistered frame');

    // Contrast: when frame:1:1 exists with another page (PAGE_B), PAGE_A still gets 'page-left' (not 'unregistered').
    assert.equal((await w2.receive({ type: 'FRAME', page: PAGE_B, since: 2000 }, sender)).ok, true);
    const wrongPage = await w2.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
    assert.equal(wrongPage.ok, false);
    assert.equal(wrongPage.code, 'page-left');
    assert.equal(app.posted.length, 0);
  }

  // Part (b1): Content script getting 'unregistered' on CREATE_JOB re-registers once (same page & since) and retries CREATE_JOB once.
  {
    let createCalls = 0;
    const h = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'FRAME' || msg.type === 'LEAVE' || msg.type === 'CANCEL_JOB') return { ok: true, data: {} };
        if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 0 } };
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'CREATE_JOB') {
          createCalls += 1;
          if (createCalls === 1) return { ok: false, code: 'unregistered', error: 'unregistered', posted: false };
          return { ok: true, data: { id: '00000000-0000-4000-8000-000000000001', status: 'queued' } };
        }
        if (msg.type === 'POLL_JOB') {
          return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        }
        return { ok: false, error: 'unexpected' };
      }
    });

    h.translateImage(h.imgs[0]);
    await flush();
    const frames = h.sentMessages.filter(m => m.type === 'FRAME');
    const creates = h.sentMessages.filter(m => m.type === 'CREATE_JOB');
    assert.equal(frames.length, 2, 'initial FRAME + one retry FRAME on unregistered');
    assert.equal(frames[1].page, frames[0].page, 'retry keeps same page token');
    assert.equal(frames[1].since, frames[0].since, 'retry keeps same since');
    assert.equal(creates.length, 2, 'initial CREATE_JOB + one retry CREATE_JOB');
    assert.equal(h.sendPage('SUMMARY').done, 1);
  }

  // Part (b2): Content script whose startup FRAME failed (e.g. 'unverified-frame') re-registers once before CREATE_JOB and succeeds.
  {
    let frameCalls = 0;
    const h = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'FRAME') {
          frameCalls += 1;
          if (frameCalls === 1) return { ok: false, code: 'unverified-frame', error: 'unverified' };
          return { ok: true, data: {} };
        }
        if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 0 } };
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'CREATE_JOB') return { ok: true, data: { id: '00000000-0000-4000-8000-000000000002', status: 'queued' } };
        if (msg.type === 'POLL_JOB') {
          return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        }
        return { ok: true, data: {} };
      }
    });

    h.translateImage(h.imgs[0]);
    await flush();
    const frames = h.sentMessages.filter(m => m.type === 'FRAME');
    const creates = h.sentMessages.filter(m => m.type === 'CREATE_JOB');
    assert.equal(frames.length, 2, 'failed startup FRAME triggers one re-registration before CREATE_JOB');
    assert.equal(frames[1].page, frames[0].page);
    assert.equal(frames[1].since, frames[0].since);
    assert.equal(creates.length, 1);
    assert.equal(h.sendPage('SUMMARY').done, 1);
  }

  // Part (b3): Persistent 'unregistered' or persistent FRAME error stops after one retry (no loop), and pagehide stops retry.
  {
    const hUnreg = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'FRAME' || msg.type === 'LEAVE' || msg.type === 'CANCEL_JOB') return { ok: true, data: {} };
        if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 0 } };
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'CREATE_JOB') return { ok: false, code: 'unregistered', error: 'still unregistered', posted: false };
        return { ok: false, error: 'unexpected' };
      }
    });
    hUnreg.translateImage(hUnreg.imgs[0]);
    await flush();
    assert.equal(hUnreg.sentMessages.filter(m => m.type === 'FRAME').length, 2, 'at most one retry FRAME');
    assert.equal(hUnreg.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 2, 'at most one retry CREATE_JOB');
    assert.equal(hUnreg.root.querySelector('.ml-toolbar').className, 'ml-toolbar is-error');

    const hBadFrame = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'FRAME') return { ok: false, code: 'unverified-frame', error: 'still unverified' };
        if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 0 } };
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        return { ok: true, data: {} };
      }
    });
    hBadFrame.translateImage(hBadFrame.imgs[0]);
    await flush();
    assert.equal(hBadFrame.sentMessages.filter(m => m.type === 'FRAME').length, 2, 'startup + one retry FRAME only');
    assert.equal(hBadFrame.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0, 'no CREATE_JOB when retry FRAME fails');
    assert.equal(hBadFrame.root.querySelector('.ml-toolbar').className, 'ml-toolbar is-error');

    const createGate = gate(), createSeen = gate();
    const hLeft = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'FRAME' || msg.type === 'LEAVE' || msg.type === 'CANCEL_JOB') return { ok: true, data: {} };
        if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 0 } };
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'CREATE_JOB') {
          createSeen.resolve();
          await createGate.promise;
          return { ok: false, code: 'unregistered', error: 'unregistered', posted: false };
        }
        return { ok: true, data: {} };
      }
    });
    hLeft.translateImage(hLeft.imgs[0]);
    await createSeen.promise;
    hLeft.dispatchWindow('pagehide', { isTrusted: true, persisted: true });
    createGate.resolve();
    await flush();
    assert.equal(hLeft.sentMessages.filter(m => m.type === 'FRAME').length, 1, 'no retry FRAME after pagehide');
    assert.equal(hLeft.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1, 'no retry CREATE_JOB after pagehide');
  }

  // Part (c): Key still holds page A after navigation A -> B when B's initial FRAME was lost -> B re-registers via WHO and translates.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const stored = { secret: SECRET };
    const sessionStored = {};
    const sender = pageSender(1, 1);

    // Worker 1 registers A and creates jobA; then Worker 1 stalls before writing B's replacement FRAME.
    let killOnB = false;
    const w1Dead = gate();
    const w1 = await background({
      stored,
      sessionStored,
      apps: { 8767: app },
      sessionHooks: {
        async beforeSet(values) {
          if (killOnB && 'frame:1:1' in values) {
            w1Dead.resolve();
            await new Promise(() => {});
          }
        }
      }
    });
    assert.equal((await w1.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender)).ok, true);
    const jobA = await w1.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
    assert.equal(jobA.ok, true);

    killOnB = true;
    let w2 = null;
    let pageB = null;
    let pageBToken = null;
    w1.setFrameHandler(async (tabId, frameId, payload) => {
      if (tabId === 1 && frameId === 1 && payload.action === 'WHO') {
        if (pageB) return pageB.deliver(payload);
        if (pageBToken) return { page: pageBToken };
      }
      throw new Error('unexpected WHO');
    });

    pageB = await setupContentHarness({
      initialImages: ['QUIy'],
      sendMessageHandler: async msg => {
        if (!w2) {
          if (msg.type === 'FRAME') {
            pageBToken = msg.page;
            void w1.receive(msg, sender);
            await w1Dead.promise;
            throw new Error('The message port closed before a response was received.');
          }
          if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
          return { ok: false, code: 'extension', error: 'worker stopped' };
        }
        const reply = await w2.receive(msg, sender);
        if (msg.type === 'POLL_JOB' && reply.ok) {
          return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        }
        return reply;
      }
    });

    assert.ok(pageBToken, 'page B attempted startup FRAME');
    assert.deepEqual(sessionStored['frame:1:1'], { page: PAGE_A, since: 1000 }, 'frame:1:1 still holds old page A after Worker 1 died');

    // Worker 2 comes up sharing storage.session and routes WHO/PAGE to pageB.
    w2 = await background({
      stored,
      sessionStored,
      apps: { 8767: app },
      frameHandler: async (tabId, frameId, payload) => {
        if (tabId === 1 && frameId === 1) return pageB.deliver(payload);
        throw new Error('Receiving end does not exist');
      }
    });

    // User translates an image on B: B re-registers (WHO confirms B), replaces A, cancels jobA, and translates.
    pageB.translateImage(pageB.imgs[0]);
    await waitFor(() => pageB.sendPage('SUMMARY').done === 1, 'page B re-registration and translation');

    assert.equal(sessionStored['frame:1:1'].page, pageBToken, 'frame:1:1 now holds B');
    assert.ok(sessionStored[`left:1:1:${PAGE_A}`], 'old page A marked left');
    assert.ok(app.deleted.includes(jobA.data.id), 'old page A job cancelled when B replaced A');
    assert.equal(app.posted.length, 2, 'app received POST for B after verified re-registration');

    // Popup SUMMARY / STOP_ALL for tab 1 now reaches iframe B.
    const popupSum = await w2.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
    assert.equal(popupSum.ok, true);
    assert.equal(popupSum.data.done, 1);
  }
});

test('slow frame in TRANSLATE_VISIBLE consumes its sent limit so later frames receive SUMMARY only and total queued stays <= 40', async () => {
  const b = await background({ stored: { secret: SECRET } });
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
  await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));

  // Subcase 1: Frame 0 responds after 5.5 s (past 5 s timeout) and queues the full sent limit (40).
  // Frame 1 must receive SUMMARY only (never TRANSLATE_VISIBLE), keeping total queued <= 40.
  let frame0Queued = 0;
  let frame1Queued = 0;
  const lateFrame0Done = gate();
  b.setFrameHandler((tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (frameId === 0 && payload.action === 'TRANSLATE_VISIBLE') {
      return new Promise(resolve => {
        const timer = setTimeout(() => {
          liveTimers.delete(timer);
          frame0Queued += payload.limit;
          lateFrame0Done.resolve();
          resolve({ count: 40, visible: 40, busy: payload.limit, done: 0, queued: payload.limit, enabled: true, translatorRejections: 0 });
        }, 5500);
        liveTimers.add(timer);
      });
    }
    if (frameId === 1) {
      if (payload.action === 'TRANSLATE_VISIBLE') {
        frame1Queued += payload.limit;
        return Promise.resolve({ count: 20, visible: 20, busy: payload.limit, done: 0, queued: payload.limit, enabled: true, translatorRejections: 0 });
      }
      if (payload.action === 'SUMMARY') {
        return Promise.resolve({ count: 20, visible: 20, busy: 0, done: 0, enabled: true, translatorRejections: 0 });
      }
    }
    throw new Error(`unexpected frame ${frameId} action ${payload.action}`);
  });

  b.tabMessages.length = 0;
  const tvReply = await b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
  await lateFrame0Done.promise;

  assert.equal(tvReply.ok, true);
  assert.equal(tvReply.data.count, 20);
  assert.equal(b.tabMessages.filter(m => m.frameId === 1 && m.payload.action === 'TRANSLATE_VISIBLE').length, 0, 'frame 1 must not receive TRANSLATE_VISIBLE after frame 0 timed out');
  assert.equal(b.tabMessages.filter(m => m.frameId === 1 && m.payload.action === 'SUMMARY').length, 1, 'frame 1 still receives SUMMARY');
  assert.equal(frame0Queued, 40);
  assert.equal(frame1Queued, 0);
  assert.ok(frame0Queued + frame1Queued <= 40, `total queued (${frame0Queued + frame1Queued}) must stay <= 40`);

  // Subcase 2: Unreachable frame 0 does NOT consume budget -> frame 1 receives TRANSLATE_VISIBLE with full limit 40.
  await b.receive({ type: 'FRAME', page: PAGE_C, since: 1000 }, pageSender(2, 0));
  await b.receive({ type: 'FRAME', page: PAGE_D, since: 1000 }, pageSender(2, 1));
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 2);
    if (frameId === 0) throw new Error('Receiving end does not exist');
    if (frameId === 1 && payload.action === 'TRANSLATE_VISIBLE') {
      return { count: 15, visible: 15, busy: 15, done: 0, queued: 15, enabled: true, translatorRejections: 0 };
    }
    throw new Error(`unexpected frame ${frameId} action ${payload.action}`);
  });
  b.tabMessages.length = 0;
  const unreachableReply = await b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 2, translator: { mode: 'local' } }, EXT_SENDER);
  assert.equal(unreachableReply.ok, true);
  const f1Tv = b.tabMessages.find(m => m.tabId === 2 && m.frameId === 1 && m.payload.action === 'TRANSLATE_VISIBLE');
  assert.ok(f1Tv, 'unreachable frame 0 must not deduct from remaining budget');
  assert.equal(f1Tv.payload.limit, 40);
});

// =============================================================================
// Broadcast STOP_ALL + owned job cancel, left-first check in
// registerFrame, cancel on owners.set failure, and OPEN_PANEL confirmation
// =============================================================================

test('STOP_ALL broadcasts to unregistered frames, cancels owned jobs of hanging frames without leaving them, and ignores duplicate STOP_ALL or already-cancelled job errors', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });

  // Tab 1: frame 0 registered (responsive), frame 1 registered (hanging, has owned job),
  // frame 2 NOT registered (no frame:1:2 in session storage, alive with a running job).
  // Tab 2: frame 0 registered with an owned job that must survive tab 1's STOP_ALL.
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
  await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));
  await b.receive({ type: 'FRAME', page: PAGE_C, since: 1000 }, pageSender(2, 0));

  const hangingJob = await b.receive(
    { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 },
    pageSender(1, 1)
  );
  const otherTabJob = await b.receive(
    { type: 'CREATE_JOB', image: 'data:image/png;base64,QUMz', translator: { mode: 'local' }, page: PAGE_C, stopGen: 0 },
    pageSender(2, 0)
  );
  assert.equal(hangingJob.ok, true);
  assert.equal(otherTabJob.ok, true);

  // Unregistered frame 2 starts translating (simulating a frame whose FRAME was not registered yet,
  // or whose job background already cancelled so CANCEL_JOB returns code 'job').
  const pollHold = gate();
  const unregisteredFrame = await setupContentHarness({
    initialImages: ['UVQ0'],
    sendMessageHandler: async msg => {
      if (msg.type === 'FRAME') return { ok: true, data: {} };
      if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 0 } };
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
      if (msg.type === 'CREATE_JOB') return { ok: true, data: { id: hangingJob.data.id, status: 'queued' } };
      if (msg.type === 'POLL_JOB') {
        await pollHold.promise;
        return { ok: false, code: 'job', error: 'Không tìm thấy tác vụ của trang này.' };
      }
      if (msg.type === 'CANCEL_JOB') {
        // Background already deleted the job owner in step (b) -> returns code 'job'.
        return { ok: false, code: 'job', error: 'Không tìm thấy tác vụ của trang này.' };
      }
      return { ok: true, data: {} };
    }
  });
  assert.equal(b.sessionStored['frame:1:2'], undefined, 'frame 2 is NOT registered in session storage');

  const frame0 = await setupContentHarness({ initialImages: ['QUEx'] });
  unregisteredFrame.translateImage(unregisteredFrame.imgs[0]);
  await flush();
  assert.equal(unregisteredFrame.sendPage('SUMMARY').busy, 1, 'unregistered frame has a busy job');

  const broadcastTargets = [];
  b.setFrameHandler((tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (frameId === undefined) {
      // Tab-wide broadcast delivers to every live frame in tab 1, including unregistered frame 2.
      broadcastTargets.push({ frameId: 0, action: payload.action }, { frameId: 2, action: payload.action });
      const r0 = frame0.deliver(payload);
      unregisteredFrame.deliver(payload);
      return Promise.resolve(r0);
    }
    if (frameId === 1) return new Promise(() => {});
    if (frameId === 0) return Promise.resolve(frame0.deliver(payload));
    throw new Error(`unexpected frame ${frameId}`);
  });

  try {
    b.tabMessages.length = 0;
    const stopReply = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    assert.equal(stopReply.ok, true);
    assert.equal(stopReply.data.busy, 0);

    // (i) Hanging frame 1's owned job is DELETEd without marking frame 1 left or dropping its registration.
    assert.deepEqual(app.deleted, [hangingJob.data.id], 'app receives DELETE for hanging subframe job');
    assert.equal(b.sessionStored[`job:${hangingJob.data.id}`], undefined, 'hanging job owner removed');
    assert.deepEqual(b.sessionStored['frame:1:1'], { page: PAGE_B, since: 1000 }, 'hanging frame 1 registration kept');
    assert.equal(b.sessionStored[`left:1:1:${PAGE_B}`], undefined, 'no left mark for hanging frame 1');
    assert.ok(b.sessionStored[`job:${otherTabJob.data.id}`], 'other tab job is untouched');

    // (ii) Unregistered frame 2 received STOP_ALL via broadcast without frameId and stopped cleanly.
    assert.ok(b.tabMessages.some(m => m.tabId === 1 && m.frameId === undefined && m.payload.action === 'STOP_ALL'));
    assert.ok(broadcastTargets.some(t => t.frameId === 2 && t.action === 'STOP_ALL'));
    assert.equal(unregisteredFrame.sendPage('SUMMARY').busy, 0, 'unregistered frame stopped');
    assert.ok(unregisteredFrame.sentMessages.some(m => m.type === 'CANCEL_JOB'));

    // Release delayed POLL_JOB (returning 'job') and send a duplicate STOP_ALL: both are harmless, no error shown.
    pollHold.resolve();
    await flush();
    const repeat = unregisteredFrame.sendPage('STOP_ALL');
    assert.equal(repeat.busy, 0);
    assert.equal(unregisteredFrame.root.querySelector('.ml-toolbar').className, 'ml-toolbar', 'already-cancelled job error must not show on toolbar');
  } finally {
    pollHold.resolve();
  }
});

test('late FRAME from an already-left page or closed tab fails with page-left before WHO/since, keeping newer registration and jobs intact', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const sender = pageSender(1, 0); // no documentId

  // A registered at since 2000; clock steps backwards so B registers at since 1000 after WHO confirms B.
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_A, since: 2000 }, sender)).ok, true);
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(payload.action, 'WHO');
    return { page: PAGE_B };
  });
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, sender)).ok, true);
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_B, since: 1000 });
  assert.ok(b.sessionStored[`left:1:0:${PAGE_A}`], 'A has active left mark');

  // B owns a live job; seed a leftover job record for A to verify only A's own jobs get cancelled.
  const jobB = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 }, sender);
  assert.equal(jobB.ok, true);
  const leftoverJobA = '00000000-0000-4000-8000-000000000777';
  b.sessionStored[`job:${leftoverJobA}`] = { tabId: 1, frameId: 0, documentId: null, page: PAGE_A, base: 'http://127.0.0.1:8767', sessionId: app.session };

  // Subcase 1: late FRAME of A (since 2000 > B's 1000) arrives when WHO throws an error.
  b.tabMessages.length = 0;
  b.setFrameHandler(async () => { throw new Error('Receiving end does not exist'); });
  const lateOnErr = await b.receive({ type: 'FRAME', page: PAGE_A, since: 2000 }, sender);
  assert.equal(lateOnErr.ok, false);
  assert.equal(lateOnErr.code, 'page-left');
  assert.equal(b.tabMessages.filter(m => m.payload.action === 'WHO').length, 0, 'WHO must not be asked for already-left sender');
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_B, since: 1000 }, 'B registration untouched');
  assert.equal(b.sessionStored[`left:1:0:${PAGE_B}`], undefined, 'B must not be marked left');
  assert.ok(!app.deleted.includes(jobB.data.id), 'B job must not be DELETEd');
  assert.ok(b.sessionStored[`job:${jobB.data.id}`], 'B job owner stays');
  assert.ok(app.deleted.includes(leftoverJobA), 'sender A own leftover job is DELETEd');
  assert.equal(b.sessionStored[`job:${leftoverJobA}`], undefined, 'sender A leftover job owner removed');

  // Subcase 2: late FRAME of A arrives when WHO would return an invalid or unrelated page token.
  for (const weirdReply of [{ page: 'not-a-valid-token' }, { page: PAGE_C }]) {
    b.tabMessages.length = 0;
    b.setFrameHandler(async () => weirdReply);
    const lateWeird = await b.receive({ type: 'FRAME', page: PAGE_A, since: 2000 }, sender);
    assert.equal(lateWeird.ok, false);
    assert.equal(lateWeird.code, 'page-left');
    assert.equal(b.tabMessages.filter(m => m.payload.action === 'WHO').length, 0);
    assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_B, since: 1000 });
    assert.equal(b.sessionStored[`left:1:0:${PAGE_B}`], undefined);
    assert.ok(!app.deleted.includes(jobB.data.id));
  }
  assert.equal((await b.receive({ type: 'POLL_JOB', id: jobB.data.id, page: PAGE_B }, sender)).ok, true, 'B job remains pollable');

  // Subcase 3: closed tab rejects late FRAME with page-left before WHO and cancels only sender's leftover job.
  b.fireTabRemoved(2);
  await waitFor(() => Boolean(b.sessionStored['closed:2']), 'closed:2 mark');
  const closedLeftover = '00000000-0000-4000-8000-000000000888';
  b.sessionStored[`job:${closedLeftover}`] = { tabId: 2, frameId: 0, documentId: null, page: PAGE_D, base: 'http://127.0.0.1:8767', sessionId: app.session };
  b.tabMessages.length = 0;
  const closedReply = await b.receive({ type: 'FRAME', page: PAGE_D, since: 1000 }, pageSender(2, 0));
  assert.equal(closedReply.ok, false);
  assert.equal(closedReply.code, 'page-left');
  assert.equal(b.tabMessages.filter(m => m.payload.action === 'WHO').length, 0);
  assert.equal(b.sessionStored['frame:2:0'], undefined);
  assert.ok(app.deleted.includes(closedLeftover));
  assert.equal(b.sessionStored[`job:${closedLeftover}`], undefined);
});

test('createJob DELETEs the accepted job immediately when writing its owner record fails', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({
    stored: { secret: SECRET },
    apps: { 8767: app },
    sessionHooks: {
      async beforeSet(values) {
        if (Object.keys(values).some(key => key.startsWith('job:'))) {
          throw new Error('QuotaExceededError');
        }
      }
    }
  });
  const sender = pageSender(1, 0);
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender)).ok, true);

  // Subcase 1: POST returns 202 with job ID, owners.set throws -> background sends DELETE with exact ID and returns error.
  const first = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
  assert.equal(first.ok, false);
  assert.match(first.error, /QuotaExceededError/);
  assert.equal(app.posted.length, 1);
  assert.deepEqual(app.deleted, [app.posted[0].id], 'app receives DELETE for the exact accepted job ID');
  assert.equal(b.sessionStored[`job:${app.posted[0].id}`], undefined);

  // Subcase 2: DELETE also fails during cleanup -> CREATE_JOB still returns the storage error cleanly.
  app.onDeleteJob = async () => { throw new TypeError('Failed to fetch'); };
  const second = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
  assert.equal(second.ok, false);
  assert.match(second.error, /QuotaExceededError/);
  assert.equal(app.posted.length, 2);
  assert.deepEqual(app.deleted, [app.posted[0].id, app.posted[1].id]);
});

test('OPEN_PANEL sends CLOSE_PANEL to earlier timed-out candidates, skips frames returning opened:false, and returns opened:false without throwing when no frame opens', async () => {
  // Subcase 1: Frame 1 (ranked first: 2 visible) times out on OPEN_PANEL and only runs it after 5.2 s;
  // Frame 0 (1 visible) opens -> Frame 1 receives CLOSE_PANEL after OPEN_PANEL and ends closed.
  {
    const b = await background({ stored: { secret: SECRET } });
    const frame0 = await setupContentHarness({ initialImages: ['QUEx'] });
    const frame1 = await setupContentHarness({ initialImages: ['QUIy', 'QUMz'] });
    await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
    await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));

    const frames = new Map([[0, frame0], [1, frame1]]);
    const frame1Actions = [];
    let frame1Chain = Promise.resolve();
    b.setFrameHandler((tabId, frameId, payload) => {
      assert.equal(tabId, 1);
      if (frameId === 1) {
        // Per-frame FIFO delivery (as Chrome and Firefox deliver messages to one frame in order).
        const run = frame1Chain.then(async () => {
          if (payload.action === 'OPEN_PANEL') {
            await new Promise(resolve => {
              const timer = setTimeout(() => { liveTimers.delete(timer); resolve(); }, 5200);
              liveTimers.add(timer);
            });
          }
          frame1Actions.push(payload.action);
          return frame1.deliver(payload);
        });
        frame1Chain = run.then(() => undefined, () => undefined);
        return run;
      }
      return Promise.resolve(frames.get(frameId).deliver(payload));
    });

    const res = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
    assert.equal(res.ok, true);
    assert.equal(res.data.opened, true);
    assert.equal(frame0.root.querySelector('.ml-panel').hidden, false, 'fallback frame 0 panel stays open');
    assert.equal(frame1.root.querySelector('.ml-panel').hidden, true, 'timed-out frame 1 panel is closed after late OPEN_PANEL');
    assert.deepEqual(frame1Actions, ['SUMMARY', 'OPEN_PANEL', 'CLOSE_PANEL'], 'frame 1 runs CLOSE_PANEL after delayed OPEN_PANEL');
  }

  // Subcase 2: Frame 0 (ranked first on 0-visible tie) has extension disabled (opened:false);
  // Frame 1 (enabled) opens -> Frame 1 is the target and result has opened:true.
  {
    const b = await background({ stored: { secret: SECRET } });
    const disabledMain = await setupContentHarness({ initialImages: [], initialSettings: { enabled: false } });
    const enabledSub = await setupContentHarness({ initialImages: [], initialSettings: { enabled: true } });
    await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(2, 0));
    await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(2, 1));
    const frames = new Map([[0, disabledMain], [1, enabledSub]]);
    b.setFrameHandler(async (tabId, frameId, payload) => frames.get(frameId).deliver(payload));

    const res = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 2 }, EXT_SENDER);
    assert.equal(res.ok, true);
    assert.equal(res.data.opened, true);
    assert.equal(disabledMain.root.querySelector('.ml-panel').hidden, true);
    assert.equal(enabledSub.root.querySelector('.ml-panel').hidden, false);
  }

  // Subcase 3: Every frame has extension disabled -> content.js returns opened:false, background
  // returns summary with opened:false (no error thrown) and no panel opens.
  {
    const b = await background({ stored: { secret: SECRET } });
    const disabledMain = await setupContentHarness({ initialImages: ['QUEx'], initialSettings: { enabled: false } });
    const disabledSub = await setupContentHarness({ initialImages: ['QUIy'], initialSettings: { enabled: false } });
    const direct = disabledMain.sendPage('OPEN_PANEL');
    assert.equal(direct.opened, false);
    assert.equal(disabledMain.root.querySelector('.ml-panel').hidden, true);

    await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(3, 0));
    await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(3, 1));
    const frames = new Map([[0, disabledMain], [1, disabledSub]]);
    b.setFrameHandler(async (tabId, frameId, payload) => frames.get(frameId).deliver(payload));

    const res = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 3 }, EXT_SENDER);
    assert.equal(res.ok, true, 'must not throw no-page when frames answered with opened:false');
    assert.equal(res.data.opened, false);
    assert.equal(res.data.enabled, false);
    assert.equal(disabledMain.root.querySelector('.ml-panel').hidden, true);
    assert.equal(disabledSub.root.querySelector('.ml-panel').hidden, true);
  }
});

// =============================================================================
// Stop mark survival across worker restart, and OPEN_PANEL
// close-on-timeout when no frame opens
// =============================================================================

test('STOP_ALL uses monotonic per-tab stop generation independent of wall clock, sweeps pre-stop jobs across worker restart, keeps post-stop/legacy jobs, and clears stop:<tabId> only on tab close', async () => {
  // Part 1: Worker 1 dies immediately after writing stop:1 = { gen: 1 } -> Worker 2 sweeps pre-stop
  // job (stopGen 0 < 1), leaves post-stop (stopGen 1), legacy/malformed stopGen, and other-tab jobs intact.
  // Second STOP_ALL increments gen to 2 and sweeps freshJob (stopGen 1 < 2) on restart.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const stored = { secret: SECRET };
    const sessionStored = {};

    let killOnStop = false;
    let w1Killed = false;
    const w1Dead = gate();
    const stallW1 = async () => {
      if (!w1Killed) return;
      w1Dead.resolve();
      await new Promise(() => {});
    };
    const w1 = await background({
      stored,
      sessionStored,
      apps: { 8767: app },
      sessionHooks: {
        beforeGet: stallW1,
        beforeRemove: stallW1,
        async beforeSet(values) {
          await stallW1();
          if (killOnStop && 'stop:1' in values) w1Killed = true;
        }
      },
      frameHandler: async (tabId, frameId, payload) => {
        if (w1Killed) {
          w1Dead.resolve();
          await new Promise(() => {});
        }
        if (tabId === 1 && frameId === 1) return new Promise(() => {});
        throw new Error(`unexpected frame ${tabId}:${frameId} ${payload.action}`);
      }
    });

    await w1.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
    await w1.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));
    await w1.receive({ type: 'FRAME', page: PAGE_C, since: 1000 }, pageSender(2, 0));

    const oldJob = await w1.receive(
      { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 },
      pageSender(1, 1)
    );
    const otherTabJob = await w1.receive(
      { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_C, stopGen: 0 },
      pageSender(2, 0)
    );
    assert.equal(oldJob.ok, true);
    assert.equal(otherTabJob.ok, true);
    assert.equal(sessionStored[`job:${oldJob.data.id}`].stopGen, 0, 'createJob records stopGen 0 when no stop mark exists');
    assert.equal('at' in sessionStored[`job:${oldJob.data.id}`], false, 'owner record no longer stores timestamp at');

    // Legacy owner record (without stopGen) and malformed stopGen must not be cancelled by stop:<tabId>.
    const legacyJobId = '00000000-0000-4000-8000-000000000901';
    sessionStored[`job:${legacyJobId}`] = {
      tabId: 1, frameId: 1, documentId: null, page: PAGE_B,
      base: 'http://127.0.0.1:8767', sessionId: app.session
    };
    const badGenJobId = '00000000-0000-4000-8000-000000000904';
    sessionStored[`job:${badGenJobId}`] = {
      tabId: 1, frameId: 1, documentId: null, page: PAGE_B,
      base: 'http://127.0.0.1:8767', sessionId: app.session, stopGen: -1
    };

    // Kill Worker 1 immediately after STOP_ALL commits stop:1 = { gen: 1 }.
    killOnStop = true;
    void w1.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await w1Dead.promise;

    assert.deepEqual(sessionStored['stop:1'], { gen: 1, pending: true }, 'worker 1 persisted stop:1 = { gen: 1, pending: true } before dying');
    assert.equal(w1.tabMessages.filter(m => m.payload.action === 'STOP_ALL').length, 0, 'worker 1 died before broadcasting STOP_ALL');
    assert.deepEqual(app.deleted, [], 'worker 1 died before sending DELETE');

    // A job recorded AFTER the stop mark (owner.stopGen === mark.gen) must not be swept on restart.
    const postStopSeededId = '00000000-0000-4000-8000-000000000902';
    sessionStored[`job:${postStopSeededId}`] = {
      tabId: 1, frameId: 0, documentId: null, page: PAGE_A,
      base: 'http://127.0.0.1:8767', sessionId: app.session,
      stopGen: 1
    };

    // Worker 2 starts sharing storage.session and runs startup sweepOrphanJobs().
    const w2 = await background({ stored, sessionStored, apps: { 8767: app } });
    await waitFor(
      () => app.deleted.includes(oldJob.data.id)
        && sessionStored[`job:${oldJob.data.id}`] === undefined
        && sessionStored['stop:1']?.pending === false,
      'worker 2 startup sweep cancels pre-stop job of unresponsive frame and clears pending stop'
    );
    await flush();

    assert.deepEqual(sessionStored['stop:1'], { gen: 1, pending: false }, 'worker 2 cleared pending after resuming stop');

    assert.deepEqual(app.deleted, [oldJob.data.id], 'only pre-stop job of tab 1 receives DELETE');
    assert.equal(sessionStored[`job:${oldJob.data.id}`], undefined, 'pre-stop job owner removed');
    assert.ok(sessionStored[`job:${postStopSeededId}`], 'post-stop job (stopGen === 1) stays');
    assert.ok(sessionStored[`job:${legacyJobId}`], 'legacy job without stopGen is untouched by stop mark');
    assert.ok(sessionStored[`job:${badGenJobId}`], 'job with negative stopGen is untouched by stop mark');
    assert.ok(sessionStored[`job:${otherTabJob.data.id}`], 'other tab job is untouched');
    assert.deepEqual(sessionStored['frame:1:1'], { page: PAGE_B, since: 1000 }, 'unresponsive frame registration stays');
    assert.equal(sessionStored[`left:1:1:${PAGE_B}`], undefined, 'unresponsive frame is not marked left');

    // A real CREATE_JOB started after STOP_ALL carries stopGen 1 and survives a worker restart.
    const freshJob = await w2.receive(
      { type: 'CREATE_JOB', image: 'data:image/png;base64,QUMz', translator: { mode: 'local' }, page: PAGE_A, stopGen: 1 },
      pageSender(1, 0)
    );
    assert.equal(freshJob.ok, true);
    assert.equal(sessionStored[`job:${freshJob.data.id}`].stopGen, 1, 'job created after STOP_ALL records stopGen 1');

    let killOnStop2 = false;
    let w3Killed = false;
    const w3Dead = gate();
    const stallW3 = async () => {
      if (!w3Killed) return;
      w3Dead.resolve();
      await new Promise(() => {});
    };
    const w3 = await background({
      stored,
      sessionStored,
      apps: { 8767: app },
      sessionHooks: {
        beforeGet: stallW3,
        beforeRemove: stallW3,
        async beforeSet(values) {
          await stallW3();
          if (killOnStop2 && 'stop:1' in values) w3Killed = true;
        }
      },
      frameHandler: async () => {
        if (w3Killed) {
          w3Dead.resolve();
          await new Promise(() => {});
        }
        return new Promise(() => {});
      }
    });
    await flush();

    assert.ok(!app.deleted.includes(freshJob.data.id), 'post-stop job survives subsequent worker restart');
    assert.ok(sessionStored[`job:${freshJob.data.id}`], 'post-stop job owner stays');
    assert.equal((await w3.receive({ type: 'POLL_JOB', id: postStopSeededId, page: PAGE_A }, pageSender(1, 0))).ok, true, 'post-stop job remains pollable');

    // A second STOP_ALL advances stop:1 to { gen: 2, pending: true } and sweeps freshJob on restart.
    killOnStop2 = true;
    void w3.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await w3Dead.promise;
    assert.deepEqual(sessionStored['stop:1'], { gen: 2, pending: true }, 'repeated STOP_ALL increments gen to 2 with pending true');

    await background({ stored, sessionStored, apps: { 8767: app } });
    await waitFor(
      () => app.deleted.includes(freshJob.data.id) && sessionStored[`job:${freshJob.data.id}`] === undefined,
      'worker 4 startup sweep cancels job created before second STOP_ALL'
    );
    await flush();
    assert.ok(!app.deleted.includes(legacyJobId), 'legacy job without stopGen still untouched');
    assert.ok(!app.deleted.includes(badGenJobId), 'malformed stopGen job still untouched');
    assert.ok(!app.deleted.includes(otherTabJob.data.id), 'other tab job still untouched');
  }

  // Part 2: System clock stepped backwards between CREATE_JOB and STOP_ALL (and jumped forward past
  // MARK_TTL before restart) has zero effect; jobs created after STOP_ALL survive regardless of clock.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const stored = { secret: SECRET };
    const sessionStored = {};
    let clock = 1_800_000_000_000; // 10:00:00

    let killOnStop = false;
    let w1Killed = false;
    const w1Dead = gate();
    const stallW1 = async () => {
      if (!w1Killed) return;
      w1Dead.resolve();
      await new Promise(() => {});
    };
    const w1 = await background({
      stored,
      sessionStored,
      apps: { 8767: app },
      now: () => clock,
      sessionHooks: {
        beforeGet: stallW1,
        beforeRemove: stallW1,
        async beforeSet(values) {
          await stallW1();
          if (killOnStop && 'stop:1' in values) w1Killed = true;
        }
      },
      frameHandler: async () => {
        if (w1Killed) {
          w1Dead.resolve();
          await new Promise(() => {});
        }
        return new Promise(() => {});
      }
    });

    await w1.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
    const preStopJob = await w1.receive(
      { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
      pageSender(1, 0)
    );
    assert.equal(preStopJob.ok, true);
    assert.equal(sessionStored[`job:${preStopJob.data.id}`].stopGen, 0);

    // Step wall clock BACKWARDS by 1 hour (09:00:00) before user clicks Stop.
    clock -= 60 * 60 * 1000;
    killOnStop = true;
    void w1.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await w1Dead.promise;
    assert.deepEqual(sessionStored['stop:1'], { gen: 1, pending: true });

    // Worker 2 starts with clock still backwards -> sweeps preStopJob because 1 > 0.
    const w2 = await background({ stored, sessionStored, apps: { 8767: app }, now: () => clock });
    await waitFor(
      () => app.deleted.includes(preStopJob.data.id)
        && sessionStored[`job:${preStopJob.data.id}`] === undefined
        && sessionStored['stop:1']?.pending === false,
      'clock-backwards pre-stop job swept on restart and pending stop cleared'
    );

    // Job created AFTER Stop while clock is backwards carries stopGen 1 and survives restart even after clock jumps +10 hours.
    const postStopJob = await w2.receive(
      { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_A, stopGen: 1 },
      pageSender(1, 0)
    );
    assert.equal(postStopJob.ok, true);
    assert.equal(sessionStored[`job:${postStopJob.data.id}`].stopGen, 1);

    clock += 10 * 60 * 60 * 1000;
    await background({ stored, sessionStored, apps: { 8767: app }, now: () => clock });
    await flush();
    assert.ok(!app.deleted.includes(postStopJob.data.id), 'post-stop job survives restart regardless of clock jump');
    assert.ok(sessionStored[`job:${postStopJob.data.id}`], 'post-stop job owner stays');
  }

  // Part 3: In-flight CREATE_JOB started BEFORE STOP_ALL is cancelled when POST finishes after STOP_ALL;
  // a concurrent CREATE_JOB started AFTER STOP_ALL wrote gen survives STOP_ALL's cancelMatchingJobs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));

    // Subcase A: CREATE_JOB starts (reads stopGen 0), pauses in POST; STOP_ALL increments gen to 1;
    // POST finishes -> createJob re-checks stopGen, DELETEs job, removes owner, returns 'stopped'.
    const postSeen = gate(), postGate = gate();
    let inFlightId = null;
    app.onPostJob = async id => {
      inFlightId = id;
      postSeen.resolve();
      await postGate.promise;
    };
    b.setFrameHandler(async () => ({ count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 }));

    const preFlight = b.receive(
      { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
      pageSender(1, 0)
    );
    await postSeen.promise;

    const stopReply = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    assert.equal(stopReply.ok, true);
    assert.deepEqual(b.sessionStored['stop:1'], { gen: 1, pending: false });

    postGate.resolve();
    const preFlightReply = await preFlight;
    assert.equal(preFlightReply.ok, false);
    assert.equal(preFlightReply.code, 'stopped');
    assert.equal(preFlightReply.stopGen, 1);
    assert.deepEqual(app.deleted, [inFlightId], 'in-flight pre-stop job is DELETEd immediately on POST completion');
    assert.equal(b.sessionStored[`job:${inFlightId}`], undefined, 'in-flight pre-stop owner removed');

    // Subcase B: while STOP_ALL has stop:1 = { gen: 2, pending: true } (paused in
    // broadcastStop), a pre-stop CREATE_JOB (stopGen 1) is rejected with 'stopped' + stopGen 2 before POST
    // (0 new POSTs). A post-stop CREATE_JOB (stopGen 2) succeeds with owner.stopGen 2 and survives STOP_ALL.
    app.onPostJob = null;
    const stopBroadcastSeen = gate(), stopBroadcastGate = gate();
    b.setFrameHandler(async (tabId, frameId, payload) => {
      if (frameId === undefined && payload.action === 'STOP_ALL') {
        assert.equal(payload.stopGen, 2);
        stopBroadcastSeen.resolve();
        await stopBroadcastGate.promise;
      }
      return { count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 };
    });

    try {
      const stop2 = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
      await stopBroadcastSeen.promise;
      assert.deepEqual(b.sessionStored['stop:1'], { gen: 2, pending: true });

      const postedBefore = app.posted.length;
      const duringStop = await b.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_A, stopGen: 1 },
        pageSender(1, 0)
      );
      assert.equal(duringStop.ok, false);
      assert.equal(duringStop.code, 'stopped');
      assert.equal(duringStop.stopGen, 2);
      assert.equal(app.posted.length, postedBefore, 'app must receive 0 POSTs for pre-stop turn (stopGen 1 < 2)');

      stopBroadcastGate.resolve();
      const stop2Reply = await stop2;
      assert.equal(stop2Reply.ok, true);
      assert.deepEqual(b.sessionStored['stop:1'], { gen: 2, pending: false });
      assert.equal(stop2Reply.data.ownedJobs, 0);

      const postStop = await b.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_A, stopGen: 2 },
        pageSender(1, 0)
      );
      assert.equal(postStop.ok, true);
      assert.equal(b.sessionStored[`job:${postStop.data.id}`].stopGen, 2);
      assert.ok(!app.deleted.includes(postStop.data.id), 'job created with current stopGen 2 survives');
    } finally {
      stopBroadcastGate.resolve();
    }
  }

  // Part 4: stop:<tabId> never expires in pruneMarks; tabRemoved(1) deletes stop:1 without touching stop:10 or unrelated keys.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    let clock = 1_800_000_000_000;
    const expiredAt = clock - 5 * 60 * 1000 - 1000;
    const oldStoppedJobId = '00000000-0000-4000-8000-000000000903';
    const sessionStored = {
      'frame:5:0': { page: PAGE_A, since: 1000 },
      [`left:9:0:${PAGE_D}`]: { at: expiredAt },
      'stop:5': { gen: 3 },
      'stop:1': { gen: 1 },
      'stop:10': { gen: 2 },
      stop_other: { at: expiredAt }
    };
    const b = await background({ stored: { secret: SECRET }, sessionStored, apps: { 8767: app }, now: () => clock });
    await flush();

    // Advance clock well past MARK_TTL and trigger pruneMarks via tabRemoved(1).
    clock += 60 * 60 * 1000;
    b.fireTabRemoved(1);
    await waitFor(() => Boolean(sessionStored['closed:1']) && sessionStored['stop:1'] === undefined, 'tab 1 removal cleans stop:1');
    await flush();

    assert.equal(sessionStored[`left:9:0:${PAGE_D}`], undefined, 'expired left mark is pruned');
    assert.deepEqual(sessionStored['stop:5'], { gen: 3 }, 'stop:5 is never pruned by pruneMarks');
    assert.deepEqual(sessionStored['stop:10'], { gen: 2 }, 'tab 10 stop mark untouched when tab 1 closes');
    assert.deepEqual(sessionStored.stop_other, { at: expiredAt }, 'non-stop: key untouched');

    // Even an hour later, stop:5 = { gen: 3 } still sweeps a pre-stop job with stopGen 2 on restart.
    sessionStored[`job:${oldStoppedJobId}`] = {
      tabId: 5, frameId: 0, documentId: null, page: PAGE_A,
      base: 'http://127.0.0.1:8767', sessionId: app.session, stopGen: 2
    };
    await background({ stored: { secret: SECRET }, sessionStored, apps: { 8767: app }, now: () => clock });
    await waitFor(
      () => app.deleted.includes(oldStoppedJobId) && sessionStored[`job:${oldStoppedJobId}`] === undefined,
      'non-expiring stop:5 sweeps job with lower stopGen even after an hour'
    );
  }
});

test('OPEN_PANEL sends CLOSE_PANEL after delayed OPEN_PANEL to a timed-out candidate and returns opened:false when no frame opens', async () => {
  // Frame 1 (ranked first: 2 visible, enabled) times out on OPEN_PANEL and only executes it after 5.2 s;
  // Frame 0 (1 visible, disabled) returns opened:false -> no frame opens, background sends CLOSE_PANEL
  // to timed-out Frame 1 after its delayed OPEN_PANEL, both panels end closed, and popup gets opened:false.
  const b = await background({ stored: { secret: SECRET } });
  const frame0 = await setupContentHarness({ initialImages: ['QUEx'], initialSettings: { enabled: false } });
  const frame1 = await setupContentHarness({ initialImages: ['QUIy', 'QUMz'], initialSettings: { enabled: true } });
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
  await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));

  const frames = new Map([[0, frame0], [1, frame1]]);
  const frame1Actions = [];
  let frame1OpenedLate = false;
  let frame1Chain = Promise.resolve();
  b.setFrameHandler((tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (frameId === 1) {
      // Per-frame FIFO delivery (matching Chrome/Firefox ordering within one frame).
      const run = frame1Chain.then(async () => {
        if (payload.action === 'OPEN_PANEL') {
          await new Promise(resolve => {
            const timer = setTimeout(() => { liveTimers.delete(timer); resolve(); }, 5200);
            liveTimers.add(timer);
          });
        }
        frame1Actions.push(payload.action);
        const reply = frame1.deliver(payload);
        if (payload.action === 'OPEN_PANEL') frame1OpenedLate = reply.opened === true;
        return reply;
      });
      frame1Chain = run.then(() => undefined, () => undefined);
      return run;
    }
    return Promise.resolve(frames.get(frameId).deliver(payload));
  });

  const res = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(res.ok, true);
  assert.equal(res.data.opened, false);
  assert.equal(res.data.enabled, false);
  assert.equal(frame1OpenedLate, true, 'delayed OPEN_PANEL actually opened frame 1 before CLOSE_PANEL arrived');
  assert.equal(frame0.root.querySelector('.ml-panel').hidden, true, 'disabled frame 0 panel stays closed');
  assert.equal(frame1.root.querySelector('.ml-panel').hidden, true, 'timed-out frame 1 panel is closed after delayed OPEN_PANEL');
  assert.deepEqual(frame1Actions, ['SUMMARY', 'OPEN_PANEL', 'CLOSE_PANEL'], 'frame 1 receives CLOSE_PANEL after delayed OPEN_PANEL');
});

test('SUMMARY and STOP_ALL report noFrames with ownedJobs when every frame hangs and tab has an owned job, and no-page when none exist', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const sender = pageSender(1, 0);
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);

  const job = await b.receive(
    { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
    sender
  );
  assert.equal(job.ok, true);

  // Every frame hangs on SUMMARY/TRANSLATE_VISIBLE/OPEN_PANEL (and broadcastStop times out).
  b.setFrameHandler(() => new Promise(() => {}));

  const sum = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  assert.equal(sum.ok, true);
  assert.deepEqual(structuredClone(sum.data), {
    count: 0,
    busy: 0,
    done: 0,
    enabled: false,
    translatorRejections: 0,
    ownedJobs: 1,
    noFrames: true
  });

  // STOP_ALL cancels the owned job (app receives DELETE) and returns ownedJobs: 0, noFrames: true.
  const stopped = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
  assert.equal(stopped.ok, true);
  assert.deepEqual(app.deleted, [job.data.id]);
  assert.equal(b.sessionStored[`job:${job.data.id}`], undefined);
  assert.deepEqual(structuredClone(stopped.data), {
    count: 0,
    busy: 0,
    done: 0,
    enabled: false,
    translatorRejections: 0,
    ownedJobs: 0,
    noFrames: true
  });

  // The remaining no-frame cases do not need the 5 s timeouts: frames that are gone
  // reject at once, which is the same "no frame replied" outcome.
  b.setFrameHandler(() => Promise.reject(new Error('Could not establish connection. Receiving end does not exist.')));
  // TRANSLATE_VISIBLE and OPEN_PANEL fail with no-page when no frame replies.
  const tv = await b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
  assert.equal(tv.ok, false);
  assert.equal(tv.code, 'no-page');
  const op = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
  assert.equal(op.ok, false);
  assert.equal(op.code, 'no-page');

  // With no frames replying and no owned jobs, both SUMMARY and STOP_ALL return no-page.
  const sumAfter = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  assert.equal(sumAfter.ok, false);
  assert.equal(sumAfter.code, 'no-page');
  const stopAfter = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
  assert.equal(stopAfter.ok, false);
  assert.equal(stopAfter.code, 'no-page');
});

test('registerFrame treats incoming FRAME as stale when WHO confirms a third live page C even with higher since', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const sender = pageSender(1, 0);

  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_A, since: 1000 });

  // Late FRAME from B with higher since arrives, while WHO confirms third page C -> rejected with 'page-left'.
  b.setFrameHandler(async () => ({ page: PAGE_C }));
  const regB = await b.receive({ type: 'FRAME', page: PAGE_B, since: 5000 }, sender);
  assert.equal(regB.ok, false);
  assert.equal(regB.code, 'page-left');
  assert.deepEqual(b.sessionStored['frame:1:0'], { page: PAGE_A, since: 1000 }, 'A stays registered when WHO answers C');
  assert.ok(b.sessionStored[`left:1:0:${PAGE_B}`], 'B is marked left');

  const jobB = await b.receive(
    { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 },
    sender
  );
  assert.equal(jobB.ok, false);
  assert.equal(jobB.code, 'page-left');
  assert.deepEqual(app.posted, [], 'app must not receive POST for stale page B');
});

// =============================================================================
// Pending STOP_ALL recovery across restart, ANNOUNCE recovery
// via SUMMARY, subframe OPEN_PANEL IntersectionObserver check, and
// createJob pre-POST stopGen check
// =============================================================================

test('worker restart resumes pending STOP_ALL on live tabs (stopping queued content images, deleting pre-stop jobs, clearing pending) and removes pending mark for closed tabs without broadcasting', async () => {
  // Part 1: Worker 1 dies right after committing stop:1 = { gen: 1, pending: true } (storage and frame sends
  // stalled forever). Worker 2 shares storage.session -> broadcasts STOP_ALL to live frame (halting its 3rd
  // queued image before CREATE_JOB), DELETEs old jobs, and marks stop:1 = { gen: 1, pending: false }.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const stored = { secret: SECRET };
    const sessionStored = {};
    const sender = pageSender(1, 0);

    let killOnStop = false;
    let w1Killed = false;
    const w1Dead = gate();
    const stallW1 = async () => {
      if (!w1Killed) return;
      w1Dead.resolve();
      await new Promise(() => {});
    };
    const w1 = await background({
      stored,
      sessionStored,
      apps: { 8767: app },
      sessionHooks: {
        beforeGet: stallW1,
        beforeRemove: stallW1,
        async beforeSet(values) {
          await stallW1();
          if (killOnStop && 'stop:1' in values) w1Killed = true;
        }
      },
      frameHandler: async () => {
        if (w1Killed) {
          w1Dead.resolve();
          await new Promise(() => {});
        }
        return new Promise(() => {});
      }
    });

    const pollHold = gate();
    let activeWorker = w1;
    const frame0 = await setupContentHarness({
      initialImages: ['QUEx', 'QUIy', 'QUMz'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') {
          await pollHold.promise;
          return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        }
        return activeWorker.receive(msg, sender);
      }
    });

    try {
      // Queue 3 images: 2 workers start CREATE_JOB immediately while image 3 waits in content's batch queue.
      const tvReply = frame0.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } });
      assert.equal(tvReply.queued, 3);
      await waitFor(() => app.posted.length === 2, 'first two batch images posted to app');
      await flush();
      const oldIds = app.posted.map(entry => entry.id);
      assert.equal(frame0.sendPage('SUMMARY').busy, 2);
      assert.ok(sessionStored[`job:${oldIds[0]}`] && sessionStored[`job:${oldIds[1]}`]);

      // Worker 1 records { gen: 1, pending: true } and dies before broadcasting STOP_ALL or deleting jobs.
      killOnStop = true;
      void w1.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
      await w1Dead.promise;

      assert.deepEqual(sessionStored['stop:1'], { gen: 1, pending: true });
      assert.equal(w1.tabMessages.filter(m => m.payload.action === 'STOP_ALL').length, 0);
      assert.deepEqual(app.deleted, []);
      assert.equal(frame0.sendPage('SUMMARY').busy, 2, 'frame did not receive STOP_ALL from dead worker 1');

      // Worker 2 starts sharing storage.session and routes tab 1 broadcasts to live frame0.
      const w2 = await background({
        stored,
        sessionStored,
        apps: { 8767: app },
        frameHandler: async (tabId, frameId, payload) => {
          assert.equal(tabId, 1);
          if (frameId === undefined || frameId === 0) return frame0.deliver(payload);
          throw new Error(`unexpected frame ${frameId}`);
        }
      });
      activeWorker = w2;

      await waitFor(
        () => sessionStored['stop:1']?.pending === false
          && oldIds.every(id => app.deleted.includes(id) && sessionStored[`job:${id}`] === undefined),
        'worker 2 resumes pending STOP_ALL, deletes old jobs, and clears pending'
      );
      pollHold.resolve();
      await flush();

      assert.ok(
        w2.tabMessages.some(m => m.tabId === 1 && m.frameId === undefined && m.payload.action === 'STOP_ALL'),
        'worker 2 broadcast STOP_ALL to tab 1'
      );
      assert.equal(frame0.sendPage('SUMMARY').busy, 0, 'frame stopped after worker 2 broadcast');
      assert.equal(app.posted.length, 2, '3rd image waiting in content queue never posted CREATE_JOB');
      assert.deepEqual(sessionStored['stop:1'], { gen: 1, pending: false }, 'pending cleared while keeping same gen 1');
    } finally {
      pollHold.resolve();
    }
  }

  // Part 2: A new TRANSLATE_VISIBLE arriving right as Worker 2 starts runs AFTER the resumed pending stop
  // via the same per-tab queue (pageTurnFor), so the new batch is never stopped by the resumed STOP_ALL.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const stored = { secret: SECRET };
    const sessionStored = {
      'frame:1:0': { page: PAGE_A, since: 1000 },
      'stop:1': { gen: 1, pending: true }
    };
    const pollHold = gate();
    const frame0 = await setupContentHarness({ initialImages: ['QUEx', 'QUIy'] });
    frame0.setPollHandler(async () => {
      await pollHold.promise;
      return { status: 'running', label: 'working' };
    });

    const delivered = [];
    const w2 = await background({
      stored,
      sessionStored,
      apps: { 8767: app },
      frameHandler: async (tabId, frameId, payload) => {
        assert.equal(tabId, 1);
        delivered.push({ frameId, action: payload.action });
        return frame0.deliver(payload);
      }
    });

    try {
      const tvReply = await w2.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
      assert.equal(tvReply.ok, true);
      await flush();

      const stopIdx = delivered.findIndex(m => m.frameId === undefined && m.action === 'STOP_ALL');
      const tvIdx = delivered.findIndex(m => m.frameId === 0 && m.action === 'TRANSLATE_VISIBLE');
      assert.ok(stopIdx >= 0, 'resumed STOP_ALL was broadcast');
      assert.ok(tvIdx > stopIdx, 'new TRANSLATE_VISIBLE ran strictly after resumed STOP_ALL');
      assert.equal(frame0.sendPage('SUMMARY').busy, 2, 'new Translate batch stays running');
      assert.deepEqual(sessionStored['stop:1'], { gen: 1, pending: false });
    } finally {
      pollHold.resolve();
    }
  }

  // Part 3: Closed tab removes pending stop mark without broadcasting; missing tabs.get treats tab as live.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const stored = { secret: SECRET };
    const closedJobId = '00000000-0000-4000-8000-000000000951';
    const sessionStored = {
      'stop:2': { gen: 1, pending: true },
      [`job:${closedJobId}`]: {
        tabId: 2, frameId: 0, documentId: null, page: PAGE_B,
        base: 'http://127.0.0.1:8767', sessionId: app.session, stopGen: 0
      }
    };

    const wClosed = await background({
      stored,
      sessionStored,
      apps: { 8767: app },
      tabGet: async tabId => {
        if (tabId === 2) throw new Error('No tab with id: 2');
        return { id: tabId };
      },
      frameHandler: async () => ({ count: 0, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0 })
    });

    await waitFor(
      () => sessionStored['stop:2'] === undefined && app.deleted.includes(closedJobId) && sessionStored[`job:${closedJobId}`] === undefined,
      'closed tab pending stop mark removed and orphan job deleted'
    );
    await flush();
    assert.equal(
      wClosed.tabMessages.filter(m => m.tabId === 2 && m.payload.action === 'STOP_ALL').length,
      0,
      'must not broadcast STOP_ALL to a closed tab'
    );

    const noGetSession = { 'stop:3': { gen: 2, pending: true } };
    const wNoGet = await background({
      stored,
      sessionStored: noGetSession,
      apps: { 8767: app },
      tabGet: null,
      frameHandler: async () => ({ count: 0, visible: 0, busy: 0, done: 0, enabled: true, translatorRejections: 0 })
    });
    await waitFor(() => noGetSession['stop:3']?.pending === false, 'without tabs.get pending stop is resumed');
    assert.deepEqual(noGetSession['stop:3'], { gen: 2, pending: false });
    assert.ok(wNoGet.tabMessages.some(m => m.tabId === 3 && m.frameId === undefined && m.payload.action === 'STOP_ALL'));
  }
});

test('SUMMARY broadcasts ANNOUNCE so an unregistered iframe re-registers without CREATE_JOB and appears in the next SUMMARY, live frames re-announce on ANNOUNCE while in-flight FRAME ignores it, and ANNOUNCE revives a pageLeft document with a new token', async () => {
  const b = await background({ stored: { secret: SECRET } });

  const frame0 = await setupContentHarness({
    initialImages: ['QUEx', 'QUIy'],
    sendMessageHandler: async msg => {
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
      return b.receive(msg, pageSender(1, 0));
    }
  });

  // Frame B's initial startup FRAME is rejected with 'unverified-frame' (so frame:1:1 is unregistered).
  let frameBAttempts = 0;
  const frameB = await setupContentHarness({
    initialImages: ['QUMz', 'UVQ0', 'UVU1'],
    sendMessageHandler: async msg => {
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
      if (msg.type === 'FRAME') {
        frameBAttempts += 1;
        if (frameBAttempts === 1) return { ok: false, code: 'unverified-frame', error: 'unverified' };
      }
      return b.receive(msg, pageSender(1, 1));
    }
  });

  assert.ok(b.sessionStored['frame:1:0'], 'main frame 0 registered at startup');
  assert.equal(b.sessionStored['frame:1:1'], undefined, 'iframe B is unregistered after unverified-frame');
  assert.equal(frame0.sentMessages.filter(m => m.type === 'FRAME').length, 1);
  assert.equal(frameB.sentMessages.filter(m => m.type === 'FRAME').length, 1);
  assert.equal(frameB.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0);

  const frames = new Map([[0, frame0], [1, frameB]]);
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (frameId === undefined) {
      let first = null;
      for (const target of frames.values()) {
        const reply = await target.deliver(payload);
        if (first === null) first = reply;
      }
      return first;
    }
    const target = frames.get(frameId);
    if (!target) throw new Error('Receiving end does not exist');
    return target.deliver(payload);
  });

  // First popup SUMMARY broadcasts ANNOUNCE -> iframe B re-sends FRAME without any CREATE_JOB.
  const sum1 = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  assert.equal(sum1.ok, true);
  assert.ok(
    b.tabMessages.some(m => m.tabId === 1 && m.frameId === undefined && m.payload.action === 'ANNOUNCE'),
    'SUMMARY broadcasts ANNOUNCE without frameId'
  );
  await waitFor(() => Boolean(b.sessionStored['frame:1:1']), 'iframe B re-registers after ANNOUNCE');
  await flush();

  assert.equal(frameB.sentMessages.filter(m => m.type === 'FRAME').length, 2, 'unregistered iframe B sent FRAME once on ANNOUNCE');
  assert.equal(frame0.sentMessages.filter(m => m.type === 'FRAME').length, 2, 'live frame 0 re-announces its current page token on ANNOUNCE');
  assert.equal(frameB.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0, 'recovery required zero CREATE_JOB');

  // Next popup SUMMARY includes iframe B's 3 images (2 + 3 = 5) and re-announces live frames cheaply.
  const sum2 = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  assert.equal(sum2.ok, true);
  assert.equal(sum2.data.count, 5, 'subsequent SUMMARY sums frame 0 and recovered iframe B');
  await flush();

  assert.equal(frame0.sentMessages.filter(m => m.type === 'FRAME').length, 3, 'frame 0 re-announces on subsequent ANNOUNCE');
  assert.equal(frameB.sentMessages.filter(m => m.type === 'FRAME').length, 3, 'frame B re-announces on subsequent ANNOUNCE');

  // Content script edge cases: in-flight FRAME and left page both ignore ANNOUNCE.
  const frameGate = gate();
  let directAttempts = 0;
  const inflightFrame = await setupContentHarness({
    initialImages: ['QUEx'],
    sendMessageHandler: async msg => {
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
      if (msg.type === 'FRAME') {
        directAttempts += 1;
        if (directAttempts === 1) {
          await frameGate.promise;
          return { ok: false, code: 'unverified-frame', error: 'unverified' };
        }
        return { ok: false, code: 'unverified-frame', error: 'still unverified' };
      }
      return { ok: true, data: {} };
    }
  });
  try {
    assert.deepEqual(structuredClone(inflightFrame.sendPage('ANNOUNCE')), {});
    await flush();
    assert.equal(inflightFrame.sentMessages.filter(m => m.type === 'FRAME').length, 1, 'in-flight FRAME ignores ANNOUNCE');

    frameGate.resolve();
    await flush();
    assert.deepEqual(structuredClone(inflightFrame.sendPage('ANNOUNCE')), {});
    await flush();
    assert.equal(inflightFrame.sentMessages.filter(m => m.type === 'FRAME').length, 2, 'failed FRAME retries on ANNOUNCE');

    // runtime.onMessage only delivers to a live document, so ANNOUNCE after pagehide
    // revives the page with a fresh page token and announces FRAME once.
    const oldPage = inflightFrame.sentMessages.find(m => m.type === 'FRAME').page;
    inflightFrame.dispatchWindow('pagehide', { isTrusted: true, persisted: true });
    assert.deepEqual(structuredClone(inflightFrame.sendPage('ANNOUNCE')), {});
    await flush();
    const framesAfterRevive = inflightFrame.sentMessages.filter(m => m.type === 'FRAME');
    assert.equal(framesAfterRevive.length, 3, 'ANNOUNCE after pagehide revives and sends FRAME once');
    assert.notEqual(framesAfterRevive[2].page, oldPage, 'revived FRAME carries a fresh page token');
  } finally {
    frameGate.resolve();
  }
});

test('subframe OPEN_PANEL confirms >= 50% visibility via IntersectionObserver, closes panel on < 50% or 1000 ms timeout, main frame does not observe, and background falls back to next frame', async () => {
  // 1. Subframe panel visible >= 50% -> opened true, panel stays open, observer disconnected.
  {
    const sub = await setupContentHarness({
      initialImages: ['QUEx'],
      subframe: true,
      panelIntersection: { isIntersecting: true, intersectionRatio: 0.5 }
    });
    const reply = await sub.sendPage('OPEN_PANEL');
    assert.equal(reply.opened, true);
    assert.equal(sub.root.querySelector('.ml-panel').hidden, false, 'panel stays open at 50% visibility');
    assert.equal(sub.ioInstances.length, 2, 'image observer + panel observer');
    assert.deepEqual(structuredClone(sub.ioInstances[1].options), { root: null, threshold: [0, 0.5] });
    assert.ok(sub.ioInstances[1].observedHistory.includes(sub.root.querySelector('.ml-panel')));
    assert.equal(sub.ioInstances[1].disconnected, true, 'panel observer disconnected after first callback');
  }

  // 2. Subframe panel visible 10% (or isIntersecting false) -> opened false, panel closed, observer disconnected.
  for (const entry of [
    { isIntersecting: true, intersectionRatio: 0.1 },
    { isIntersecting: false, intersectionRatio: 0.9 }
  ]) {
    const sub = await setupContentHarness({
      initialImages: ['QUEx'],
      subframe: true,
      panelIntersection: entry
    });
    const reply = await sub.sendPage('OPEN_PANEL');
    assert.equal(reply.opened, false);
    assert.equal(sub.root.querySelector('.ml-panel').hidden, true, 'panel closed when visibility check fails');
    assert.equal(sub.ioInstances[1].disconnected, true, 'panel observer disconnected on failure');
  }

  // 3. Subframe panel receives no IO callback within 1000 ms -> opened false, panel closed, observer disconnected.
  {
    const sub = await setupContentHarness({
      initialImages: ['QUEx'],
      subframe: true,
      panelIntersection: null
    });
    const started = Date.now();
    const reply = await sub.sendPage('OPEN_PANEL');
    const elapsed = Date.now() - started;
    assert.equal(reply.opened, false);
    assert.ok(elapsed >= 900 && elapsed < 2500, `panel IO timeout bounded near 1000 ms (got ${elapsed} ms)`);
    assert.equal(sub.root.querySelector('.ml-panel').hidden, true, 'panel closed on IO timeout');
    assert.equal(sub.ioInstances[1].disconnected, true, 'panel observer disconnected on timeout');
  }

  // 4. Main frame constructs one IntersectionObserver for image eviction, never observes the panel.
  {
    const main = await setupContentHarness({
      initialImages: ['QUEx'],
      subframe: false,
      withIntersectionObserver: true
    });
    const reply = main.sendPage('OPEN_PANEL');
    assert.equal(typeof reply?.then, 'undefined', 'main frame OPEN_PANEL answers synchronously');
    assert.equal(reply.opened, true);
    assert.equal(main.root.querySelector('.ml-panel').hidden, false);
    const panelEl = main.root.querySelector('.ml-panel');
    assert.equal(
      main.ioInstances.some(io => io.observedHistory.includes(panelEl)),
      false,
      'main frame must not observe panel with IntersectionObserver'
    );
  }

  // 5. End-to-end with background: off-screen subframe (count 3, visible 0, panel 10%) returns opened:false
  // so background falls back to main frame (count 0, visible 0) instead of confirming an invisible panel.
  {
    const b = await background({ stored: { secret: SECRET } });
    const main = await setupContentHarness({ initialImages: [], subframe: false, withIntersectionObserver: true });
    const offscreenSub = await setupContentHarness({
      initialImages: ['QUEx', 'QUIy', 'QUMz'],
      subframe: true,
      panelIntersection: { isIntersecting: true, intersectionRatio: 0.1 }
    });
    await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
    await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));
    const frames = new Map([[0, main], [1, offscreenSub]]);
    b.setFrameHandler(async (tabId, frameId, payload) => {
      assert.equal(tabId, 1);
      return frames.get(frameId).deliver(payload);
    });

    const res = await b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
    assert.equal(res.ok, true);
    assert.equal(res.data.opened, true);
    assert.equal(offscreenSub.root.querySelector('.ml-panel').hidden, true, 'off-screen subframe panel stays closed');
    assert.equal(main.root.querySelector('.ml-panel').hidden, false, 'background falls back to main frame');
  }
});

test('createJob checks stopGen before POST so a STOP_ALL during discover prevents POST /v5/jobs and returns stopped', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const sender = pageSender(1, 0);
  await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);
  b.setFrameHandler(async () => ({ count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 }));

  const healthSeen = gate(), healthGate = gate();
  app.onHealth = async () => {
    healthSeen.resolve();
    await healthGate.promise;
  };

  try {
    // CREATE_JOB carries stopGen = 0, then pauses inside discover() before POST /v5/jobs.
    const createPromise = b.receive(
      { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
      sender
    );
    await healthSeen.promise;

    // STOP_ALL advances stop:1 to gen = 1 while createJob is still before POST.
    const stopReply = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    assert.equal(stopReply.ok, true);
    assert.deepEqual(b.sessionStored['stop:1'], { gen: 1, pending: false });

    healthGate.resolve();
    const createReply = await createPromise;
    assert.equal(createReply.ok, false);
    assert.equal(createReply.code, 'stopped');
    assert.equal(createReply.stopGen, 1);
    assert.deepEqual(app.posted, [], 'app must not receive POST /v5/jobs when stopGen advanced before POST');
    assert.deepEqual(app.deleted, [], 'no job was created so no DELETE was needed');
    assert.equal(Object.keys(b.sessionStored).some(key => key.startsWith('job:')), false);
  } finally {
    healthGate.resolve();
  }
});

// =============================================================================
// Pending stop blocks CREATE_JOB, missing/mismatched frame registration
// sweeps orphan jobs, revive() on runtime.onMessage & start() after missed
// pageshow, and subframe OPEN_PANEL focus after IO with preventScroll
// =============================================================================

// stopGen is bound to the translation turn in content.js rather than
// rejecting by pending; pre-stop turns (stopGen < tab gen) never POST even after pending clears,
// while post-stop turns (stopGen === tab gen) proceed even while pending is still true.
test('pre-stop CREATE_JOB (stopGen < tab gen) is rejected with stopped + stopGen across restart before and after pending clears, post-owners.set cancels when gen advances, and post-stop turns are not blocked by pending', async () => {
  // Part 1: Worker 1 dies right after writing stop:1 = { gen: 1, pending: true }; Worker 2 starts
  // and holds the replayed STOP_ALL (carrying stopGen: 1) before it reaches the frame. An old turn's
  // CREATE_JOB (stopGen: 0) gets 0 POSTs and code 'stopped' + stopGen 1, both while pending is true
  // and after pending flips to false. A new turn with stopGen: 1 succeeds.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const stored = { secret: SECRET };
    const sessionStored = {};
    const sender = pageSender(1, 1);

    let killOnStop = false;
    let w1Killed = false;
    const w1Dead = gate();
    const stallW1 = async () => {
      if (!w1Killed) return;
      w1Dead.resolve();
      await new Promise(() => {});
    };
    const w1 = await background({
      stored,
      sessionStored,
      apps: { 8767: app },
      sessionHooks: {
        beforeGet: stallW1,
        beforeRemove: stallW1,
        async beforeSet(values) {
          await stallW1();
          if (killOnStop && 'stop:1' in values) w1Killed = true;
        }
      },
      frameHandler: async () => {
        if (w1Killed) {
          w1Dead.resolve();
          await new Promise(() => {});
        }
        return new Promise(() => {});
      }
    });

    const reg = await w1.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);
    assert.equal(reg.ok, true);
    assert.deepEqual(structuredClone(reg.data), { stopGen: 0 });

    killOnStop = true;
    void w1.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await w1Dead.promise;
    assert.deepEqual(sessionStored['stop:1'], { gen: 1, pending: true });

    // Worker 2 starts and pauses right as it broadcasts the replayed STOP_ALL (before the frame receives it).
    const replaySeen = gate(), replayGate = gate();
    let replayedStopGen = null;
    const w2 = await background({
      stored,
      sessionStored,
      apps: { 8767: app },
      frameHandler: async (tabId, frameId, payload) => {
        if (tabId === 1 && frameId === undefined && payload.action === 'STOP_ALL') {
          replayedStopGen = payload.stopGen;
          replaySeen.resolve();
          await replayGate.promise;
        }
        return { count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 };
      }
    });

    try {
      await replaySeen.promise;
      assert.equal(replayedStopGen, 1, 'replayed STOP_ALL broadcast carries stopGen: 1');
      assert.deepEqual(sessionStored['stop:1'], { gen: 1, pending: true }, 'replayed STOP_ALL still pending');

      // Old image's CREATE_JOB (stopGen 0) arrives BEFORE the replayed STOP_ALL reaches the frame.
      const staleCreate = await w2.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
        sender
      );
      assert.equal(staleCreate.ok, false);
      assert.equal(staleCreate.code, 'stopped');
      assert.equal(staleCreate.stopGen, 1);
      assert.deepEqual(app.posted, [], 'app must receive 0 POSTs for pre-stop turn while pending');
      assert.equal(Object.keys(sessionStored).some(k => k.startsWith('job:')), false);

      // Finish the replayed STOP_ALL -> pending flips to false.
      replayGate.resolve();
      await waitFor(() => sessionStored['stop:1']?.pending === false, 'worker 2 clears pending stop');

      // Even after pending is false, a late pre-stop CREATE_JOB (stopGen 0) STILL gets 0 POSTs.
      const lateStale = await w2.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
        sender
      );
      assert.equal(lateStale.ok, false);
      assert.equal(lateStale.code, 'stopped');
      assert.equal(lateStale.stopGen, 1);
      assert.deepEqual(app.posted, [], 'app must still receive 0 POSTs for pre-stop turn after pending clears');

      // A new turn started after receiving stopGen 1 succeeds with owner.stopGen === 1.
      const freshCreate = await w2.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_A, stopGen: 1 },
        sender
      );
      assert.equal(freshCreate.ok, true);
      assert.equal(app.posted.length, 1);
      assert.equal(sessionStored[`job:${freshCreate.data.id}`].stopGen, 1);
    } finally {
      replayGate.resolve();
    }
  }

  // Part 2: Post-owners.set check cancels the job if stop:<tab>.gen advanced past message.stopGen
  // during POST, while pending alone (same gen) does NOT reject a post-stop turn.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const sessionStored = { 'stop:1': { gen: 1, pending: false } };
    const b = await background({ stored: { secret: SECRET }, sessionStored, apps: { 8767: app } });
    const sender = pageSender(1, 0);
    const reg = await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);
    assert.equal(reg.ok, true);
    assert.deepEqual(structuredClone(reg.data), { stopGen: 1 });

    let postedId = null;
    app.onPostJob = async id => {
      postedId = id;
      sessionStored['stop:1'] = { gen: 2, pending: true };
    };

    const res = await b.receive(
      { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 1 },
      sender
    );
    assert.equal(res.ok, false);
    assert.equal(res.code, 'stopped');
    assert.equal(res.stopGen, 2);
    assert.deepEqual(app.deleted, [postedId], 'job must be DELETEd when stop:<tab>.gen advances past stopGen after owners.set');
    assert.equal(sessionStored[`job:${postedId}`], undefined, 'job owner must be removed after cancel');

    // A post-stop turn with stopGen 2 succeeds even while stop:1.pending is still true.
    app.onPostJob = null;
    const allowedWhilePending = await b.receive(
      { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_A, stopGen: 2 },
      sender
    );
    assert.equal(allowedWhilePending.ok, true);
    assert.equal(sessionStored[`job:${allowedWhilePending.data.id}`].stopGen, 2);
  }
});

// sweepOrphanJobs checks frame:* keys so a job whose LEAVE mark expired before worker 2 restarted is still DELETEd.
test('sweepOrphanJobs DELETEs orphan jobs when frame registration is missing or mismatched after LEAVE mark expires, while keeping live jobs', async () => {
  // Part 1: LEAVE writes left mark and removes frame:1:1, then worker 1 dies before DELETE;
  // clock advances past 5 min MARK_TTL so left mark expires -> worker 2 still DELETEs via frameState !== 'ok'.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const stored = { secret: SECRET };
    const sessionStored = {};
    let clock = 1_800_000_000_000;

    let leftMarked = false;
    let stalledOnce = false;
    const w1Dead = gate();
    const w1 = await background({
      stored,
      sessionStored,
      apps: { 8767: app },
      now: () => clock,
      sessionHooks: {
        async beforeSet(values) {
          if (Object.keys(values).some(k => k.startsWith('left:'))) leftMarked = true;
        },
        async beforeGet(keys) {
          if (leftMarked && keys === null && !stalledOnce) {
            stalledOnce = true;
            w1Dead.resolve();
            await new Promise(() => {});
          }
        }
      }
    });

    assert.equal((await w1.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 1))).ok, true);
    const orphanJob = await w1.receive(
      { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
      pageSender(1, 1)
    );
    assert.equal(orphanJob.ok, true);

    assert.equal((await w1.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(2, 0))).ok, true);
    const liveJob = await w1.receive(
      { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 },
      pageSender(2, 0)
    );
    assert.equal(liveJob.ok, true);

    void w1.receive({ type: 'LEAVE', page: PAGE_A }, pageSender(1, 1));
    await w1Dead.promise;
    assert.ok(sessionStored[`left:1:1:${PAGE_A}`], 'worker 1 wrote leave mark');
    assert.equal(sessionStored['frame:1:1'], undefined, 'worker 1 removed frame:1:1 before dying');
    assert.ok(sessionStored[`job:${orphanJob.data.id}`], 'orphan job owner still present');
    assert.deepEqual(app.deleted, [], 'worker 1 died before sending DELETE');

    // Advance clock past the 5-minute TTL so the leave mark has expired.
    clock += 6 * 60 * 1000;
    await background({ stored, sessionStored, apps: { 8767: app }, now: () => clock });
    await waitFor(
      () => app.deleted.includes(orphanJob.data.id) && sessionStored[`job:${orphanJob.data.id}`] === undefined,
      'worker 2 sweeps orphan job after expired leave mark because frame:1:1 is missing'
    );
    await flush();

    assert.ok(!app.deleted.includes(liveJob.data.id), 'live page job with matching frame registration survives');
    assert.ok(sessionStored[`job:${liveJob.data.id}`]);
  }

  // Part 2: Direct storage.session state with no left/closed marks: missing frame key and
  // mismatched frame page both trigger DELETE on startup sweep.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const missingFrameJob = '00000000-0000-4000-8000-000000000961';
    const mismatchFrameJob = '00000000-0000-4000-8000-000000000962';
    const sessionStored = {
      [`job:${missingFrameJob}`]: {
        tabId: 3, frameId: 1, documentId: null, page: PAGE_A,
        base: 'http://127.0.0.1:8767', sessionId: app.session, stopGen: 0
      },
      'frame:4:1': { page: PAGE_C, since: 2000 },
      [`job:${mismatchFrameJob}`]: {
        tabId: 4, frameId: 1, documentId: null, page: PAGE_A,
        base: 'http://127.0.0.1:8767', sessionId: app.session, stopGen: 0
      }
    };
    await background({ stored: { secret: SECRET }, sessionStored, apps: { 8767: app } });
    await waitFor(
      () => app.deleted.includes(missingFrameJob)
        && app.deleted.includes(mismatchFrameJob)
        && sessionStored[`job:${missingFrameJob}`] === undefined
        && sessionStored[`job:${mismatchFrameJob}`] === undefined,
      'startup sweep DELETEs jobs with missing or mismatched frame registration'
    );
  }
});

// Without pageshow, SUMMARY/ANNOUNCE and a trusted start() click revive the page with a new token.
test('document restored from bfcache without pageshow revives with a new page token on runtime.onMessage (SUMMARY/ANNOUNCE) and on trusted start() click', async () => {
  // Part 1: Trusted pagehide, NO pageshow; popup sends SUMMARY -> content revives with a fresh
  // page token, sends FRAME, and translating an image succeeds with CREATE_JOB using the new token.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    const sender = pageSender(1, 0);

    const h = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        return b.receive(msg, sender);
      }
    });

    b.setFrameHandler(async (tabId, frameId, payload) => {
      assert.equal(tabId, 1);
      if (frameId === undefined || frameId === 0) return h.deliver(payload);
      throw new Error(`unexpected frame ${frameId}`);
    });

    const page1 = h.sentMessages.find(m => m.type === 'FRAME').page;
    assert.equal(b.sessionStored['frame:1:0'].page, page1);

    // Real pagehide without any subsequent pageshow (page blocked pageshow).
    h.dispatchWindow('pagehide', { isTrusted: true, persisted: true });
    await waitFor(() => b.sessionStored['frame:1:0'] === undefined, 'LEAVE removed frame:1:0');
    await flush();

    // Popup sends SUMMARY (which broadcasts ANNOUNCE and sends SUMMARY) -> content revives once.
    const sum = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
    assert.equal(sum.ok, true);
    await waitFor(() => Boolean(b.sessionStored['frame:1:0']), 'revived content re-registered frame:1:0');
    await flush();

    const frames = h.sentMessages.filter(m => m.type === 'FRAME');
    assert.equal(frames.length, 2, 'revive sends exactly one new FRAME');
    const page2 = frames[1].page;
    assert.match(page2, /^[a-f0-9]{32}$/);
    assert.notEqual(page2, page1, 'revived page gets a fresh 32-hex token');
    assert.ok(frames[1].since > frames[0].since, 'revived page advances since');
    assert.equal(b.sessionStored['frame:1:0'].page, page2);

    // Translating an image succeeds using the new page token.
    h.translateImage(h.imgs[0]);
    await waitFor(() => h.sendPage('SUMMARY').done === 1, 'image translates after revive via SUMMARY');
    const created = h.sentMessages.filter(m => m.type === 'CREATE_JOB').at(-1);
    assert.equal(created.page, page2);
    assert.equal(app.posted.length, 1);
  }

  // Part 2: Trusted pagehide, NO pageshow, NO popup message -> untrusted click does nothing;
  // trusted click on the image's Dịch button calls start() -> revive() rotates page token,
  // sends FRAME, and CREATE_JOB succeeds with the new token.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    const sender = pageSender(1, 0);

    const h = await setupContentHarness({
      initialImages: ['QUIy'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        return b.receive(msg, sender);
      }
    });

    const page1 = h.sentMessages.find(m => m.type === 'FRAME').page;
    h.dispatchWindow('pagehide', { isTrusted: true, persisted: true });
    await waitFor(() => b.sessionStored['frame:1:0'] === undefined, 'LEAVE removed frame:1:0');
    await flush();

    // Untrusted click must not revive or translate.
    const translateBtn = h.root.querySelector('.ml-toolbar').querySelector('button');
    translateBtn.click({ isTrusted: false });
    await flush();
    assert.equal(h.sentMessages.filter(m => m.type === 'FRAME').length, 1, 'untrusted click must not revive');
    assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0);

    // Trusted click on Dịch button revives inside start() and completes translation.
    translateBtn.click({ isTrusted: true });
    await waitFor(() => h.root.querySelectorAll('.ml-segmented').length === 1, 'trusted click translates after missed pageshow');
    await flush();

    const frames = h.sentMessages.filter(m => m.type === 'FRAME');
    assert.equal(frames.length, 2, 'start() revive sends new FRAME');
    const page2 = frames[1].page;
    assert.notEqual(page2, page1);
    assert.equal(b.sessionStored['frame:1:0'].page, page2);
    const created = h.sentMessages.filter(m => m.type === 'CREATE_JOB').at(-1);
    assert.equal(created.page, page2);
    assert.equal(app.posted.length, 1);
  }
});

// panel.open() defers close.focus({ preventScroll: true }) until subframe IO visibility passes.
test('subframe OPEN_PANEL opens without focus while measuring IO, focuses close with preventScroll:true only if passed, never focuses on failure, and main frame uses preventScroll:true', async () => {
  // 1. Subframe passes (>= 50%): zero focus calls while open for measuring, then close.focus({ preventScroll: true }) once.
  {
    const sub = await setupContentHarness({
      initialImages: ['QUEx'],
      subframe: true,
      panelIntersection: null
    });
    const panelEl = sub.root.querySelector('.ml-panel');
    const closeBtn = panelEl.querySelector('.ml-panel-head').querySelector('button');

    const pending = sub.sendPage('OPEN_PANEL');
    assert.equal(panelEl.hidden, false, 'panel is open for IO measurement');
    assert.equal(sub.focusCalls.length, 0, 'opening subframe panel to measure must not call focus()');

    sub.ioInstances[1].callback([{ target: panelEl, isIntersecting: true, intersectionRatio: 0.5 }]);
    const reply = await pending;
    assert.equal(reply.opened, true);
    assert.equal(panelEl.hidden, false);
    assert.equal(sub.focusCalls.length, 1, 'focus called once after IO passes');
    assert.equal(sub.focusCalls[0].node, closeBtn);
    assert.deepEqual(sub.focusCalls[0].options, { preventScroll: true });
  }

  // 2. Subframe fails (< 50%, not intersecting, or timeout): focus is never called.
  for (const entry of [
    { isIntersecting: true, intersectionRatio: 0.1 },
    { isIntersecting: false, intersectionRatio: 0.9 },
    null
  ]) {
    const sub = await setupContentHarness({
      initialImages: ['QUEx'],
      subframe: true,
      panelIntersection: entry
    });
    const reply = await sub.sendPage('OPEN_PANEL');
    assert.equal(reply.opened, false);
    assert.equal(sub.root.querySelector('.ml-panel').hidden, true);
    assert.equal(sub.focusCalls.length, 0, 'failed subframe OPEN_PANEL must never call focus()');
  }

  // 3. Main frame opens synchronously and focuses close with { preventScroll: true }.
  {
    const main = await setupContentHarness({
      initialImages: ['QUEx'],
      subframe: false,
      withIntersectionObserver: true
    });
    const panelEl = main.root.querySelector('.ml-panel');
    const closeBtn = panelEl.querySelector('.ml-panel-head').querySelector('button');
    const reply = main.sendPage('OPEN_PANEL');
    assert.equal(reply.opened, true);
    assert.equal(main.focusCalls.length, 1);
    assert.equal(main.focusCalls[0].node, closeBtn);
    assert.deepEqual(main.focusCalls[0].options, { preventScroll: true });
  }
});

// =============================================================================
// Turn-bound stopGen, per-tab frameTurn + immediate closed:<tab> mark,
// live-document recovery from revoked page token, and host-origin offset in layout/menu
// =============================================================================

// An iframe's pre-stop batch image finishing readImage() keeps its original stopGen
// and is rejected even after the main frame clears pending.
test('pre-stop iframe batch image never POSTs even after main frame clears pending, while post-stop clicks and all stopGen sources advance knownStopGen', async () => {
  // Part 1: Main frame replies to STOP_ALL broadcast immediately while iframe holds broadcast;
  // pending is cleared; iframe's old batch images finish reading -> 0 POSTs + 'stopped';
  // after broadcast updates knownStopGen, clicking Dịch POSTs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });

    const frame0 = await setupContentHarness({
      initialImages: [],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        return b.receive(msg, pageSender(1, 0));
      }
    });

    const decodeGate = gate();
    let holdDecode = true;
    const frame1 = await setupContentHarness({
      initialImages: ['QUEx', 'QUIy'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        return b.receive(msg, pageSender(1, 1));
      }
    });
    frame1.setDecodeHandler(async () => {
      if (holdDecode) await decodeGate.promise;
      return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
    });

    // Second iframe (subframe off-screen so TRANSLATE_VISIBLE queues 0 here) verifies
    // STOP_ALL broadcast alone raises knownStopGen.
    const frame2 = await setupContentHarness({
      initialImages: ['QUMz'],
      subframe: true,
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        return b.receive(msg, pageSender(1, 2));
      }
    });

    const frames = new Map([[0, frame0], [1, frame1], [2, frame2]]);
    let heldStopBroadcast = null;
    b.setFrameHandler(async (tabId, frameId, payload) => {
      assert.equal(tabId, 1);
      if (frameId === undefined) {
        if (payload.action === 'STOP_ALL') {
          // Main frame answers the broadcast immediately; iframes hold it until delivered below.
          heldStopBroadcast = structuredClone(payload);
          return frame0.deliver(payload);
        }
        let first = null;
        for (const target of frames.values()) {
          const reply = await target.deliver(payload);
          if (first === null) first = reply;
        }
        return first;
      }
      const target = frames.get(frameId);
      if (!target) throw new Error('Receiving end does not exist');
      return target.deliver(payload);
    });

    try {
      // Queue batch on tab 1 before Stop: frame1 starts reading its 2 images with captured stopGen 0.
      const tv = await b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
      assert.equal(tv.ok, true);
      await flush();
      assert.equal(frame1.sendPage('SUMMARY').busy, 2);
      assert.equal(app.posted.length, 0);

      // User presses Stop: main frame replies immediately -> pending flips to false while frame1 still holds broadcast.
      const stopReply = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
      assert.equal(stopReply.ok, true);
      assert.deepEqual(b.sessionStored['stop:1'], { gen: 1, pending: false }, 'pending already cleared after main frame replied');
      assert.deepEqual(heldStopBroadcast, { type: 'PAGE', action: 'STOP_ALL', stopGen: 1 });

      // Iframe's old batch images finish reading and send CREATE_JOB (captured stopGen 0) AFTER pending cleared.
      holdDecode = false;
      decodeGate.resolve();
      await waitFor(() => frame1.sendPage('SUMMARY').busy === 0, 'iframe old batch images settled');
      await flush();

      const oldCreates = frame1.sentMessages.filter(m => m.type === 'CREATE_JOB');
      assert.ok(oldCreates.length >= 1 && oldCreates.every(m => m.stopGen === 0), 'pre-stop batch sent stopGen 0');
      assert.equal(app.posted.length, 0, 'app must receive 0 POSTs from pre-stop iframe batch even after pending cleared');
      assert.equal(frame1.root.querySelector('.ml-toolbar').className, 'ml-toolbar', 'stopped image returns to idle without error');

      // Now iframes process the held STOP_ALL broadcast (knownStopGen becomes 1) and user clicks Dịch.
      frame1.deliver(heldStopBroadcast);
      frame2.deliver(heldStopBroadcast);
      await flush();

      frame1.root.querySelector('.ml-toolbar').querySelector('button').click();
      await waitFor(() => frame1.sendPage('SUMMARY').done === 1, 'post-stop click on frame1 translates');
      assert.equal(app.posted.length, 1, 'post-stop click on frame1 POSTs to app');
      assert.equal(frame1.sentMessages.filter(m => m.type === 'CREATE_JOB').at(-1).stopGen, 1);

      frame2.root.querySelector('.ml-toolbar').querySelector('button').click();
      await waitFor(() => frame2.sendPage('SUMMARY').done === 1, 'post-stop click on frame2 translates');
      assert.equal(app.posted.length, 2, 'frame2 learned stopGen 1 solely from STOP_ALL broadcast and POSTed');
      assert.equal(frame2.sentMessages.filter(m => m.type === 'CREATE_JOB').at(-1).stopGen, 1);
    } finally {
      decodeGate.resolve();
    }
  }

  // Part 2: BEGIN_TURN provides the turn's stopGen (ignoring FRAME/stopped/STOP_ALL
  // gens for future turns), retrying CREATE_JOB after 'unregistered' keeps the turn's originally obtained
  // stopGen, and TRANSLATE_VISIBLE uses its command stopGen without calling BEGIN_TURN.
  {
    let beginGen = 2;
    let createMode = 'unregistered-once';
    let createCount = 0;
    const h = await setupContentHarness({
      initialImages: ['QUEx', 'QUIy'],
      sendMessageHandler: async msg => {
        if (msg.type === 'FRAME') return { ok: true, data: { stopGen: 99 } };
        if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: beginGen } };
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        if (msg.type === 'CREATE_JOB') {
          createCount += 1;
          if (createMode === 'unregistered-once' && createCount === 1) {
            beginGen = 6; // A later gen must NOT alter this turn's already-obtained stopGen 2.
            return { ok: false, code: 'unregistered', error: 'unregistered', posted: false };
          }
          if (createMode === 'stopped-with-gen') {
            createMode = 'ok';
            return { ok: false, code: 'stopped', error: 'stopped', stopGen: 9 };
          }
          return { ok: true, data: { id: `00000000-0000-4000-8000-${String(createCount).padStart(12, '0')}`, status: 'queued' } };
        }
        return { ok: true, data: {} };
      }
    });

    // BEGIN_TURN returned { stopGen: 2 } -> first click uses 2, and retry after 'unregistered' still sends 2.
    h.root.querySelector('.ml-toolbar').querySelector('button').click();
    await waitFor(() => h.sendPage('SUMMARY').done === 1, 'first image translated after retry');
    const firstTwoCreates = h.sentMessages.filter(m => m.type === 'CREATE_JOB');
    assert.equal(firstTwoCreates.length, 2);
    assert.equal(firstTwoCreates[0].stopGen, 2, 'BEGIN_TURN supplied stopGen 2 for this turn');
    assert.equal(firstTwoCreates[1].stopGen, 2, 'retry after re-registering keeps turn stopGen 2');

    // Next turn asks BEGIN_TURN fresh (6), receives 'stopped' (9), then next turn asks BEGIN_TURN (9).
    createMode = 'stopped-with-gen';
    h.translateImage(h.imgs[1]);
    await flush();
    const afterRetryCreate = h.sentMessages.filter(m => m.type === 'CREATE_JOB').at(-1);
    assert.equal(afterRetryCreate.stopGen, 6, 'subsequent turn gets fresh stopGen 6 from BEGIN_TURN');

    beginGen = 9;
    h.sendPage('STOP_ALL', { stopGen: 3 });
    h.translateImage(h.imgs[1]);
    await waitFor(() => h.sendPage('SUMMARY').done === 2, 'second image translates with stopGen 9 from BEGIN_TURN');
    assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').at(-1).stopGen, 9);

    // TRANSLATE_VISIBLE uses its command stopGen directly without sending BEGIN_TURN.
    const hBatch = await setupContentHarness({ initialImages: ['QUEx'] });
    hBatch.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' }, stopGen: 11 });
    await waitFor(() => hBatch.sendPage('SUMMARY').done === 1, 'batch translates with stopGen from TRANSLATE_VISIBLE');
    assert.equal(hBatch.sentMessages.filter(m => m.type === 'BEGIN_TURN').length, 0, 'popup batch uses command stopGen directly');
    assert.equal(hBatch.sentMessages.filter(m => m.type === 'CREATE_JOB').at(-1).stopGen, 11);
  }
});

// frameTurn is per-tab and tabRemoved writes closed:<tab> immediately outside the queue.
test('frameTurn is per-tab and tabRemoved writes closed:<tab> immediately outside the queue so a closed tab sends 0 POSTs', async () => {
  // Part 1: Tab A holds frameTurnFor(1) in WHO while tab B closes during CREATE_JOB's discover() ->
  // closed:2 is written immediately and app receives 0 POSTs from tab B.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    const tabA = pageSender(1, 0);
    const tabB = pageSender(2, 0);

    assert.equal((await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, tabA)).ok, true);
    assert.equal((await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, tabB)).ok, true);

    const whoSeen = gate(), whoGate = gate();
    const healthSeen = gate(), healthGate = gate();
    b.setFrameHandler(async (tabId, frameId, payload) => {
      if (tabId === 1 && payload.action === 'WHO') {
        whoSeen.resolve();
        await whoGate.promise;
        return { page: PAGE_A };
      }
      throw new Error(`unexpected frame ${tabId}:${frameId} ${payload.action}`);
    });
    app.onHealth = async () => {
      healthSeen.resolve();
      await healthGate.promise;
    };

    try {
      // Tab A enters frameTurnFor(1) and hangs waiting on WHO.
      let tabAFrameDone = false;
      const tabAFrame = b.receive({ type: 'FRAME', page: PAGE_C, since: 2000 }, tabA).then(res => {
        tabAFrameDone = true;
        return res;
      });
      await whoSeen.promise;

      // Tab B starts CREATE_JOB and pauses inside discover() before POST.
      const tabBCreate = b.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_B, stopGen: 0 },
        tabB
      );
      await healthSeen.promise;

      // Tab B closes while Tab A still holds its WHO turn: closed:2 and frame:2:0 cleanup finish immediately.
      const started = Date.now();
      b.fireTabRemoved(2);
      await waitFor(
        () => Boolean(b.sessionStored['closed:2']) && b.sessionStored['frame:2:0'] === undefined,
        'closed:2 written and frame:2:0 cleaned without waiting on tab A'
      );
      const elapsed = Date.now() - started;
      assert.ok(elapsed < 1000, `tab B close must not wait for tab A WHO (got ${elapsed} ms)`);
      assert.equal(tabAFrameDone, false, 'tab A WHO is still pending when tab B close completes');

      // Release tab B's discover(): sees closed:2 and rejects before POST (0 POSTs).
      healthGate.resolve();
      const createReply = await tabBCreate;
      assert.equal(createReply.ok, false);
      assert.equal(createReply.code, 'page-left');
      assert.equal(app.posted.length, 0, 'app must receive 0 POSTs from closed tab B');

      whoGate.resolve();
      const tabAReply = await tabAFrame;
      assert.equal(tabAReply.ok, false);
      assert.equal(tabAReply.code, 'page-left');
    } finally {
      whoGate.resolve();
      healthGate.resolve();
    }
  }

  // Part 2: Even when tab B ITSELF holds its own frameTurnFor(B) in WHO, tabRemoved(B) still
  // writes closed:B immediately outside frameTurnFor(B) so tab B's in-flight CREATE_JOB sends 0 POSTs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    const tabBMain = pageSender(3, 0);
    const tabBSub = pageSender(3, 1);

    assert.equal((await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, tabBMain)).ok, true);
    assert.equal((await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, tabBSub)).ok, true);

    const whoSeen = gate(), whoGate = gate();
    const healthSeen = gate(), healthGate = gate();
    b.setFrameHandler(async (tabId, frameId, payload) => {
      if (tabId === 3 && frameId === 1 && payload.action === 'WHO') {
        whoSeen.resolve();
        await whoGate.promise;
        return { page: PAGE_B };
      }
      throw new Error(`unexpected frame ${tabId}:${frameId}`);
    });
    app.onHealth = async () => {
      healthSeen.resolve();
      await healthGate.promise;
    };

    try {
      const subFrame = b.receive({ type: 'FRAME', page: PAGE_C, since: 2000 }, tabBSub);
      await whoSeen.promise;

      const mainCreate = b.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
        tabBMain
      );
      await healthSeen.promise;

      const started = Date.now();
      b.fireTabRemoved(3);
      await waitFor(() => Boolean(b.sessionStored['closed:3']), 'closed:3 written outside frameTurnFor(3)');
      const elapsed = Date.now() - started;
      assert.ok(elapsed < 1000, `closed:3 must be written immediately (got ${elapsed} ms)`);

      healthGate.resolve();
      const createReply = await mainCreate;
      assert.equal(createReply.ok, false);
      assert.equal(createReply.code, 'page-left');
      assert.equal(app.posted.length, 0, 'app must receive 0 POSTs from closed tab 3');

      whoGate.resolve();
      await subFrame;
      await waitFor(() => b.sessionStored['frame:3:0'] === undefined && b.sessionStored['frame:3:1'] === undefined, 'tab 3 frames cleaned after WHO');
    } finally {
      whoGate.resolve();
      healthGate.resolve();
    }
  }
});

// A live document whose page token was revoked self-recovers via SUMMARY mismatch or CREATE_JOB page-left.
test('live document whose page token was revoked self-recovers via SUMMARY (ANNOUNCE force) and via CREATE_JOB page-left without looping', async () => {
  // Part 1: A misses both pagehide and pageshow, B registers replacing A (left:A), A returns:
  // SUMMARY -> A replies page A != B -> A receives ANNOUNCE force -> FRAME(A) gets 'page-left' ->
  // A revives with fresh token -> FRAME(new) succeeds (WHO confirms new) -> clicking Dịch POSTs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    const sender = pageSender(1, 0);

    const frameA = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        return b.receive(msg, sender);
      }
    });

    const pageA = frameA.sentMessages.find(m => m.type === 'FRAME').page;
    assert.equal(b.sessionStored['frame:1:0'].page, pageA);

    // B replaces A while A is in bfcache without receiving pagehide/pageshow.
    b.setFrameHandler(async (tabId, frameId, payload) => {
      if (payload.action === 'WHO') return { page: PAGE_B };
      throw new Error(`unexpected ${payload.action}`);
    });
    const regB = await b.receive({ type: 'FRAME', page: PAGE_B, since: Date.now() + 1000 }, sender);
    assert.equal(regB.ok, true);
    assert.equal(b.sessionStored['frame:1:0'].page, PAGE_B);
    assert.ok(b.sessionStored[`left:1:0:${pageA}`], 'page A is marked left');

    // A is live again (no pagehide, no pageshow): browser routes messages for frame 0 to A.
    b.setFrameHandler(async (tabId, frameId, payload) => {
      assert.equal(tabId, 1);
      if (frameId === undefined || frameId === 0) return frameA.deliver(payload);
      throw new Error(`unexpected frame ${frameId}`);
    });
    assert.equal(frameA.sendPage('SUMMARY').page, pageA, 'SUMMARY includes content pageId');

    b.tabMessages.length = 0;
    const sum = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
    assert.equal(sum.ok, true);

    await waitFor(
      () => b.sessionStored['frame:1:0']?.page && b.sessionStored['frame:1:0'].page !== PAGE_B,
      'A self-recovers registration after SUMMARY detects mismatch'
    );
    await flush();

    assert.ok(
      b.tabMessages.some(m => m.tabId === 1 && m.frameId === undefined && m.payload.action === 'ANNOUNCE' && !Object.hasOwn(m.payload, 'force')),
      'background broadcast ANNOUNCE without force triggers self-recovery'
    );
    const pageNew = b.sessionStored['frame:1:0'].page;
    assert.match(pageNew, /^[a-f0-9]{32}$/);
    assert.notEqual(pageNew, pageA, 'revived token differs from revoked page A');
    assert.notEqual(pageNew, PAGE_B, 'revived token replaces B');
    assert.deepEqual(structuredClone(frameA.sendPage('WHO')), { page: pageNew }, 'WHO answers the new token');
    const framesSent = frameA.sentMessages.filter(m => m.type === 'FRAME').map(m => m.page);
    assert.deepEqual(framesSent, [pageA, pageA, pageNew], 'startup FRAME(A), forced FRAME(A) -> page-left, revived FRAME(new)');

    // Clicking Dịch on A POSTs and translates cleanly.
    frameA.root.querySelector('.ml-toolbar').querySelector('button').click();
    await waitFor(() => frameA.sendPage('SUMMARY').done === 1, 'A translates after self-recovery');
    assert.equal(app.posted.length, 1);
    assert.equal(frameA.sentMessages.filter(m => m.type === 'CREATE_JOB').at(-1).page, pageNew);
  }

  // Part 2: Without SUMMARY, clicking Dịch directly on A recovers in submitJob on CREATE_JOB 'page-left'.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    const sender = pageSender(1, 0);

    const frameA = await setupContentHarness({
      initialImages: ['QUIy'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        return b.receive(msg, sender);
      }
    });
    const pageA = frameA.sentMessages.find(m => m.type === 'FRAME').page;

    b.setFrameHandler(async () => ({ page: PAGE_B }));
    assert.equal((await b.receive({ type: 'FRAME', page: PAGE_B, since: Date.now() + 1000 }, sender)).ok, true);
    assert.ok(b.sessionStored[`left:1:0:${pageA}`]);

    // A returns without pagehide/pageshow and user clicks Dịch directly.
    b.setFrameHandler(async (tabId, frameId, payload) => frameA.deliver(payload));
    frameA.root.querySelector('.ml-toolbar').querySelector('button').click();
    await waitFor(() => frameA.sendPage('SUMMARY').done === 1, 'direct click recovers on CREATE_JOB page-left');
    await flush();

    const pageNew = b.sessionStored['frame:1:0'].page;
    assert.notEqual(pageNew, pageA);
    assert.notEqual(pageNew, PAGE_B);
    assert.equal(app.posted.length, 1);
    const creates = frameA.sentMessages.filter(m => m.type === 'CREATE_JOB');
    assert.deepEqual(creates.map(m => m.page), [pageA, pageNew], 'first CREATE_JOB with revoked A, single retry with new token');
    assert.equal(frameA.sentMessages.filter(m => m.type === 'POLL_JOB').at(-1).page, pageNew, 'POLL_JOB uses revived page token');
  }

  // Part 3: Persistent 'page-left' (e.g. closed tab) retries at most once in announceFrame and submitJob (no loop).
  {
    const hFrame = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'FRAME') return { ok: false, code: 'page-left', error: 'left' };
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        return { ok: true, data: {} };
      }
    });
    assert.equal(hFrame.sentMessages.filter(m => m.type === 'FRAME').length, 2, 'startup FRAME revives at most once on persistent page-left');

    const hCreate = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'FRAME') return { ok: true, data: { stopGen: 0 } };
        if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 0 } };
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'CREATE_JOB') return { ok: false, code: 'page-left', error: 'left', posted: false };
        return { ok: true, data: {} };
      }
    });
    hCreate.translateImage(hCreate.imgs[0]);
    await flush();
    assert.equal(hCreate.sentMessages.filter(m => m.type === 'FRAME').length, 2, 'submitJob revives at most once on persistent CREATE_JOB page-left');
    assert.equal(hCreate.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 2, 'submitJob retries CREATE_JOB at most once');
    assert.equal(hCreate.root.querySelector('.ml-toolbar').className, 'ml-toolbar is-error');

    // Shared single-retry limit: 'unregistered' followed by 'page-left' stops after one retry.
    let mixedCalls = 0;
    const hMixed = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'FRAME') return { ok: true, data: { stopGen: 0 } };
        if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 0 } };
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'CREATE_JOB') {
          mixedCalls += 1;
          return mixedCalls === 1
            ? { ok: false, code: 'unregistered', error: 'unregistered', posted: false }
            : { ok: false, code: 'page-left', error: 'left', posted: false };
        }
        return { ok: true, data: {} };
      }
    });
    hMixed.translateImage(hMixed.imgs[0]);
    await flush();
    assert.equal(hMixed.sentMessages.filter(m => m.type === 'FRAME').length, 2, 'shared retry limit allows only one re-registration');
    assert.equal(hMixed.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 2, 'shared retry limit stops after unregistered -> page-left');
    assert.equal(hMixed.root.querySelector('.ml-toolbar').className, 'ml-toolbar is-error');
  }
});

// layout() and menu positioning subtract host's fixed origin when <html> creates a containing block.
test('layout() and menu subtract host.getBoundingClientRect() origin so overlays align when <html> shifts fixed coordinates', async () => {
  const h = await setupContentHarness({ initialImages: ['QUEx'] });

  // Simulate a page scrolled 500px down under filter / will-change: transform / contain on <html>:
  // host sits at viewport (left: 0, top: -500); image sits at viewport (left: 40, top: 100).
  h.host.getBoundingClientRect = () => ({ left: 0, top: -500, right: 1000, bottom: 1500, width: 1000, height: 2000 });
  h.imgs[0].getBoundingClientRect = () => ({ left: 40, top: 100, right: 440, bottom: 700, width: 400, height: 600 });
  h.runLayout();

  const item = h.root.querySelector('.ml-item');
  const toolbar = item.querySelector('.ml-toolbar');
  assert.equal(item.style.left, '40px');
  assert.equal(item.style.top, '600px', 'image at viewport top 100 is placed at top 600 inside host at top -500');
  assert.equal(item.style.clipPath, 'inset(0px 0px 0px 0px)', 'clipPath still computed in viewport coordinates');
  assert.equal(toolbar.style.top, '8px');

  // Image partially scrolled off the top of the viewport (top -50) still pins toolbar 8px below viewport top.
  h.imgs[0].getBoundingClientRect = () => ({ left: 40, top: -50, right: 440, bottom: 550, width: 400, height: 600 });
  h.runLayout();
  assert.equal(item.style.top, '450px');
  assert.equal(item.style.clipPath, 'inset(50px 0px 0px 0px)');
  assert.equal(toolbar.style.top, '58px', '450 + 58 = 508 inside host at -500 -> viewport top 8');

  // Horizontal + vertical shift on host (left -120, top -500, right 1080) offsets both left and top, and menu too.
  h.host.getBoundingClientRect = () => ({ left: -120, top: -500, right: 1080, bottom: 1500, width: 1200, height: 2000 });
  h.imgs[0].getBoundingClientRect = () => ({ left: 40, top: 100, right: 440, bottom: 700, width: 400, height: 600 });
  h.runLayout();
  assert.equal(item.style.left, '160px', '40 - (-120) = 160');
  assert.equal(item.style.top, '600px', '100 - (-500) = 600');

  // Translate image so the ⋯ menu opens, and verify menu coordinates subtract host origin as well.
  h.translateImage(h.imgs[0]);
  await waitFor(() => h.sendPage('SUMMARY').done === 1, 'image translated for menu check');
  const moreBtn = item.querySelector('.ml-toolbar').querySelector('.ml-icon-button');
  moreBtn.getBoundingClientRect = () => ({ left: 400, top: 108, right: 428, bottom: 136, width: 28, height: 28 });
  moreBtn.click();
  const menu = h.root.querySelector('.ml-menu');
  assert.ok(menu, 'menu opened');
  assert.equal(menu.style.top, '642px', 'menu top 136 + 6 - (-500) = 642');
  assert.equal(menu.style.right, '652px', 'menu right (1000 - 428) + (1080 - 1000) = 652');
});

// =============================================================================
// Command-bound stopGen + selective STOP_ALL, beforeSend recheck + immediate leave mark,
// posted flag preventing auto-resubmit, unknown knownStopGen before FRAME, and shifted panel position
// =============================================================================

// content no longer tracks knownStopGen locally; background rejects
// delayed gen-0 TRANSLATE_VISIBLE jobs with 'stopped' (0 POSTs, idle without error), and
// replayed STOP_ALL (gen g) still stops only turns with gen < g.
test('stale TRANSLATE_VISIBLE (gen 0 after STOP_ALL gen 1) sends 0 POSTs and restores idle, and replayed STOP_ALL (gen g) only stops turns with gen < g', async () => {
  // (a) Delayed TRANSLATE_VISIBLE gen 0 arrives at iframe AFTER STOP_ALL gen 1 -> background rejects with 'stopped', 0 POSTs, idle.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });

    const frame0 = await setupContentHarness({
      initialImages: [],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        return b.receive(msg, pageSender(1, 0));
      }
    });
    const frame1 = await setupContentHarness({
      initialImages: ['QUEx', 'QUIy'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        return b.receive(msg, pageSender(1, 1));
      }
    });

    // Capture the gen-0 TRANSLATE_VISIBLE payload before it reaches frame1, run STOP_ALL (gen 1)
    // so frame1 learns stopGen 1, then deliver the delayed gen-0 TRANSLATE_VISIBLE to frame1.
    let delayedTv = null;
    b.setFrameHandler(async (tabId, frameId, payload) => {
      assert.equal(tabId, 1);
      if (frameId === undefined) {
        frame1.deliver(payload);
        return frame0.deliver(payload);
      }
      if (frameId === 0) return frame0.deliver(payload);
      if (frameId === 1) {
        if (payload.action === 'TRANSLATE_VISIBLE' && delayedTv === null) {
          delayedTv = structuredClone(payload);
          return new Promise(() => {});
        }
        return frame1.deliver(payload);
      }
      throw new Error(`unexpected frame ${frameId}`);
    });

    const tvPromise = b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
    await waitFor(() => delayedTv !== null, 'background sent gen-0 TRANSLATE_VISIBLE to frame1');
    assert.equal(delayedTv.stopGen, 0);

    // Let STOP_ALL queue behind the timed-out TRANSLATE_VISIBLE (advancing tab gen to 1 and notifying frame1).
    const stopPromise = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    const [tvReply, stopReply] = await Promise.all([tvPromise, stopPromise]);
    assert.equal(tvReply.ok, true);
    assert.equal(stopReply.ok, true);
    assert.deepEqual(b.sessionStored['stop:1'], { gen: 1, pending: false });

    // Now the stale gen-0 TRANSLATE_VISIBLE finally reaches frame1 -> sends stopGen 0, background rejects 'stopped', 0 POSTs.
    frame1.deliver(delayedTv);
    await waitFor(() => frame1.sendPage('SUMMARY').busy === 0, 'stale gen-0 batch settled');
    await flush();
    const staleCreates = frame1.sentMessages.filter(m => m.type === 'CREATE_JOB');
    assert.ok(staleCreates.length >= 1 && staleCreates.every(m => m.stopGen === 0), 'stale command keeps its gen-0 stopGen');
    assert.equal(frame1.sendPage('SUMMARY').done, 0);
    assert.equal(frame1.root.querySelector('.ml-toolbar').className, 'ml-toolbar', 'rejected stale batch restores idle without error');
    assert.equal(app.posted.length, 0, 'app must receive 0 POSTs from delayed gen-0 TRANSLATE_VISIBLE');
  }

  // (b) Replayed STOP_ALL gen 1 does NOT stop a running gen-1 batch or gen-1 single click,
  // while stopping any older gen-0 turn; STOP_ALL without stopGen still stops all turns.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const sessionStored = { 'stop:1': { gen: 1, pending: false } };
    const b = await background({ stored: { secret: SECRET }, sessionStored, apps: { 8767: app } });
    const sender = pageSender(1, 1);

    const pollHold = gate();
    const frame1 = await setupContentHarness({
      initialImages: ['QUEx', 'QUIy', 'QUMz'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') {
          await pollHold.promise;
          return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        }
        return b.receive(msg, sender);
      }
    });

    try {
      // Start a gen-1 batch of 3 images (2 busy in POLL_JOB, 1 waiting in queue).
      const batchReply = frame1.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' }, limit: 40, stopGen: 1 });
      assert.equal(batchReply.queued, 3);
      await waitFor(() => app.posted.length === 2, 'first two gen-1 batch images posted');
      await flush();
      assert.equal(frame1.sendPage('SUMMARY').busy, 2);

      // Replayed STOP_ALL with stopGen 1 must NOT stop the gen-1 batch or its busy images.
      const replayed = frame1.sendPage('STOP_ALL', { stopGen: 1 });
      assert.equal(replayed.busy, 2, 'gen-1 batch images must keep running on replayed STOP_ALL gen 1');
      assert.equal(frame1.sentMessages.filter(m => m.type === 'CANCEL_JOB').length, 0, 'no CANCEL_JOB sent for gen-1 turn');

      pollHold.resolve();
      await waitFor(() => frame1.sendPage('SUMMARY').done === 3, 'all 3 gen-1 batch images finish after replayed STOP_ALL');
      assert.equal(app.posted.length, 3);
    } finally {
      pollHold.resolve();
    }

    // Single-image turns: an older gen-0 turn IS stopped by STOP_ALL gen 1, while a newer gen-1
    // click running alongside it survives STOP_ALL gen 1 (and STOP_ALL without stopGen stops it).
    const pollMixed = gate();
    let mixedTurnGen = 0;
    const mixed = await setupContentHarness({
      initialImages: ['QUEx', 'QUIy'],
      sendMessageHandler: async msg => {
        if (msg.type === 'FRAME') return { ok: true, data: { stopGen: 0 } };
        if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: mixedTurnGen } };
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'CREATE_JOB') {
          if (msg.stopGen === 0 && msg.image === mixed.imgs[0].src) {
            return { ok: true, data: { id: '00000000-0000-4000-8000-000000000111', status: 'queued' } };
          }
          return { ok: true, data: { id: '00000000-0000-4000-8000-000000000222', status: 'queued' } };
        }
        if (msg.type === 'POLL_JOB') {
          await pollMixed.promise;
          return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        }
        return { ok: true, data: {} };
      }
    });

    try {
      // Image 0 starts with gen 0 from BEGIN_TURN.
      mixed.translateImage(mixed.imgs[0]);
      await waitFor(() => mixed.sentMessages.some(m => m.type === 'POLL_JOB' && m.id.endsWith('111')), 'img 0 polling');

      // Background's tab stopGen advances to 1; Image 1 gets gen 1 from BEGIN_TURN.
      mixedTurnGen = 1;
      mixed.translateImage(mixed.imgs[1]);
      await waitFor(() => mixed.sentMessages.some(m => m.type === 'POLL_JOB' && m.id.endsWith('222')), 'img 1 polling with gen 1');
      assert.equal(mixed.sendPage('SUMMARY').busy, 2);

      // Replayed STOP_ALL gen 1 stops ONLY img 0 (turnGen 0 < 1) and keeps img 1 (turnGen 1) running.
      const afterSelective = mixed.sendPage('STOP_ALL', { stopGen: 1 });
      assert.equal(afterSelective.busy, 1, 'only gen-0 turn stopped; gen-1 turn keeps running');
      assert.deepEqual(
        mixed.sentMessages.filter(m => m.type === 'CANCEL_JOB').map(m => m.id),
        ['00000000-0000-4000-8000-000000000111'],
        'CANCEL_JOB sent only for gen-0 image'
      );

      // Internal/unqualified STOP_ALL (no stopGen) stops the remaining gen-1 image too.
      const afterAll = mixed.sendPage('STOP_ALL');
      assert.equal(afterAll.busy, 0, 'unqualified STOP_ALL stops all busy turns');
      assert.deepEqual(
        mixed.sentMessages.filter(m => m.type === 'CANCEL_JOB').map(m => m.id),
        ['00000000-0000-4000-8000-000000000111', '00000000-0000-4000-8000-000000000222']
      );
    } finally {
      pollMixed.resolve();
    }
  }
});

// call() runs beforeSend after signing/sealing, and leavePage writes left:<tab>:<frame>:<page> outside frameTurnFor(tabId).
test('LEAVE (even behind WHO), tabs.onRemoved, and STOP_ALL during signing/sealing prevent POST via call() beforeSend', async () => {
  // Part 1: LEAVE arrives while createJob is paused inside sealPacket AND another frame holds
  // frameTurnFor(1) in WHO -> left mark is written immediately and app receives 0 POSTs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const encryptSeen = gate(), encryptGate = gate();
    const whoSeen = gate(), whoGate = gate();
    let holdEncrypt = true;
    const b = await background({
      stored: { secret: SECRET },
      apps: { 8767: app },
      subtleHooks: {
        async beforeEncrypt() {
          if (!holdEncrypt) return;
          holdEncrypt = false;
          encryptSeen.resolve();
          await encryptGate.promise;
        }
      },
      frameHandler: async (tabId, frameId, payload) => {
        if (tabId === 1 && frameId === 1 && payload.action === 'WHO') {
          whoSeen.resolve();
          await whoGate.promise;
          return { page: PAGE_B };
        }
        throw new Error(`unexpected ${tabId}:${frameId} ${payload.action}`);
      }
    });

    await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(1, 0));
    await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));

    try {
      // Frame 1 holds frameTurnFor(1) in WHO.
      const whoFrame = b.receive({ type: 'FRAME', page: PAGE_C, since: 2000 }, pageSender(1, 1));
      await whoSeen.promise;

      // Frame 0 starts CREATE_JOB and pauses inside sealPacket (after all pre-call checks).
      const createPromise = b.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
        pageSender(1, 0)
      );
      await encryptSeen.promise;

      // Frame 0 sends LEAVE: left mark must be written immediately outside frameTurnFor(1).
      const leavePromise = b.receive({ type: 'LEAVE', page: PAGE_A }, pageSender(1, 0));
      await waitFor(() => Boolean(b.sessionStored[`left:1:0:${PAGE_A}`]), 'LEAVE writes left mark immediately even while WHO holds frameTurnFor(1)');

      encryptGate.resolve();
      const createReply = await createPromise;
      assert.equal(createReply.ok, false);
      assert.equal(createReply.code, 'page-left');
      assert.equal(createReply.posted, false);
      assert.deepEqual(app.posted, [], 'app must receive 0 POSTs when LEAVE arrives during sealPacket');

      whoGate.resolve();
      await Promise.all([whoFrame, leavePromise]);
      assert.equal(b.sessionStored['frame:1:0'], undefined, 'frame:1:0 cleaned once frameTurnFor(1) resumed');
    } finally {
      encryptGate.resolve();
      whoGate.resolve();
    }
  }

  // Part 2: tabs.onRemoved completes while createJob is paused inside sealPacket -> 0 POSTs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const encryptSeen = gate(), encryptGate = gate();
    let holdEncrypt = true;
    const b = await background({
      stored: { secret: SECRET },
      apps: { 8767: app },
      subtleHooks: {
        async beforeEncrypt() {
          if (!holdEncrypt) return;
          holdEncrypt = false;
          encryptSeen.resolve();
          await encryptGate.promise;
        }
      }
    });
    await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(2, 0));

    try {
      const createPromise = b.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
        pageSender(2, 0)
      );
      await encryptSeen.promise;

      b.fireTabRemoved(2);
      await waitFor(() => Boolean(b.sessionStored['closed:2']), 'closed:2 written during sealPacket');

      encryptGate.resolve();
      const createReply = await createPromise;
      assert.equal(createReply.ok, false);
      assert.equal(createReply.code, 'page-left');
      assert.equal(createReply.posted, false);
      assert.deepEqual(app.posted, [], 'app must receive 0 POSTs when tab closes during sealPacket');
    } finally {
      encryptGate.resolve();
    }
  }

  // Part 3: STOP_ALL completes while createJob is paused inside sealPacket -> 0 POSTs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const encryptSeen = gate(), encryptGate = gate();
    let holdEncrypt = true;
    const b = await background({
      stored: { secret: SECRET },
      apps: { 8767: app },
      subtleHooks: {
        async beforeEncrypt() {
          if (!holdEncrypt) return;
          holdEncrypt = false;
          encryptSeen.resolve();
          await encryptGate.promise;
        }
      },
      frameHandler: async () => ({ count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 })
    });
    await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, pageSender(3, 0));

    try {
      const createPromise = b.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUMz', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
        pageSender(3, 0)
      );
      await encryptSeen.promise;

      const stopReply = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 3 }, EXT_SENDER);
      assert.equal(stopReply.ok, true);
      assert.deepEqual(b.sessionStored['stop:3'], { gen: 1, pending: false });

      encryptGate.resolve();
      const createReply = await createPromise;
      assert.equal(createReply.ok, false);
      assert.equal(createReply.code, 'stopped');
      assert.equal(createReply.stopGen, 1);
      assert.equal(createReply.posted, false);
      assert.deepEqual(app.posted, [], 'app must receive 0 POSTs when STOP_ALL completes during sealPacket');
    } finally {
      encryptGate.resolve();
    }
  }

  // Part 4: Direct call() invokes beforeSend AFTER signing & sealing and skips fetch on throw.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const order = [];
    const b = await background({
      stored: { secret: SECRET },
      apps: { 8767: app },
      subtleHooks: {
        async beforeEncrypt() { order.push('encrypt'); }
      }
    });
    const found = await b.discover();
    b.sent.length = 0;
    const sentinel = new Error('blocked before fetch');
    await assert.rejects(
      b.call(found, '/v5/jobs', 'POST', { image: 'x' }, {
        async beforeSend() {
          order.push('beforeSend');
          throw sentinel;
        }
      }),
      error => error === sentinel
    );
    assert.deepEqual(order, ['encrypt', 'beforeSend'], 'beforeSend runs after sealPacket');
    assert.deepEqual(b.sent, [], 'fetch is never called when beforeSend throws');
  }
});

// createJob returns `posted` so post-POST page-left / unregistered does not auto-resubmit a second POST.
test('createJob reports posted true/false, and post-POST page-left or unregistered sends 0 second POST while recovering registration', async () => {
  // Part 1: page-left happens AFTER POST (B replaces A while POST is in flight) ->
  // app gets exactly 1 POST and 1 DELETE, 0 second POST, image returns to idle, registration recovers.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    const sender = pageSender(1, 0);

    const frameA = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        return b.receive(msg, sender);
      }
    });
    const pageA = frameA.sentMessages.find(m => m.type === 'FRAME').page;
    assert.equal(b.sessionStored['frame:1:0'].page, pageA);

    let replacedOnce = false;
    app.onPostJob = async () => {
      if (replacedOnce) return;
      replacedOnce = true;
      // While POST #1 is in flight on the app, B replaces A, then live A becomes routed again.
      b.setFrameHandler(async () => ({ page: PAGE_B }));
      assert.equal((await b.receive({ type: 'FRAME', page: PAGE_B, since: Date.now() + 1000 }, sender)).ok, true);
      b.setFrameHandler(async (tabId, frameId, payload) => frameA.deliver(payload));
    };

    frameA.root.querySelector('.ml-toolbar').querySelector('button').click();
    await waitFor(
      () => b.sessionStored['frame:1:0']?.page && b.sessionStored['frame:1:0'].page !== pageA && b.sessionStored['frame:1:0'].page !== PAGE_B,
      'frameA recovers registration to a fresh page token after post-POST page-left'
    );
    await flush();

    assert.equal(app.posted.length, 1, 'app must receive exactly 1 POST (no automatic resubmit)');
    assert.deepEqual(app.deleted, [app.posted[0].id], 'app receives 1 DELETE for the cancelled POST');
    assert.equal(frameA.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1, 'content script sent only 1 CREATE_JOB');
    assert.equal(frameA.sendPage('SUMMARY').busy, 0);
    assert.equal(frameA.sendPage('SUMMARY').done, 0);
    assert.equal(frameA.root.querySelector('.ml-toolbar').className, 'ml-toolbar', 'image restored to idle without error');

    const pageNew = b.sessionStored['frame:1:0'].page;
    assert.match(pageNew, /^[a-f0-9]{32}$/);
    assert.notEqual(pageNew, pageA);
    assert.notEqual(pageNew, PAGE_B);

    // Subsequent explicit user click succeeds using the recovered registration.
    frameA.root.querySelector('.ml-toolbar').querySelector('button').click();
    await waitFor(() => frameA.sendPage('SUMMARY').done === 1, 'subsequent click translates with recovered registration');
    assert.equal(app.posted.length, 2);
    assert.equal(frameA.sentMessages.filter(m => m.type === 'CREATE_JOB').at(-1).page, pageNew);
  }

  // Part 2: unregistered happens AFTER POST (frame key dropped during POST) ->
  // 1 POST + 1 DELETE, 0 second POST, frame registration re-announced for next click.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    const sender = pageSender(2, 0);

    const frame0 = await setupContentHarness({
      initialImages: ['QUIy'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        return b.receive(msg, sender);
      }
    });
    const pageA = frame0.sentMessages.find(m => m.type === 'FRAME').page;

    let droppedOnce = false;
    app.onPostJob = async () => {
      if (droppedOnce) return;
      droppedOnce = true;
      delete b.sessionStored['frame:2:0'];
    };

    frame0.root.querySelector('.ml-toolbar').querySelector('button').click();
    await waitFor(() => b.sessionStored['frame:2:0']?.page === pageA && app.deleted.length === 1, 'registration re-announced after post-POST unregistered');
    await flush();

    assert.equal(app.posted.length, 1, 'no second POST after post-POST unregistered');
    assert.deepEqual(app.deleted, [app.posted[0].id]);
    assert.equal(frame0.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1);
    assert.equal(frame0.root.querySelector('.ml-toolbar').className, 'ml-toolbar');
  }

  // Part 3: posted flag values on owners.set failure (true) vs pre-POST errors (false).
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({
      stored: { secret: SECRET },
      apps: { 8767: app },
      sessionHooks: {
        async beforeSet(values) {
          if (Object.keys(values).some(key => key.startsWith('job:'))) throw new Error('QuotaExceededError');
        }
      }
    });
    const sender = pageSender(3, 0);

    const badAction = await b.receive({ type: 'CREATE_JOB', image: 'x', translator: { mode: 'local' }, page: 'bad', stopGen: 0 }, sender);
    assert.equal(badAction.ok, false);
    assert.equal(badAction.posted, false);

    const unreg = await b.receive({ type: 'CREATE_JOB', image: 'x', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
    assert.equal(unreg.ok, false);
    assert.equal(unreg.code, 'unregistered');
    assert.equal(unreg.posted, false);

    await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);
    const ownerFail = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
    assert.equal(ownerFail.ok, false);
    assert.equal(ownerFail.posted, true, 'owners.set failure after POST must report posted: true');
    assert.equal(app.posted.length, 1);
    assert.deepEqual(app.deleted, [app.posted[0].id]);
  }
});

// clicking Dịch before startup FRAME answers gets stopGen 1 from BEGIN_TURN
// and waits for FRAME before CREATE_JOB; failed FRAME still errors without CREATE_JOB.
test('clicking Dịch before FRAME obtains stopGen 1 from BEGIN_TURN, waits for FRAME, and POSTs, while failed FRAME errors without CREATE_JOB', async () => {
  // Part 1: Tab already has stop:1 = { gen: 1 }; new content script holds FRAME reply;
  // user clicks Dịch; releasing FRAME delivers stopGen 1 -> CREATE_JOB sends stopGen 1 and POSTs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const sessionStored = { 'stop:1': { gen: 1, pending: false } };
    const b = await background({ stored: { secret: SECRET }, sessionStored, apps: { 8767: app } });
    const sender = pageSender(1, 0);

    const frameSeen = gate(), frameGate = gate();
    const h = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'FRAME') {
          frameSeen.resolve();
          await frameGate.promise;
          return b.receive(msg, sender);
        }
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        return b.receive(msg, sender);
      }
    });

    try {
      await frameSeen.promise;

      // User clicks Dịch while knownStopGen is still null (FRAME response held).
      h.root.querySelector('.ml-toolbar').querySelector('button').click();
      await flush();
      assert.equal(h.sendPage('SUMMARY').busy, 1);
      assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0, 'CREATE_JOB waits for FRAME');

      // Release FRAME (background returns { stopGen: 1 }) -> CREATE_JOB sends stopGen 1 and POSTs.
      frameGate.resolve();
      await waitFor(() => h.sendPage('SUMMARY').done === 1, 'image translates after FRAME delivers stopGen 1');
      const creates = h.sentMessages.filter(m => m.type === 'CREATE_JOB');
      assert.equal(creates.length, 1);
      assert.equal(creates[0].stopGen, 1, 'CREATE_JOB captures stopGen 1 from FRAME reply');
      assert.equal(app.posted.length, 1, 'app receives POST on first click');
    } finally {
      frameGate.resolve();
    }
  }

  // Part 2: FRAME fails persistently -> reports error without CREATE_JOB.
  {
    const h = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 0 } };
        if (msg.type === 'FRAME') return { ok: false, code: 'unverified-frame', error: 'unverified' };
        return { ok: true, data: {} };
      }
    });
    h.root.querySelector('.ml-toolbar').querySelector('button').click();
    await flush();
    assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0, 'no CREATE_JOB when FRAME failed');
    assert.equal(h.root.querySelector('.ml-toolbar').className, 'ml-toolbar is-error');
  }
});

// panel.element compensates for hostOrigin() so its header and controls stay on-screen.
test('OPEN_PANEL and layout() position panel.element relative to hostOrigin() and innerHeight', async () => {
  const h = await setupContentHarness({ initialImages: ['QUEx'] });
  const panelEl = h.root.querySelector('.ml-panel');

  // Normal host origin (0, 0, right = innerWidth = 1000, innerHeight = 20000).
  h.host.getBoundingClientRect = () => ({ left: 0, top: 0, right: 1000, bottom: 20000, width: 1000, height: 20000 });
  assert.equal(h.sendPage('OPEN_PANEL').opened, true);
  assert.equal(panelEl.style.top, '0px');
  assert.equal(panelEl.style.height, '20000px');
  assert.equal(panelEl.style.bottom, 'auto');
  assert.equal(panelEl.style.right, '0px');

  // Host shifted vertically by -500 when opening panel -> top '500px' and height === innerHeight.
  h.sendPage('CLOSE_PANEL');
  h.host.getBoundingClientRect = () => ({ left: 0, top: -500, right: 1000, bottom: 19500, width: 1000, height: 20000 });
  assert.equal(h.sendPage('OPEN_PANEL').opened, true);
  assert.equal(panelEl.style.top, '500px');
  assert.equal(panelEl.style.height, '20000px');
  assert.equal(panelEl.style.bottom, 'auto');
  assert.equal(panelEl.style.right, '0px');

  // Further scroll / horizontal shift while panel is open updates panel inline styles on layout().
  h.host.getBoundingClientRect = () => ({ left: -120, top: -850, right: 1080, bottom: 19150, width: 1200, height: 20000 });
  h.runLayout();
  assert.equal(panelEl.style.top, '850px');
  assert.equal(panelEl.style.height, '20000px');
  assert.equal(panelEl.style.bottom, 'auto');
  assert.equal(panelEl.style.right, '80px', 'origin.right (1080) - innerWidth (1000) = 80px');

  // Closing the panel stops layout() from mutating its inline position.
  h.sendPage('CLOSE_PANEL');
  h.host.getBoundingClientRect = () => ({ left: 0, top: -1200, right: 1000, bottom: 18800, width: 1000, height: 20000 });
  h.runLayout();
  assert.equal(panelEl.style.top, '850px');
});

// =============================================================================
// BEGIN_TURN in per-tab queue, synchronous in-memory check in beforeSend,
// unconditional ANNOUNCE re-registration, and viewport positioning for .ml-editor & .ml-backdrop
// =============================================================================

// BEGIN_TURN serializes clicks behind an in-flight STOP_ALL in pageTurnFor so pre-stop clicks never use post-stop gens.
test('background orders BEGIN_TURN and STOP_ALL in pageTurnFor: pre-stop click gets 0 POSTs regardless of FRAME/STOP delivery order, post-stop click POSTs and survives late STOP_ALL', async () => {
  // Part 1a: BEGIN_TURN enters pageTurnFor(1) BEFORE STOP_ALL, and startup FRAME reply (gen 1)
  // reaches content BEFORE STOP_ALL broadcast -> turn still uses gen 0, rejected 'stopped', 0 POSTs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    const sender = pageSender(1, 0);

    const frameSeen = gate(), frameGate = gate();
    let heldStop = null;
    b.setFrameHandler(async (tabId, frameId, payload) => {
      assert.equal(tabId, 1);
      if (frameId === undefined && payload.action === 'STOP_ALL') {
        heldStop = structuredClone(payload);
        return { count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 };
      }
      return { count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 };
    });

    const h = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'FRAME') {
          frameSeen.resolve();
          await frameGate.promise;
          return b.receive(msg, sender);
        }
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        return b.receive(msg, sender);
      }
    });

    try {
      await frameSeen.promise;

      // User clicks Dịch BEFORE STOP_ALL -> BEGIN_TURN runs first in pageTurnFor(1) and returns gen 0.
      h.root.querySelector('.ml-toolbar').querySelector('button').click();
      await waitFor(() => h.sentMessages.some(m => m.type === 'BEGIN_TURN'), 'BEGIN_TURN sent immediately on click');
      await flush();

      // Popup sends STOP_ALL -> advances tab 1 to gen 1 (broadcast held so FRAME arrives first).
      const stopReply = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
      assert.equal(stopReply.ok, true);
      assert.deepEqual(b.sessionStored['stop:1'], { gen: 1, pending: false });
      assert.deepEqual(heldStop, { type: 'PAGE', action: 'STOP_ALL', stopGen: 1 });

      // Release startup FRAME FIRST (background replies { stopGen: 1 } before STOP_ALL reaches content).
      frameGate.resolve();
      await waitFor(() => h.sendPage('SUMMARY').busy === 0, 'pre-stop click settles after FRAME reply');
      await flush();

      const creates = h.sentMessages.filter(m => m.type === 'CREATE_JOB');
      assert.equal(creates.length, 1);
      assert.equal(creates[0].stopGen, 0, 'turn kept stopGen 0 from BEGIN_TURN despite FRAME carrying 1');
      assert.equal(app.posted.length, 0, 'app must receive 0 POSTs when BEGIN_TURN preceded STOP_ALL');
      assert.equal(h.sendPage('SUMMARY').done, 0);
      assert.equal(h.root.querySelector('.ml-toolbar').className, 'ml-toolbar', 'stopped turn returns to idle without error');
    } finally {
      frameGate.resolve();
    }
  }

  // Part 1b: BEGIN_TURN runs BEFORE STOP_ALL in pageTurnFor(1), and STOP_ALL broadcast arrives at
  // content BEFORE BEGIN_TURN reply arrives -> turn stops cleanly on BEGIN_TURN reply with 0 POSTs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    const sender = pageSender(1, 0);

    const beginResolved = gate(), beginReplyGate = gate();
    const h = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'BEGIN_TURN') {
          const reply = await b.receive(msg, sender);
          beginResolved.resolve();
          await beginReplyGate.promise;
          return reply;
        }
        return b.receive(msg, sender);
      }
    });
    b.setFrameHandler(async (tabId, frameId, payload) => {
      assert.equal(tabId, 1);
      return h.deliver(payload);
    });

    try {
      h.root.querySelector('.ml-toolbar').querySelector('button').click();
      await beginResolved.promise;

      // STOP_ALL runs in slot #2 and delivers STOP_ALL { stopGen: 1 } while BEGIN_TURN reply (0) is still in flight.
      const stopReply = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
      assert.equal(stopReply.ok, true);

      beginReplyGate.resolve();
      await waitFor(() => h.sendPage('SUMMARY').busy === 0, 'click stopped once BEGIN_TURN returned gen 0 < 1');
      await flush();

      assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0, 'aborted before CREATE_JOB');
      assert.equal(app.posted.length, 0, '0 POSTs');
      assert.equal(h.root.querySelector('.ml-toolbar').className, 'ml-toolbar');
    } finally {
      beginReplyGate.resolve();
    }
  }

  // Part 2: BEGIN_TURN enters pageTurnFor(1) AFTER STOP_ALL -> POSTs with gen 1 and is NOT
  // stopped by STOP_ALL broadcast arriving during BEGIN_TURN or replayed afterwards.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    const sender = pageSender(1, 0);

    const pollHold = gate();
    const h = await setupContentHarness({
      initialImages: ['QUEx'],
      sendMessageHandler: async msg => {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'POLL_JOB') {
          await pollHold.promise;
          return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        }
        return b.receive(msg, sender);
      }
    });

    const stopBroadcastSeen = gate(), stopBroadcastGate = gate();
    let heldStop = null;
    b.setFrameHandler(async (tabId, frameId, payload) => {
      assert.equal(tabId, 1);
      if (frameId === undefined && payload.action === 'STOP_ALL') {
        heldStop = structuredClone(payload);
        stopBroadcastSeen.resolve();
        await stopBroadcastGate.promise;
        return { count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 };
      }
      return h.deliver(payload);
    });

    try {
      // Slot #1: STOP_ALL starts, advances tab 1 to gen 1, and pauses inside broadcastStop.
      const stopPromise = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
      await stopBroadcastSeen.promise;
      assert.deepEqual(heldStop, { type: 'PAGE', action: 'STOP_ALL', stopGen: 1 });

      // Slot #2: User clicks Dịch -> BEGIN_TURN queues behind STOP_ALL in pageTurnFor(1).
      h.root.querySelector('.ml-toolbar').querySelector('button').click();
      await waitFor(() => h.sentMessages.some(m => m.type === 'BEGIN_TURN'), 'BEGIN_TURN queued behind STOP_ALL');
      assert.equal(h.sendPage('SUMMARY').busy, 1);

      // The earlier STOP_ALL broadcast arrives at content WHILE BEGIN_TURN is still queued: must NOT stop this click.
      h.deliver(heldStop);
      assert.equal(h.sendPage('SUMMARY').busy, 1, 'pending post-stop click survives STOP_ALL gen 1 broadcast');

      // Release STOP_ALL -> BEGIN_TURN runs in slot #2, gets gen 1, sends CREATE_JOB { stopGen: 1 } and POSTs.
      stopBroadcastGate.resolve();
      const stopReply = await stopPromise;
      assert.equal(stopReply.ok, true);
      await waitFor(() => app.posted.length === 1, 'post-stop click POSTs to app');
      assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').at(-1).stopGen, 1);

      // Delivering STOP_ALL gen 1 again after BEGIN_TURN resolved must still not cancel the gen-1 job.
      h.deliver(heldStop);
      await flush();
      assert.equal(h.sentMessages.filter(m => m.type === 'CANCEL_JOB').length, 0);
      assert.equal(h.sendPage('SUMMARY').busy, 1);

      pollHold.resolve();
      await waitFor(() => h.sendPage('SUMMARY').done === 1, 'post-stop click finishes translating');
    } finally {
      stopBroadcastGate.resolve();
      pollHold.resolve();
    }
  }

  // Part 3: Panel batch (Dịch ảnh đã chọn) sends BEGIN_TURN once and uses its stopGen;
  // BEGIN_TURN failure ends single click and panel batch in error without CREATE_JOB;
  // BEGIN_TURN enforces page-only sender boundaries.
  {
    const b = await background({ stored: { secret: SECRET } });
    assert.equal((await b.receive({ type: 'BEGIN_TURN' }, EXT_SENDER)).code, 'type', 'extension page cannot call BEGIN_TURN');
    assert.equal((await b.receive({ type: 'BEGIN_TURN' }, { id: 'wrong', tab: { id: 1 }, frameId: 0, url: 'https://comic.example/' })).code, 'sender');
    assert.equal((await b.receive({ type: 'BEGIN_TURN' }, pageSender(1, 0, 'chrome://settings'))).code, 'sender');

    // Panel batch uses BEGIN_TURN once for all selected images.
    let panelJobSeq = 0;
    const hPanel = await setupContentHarness({
      initialImages: ['QUEx', 'QUIy'],
      sendMessageHandler: async msg => {
        if (msg.type === 'FRAME') return { ok: true, data: {} };
        if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 4 } };
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'CREATE_JOB') {
          panelJobSeq += 1;
          return { ok: true, data: { id: `00000000-0000-4000-8000-${String(panelJobSeq).padStart(12, '0')}`, status: 'queued' } };
        }
        if (msg.type === 'POLL_JOB') return { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
        return { ok: true, data: {} };
      }
    });
    hPanel.sendPage('OPEN_PANEL');
    const panelRunBtn = hPanel.root.querySelector('.ml-panel-actions').querySelector('button');
    panelRunBtn.click();
    await waitFor(() => hPanel.sendPage('SUMMARY').done === 2, 'panel batch finishes both images');
    assert.equal(hPanel.sentMessages.filter(m => m.type === 'BEGIN_TURN').length, 1, 'panel batch calls BEGIN_TURN once');
    assert.deepEqual(hPanel.sentMessages.filter(m => m.type === 'CREATE_JOB').map(m => m.stopGen), [4, 4]);

    // Failed BEGIN_TURN ends single click and panel batch with error and 0 CREATE_JOBs.
    const hFail = await setupContentHarness({
      initialImages: ['QUEx', 'QUIy'],
      sendMessageHandler: async msg => {
        if (msg.type === 'FRAME') return { ok: true, data: {} };
        if (msg.type === 'BEGIN_TURN') return { ok: false, code: 'extension', error: 'begin failed' };
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        return { ok: true, data: {} };
      }
    });
    hFail.root.querySelector('.ml-toolbar').querySelector('button').click();
    await flush();
    assert.equal(hFail.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0);
    assert.equal(hFail.root.querySelector('.ml-toolbar').className, 'ml-toolbar is-error');

    hFail.sendPage('OPEN_PANEL');
    hFail.root.querySelector('.ml-panel-actions').querySelector('button').click();
    await flush();
    assert.equal(hFail.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0);
    assert.equal(hFail.root.querySelector('.ml-panel-actions').querySelector('button').disabled, false, 'panel batch resets running state after BEGIN_TURN failure');
  }
});

// beforeSend checks synchronous in-memory state so LEAVE / tabs.onRemoved / STOP_ALL during storage reads still prevent POST.
test('LEAVE, tabs.onRemoved, and STOP_ALL arriving while beforeSend awaits owners.get prevent POST synchronously via in-memory state', async () => {
  // Subcase 1: LEAVE arrives while beforeSend awaits frame:1:0 (after left:1:0:PAGE_A was already read as empty,
  // and even while owners.set for left:* is still blocked) -> 0 POSTs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    let inBeforeSend = false;
    let holdFrameGet = true;
    const frameGetSeen = gate(), frameGetGate = gate();
    const writeGate = gate();
    const b = await background({
      stored: { secret: SECRET },
      apps: { 8767: app },
      subtleHooks: {
        async beforeEncrypt() { inBeforeSend = true; }
      },
      sessionHooks: {
        async beforeGet(keys) {
          if (inBeforeSend && holdFrameGet && keys === 'frame:1:0') {
            holdFrameGet = false;
            frameGetSeen.resolve();
            await frameGetGate.promise;
          }
        },
        async beforeSet(values) {
          if (Object.keys(values).some(k => k.startsWith('left:'))) await writeGate.promise;
        }
      }
    });
    const sender = pageSender(1, 0);
    await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);

    try {
      const createPromise = b.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
        sender
      );
      await frameGetSeen.promise;
      await flush();

      // LEAVE arrives after beforeSend already read empty left/closed/stop and while storage write is blocked.
      const leavePromise = b.receive({ type: 'LEAVE', page: PAGE_A }, sender);
      assert.equal(b.sessionStored[`left:1:0:${PAGE_A}`], undefined, 'storage left mark not written yet');

      frameGetGate.resolve();
      const createReply = await createPromise;
      assert.equal(createReply.ok, false);
      assert.equal(createReply.code, 'page-left');
      assert.equal(createReply.posted, false);
      assert.deepEqual(app.posted, [], '0 POSTs when LEAVE arrives during beforeSend storage reads');

      writeGate.resolve();
      await leavePromise;
    } finally {
      frameGetGate.resolve();
      writeGate.resolve();
    }
  }

  // Subcase 2: tabs.onRemoved fires while beforeSend awaits frame:2:0 (and closed:2 write is blocked) -> 0 POSTs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    let inBeforeSend = false;
    let holdFrameGet = true;
    const frameGetSeen = gate(), frameGetGate = gate();
    const writeGate = gate();
    const b = await background({
      stored: { secret: SECRET },
      apps: { 8767: app },
      subtleHooks: {
        async beforeEncrypt() { inBeforeSend = true; }
      },
      sessionHooks: {
        async beforeGet(keys) {
          if (inBeforeSend && holdFrameGet && keys === 'frame:2:0') {
            holdFrameGet = false;
            frameGetSeen.resolve();
            await frameGetGate.promise;
          }
        },
        async beforeSet(values) {
          if ('closed:2' in values) await writeGate.promise;
        }
      }
    });
    const sender = pageSender(2, 0);
    await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);

    try {
      const createPromise = b.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUIy', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
        sender
      );
      await frameGetSeen.promise;
      await flush();

      b.fireTabRemoved(2);
      assert.equal(b.sessionStored['closed:2'], undefined, 'storage closed mark not written yet');

      frameGetGate.resolve();
      const createReply = await createPromise;
      assert.equal(createReply.ok, false);
      assert.equal(createReply.code, 'page-left');
      assert.equal(createReply.posted, false);
      assert.deepEqual(app.posted, [], '0 POSTs when tabs.onRemoved fires during beforeSend storage reads');

      writeGate.resolve();
      await waitFor(() => Boolean(b.sessionStored['closed:2']), 'closed:2 persisted after unblocking write');
    } finally {
      frameGetGate.resolve();
      writeGate.resolve();
    }
  }

  // Subcase 3: STOP_ALL starts in pageTurnFor while beforeSend awaits frame:3:0 (after stop:3 was read as 0,
  // and even before stop:3 storage write completes) -> 0 POSTs.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    let inBeforeSend = false;
    let holdFrameGet = true;
    const frameGetSeen = gate(), frameGetGate = gate();
    const stopSetSeen = gate(), stopSetGate = gate();
    let holdStopSet = true;
    const b = await background({
      stored: { secret: SECRET },
      apps: { 8767: app },
      subtleHooks: {
        async beforeEncrypt() { inBeforeSend = true; }
      },
      sessionHooks: {
        async beforeGet(keys) {
          if (inBeforeSend && holdFrameGet && keys === 'frame:3:0') {
            holdFrameGet = false;
            frameGetSeen.resolve();
            await frameGetGate.promise;
          }
        },
        async beforeSet(values) {
          if (holdStopSet && 'stop:3' in values) {
            holdStopSet = false;
            stopSetSeen.resolve();
            await stopSetGate.promise;
          }
        }
      },
      frameHandler: async () => ({ count: 1, visible: 1, busy: 0, done: 0, enabled: true, translatorRejections: 0 })
    });
    const sender = pageSender(3, 0);
    await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);

    try {
      const createPromise = b.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUMz', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
        sender
      );
      await frameGetSeen.promise;
      await flush();

      // STOP_ALL computes gen 1 and commits stopGens in memory BEFORE awaiting owners.set('stop:3').
      const stopPromise = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 3 }, EXT_SENDER);
      await stopSetSeen.promise;
      assert.equal(b.sessionStored['stop:3'], undefined, 'storage stop mark not written yet');

      frameGetGate.resolve();
      const createReply = await createPromise;
      assert.equal(createReply.ok, false);
      assert.equal(createReply.code, 'stopped');
      assert.equal(createReply.stopGen, 1);
      assert.equal(createReply.posted, false);
      assert.deepEqual(app.posted, [], '0 POSTs when STOP_ALL arrives during beforeSend storage reads');

      stopSetGate.resolve();
      const stopReply = await stopPromise;
      assert.equal(stopReply.ok, true);
    } finally {
      frameGetGate.resolve();
      stopSetGate.resolve();
    }
  }
});

// A registered iframe removed while unreachable re-registers on broadcast ANNOUNCE after returning from bfcache.
test('registered iframe removed when unreachable during navigation recovers on next SUMMARY ANNOUNCE after bfcache return without pagehide/pageshow', async () => {
  const b = await background({ stored: { secret: SECRET } });

  const frame0 = await setupContentHarness({
    initialImages: ['QUEx', 'QUIy'],
    sendMessageHandler: async msg => {
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
      return b.receive(msg, pageSender(1, 0));
    }
  });
  const frame1 = await setupContentHarness({
    initialImages: ['QUMz', 'UVQ0', 'UVU1'],
    sendMessageHandler: async msg => {
      if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
      return b.receive(msg, pageSender(1, 1));
    }
  });

  const initialIframePage = frame1.sentMessages.find(m => m.type === 'FRAME').page;
  assert.equal(b.sessionStored['frame:1:1'].page, initialIframePage, 'iframe registered successfully');

  let iframeReachable = true;
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (frameId === undefined) {
      const r0 = await frame0.deliver(payload);
      if (iframeReachable) await frame1.deliver(payload);
      return r0;
    }
    if (frameId === 0) return frame0.deliver(payload);
    if (frameId === 1) {
      if (!iframeReachable) throw new Error('Receiving end does not exist');
      return frame1.deliver(payload);
    }
    throw new Error(`unexpected frame ${frameId}`);
  });

  const sumInitial = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  assert.equal(sumInitial.ok, true);
  assert.equal(sumInitial.data.count, 5, 'popup initially sees both main frame and iframe');

  // Iframe goes into bfcache during navigation (misses pagehide): popup SUMMARY gets send error and deletes frame:1:1.
  iframeReachable = false;
  const sumWhileGone = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  assert.equal(sumWhileGone.ok, true);
  assert.equal(sumWhileGone.data.count, 2, 'only main frame counted while iframe is unreachable');
  assert.equal(b.sessionStored['frame:1:1'], undefined, 'iframe registration removed on send error');

  // Iframe returns from bfcache (misses pageshow too: still has registrationState ok and pageLeft false).
  iframeReachable = true;
  const sumRecover = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  assert.equal(sumRecover.ok, true);
  await waitFor(
    () => Boolean(b.sessionStored['frame:1:1']?.page) && b.sessionStored['frame:1:1'].page !== initialIframePage,
    'iframe re-registers via broadcast ANNOUNCE and revives revoked page token'
  );
  await flush();

  // Next SUMMARY includes the recovered iframe's 3 images again (2 + 3 = 5).
  const sumBack = await b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
  assert.equal(sumBack.ok, true);
  assert.equal(sumBack.data.count, 5, 'recovered iframe is visible in popup again');
});

// .ml-editor and .ml-backdrop compensate for hostOrigin() when <html> shifts the fixed containing block.
test('.ml-editor and .ml-backdrop compensate for hostOrigin() on open and during layout()', async () => {
  const h = await setupContentHarness({ initialImages: ['QUEx'] });

  // Translate the image so its ⋯ menu exposes both "Xem chữ gốc và bản dịch" and "Sửa vùng chữ".
  h.translateImage(h.imgs[0]);
  await waitFor(() => h.sendPage('SUMMARY').done === 1, 'image translated');

  const item = h.root.querySelector('.ml-item');
  const openMenu = () => {
    item.querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
    return h.root.querySelector('.ml-menu');
  };

  // 1. .ml-backdrop (text dialog): host rect top -500 -> top '500px', height innerHeight (20000px).
  h.host.getBoundingClientRect = () => ({ left: 0, top: -500, right: 1000, bottom: 19500, width: 1000, height: 20000 });
  openMenu().querySelectorAll('button').find(b => b.textContent.includes('Xem chữ gốc và bản dịch')).click();
  const backdrop = h.root.querySelector('.ml-backdrop');
  assert.ok(backdrop, 'text dialog backdrop opened');
  assert.equal(backdrop.style.top, '500px');
  assert.equal(backdrop.style.left, '0px');
  assert.equal(backdrop.style.width, '1000px');
  assert.equal(backdrop.style.height, '20000px');
  assert.equal(backdrop.style.bottom, 'auto');
  assert.equal(backdrop.style.right, 'auto');

  // Scroll/shift while backdrop is open updates its inline position on layout().
  h.host.getBoundingClientRect = () => ({ left: -120, top: -850, right: 1080, bottom: 19150, width: 1200, height: 20000 });
  h.runLayout();
  assert.equal(backdrop.style.top, '850px');
  assert.equal(backdrop.style.left, '120px');
  assert.equal(backdrop.style.width, '1000px');
  assert.equal(backdrop.style.height, '20000px');
  assert.equal(backdrop.style.bottom, 'auto');
  assert.equal(backdrop.style.right, 'auto');

  // Closing the dialog stops layout() from mutating its backdrop.
  backdrop.querySelectorAll('button').find(b => b.textContent === 'Đóng').click();
  assert.equal(h.root.querySelector('.ml-backdrop'), null);
  h.host.getBoundingClientRect = () => ({ left: 0, top: -1200, right: 1000, bottom: 18800, width: 1000, height: 20000 });
  h.runLayout();
  assert.equal(backdrop.style.top, '850px');

  // 2. .ml-editor: host rect top -500 -> top '500px', height innerHeight (20000px).
  h.host.getBoundingClientRect = () => ({ left: 0, top: -500, right: 1000, bottom: 19500, width: 1000, height: 20000 });
  openMenu().querySelectorAll('button').find(b => b.textContent.includes('Sửa vùng chữ')).click();
  await flush();
  const editor = h.root.querySelector('.ml-editor');
  assert.ok(editor, 'editor opened');
  assert.equal(editor.style.top, '500px');
  assert.equal(editor.style.left, '0px');
  assert.equal(editor.style.width, '1000px');
  assert.equal(editor.style.height, '20000px');
  assert.equal(editor.style.bottom, 'auto');
  assert.equal(editor.style.right, 'auto');

  // Scroll/shift while editor is open updates its inline position on layout().
  h.host.getBoundingClientRect = () => ({ left: -80, top: -900, right: 1080, bottom: 19100, width: 1160, height: 20000 });
  h.runLayout();
  assert.equal(editor.style.top, '900px');
  assert.equal(editor.style.left, '80px');
  assert.equal(editor.style.width, '1000px');
  assert.equal(editor.style.height, '20000px');
  assert.equal(editor.style.bottom, 'auto');
  assert.equal(editor.style.right, 'auto');

  // Closing the editor stops layout() from mutating it.
  editor.querySelectorAll('button').find(b => b.textContent === 'Xong').click();
  await flush();
  assert.equal(h.root.querySelector('.ml-editor'), null);
  h.host.getBoundingClientRect = () => ({ left: 0, top: -1400, right: 1000, bottom: 18600, width: 1000, height: 20000 });
  h.runLayout();
  assert.equal(editor.style.top, '900px');
});

// =============================================================================
// Tab queue ordering and stop/leave cancellation
// =============================================================================

const CONNECTED_REPLY = { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
const DONE_POLL_REPLY = { ok: true, data: { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } } };
const FAKE_SUMMARY = { count: 1, visible: 1, busy: 0, done: 0, queued: 0, enabled: true, translatorRejections: 0 };

/** Content harness whose messages go to background `b` as `sender`. Records the
    background's replies to CREATE_JOB / CANCEL_SUBMISSION, and can hold the
    CREATE_JOB reply on its way back to the content script (`holdCreateReply.gate`). */
async function routedContent(b, sender, { images = ['QUEx'], holdCreateReply = { gate: null } } = {}) {
  const pending = { creates: [], cancels: [] };
  const h = await setupContentHarness({
    initialImages: images,
    sendMessageHandler: async msg => {
      if (msg.type === 'STATUS') return CONNECTED_REPLY;
      if (msg.type === 'POLL_JOB') return DONE_POLL_REPLY;
      if (msg.type === 'CANCEL_SUBMISSION') {
        const p = b.receive(msg, sender);
        pending.cancels.push(p);
        return p;
      }
      if (msg.type === 'CREATE_JOB') {
        const p = b.receive(msg, sender);
        pending.creates.push(p);
        const reply = await p;
        if (holdCreateReply.gate) await holdCreateReply.gate.promise;
        return reply;
      }
      return b.receive(msg, sender);
    }
  });
  return { h, pending };
}

/** The image's stop control while it is busy (falls back to the toolbar's first button). */
function stopButton(h) {
  const buttons = h.root.querySelector('.ml-toolbar').querySelectorAll('button');
  const label = btn => [btn.textContent, btn.title, btn.getAttribute('aria-label')].filter(t => typeof t === 'string').join(' ');
  return buttons.find(btn => /Dừng|Stop/.test(label(btn))) || buttons[0];
}

const touchesSettings = keys => keys === null || keys === undefined || keys === 'settings'
  || (Array.isArray(keys) && keys.includes('settings'))
  || (typeof keys === 'object' && !Array.isArray(keys) && Object.prototype.hasOwnProperty.call(keys, 'settings'));

// TRANSLATE_VISIBLE stops walking the frame list as soon as STOP_ALL is received.
test('STOP_ALL received while TRANSLATE_VISIBLE waits on frame 0 stops TRANSLATE_VISIBLE reaching frame 1; frame 1 only gets SUMMARY and sends 0 POSTs', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const { h: frame0 } = await routedContent(b, pageSender(1, 0), { images: ['QUEx'] });
  const { h: frame1 } = await routedContent(b, pageSender(1, 1), { images: ['QUIy'] });
  assert.ok(b.sessionStored['frame:1:1'], 'frame 1 registered');

  const tvSeen = gate(), tvGate = gate();
  let holdTv = true;
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (frameId === undefined) {
      const r0 = await frame0.deliver(payload);
      await frame1.deliver(payload);
      return r0;
    }
    if (frameId === 0) {
      const reply = await frame0.deliver(payload);
      if (payload.action === 'TRANSLATE_VISIBLE' && holdTv) {
        holdTv = false;
        tvSeen.resolve();
        await tvGate.promise;
      }
      return reply;
    }
    if (frameId === 1) return frame1.deliver(payload);
    throw new Error(`unexpected frame ${frameId}`);
  });

  try {
    const tvPromise = b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
    await tvSeen.promise;
    // Frame 0 already got TRANSLATE_VISIBLE before Stop and posts its own image.
    await waitFor(() => app.posted.length === 1, 'frame 0 posts its image before Stop');

    const stopPromise = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await flush();

    tvGate.resolve();
    const [tvReply, stopReply] = await Promise.all([tvPromise, stopPromise]);
    await flush();

    assert.equal(tvReply.ok, true);
    assert.equal(stopReply.ok, true, 'STOP_ALL still completes normally');
    assert.deepEqual(structuredClone(b.sessionStored['stop:1']), { gen: 1, pending: false });
    assert.equal(
      b.tabMessages.filter(m => m.frameId === 1 && m.payload.action === 'TRANSLATE_VISIBLE').length, 0,
      'frame 1 must not receive TRANSLATE_VISIBLE after STOP_ALL was received'
    );
    assert.ok(b.tabMessages.some(m => m.frameId === 1 && m.payload.action === 'SUMMARY'), 'frame 1 is only asked SUMMARY');
    assert.ok(b.tabMessages.some(m => m.frameId === undefined && m.payload.action === 'STOP_ALL'), 'stop broadcast still sent in STOP_ALL turn');
    assert.equal(frame1.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0);
    assert.equal(app.posted.length, 1, 'app receives 0 POSTs from frame 1');
  } finally {
    tvGate.resolve();
  }
});

// The context-menu handler captures stopGen in the tab queue so a pre-Stop click never POSTs.
test('context-menu translate carries the stop gen of the click; pre-Stop click is refused with 0 POSTs and no BEGIN_TURN, post-Stop click POSTs', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const { h } = await routedContent(b, pageSender(1, 0), { images: ['QUEx'] });

  const held = [];
  let imageSeen = gate();
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (payload.type === 'TRANSLATE_IMAGE') {
      // Hold delivery to the frame without blocking the background.
      held.push(structuredClone(payload));
      imageSeen.resolve();
      return undefined;
    }
    return h.deliver(payload);
  });
  const info = { menuItemId: 'manga-lens-translate', srcUrl: h.imgs[0].src, frameId: 0, pageUrl: 'https://comic.example/' };
  const tab = { id: 1, url: 'https://comic.example/' };

  // Part 1: menu clicked BEFORE Stop; delivery held until STOP_ALL has finished.
  h.contextMenu(h.imgs[0]);
  b.clickMenu(info, tab);
  const stopReply = await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
  assert.equal(stopReply.ok, true);
  await imageSeen.promise;
  assert.equal(held.length, 1);
  assert.equal(held[0].url, h.imgs[0].src);
  assert.equal(held[0].stopGen, 0, 'TRANSLATE_IMAGE carries the gen read in the menu turn (before Stop)');

  h.deliver(held[0]);
  await flush();
  await waitFor(() => h.sendPage('SUMMARY').busy === 0, 'pre-Stop menu turn settles');
  await flush();
  assert.equal(h.sentMessages.filter(m => m.type === 'BEGIN_TURN').length, 0, 'no BEGIN_TURN for a menu turn');
  for (const create of h.sentMessages.filter(m => m.type === 'CREATE_JOB')) assert.equal(create.stopGen, 0);
  assert.equal(app.posted.length, 0, 'app receives 0 POSTs for a menu click made before Stop');
  assert.equal(h.sendPage('SUMMARY').done, 0);
  assert.equal(h.root.querySelector('.ml-toolbar').className, 'ml-toolbar');

  // Part 2: menu clicked AFTER Stop finished -> new gen, POST goes out.
  imageSeen = gate();
  h.contextMenu(h.imgs[0]);
  b.clickMenu(info, tab);
  await imageSeen.promise;
  assert.equal(held[1].stopGen, 1);
  h.deliver(held[1]);
  await waitFor(() => app.posted.length === 1, 'post-Stop menu click POSTs');
  assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').at(-1).stopGen, 1);
  assert.equal(h.sentMessages.filter(m => m.type === 'BEGIN_TURN').length, 0);
  await waitFor(() => h.sendPage('SUMMARY').done === 1, 'post-Stop menu click translates');
});

// CANCEL_SUBMISSION lets the image's Stop button cancel a CREATE_JOB before it has a job ID.
test('image Stop during submission sends CANCEL_SUBMISSION: 0 POSTs before fetch, DELETE when the app already issued an ID, and other frames cannot cancel', async () => {
  // Case 1: Stop while background is sealing the POST -> 0 POSTs, idle without error.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    let armed = false;
    const encryptSeen = gate(), encryptGate = gate();
    const b = await background({
      stored: { secret: SECRET },
      apps: { 8767: app },
      subtleHooks: {
        async beforeEncrypt() {
          if (!armed) return;
          armed = false;
          encryptSeen.resolve();
          await encryptGate.promise;
        }
      }
    });
    const { h, pending } = await routedContent(b, pageSender(1, 0));
    const page = h.sentMessages.find(m => m.type === 'FRAME').page;
    try {
      armed = true;
      h.root.querySelector('.ml-toolbar').querySelector('button').click();
      await encryptSeen.promise;
      assert.equal(h.sendPage('SUMMARY').busy, 1);
      const create = h.sentMessages.find(m => m.type === 'CREATE_JOB');
      assert.match(create.submission, /^[a-f0-9]{32}$/);

      stopButton(h).click();
      await waitFor(() => h.sentMessages.some(m => m.type === 'CANCEL_SUBMISSION'), 'CANCEL_SUBMISSION sent on image Stop');
      const cancel = h.sentMessages.find(m => m.type === 'CANCEL_SUBMISSION');
      assert.equal(cancel.submission, create.submission);
      assert.equal(cancel.page, page);
      await Promise.all(pending.cancels);

      encryptGate.resolve();
      await Promise.all(pending.creates);
      await flush();
      assert.deepEqual(app.posted, [], 'app receives 0 POSTs for a stopped submission');
      assert.equal(h.sendPage('SUMMARY').busy, 0);
      assert.equal(h.sendPage('SUMMARY').done, 0);
      assert.equal(h.root.querySelector('.ml-toolbar').className, 'ml-toolbar', 'idle, no error');
    } finally {
      encryptGate.resolve();
    }
  }

  // Case 2a: POST reached the app (reply held at the app, and later held on the way to content) -> DELETE that ID.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    const holdCreateReply = { gate: gate() };
    const { h, pending } = await routedContent(b, pageSender(1, 0), { holdCreateReply });
    const postSeen = gate(), postGate = gate();
    app.onPostJob = async () => { postSeen.resolve(); await postGate.promise; };
    try {
      h.root.querySelector('.ml-toolbar').querySelector('button').click();
      await postSeen.promise;
      const id = app.posted[0].id;

      stopButton(h).click();
      await waitFor(() => h.sentMessages.some(m => m.type === 'CANCEL_SUBMISSION'), 'CANCEL_SUBMISSION sent on image Stop');
      await Promise.all(pending.cancels);

      postGate.resolve();
      await waitFor(() => app.deleted.includes(id), 'background DELETEs the job of the cancelled submission');
      await waitFor(() => b.sessionStored[`job:${id}`] === undefined, 'owner record removed');

      holdCreateReply.gate.resolve();
      await flush();
      assert.equal(app.posted.length, 1, 'no second POST');
      assert.equal(h.sendPage('SUMMARY').busy, 0);
      assert.equal(h.root.querySelector('.ml-toolbar').className, 'ml-toolbar');
    } finally {
      postGate.resolve();
      holdCreateReply.gate.resolve();
    }
  }

  // Case 2b: owner already written, reply not yet back at content -> DELETE that ID.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
    const holdCreateReply = { gate: gate() };
    const { h, pending } = await routedContent(b, pageSender(1, 0), { holdCreateReply });
    try {
      h.root.querySelector('.ml-toolbar').querySelector('button').click();
      await waitFor(() => pending.creates.length === 1, 'CREATE_JOB sent');
      const reply = await pending.creates[0];
      assert.equal(reply.ok, true);
      const id = reply.data.id;
      assert.ok(b.sessionStored[`job:${id}`]);

      stopButton(h).click();
      await waitFor(() => h.sentMessages.some(m => m.type === 'CANCEL_SUBMISSION'), 'CANCEL_SUBMISSION sent on image Stop');
      await Promise.all(pending.cancels);
      await waitFor(() => app.deleted.includes(id), 'DELETE while reply is still held from content');
      assert.equal(b.sessionStored[`job:${id}`], undefined);

      holdCreateReply.gate.resolve();
      await flush();
      assert.equal(app.posted.length, 1);
      assert.equal(h.root.querySelector('.ml-toolbar').className, 'ml-toolbar');
    } finally {
      holdCreateReply.gate.resolve();
    }
  }

  // Case 3: another frame / another tab sends CANCEL_SUBMISSION with the same code -> no effect.
  {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    let armed = false;
    const encryptSeen = gate(), encryptGate = gate();
    const b = await background({
      stored: { secret: SECRET },
      apps: { 8767: app },
      subtleHooks: {
        async beforeEncrypt() {
          if (!armed) return;
          armed = false;
          encryptSeen.resolve();
          await encryptGate.promise;
        }
      }
    });
    const { h } = await routedContent(b, pageSender(1, 0));
    await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 1));
    await b.receive({ type: 'FRAME', page: PAGE_C, since: 1000 }, pageSender(2, 0));
    try {
      armed = true;
      h.root.querySelector('.ml-toolbar').querySelector('button').click();
      await encryptSeen.promise;
      const { submission } = h.sentMessages.find(m => m.type === 'CREATE_JOB');
      assert.match(submission, /^[a-f0-9]{32}$/);
      await b.receive({ type: 'CANCEL_SUBMISSION', submission, page: PAGE_B }, pageSender(1, 1));
      await b.receive({ type: 'CANCEL_SUBMISSION', submission, page: PAGE_C }, pageSender(2, 0));

      encryptGate.resolve();
      await waitFor(() => h.sendPage('SUMMARY').done === 1, 'own submission still translates');
      assert.equal(app.posted.length, 1);
      assert.deepEqual(app.deleted, []);
    } finally {
      encryptGate.resolve();
    }
  }
});

// The click handler ignores clicks when the image source changed since the last layout.
test('Dịch click is ignored when the image source changed since layout, and translates the new source after re-layout', async () => {
  const decoded = [];
  const h = await setupContentHarness({
    initialImages: ['QUEx'],
    sendMessageHandler: async msg => {
      if (msg.type === 'FRAME' || msg.type === 'LEAVE' || msg.type === 'CANCEL_JOB') return { ok: true, data: {} };
      if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 0 } };
      if (msg.type === 'STATUS') return CONNECTED_REPLY;
      if (msg.type === 'FETCH_IMAGE') return { ok: false, code: 'fetch', error: 'test' };
      if (msg.type === 'CREATE_JOB') return { ok: true, data: { id: '00000000-0000-4000-8000-000000000001', status: 'queued' } };
      if (msg.type === 'POLL_JOB') return DONE_POLL_REPLY;
      return { ok: true, data: {} };
    }
  });
  h.setDecodeHandler(async image => {
    decoded.push(image);
    return { width: 400, height: 600, closed: false, close() { this.closed = true; } };
  });
  const img = h.imgs[0];
  const A = 'https://comic.example/a.png';
  const B = 'https://comic.example/b.png';
  img.src = A; img.currentSrc = A;
  h.runLayout();
  await flush();

  // Source changes to B without a new layout; user clicks the button that still shows A.
  img.src = B; img.currentSrc = B;
  const before = h.sentMessages.length;
  decoded.length = 0;
  h.root.querySelector('.ml-toolbar').querySelector('button').click();
  await flush();
  const stale = h.sentMessages.slice(before).filter(m => ['FETCH_IMAGE', 'CREATE_JOB', 'BEGIN_TURN'].includes(m.type));
  assert.deepEqual(stale, [], 'stale click must not read the image or send anything');
  assert.equal(decoded.length, 0, 'stale click must not decode the image');
  assert.equal(h.sendPage('SUMMARY').busy, 0);

  // After re-layout the click translates source B.
  h.runLayout();
  await flush();
  const mark = h.sentMessages.length;
  h.root.querySelector('.ml-toolbar').querySelector('button').click();
  const evidence = () => {
    const out = h.sentMessages.slice(mark).filter(m => m.type === 'FETCH_IMAGE' || m.type === 'CREATE_JOB').map(m => JSON.stringify(m));
    for (const d of decoded) out.push(typeof d === 'string' ? d : String(d?.currentSrc || d?.src || d?.url || ''));
    return out;
  };
  await waitFor(() => evidence().some(e => e.includes('b.png')), 'click after re-layout reads source B');
  assert.ok(!evidence().some(e => e.includes('a.png')), 'old source A is never read');
});

// The LEAVE handler marks the page left and deletes owned jobs even when reading settings throws.
test('LEAVE marks the page left and DELETEs its job even when reading settings throws', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  let failSettings = false;
  const b = await background({
    stored: { secret: SECRET },
    apps: { 8767: app },
    localHooks: {
      async beforeGet(keys) {
        if (failSettings && touchesSettings(keys)) throw new Error('storage.local read failed');
      }
    }
  });
  const sender = pageSender(1, 0);
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender)).ok, true);
  const job = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
  assert.equal(job.ok, true);

  failSettings = true;
  await b.receive({ type: 'LEAVE', page: PAGE_A }, sender);
  await waitFor(() => app.deleted.includes(job.data.id), 'job DELETEd on LEAVE');
  assert.ok(b.sessionStored[`left:1:0:${PAGE_A}`], 'left mark written');
  await waitFor(() => b.sessionStored[`job:${job.data.id}`] === undefined, 'owner record removed');
});

// Passes on current code; must fail if BEGIN_TURN skips the tab queue (it would then get
// gen 0 at once and POST before STOP_ALL ran, or be refused afterwards).
test('BEGIN_TURN queued behind a waiting STOP_ALL gets the new gen and POSTs only after earlier turns finish', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const { h: frame1 } = await routedContent(b, pageSender(1, 1), { images: ['QUIy'] });

  const tvSeen = gate(), tvGate = gate();
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (frameId === undefined) {
      await frame1.deliver(payload);
      return FAKE_SUMMARY;
    }
    if (frameId === 0) {
      if (payload.action === 'TRANSLATE_VISIBLE') {
        tvSeen.resolve();
        await tvGate.promise;
      }
      return FAKE_SUMMARY;
    }
    if (frameId === 1) {
      if (payload.action === 'TRANSLATE_VISIBLE') return FAKE_SUMMARY;
      return frame1.deliver(payload);
    }
    throw new Error(`unexpected frame ${frameId}`);
  });

  try {
    const tvPromise = b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
    await tvSeen.promise;
    const stopPromise = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await flush();

    frame1.root.querySelector('.ml-toolbar').querySelector('button').click();
    await waitFor(() => frame1.sentMessages.some(m => m.type === 'BEGIN_TURN'), 'BEGIN_TURN sent after STOP_ALL');
    await flush();
    assert.equal(app.posted.length, 0, 'no POST while earlier turns are still running');
    assert.equal(frame1.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0);

    tvGate.resolve();
    const [tvReply, stopReply] = await Promise.all([tvPromise, stopPromise]);
    assert.equal(tvReply.ok, true);
    assert.equal(stopReply.ok, true);
    await waitFor(() => app.posted.length === 1, 'click after Stop POSTs');
    assert.equal(frame1.sentMessages.filter(m => m.type === 'CREATE_JOB').at(-1).stopGen, 1);
    await waitFor(() => frame1.sendPage('SUMMARY').done === 1, 'click after Stop translates');
    assert.deepEqual(app.deleted, []);
  } finally {
    tvGate.resolve();
  }
});

// Passes on current code; must fail if the in-memory left/closed mark is removed: every
// storage.session read and write is held after createJob passed its storage checks, and
// the storage marks of LEAVE / onRemoved stay unwritten.
test('in-memory left/closed mark alone refuses the POST while all storage.session access is held', async () => {
  for (const variant of ['leave', 'close']) {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const tabId = variant === 'leave' ? 1 : 2;
    let holdAll = false;
    const encryptSeen = gate(), allGate = gate(), markGate = gate();
    let armed = false;
    const b = await background({
      stored: { secret: SECRET },
      apps: { 8767: app },
      subtleHooks: {
        async beforeEncrypt() {
          if (!armed) return;
          armed = false;
          holdAll = true;
          encryptSeen.resolve();
        }
      },
      sessionHooks: {
        async beforeGet() { if (holdAll) await allGate.promise; },
        async beforeSet(values) {
          if (holdAll) await allGate.promise;
          if (Object.keys(values).some(k => k.startsWith('left:') || k.startsWith('closed:'))) await markGate.promise;
        },
        async beforeRemove() { if (holdAll) await allGate.promise; }
      }
    });
    const sender = pageSender(tabId, 0);
    await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender);

    try {
      armed = true;
      const createPromise = b.receive(
        { type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 },
        sender
      );
      await encryptSeen.promise;
      await flush();

      let leavePromise = null;
      if (variant === 'leave') leavePromise = b.receive({ type: 'LEAVE', page: PAGE_A }, sender);
      else b.fireTabRemoved(tabId);
      await flush();
      assert.equal(b.sessionStored[`left:${tabId}:0:${PAGE_A}`], undefined);
      assert.equal(b.sessionStored[`closed:${tabId}`], undefined);

      allGate.resolve();
      const createReply = await createPromise;
      assert.equal(createReply.ok, false, `${variant}: createJob refused`);
      assert.equal(createReply.posted, false);
      assert.deepEqual(app.posted, [], `${variant}: app receives 0 POSTs`);

      markGate.resolve();
      if (leavePromise) await leavePromise;
    } finally {
      allGate.resolve();
      markGate.resolve();
    }
  }
});

// ---- Pre-POST stop barrier and tab queue ordering ----

// A STOP_ALL receipt barrier blocks the POST of a job already being sealed while Stop still waits in the tab queue.
test('STOP_ALL blocks the POST of a job already being sealed while Stop still waits in the tab queue', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  let armed = false;
  const encryptSeen = gate(), encryptGate = gate();
  const b = await background({
    stored: { secret: SECRET },
    apps: { 8767: app },
    subtleHooks: {
      async beforeEncrypt() {
        if (!armed) return;
        armed = false;
        encryptSeen.resolve();
        await encryptGate.promise;
      }
    }
  });
  const { h: frame0, pending } = await routedContent(b, pageSender(1, 0), { images: ['QUEx'] });
  const tvGate = gate();
  let holdTv = true;
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    const reply = await frame0.deliver(payload);
    if (frameId === 0 && payload.action === 'TRANSLATE_VISIBLE' && holdTv) {
      holdTv = false;
      await tvGate.promise;
    }
    return reply;
  });

  try {
    armed = true;
    const tvPromise = b.receive({ type: 'PAGE', action: 'TRANSLATE_VISIBLE', tabId: 1, translator: { mode: 'local' } }, EXT_SENDER);
    // Frame 0 got Translate before Stop and is sealing its CREATE_JOB body.
    await encryptSeen.promise;
    assert.equal(frame0.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1);

    // Stop is received now; its queue turn waits behind the held TRANSLATE_VISIBLE.
    const stopPromise = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await flush();

    encryptGate.resolve();
    await Promise.all(pending.creates);
    await flush();
    assert.deepEqual(app.posted, [], 'no POST leaves after STOP_ALL was received, even before its queue turn ran');

    tvGate.resolve();
    const [tvReply, stopReply] = await Promise.all([tvPromise, stopPromise]);
    assert.equal(tvReply.ok, true);
    assert.equal(stopReply.ok, true);
    await flush();
    assert.deepEqual(app.posted, [], 'still no POST after Stop completed');
    assert.deepEqual(structuredClone(b.sessionStored['stop:1']), { gen: 1, pending: false });
    assert.equal(b.sessionStored['stopRequest:1'], undefined, 'the durable stop request is cleared once Stop ran');
    await waitFor(() => frame0.sendPage('SUMMARY').busy === 0, 'frame 0 settles');
  } finally {
    encryptGate.resolve();
    tvGate.resolve();
  }
});

// A received STOP_ALL is persisted at receipt so a worker restart before its queue turn still replays it.
test('a STOP_ALL received by a worker that dies before its queue turn is replayed by the next worker', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const stored = { secret: SECRET };
  const sessionStored = {};
  const sender = pageSender(1, 0);
  let armKill = false, killed = false;
  const w1Dead = gate();
  const stallIfKilled = async () => {
    if (!killed) return;
    w1Dead.resolve();
    await new Promise(() => {});
  };
  const w1 = await background({
    stored,
    sessionStored,
    apps: { 8767: app },
    frameHandler: async () => FAKE_SUMMARY,
    sessionHooks: {
      beforeGet: stallIfKilled,
      beforeRemove: stallIfKilled,
      async beforeSet(values) {
        await stallIfKilled();
        // Die right after the request written at receipt (still open), before the Stop turn
        // turns it into the pending stop mark.
        const request = values['stopRequest:1'];
        if (armKill && request && request.consumedGen === undefined) killed = true;
      }
    }
  });
  assert.equal((await w1.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender)).ok, true);
  const job = await w1.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
  assert.equal(job.ok, true);

  // A stale request for a tab that no longer exists must be dropped, not replayed.
  sessionStored['stopRequest:5'] = { at: Date.now() };

  armKill = true;
  void w1.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
  await waitFor(() => sessionStored['stopRequest:1'] !== undefined, 'stop request written at receipt');
  await flush();
  assert.equal(sessionStored['stopRequest:1'].consumedGen, undefined, 'the request is still open');
  assert.equal(sessionStored['stop:1'], undefined, 'worker 1 died before its Stop turn raised the gen');
  assert.deepEqual(app.deleted, [], 'worker 1 died before its Stop turn cancelled anything');

  const w2Broadcasts = [];
  await background({
    stored,
    sessionStored,
    apps: { 8767: app },
    tabGet: tabId => { if (tabId === 5) throw new Error('No tab with id: 5'); return { id: tabId }; },
    frameHandler: async (tabId, frameId, payload) => {
      if (frameId === undefined) w2Broadcasts.push({ tabId, action: payload.action });
      return FAKE_SUMMARY;
    }
  });
  await waitFor(() => app.deleted.includes(job.data.id), 'worker 2 replays Stop and DELETEs the pre-Stop job');
  await waitFor(() => sessionStored['stopRequest:1'] === undefined, 'replayed request cleared');
  assert.equal(sessionStored['stop:1']?.gen, 1, 'the replayed Stop raised the gen');
  assert.ok(w2Broadcasts.some(m => m.tabId === 1 && m.action === 'STOP_ALL'), 'the replayed Stop reaches the frames');
  await waitFor(() => sessionStored['stopRequest:5'] === undefined, 'request of a closed tab removed');
  assert.ok(!w2Broadcasts.some(m => m.tabId === 5), 'nothing is sent to a closed tab');
});

// The menu turn names the clicked document's page token so a replacement document ignores it.
test('a context-menu translate only reaches the document that was clicked, not one that replaced it in the frame', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const sender = pageSender(1, 0);
  const { h: docA } = await routedContent(b, sender, { images: ['QUEx'] });
  const pageA = docA.sentMessages.find(m => m.type === 'FRAME').page;
  let current = docA;
  const busyGate = gate();
  const images = [];
  b.setFrameHandler(async (tabId, frameId, payload) => {
    assert.equal(tabId, 1);
    if (payload.type === 'TRANSLATE_IMAGE') images.push(structuredClone(payload));
    const reply = await current.deliver(payload);
    // OPEN_PANEL keeps the tab queue busy without sending any image to the app.
    if (payload.action === 'OPEN_PANEL') await busyGate.promise;
    return reply;
  });
  const info = { menuItemId: 'manga-lens-translate', srcUrl: docA.imgs[0].src, frameId: 0, pageUrl: 'https://comic.example/' };
  const tab = { id: 1, url: 'https://comic.example/' };

  try {
    // The tab queue is busy with an OPEN_PANEL that waits on the frame.
    const busyPromise = b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
    await flush();
    const postedBefore = app.posted.length;
    assert.equal(postedBefore, 0);

    // The user clicks the menu in document A; A then navigates to B in the same frame.
    docA.contextMenu(docA.imgs[0]);
    b.clickMenu(info, tab);
    await flush();
    await b.receive({ type: 'LEAVE', page: pageA }, sender);
    const { h: docB } = await routedContent(b, sender, { images: ['QUEx'] });
    const pageB = docB.sentMessages.find(m => m.type === 'FRAME').page;
    assert.notEqual(pageA, pageB);
    current = docB;

    busyGate.resolve();
    assert.equal((await busyPromise).ok, true);
    await waitFor(() => images.length === 1, 'menu turn runs once the queue is free');
    assert.equal(images[0].page, pageA, 'the menu command names the document that was clicked');
    await flush();
    await waitFor(() => docB.sendPage('SUMMARY').busy === 0, 'document B stays idle');
    assert.equal(docB.sentMessages.filter(m => m.type === 'CREATE_JOB' || m.type === 'BEGIN_TURN').length, 0, 'document B ignores a command for A');
    assert.equal(app.posted.length, postedBefore, 'app receives 0 POSTs from the stale menu command');

    // A normal menu click on the current document still translates.
    docB.contextMenu(docB.imgs[0]);
    b.clickMenu({ ...info, srcUrl: docB.imgs[0].src }, tab);
    await waitFor(() => images.length === 2, 'second menu turn');
    assert.equal(images[1].page, pageB);
    await waitFor(() => app.posted.length === postedBefore + 1, 'the menu translate of the current document POSTs');
  } finally {
    busyGate.resolve();
  }
});

// An image Stop is persisted so it survives a worker restart right after the job owner is written.
test('an image Stop survives a worker restart that happens right after the job owner is written', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const stored = { secret: SECRET };
  const sessionStored = {};
  const sender = pageSender(1, 0);
  let armKill = false, killed = false;
  const stallIfKilled = async () => { if (killed) await new Promise(() => {}); };
  const w1 = await background({
    stored,
    sessionStored,
    apps: { 8767: app },
    sessionHooks: {
      beforeGet: stallIfKilled,
      beforeRemove: stallIfKilled,
      async beforeSet(values) {
        await stallIfKilled();
        if (armKill && Object.keys(values).some(key => key.startsWith('job:'))) killed = true;
      }
    }
  });
  const { h, pending } = await routedContent(w1, sender);
  const postSeen = gate(), postGate = gate();
  app.onPostJob = async () => { postSeen.resolve(); await postGate.promise; };
  try {
    h.root.querySelector('.ml-toolbar').querySelector('button').click();
    await postSeen.promise;
    const id = app.posted[0].id;

    // The POST reached the app but no owner record exists yet; the user stops this image.
    stopButton(h).click();
    await waitFor(() => h.sentMessages.some(m => m.type === 'CANCEL_SUBMISSION'), 'CANCEL_SUBMISSION sent');
    await Promise.all(pending.cancels);
    assert.equal(sessionStored[`job:${id}`], undefined, 'owner not written yet when the Stop arrived');

    // Worker 1 dies right after writing the owner, before its post-POST checks.
    armKill = true;
    postGate.resolve();
    await waitFor(() => sessionStored[`job:${id}`] !== undefined && killed, 'owner written, then worker 1 died');
    await flush();
    assert.ok(!app.deleted.includes(id));

    await background({ stored, sessionStored, apps: { 8767: app } });
    await waitFor(() => app.deleted.includes(id), 'worker 2 cancels the job the user stopped');
  } finally {
    postGate.resolve();
  }
});

// LEAVE and tab close still delete owned jobs even if writing the left:/closed: mark fails.
test('LEAVE and tab close still DELETE owned jobs when writing their mark to storage.session fails', async () => {
  for (const kind of ['left:', 'closed:']) {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    const b = await background({
      stored: { secret: SECRET },
      apps: { 8767: app },
      sessionHooks: {
        async beforeSet(values) {
          if (Object.keys(values).some(key => key.startsWith(kind))) throw new Error('storage.session write failed');
        }
      }
    });
    const sender = pageSender(1, 0);
    assert.equal((await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender)).ok, true);
    const job = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
    assert.equal(job.ok, true);

    if (kind === 'left:') await b.receive({ type: 'LEAVE', page: PAGE_A }, sender);
    else b.fireTabRemoved(1);
    await waitFor(() => app.deleted.includes(job.data.id), `${kind} write failure still DELETEs the owned job`);
    await waitFor(() => b.sessionStored[`job:${job.data.id}`] === undefined, 'owner record removed');
  }
});

// ---- Stop barrier resilience across settings/storage failures ----

// Even when the Stop turn cannot read settings, the Stop barrier stays active and Stop completes.
test('a Stop whose settings read fails still blocks the sealed POST and still completes', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  let armed = false, failSettings = false;
  const encryptSeen = gate(), encryptGate = gate();
  const b = await background({
    stored: { secret: SECRET },
    apps: { 8767: app },
    localHooks: {
      async beforeGet(keys) {
        if (failSettings && touchesSettings(keys)) throw new Error('storage.local read failed');
      }
    },
    subtleHooks: {
      async beforeEncrypt() {
        if (!armed) return;
        armed = false;
        encryptSeen.resolve();
        await encryptGate.promise;
      }
    }
  });
  const { h, pending } = await routedContent(b, pageSender(1, 0));
  b.setFrameHandler(async (tabId, frameId, payload) => h.deliver(payload));
  try {
    armed = true;
    h.root.querySelector('.ml-toolbar').querySelector('button').click();
    await encryptSeen.promise;

    failSettings = true;
    const stopPromise = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await flush();
    encryptGate.resolve();
    await Promise.all(pending.creates);
    await flush();
    assert.deepEqual(app.posted, [], 'no POST although the Stop turn could not read the settings');

    const stopReply = await stopPromise;
    assert.equal(stopReply.ok, true, 'the Stop still runs without the settings');
    assert.equal(b.sessionStored['stop:1']?.gen, 1);
    assert.ok(b.tabMessages.some(m => m.frameId === undefined && m.payload.action === 'STOP_ALL'), 'the Stop reaches the frames');
  } finally {
    encryptGate.resolve();
  }
});

// Startup clean-up of a consumed Stop request checks the request ID so it never deletes a newer Stop request.
test('cleaning up a consumed Stop request never deletes a newer Stop request', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const stored = { secret: SECRET };
  const X = '9'.repeat(32);
  const sessionStored = {
    'stopRequest:1': { at: Date.now(), id: X, consumedGen: 1 },
    'stop:1': { gen: 1, pending: false },
    'frame:1:0': { page: PAGE_A, since: 1000 }
  };
  const sender = pageSender(1, 0);
  let holdCleanup = true, removed = false, newWritten = false, killed = false;
  const cleanupSeen = gate(), cleanupGate = gate();
  const maybeKill = () => { if (removed && newWritten) killed = true; };
  const stallIfKilled = async () => { if (killed) await new Promise(() => {}); };
  await background({
    stored,
    sessionStored,
    apps: { 8767: app },
    frameHandler: async () => FAKE_SUMMARY,
    sessionHooks: {
      beforeGet: stallIfKilled,
      async beforeRemove(keys) {
        await stallIfKilled();
        const list = Array.isArray(keys) ? keys : [keys];
        if (list.includes('stopRequest:1') && holdCleanup) {
          holdCleanup = false;
          cleanupSeen.resolve();
          await cleanupGate.promise;
          queueMicrotask(() => { removed = true; maybeKill(); });
        }
      },
      async beforeSet(values) {
        await stallIfKilled();
        const record = values['stopRequest:1'];
        if (record && record.id !== X && record.consumedGen === undefined) queueMicrotask(() => { newWritten = true; maybeKill(); });
      }
    }
  }).then(async w2 => {
    await cleanupSeen.promise;
    // The user presses Stop while worker 2 is cleaning up the consumed request X.
    void w2.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await flush();
    cleanupGate.resolve();
  });
  await waitFor(() => killed, 'worker 2 dies once both the clean-up and the new request happened');
  const left = sessionStored['stopRequest:1'];
  assert.ok(left && left.id !== X, 'the newer Stop request survives the clean-up of X');

  const w3 = await background({ stored, sessionStored, apps: { 8767: app }, frameHandler: async () => FAKE_SUMMARY });
  await waitFor(() => sessionStored['stop:1']?.gen === 2, 'worker 3 replays the newer Stop');
  const job = await w3.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 1 }, sender);
  assert.equal(job.ok, false);
  assert.equal(job.code, 'stopped');
  assert.deepEqual(app.posted, [], 'a turn from before the newer Stop never POSTs');
});

// A frame confirmed gone during SUMMARY is blocked immediately without waiting for the tab's frame queue; a slow frame is not.
test('a frame found gone is blocked at once even while another frame holds the frame queue; a slow frame is not', async () => {
  for (const mode of ['gone', 'slow']) {
    const app = fakeApp(8767, { paired: [CLIENT_KEY] });
    let armed = false;
    const encryptSeen = gate(), encryptGate = gate();
    const b = await background({
      stored: { secret: SECRET },
      apps: { 8767: app },
      subtleHooks: {
        async beforeEncrypt() {
          if (!armed) return;
          armed = false;
          encryptSeen.resolve();
          await encryptGate.promise;
        }
      }
    });
    const { h: frameA, pending } = await routedContent(b, pageSender(1, 1), { images: ['QUEx'] });
    assert.equal((await b.receive({ type: 'FRAME', page: PAGE_B, since: 1000 }, pageSender(1, 2))).ok, true);
    const whoSeen = gate(), whoGate = gate(), summaryA = gate();
    b.setFrameHandler(async (tabId, frameId, payload) => {
      if (frameId === undefined) return {};
      if (frameId === 2 && payload.action === 'WHO') { whoSeen.resolve(); await whoGate.promise; return { page: PAGE_B }; }
      if (frameId === 1 && payload.action === 'SUMMARY') {
        summaryA.resolve();
        if (mode === 'gone') throw new Error('Could not establish connection. Receiving end does not exist.');
        return new Promise(() => {});
      }
      if (frameId === 1) return frameA.deliver(payload);
      return FAKE_SUMMARY;
    });
    try {
      armed = true;
      frameA.root.querySelector('.ml-toolbar').querySelector('button').click();
      await encryptSeen.promise;

      // Frame 2 holds the tab's frame queue: its FRAME with another page waits on WHO.
      void b.receive({ type: 'FRAME', page: PAGE_C, since: 2000 }, pageSender(1, 2));
      await whoSeen.promise;

      void b.receive({ type: 'PAGE', action: 'SUMMARY', tabId: 1 }, EXT_SENDER);
      await summaryA.promise;
      await flush();

      encryptGate.resolve();
      await Promise.all(pending.creates);
      await flush();
      if (mode === 'gone') assert.deepEqual(app.posted, [], 'the gone frame\'s job never POSTs');
      else assert.equal(app.posted.length, 1, 'a slow frame is not treated as gone');
    } finally {
      encryptGate.resolve();
      whoGate.resolve();
    }
  }
});

// An image Stop with a job ID is persisted until DELETE so a worker restart in between still cancels it.
test('an image Stop with a job ID survives a worker restart before the DELETE', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const stored = { secret: SECRET };
  const sessionStored = {};
  const sender = pageSender(1, 0);
  let armKill = false, killed = false;
  const stallIfKilled = async () => { if (killed) await new Promise(() => {}); };
  const w1 = await background({
    stored,
    sessionStored,
    apps: { 8767: app },
    subtleHooks: { beforeSign: stallIfKilled },
    sessionHooks: {
      beforeGet: stallIfKilled,
      beforeRemove: stallIfKilled,
      async beforeSet(values) {
        await stallIfKilled();
        if (armKill && Object.keys(values).some(key => key.startsWith('cancelJob:'))) queueMicrotask(() => { killed = true; });
      }
    }
  });
  assert.equal((await w1.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender)).ok, true);
  const job = await w1.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
  assert.equal(job.ok, true);

  armKill = true;
  void w1.receive({ type: 'CANCEL_JOB', id: job.data.id, page: PAGE_A }, sender);
  await waitFor(() => sessionStored[`cancelJob:${job.data.id}`] !== undefined && killed, 'cancel mark written, then worker 1 died');
  await flush();
  assert.ok(!app.deleted.includes(job.data.id), 'worker 1 died before its DELETE');

  await background({ stored, sessionStored, apps: { 8767: app } });
  await waitFor(() => app.deleted.includes(job.data.id), 'worker 2 DELETEs the job the user stopped');
});

// The post-POST check must also notice a Stop that is still waiting in the tab queue.
test('a Stop still waiting in the queue cancels a job whose POST reply was in flight', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const b = await background({ stored: { secret: SECRET }, apps: { 8767: app } });
  const sender = pageSender(1, 0);
  assert.equal((await b.receive({ type: 'FRAME', page: PAGE_A, since: 1000 }, sender)).ok, true);
  const postSeen = gate(), postGate = gate(), busyGate = gate();
  app.onPostJob = async () => { postSeen.resolve(); await postGate.promise; };
  b.setFrameHandler(async (tabId, frameId, payload) => {
    if (payload.action === 'OPEN_PANEL') { await busyGate.promise; return { ...FAKE_SUMMARY, opened: true }; }
    return FAKE_SUMMARY;
  });
  try {
    const createPromise = b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 0 }, sender);
    await postSeen.promise;
    const id = app.posted[0].id;

    // An OPEN_PANEL holds the tab queue; the Stop is received and waits behind it.
    const busyPromise = b.receive({ type: 'PAGE', action: 'OPEN_PANEL', tabId: 1 }, EXT_SENDER);
    await flush();
    const stopPromise = b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await flush();

    postGate.resolve();
    const reply = await createPromise;
    assert.equal(reply.ok, false);
    assert.equal(reply.code, 'stopped');
    await waitFor(() => app.deleted.includes(id), 'the in-flight job is DELETEd because a Stop was waiting');

    busyGate.resolve();
    await Promise.all([busyPromise, stopPromise]);
  } finally {
    postGate.resolve();
    busyGate.resolve();
  }
});

// ---- Stop barrier when storage read of stop:<tab> fails ----

// Fails if a Stop that cannot advance its gen (storage read of stop:<tab> fails) drops the
// "Stop pending" barrier: a job being sealed would then POST. The barrier lifts once a later
// Stop succeeds, so the tab can translate again.
test('a Stop that fails before advancing its gen keeps the barrier until a later Stop succeeds', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  let armed = false, failStopRead = false;
  const encryptSeen = gate(), encryptGate = gate();
  const b = await background({
    stored: { secret: SECRET },
    apps: { 8767: app },
    sessionHooks: {
      async beforeGet(keys) {
        if (failStopRead && (keys === 'stop:1' || (Array.isArray(keys) && keys.includes('stop:1')))) {
          failStopRead = false;
          throw new Error('storage.session read failed');
        }
      }
    },
    subtleHooks: {
      async beforeEncrypt() {
        if (!armed) return;
        armed = false;
        encryptSeen.resolve();
        await encryptGate.promise;
      }
    }
  });
  const { h, pending } = await routedContent(b, pageSender(1, 0));
  // The frames never get the Stop broadcast, so only the background barrier can block the POST.
  b.setFrameHandler(async (tabId, frameId, payload) => (payload.action === 'STOP_ALL' ? {} : h.deliver(payload)));
  try {
    armed = true;
    h.root.querySelector('.ml-toolbar').querySelector('button').click();
    await encryptSeen.promise;

    failStopRead = true;
    await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    assert.equal(failStopRead, false, 'the Stop turn hit the failing read');
    assert.equal(b.sessionStored['stop:1'], undefined, 'the failed Stop did not advance the gen');

    encryptGate.resolve();
    await Promise.all(pending.creates);
    await flush();
    assert.deepEqual(app.posted, [], 'the failed Stop still blocks the sealed POST');

    assert.equal((await b.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER)).ok, true);
    assert.equal(b.sessionStored['stop:1']?.gen, 1, 'the later Stop advances the gen');
    const page = b.sessionStored['frame:1:0']?.page;
    const job = await b.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page, stopGen: 1 }, pageSender(1, 0));
    assert.equal(job.ok, true, `after a successful Stop the tab translates again: ${JSON.stringify(job)}`);
    assert.equal(app.posted.length, 1);
  } finally {
    encryptGate.resolve();
  }
});

// Fails if the clean-up of a consumed request deletes whatever stopRequest:<tab> holds: worker 2
// reads the consumed request X, the user presses Stop (request Y written) before the clean-up is
// queued, and the clean-up must leave Y for a restarted worker to replay.
test('a clean-up queued after a newer Stop request was written leaves that request', async () => {
  const app = fakeApp(8767, { paired: [CLIENT_KEY] });
  const stored = { secret: SECRET };
  const X = '9'.repeat(32);
  const sessionStored = {
    'stopRequest:1': { at: Date.now(), id: X, consumedGen: 1 },
    'stop:1': { gen: 1, pending: false },
    'frame:1:0': { page: PAGE_A, since: 1000 }
  };
  const sender = pageSender(1, 0);
  let holdClosed = true, released = false, killed = false;
  const closedSeen = gate(), closedGate = gate();
  await background({
    stored,
    sessionStored,
    apps: { 8767: app },
    frameHandler: async () => FAKE_SUMMARY,
    sessionHooks: {
      async beforeGet(keys) {
        if (killed) await new Promise(() => {});
        // The replay reads stopRequest:1 and closed:1 together; hold the closed:1 read so the
        // request X is already read when the user presses Stop.
        if (keys === 'closed:1' && holdClosed) {
          holdClosed = false;
          closedSeen.resolve();
          await closedGate.promise;
          released = true;
          return;
        }
        // The newer Stop's own turn starts by reading stop:1: worker 2 dies there.
        if (released && keys === 'stop:1') {
          killed = true;
          await new Promise(() => {});
        }
      },
      async beforeSet() { if (killed) await new Promise(() => {}); },
      async beforeRemove() { if (killed) await new Promise(() => {}); }
    }
  }).then(async w2 => {
    await closedSeen.promise;
    void w2.receive({ type: 'PAGE', action: 'STOP_ALL', tabId: 1 }, EXT_SENDER);
    await waitFor(() => sessionStored['stopRequest:1']?.id !== X, 'the newer request Y is written');
    closedGate.resolve();
  });
  await waitFor(() => killed, 'worker 2 dies when the newer Stop turn starts');
  const left = sessionStored['stopRequest:1'];
  assert.ok(left && left.id !== X && left.consumedGen === undefined, 'the newer open request survives the clean-up of X');

  const w3 = await background({ stored, sessionStored, apps: { 8767: app }, frameHandler: async () => FAKE_SUMMARY });
  await waitFor(() => sessionStored['stop:1']?.gen === 2, 'worker 3 replays the newer Stop');
  const job = await w3.receive({ type: 'CREATE_JOB', image: 'data:image/png;base64,QUEx', translator: { mode: 'local' }, page: PAGE_A, stopGen: 1 }, sender);
  assert.equal(job.ok, false);
  assert.equal(job.code, 'stopped');
  assert.deepEqual(app.posted, [], 'a turn from before the newer Stop never POSTs');
});
