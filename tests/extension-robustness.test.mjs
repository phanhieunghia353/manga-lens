// Every wait is bounded (2 s); assertions compare primitives only (a failing comparison of fake DOM objects prints the whole tree).
import test, { afterEach } from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import vm from 'node:vm';
import { createCipheriv, createDecipheriv, createHash, createHmac, randomBytes } from 'node:crypto';

const rawSource = file => readFile(new URL(`../extension/${file}`, import.meta.url), 'utf8');
const source = async file => file === 'common.js'
  ? (await Promise.all(['text/vi.js', 'text/en.js', 'common.js'].map(rawSource))).join('\n')
  : rawSource(file);

const liveTimers = new Set();
const activeHarnesses = [];

afterEach(() => {
  for (const h of activeHarnesses) h.closed = true;
  activeHarnesses.length = 0;
  for (const h of liveTimers) clearTimeout(h);
  liveTimers.clear();
});

const flush = async (turns = 15) => {
  for (let i = 0; i < turns; i += 1) await new Promise(setImmediate);
};

const gate = () => {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
};

const WAIT_LIMIT_MS = 2000;

function bounded(promise, label = 'wait', ms = WAIT_LIMIT_MS) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = globalThis.setTimeout(() => {
      liveTimers.delete(timer);
      reject(new Error(`Timed out after ${ms} ms waiting for ${label}`));
    }, ms);
    liveTimers.add(timer);
  });
  return Promise.race([Promise.resolve(promise), timeout]).finally(() => {
    liveTimers.delete(timer);
    globalThis.clearTimeout(timer);
  });
}

// ---- Minimal real image byte builders ----

function u32be(n) {
  return [(n >>> 24) & 0xff, (n >>> 16) & 0xff, (n >>> 8) & 0xff, n & 0xff];
}
function u16be(n) {
  return [(n >>> 8) & 0xff, n & 0xff];
}
function u32le(n) {
  return [n & 0xff, (n >>> 8) & 0xff, (n >>> 16) & 0xff, (n >>> 24) & 0xff];
}
function u24le(n) {
  return [n & 0xff, (n >>> 8) & 0xff, (n >>> 16) & 0xff];
}
function u16le(n) {
  return [n & 0xff, (n >>> 8) & 0xff];
}
function ascii(str) {
  return [...str].map(c => c.charCodeAt(0));
}

function makePng(width, height) {
  return new Uint8Array([
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
    ...u32be(13), ...ascii('IHDR'),
    ...u32be(width), ...u32be(height),
    8, 2, 0, 0, 0,
    0, 0, 0, 0,
    ...u32be(0), ...ascii('IEND'), 0, 0, 0, 0
  ]);
}

function makeJpeg(width, height, { sof = 0xc0, withApp0 = true } = {}) {
  const bytes = [0xff, 0xd8];
  if (withApp0) {
    bytes.push(0xff, 0xe0, ...u16be(16), ...ascii('JFIF'), 0, 1, 1, 0, 0, 1, 0, 1, 0, 0);
  }
  bytes.push(0xff, sof, ...u16be(11), 8, ...u16be(height), ...u16be(width), 1, 1, 0x11, 0);
  bytes.push(0xff, 0xd9);
  return new Uint8Array(bytes);
}

function makeGif(screenW, screenH, { left = 0, top = 0, frameW = screenW, frameH = screenH } = {}) {
  return new Uint8Array([
    ...ascii('GIF89a'),
    ...u16le(screenW), ...u16le(screenH), 0x00, 0x00, 0x00,
    0x2c, ...u16le(left), ...u16le(top), ...u16le(frameW), ...u16le(frameH), 0x00,
    0x02, 0x00, 0x3b
  ]);
}

function makeWebpVp8(width, height) {
  const payload = [0x00, 0x00, 0x00, 0x9d, 0x01, 0x2a, ...u16le(width & 0x3fff), ...u16le(height & 0x3fff)];
  const riffSize = 4 + 8 + payload.length;
  return new Uint8Array([
    ...ascii('RIFF'), ...u32le(riffSize), ...ascii('WEBP'),
    ...ascii('VP8 '), ...u32le(payload.length), ...payload
  ]);
}

function makeWebpVp8l(width, height) {
  const packed = ((width - 1) & 0x3fff) | (((height - 1) & 0x3fff) << 14);
  const payload = [0x2f, ...u32le(packed)];
  const riffSize = 4 + 8 + payload.length;
  return new Uint8Array([
    ...ascii('RIFF'), ...u32le(riffSize), ...ascii('WEBP'),
    ...ascii('VP8L'), ...u32le(payload.length), ...payload, 0x00
  ]);
}

function makeWebpVp8x(width, height) {
  const payload = [0, 0, 0, 0, ...u24le(width - 1), ...u24le(height - 1)];
  const riffSize = 4 + 8 + payload.length;
  return new Uint8Array([
    ...ascii('RIFF'), ...u32le(riffSize), ...ascii('WEBP'),
    ...ascii('VP8X'), ...u32le(payload.length), ...payload
  ]);
}

function makeBmp(width, height) {
  const dib = new Array(40).fill(0);
  dib.splice(0, 4, ...u32le(40));
  dib.splice(4, 4, ...u32le(width >>> 0));
  dib.splice(8, 4, ...u32le(height | 0));
  dib.splice(12, 2, ...u16le(1));
  dib.splice(14, 2, ...u16le(24));
  return new Uint8Array([
    ...ascii('BM'), ...u32le(54), 0, 0, 0, 0, ...u32le(54),
    ...dib
  ]);
}

function box(type, payload) {
  return [...u32be(8 + payload.length), ...ascii(type), ...payload];
}

function makeAvif(width, height, { brand = 'avif', withGrid = false } = {}) {
  const ftyp = box('ftyp', [...ascii(brand), ...u32be(0), ...ascii(brand), ...ascii('mif1')]);
  const ispe = box('ispe', [0, 0, 0, 0, ...u32be(width), ...u32be(height)]);
  const ipco = box('ipco', ispe);
  const iprp = box('iprp', ipco);
  const metaChildren = [...iprp];
  if (withGrid) {
    const infe = box('infe', [2, 0, 0, 0, ...u16be(1), ...u16be(0), ...ascii('grid'), 0]);
    const iinf = box('iinf', [0, 0, 0, 0, ...u16be(1), ...infe]);
    metaChildren.push(...iinf);
  }
  const meta = box('meta', [0, 0, 0, 0, ...metaChildren]);
  return new Uint8Array([...ftyp, ...meta]);
}

// ---- Shared / Renderer harness ----

async function setupRenderer({ createImageBitmapImpl } = {}) {
  const [common, rendererSrc] = await Promise.all([source('common.js'), source('renderer.js')]);
  const bitmapCalls = [];
  const context = vm.createContext({
    URL, Intl, atob, btoa, Blob, Uint8Array, DataView, TextDecoder,
    createImageBitmap: async (...args) => {
      bitmapCalls.push(args);
      if (createImageBitmapImpl) return createImageBitmapImpl(...args);
      return { width: 1, height: 1, close() {} };
    }
  });
  vm.runInContext(common, context);
  vm.runInContext(rendererSrc, context);
  return { renderer: context.MangaLens.renderer, bitmapCalls };
}

// ---- Image size parsing tests ----

test('renderer.imageSize parses PNG, JPEG (APP+SOF0, SOF2), GIF, WebP (VP8/VP8L/VP8X), BMP (+/- height), AVIF', async () => {
  const { renderer } = await setupRenderer();
  assert.equal(typeof renderer.imageSize, 'function', 'renderer.imageSize must exist');
  const expectSize = (actual, width, height) => {
    assert.ok(actual, `expected { width: ${width}, height: ${height} }, got ${actual}`);
    assert.equal(actual.width, width);
    assert.equal(actual.height, height);
  };

  expectSize(renderer.imageSize(makePng(640, 480), 'image/png'), 640, 480);
  expectSize(renderer.imageSize(makeJpeg(800, 600, { sof: 0xc0, withApp0: true }), 'image/jpeg'), 800, 600);
  expectSize(renderer.imageSize(makeJpeg(1024, 768, { sof: 0xc2, withApp0: false }), 'image/jpeg'), 1024, 768);

  expectSize(renderer.imageSize(makeGif(320, 240, { left: 10, top: 20, frameW: 100, frameH: 80 }), 'image/gif'), 320, 240);
  assert.equal(renderer.imageSize(makeGif(100, 100, { left: 50, top: 0, frameW: 60, frameH: 50 }), 'image/gif'), null, 'GIF frame exceeding screen returns null');

  expectSize(renderer.imageSize(makeWebpVp8(500, 700), 'image/webp'), 500, 700);
  expectSize(renderer.imageSize(makeWebpVp8l(512, 1024), 'image/webp'), 512, 1024);
  expectSize(renderer.imageSize(makeWebpVp8x(1200, 1600), 'image/webp'), 1200, 1600);

  expectSize(renderer.imageSize(makeBmp(300, 200), 'image/bmp'), 300, 200);
  expectSize(renderer.imageSize(makeBmp(300, -200), 'image/bmp'), 300, 200);

  expectSize(renderer.imageSize(makeAvif(900, 1200, { brand: 'avif' }), 'image/avif'), 900, 1200);
  assert.equal(renderer.imageSize(makeAvif(900, 1200, { brand: 'avis' }), 'image/avif'), null, 'AVIF brand avis returns null');
  assert.equal(renderer.imageSize(makeAvif(900, 1200, { brand: 'avif', withGrid: true }), 'image/avif'), null, 'AVIF with grid item returns null');
});

test('renderer.imageSize returns null for truncated headers, ICO, and JXL', async () => {
  const { renderer } = await setupRenderer();
  assert.equal(typeof renderer.imageSize, 'function', 'renderer.imageSize must exist');

  assert.equal(renderer.imageSize(makePng(100, 100).subarray(0, 16), 'image/png'), null);
  assert.equal(renderer.imageSize(makeJpeg(100, 100).subarray(0, 10), 'image/jpeg'), null);
  assert.equal(renderer.imageSize(makeGif(100, 100).subarray(0, 10), 'image/gif'), null);
  assert.equal(renderer.imageSize(makeWebpVp8(100, 100).subarray(0, 14), 'image/webp'), null);
  assert.equal(renderer.imageSize(makeBmp(100, 100).subarray(0, 20), 'image/bmp'), null);
  assert.equal(renderer.imageSize(makeAvif(100, 100).subarray(0, 20), 'image/avif'), null);

  const ico = new Uint8Array([0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 16, 16, 0, 0, 1, 0, 32, 0, 0, 0, 0, 0, 22, 0, 0, 0]);
  assert.equal(renderer.imageSize(ico, 'image/x-icon'), null);

  const jxlCodestream = new Uint8Array([0xff, 0x0a, 0x00, 0x00]);
  const jxlContainer = new Uint8Array([0, 0, 0, 12, ...ascii('JXL '), 0x0d, 0x0a, 0x87, 0x0a]);
  assert.equal(renderer.imageSize(jxlCodestream, 'image/jxl'), null);
  assert.equal(renderer.imageSize(jxlContainer, 'image/jxl'), null);
});

test('decodeImage rejects a 1x1-body PNG claiming 30000x30000 in IHDR BEFORE calling createImageBitmap', async () => {
  const { renderer, bitmapCalls } = await setupRenderer();
  const bombPng = makePng(30000, 30000);
  const dataUrl = `data:image/png;base64,${Buffer.from(bombPng).toString('base64')}`;

  await bounded(assert.rejects(() => renderer.decodeImage(dataUrl)), 'decodeImage rejects oversized PNG');
  assert.equal(bitmapCalls.length, 0, 'createImageBitmap must not be called when header size exceeds limits');
});

// ---- Page / Content / Overlay harness (modeled on tests/extension-page.test.mjs) ----

async function setupPageHarness({
  initialSettings = {},
  initialImages = ['https://comic.example/1.png'],
  translator = { mode: 'local' }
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
  let onStorageChanged = null;
  let shadow = null;
  let nowPerfMs = 1000;
  const rafCallbacks = [];
  const focusCalls = [];
  const windowListeners = new Map();
  const documentListeners = new Map();
  const computedStyles = new WeakMap();
  const mutationObservers = [];
  const intersectionObservers = [];

  class FakeMutationObserver {
    constructor(callback) {
      this.callback = callback;
      this.targets = [];
      this.records = [];
      this.scheduled = false;
      mutationObservers.push(this);
    }
    observe(target, options = {}) { this.targets.push({ target, options }); }
    disconnect() { this.targets.length = 0; this.records.length = 0; }
    takeRecords() { return this.records.splice(0); }
  }

  class FakeIntersectionObserver {
    constructor(callback) {
      this.callback = callback;
      this.targets = new Set();
      intersectionObservers.push(this);
    }
    observe(target) {
      this.targets.add(target);
      const r = target.getBoundingClientRect();
      const inView = r.bottom > 0 && r.right > 0 && r.top < 2000 && r.left < 1000 && r.width > 0 && r.height > 0;
      queueMicrotask(() => {
        if (!this.targets.has(target)) return;
        this.callback([{ target, isIntersecting: inView, intersectionRatio: inView ? 1 : 0 }], this);
      });
    }
    unobserve(target) { this.targets.delete(target); }
    disconnect() { this.targets.clear(); }
  }

  function triggerIntersections() {
    for (const io of intersectionObservers) {
      const entries = [];
      for (const target of io.targets) {
        const r = target.getBoundingClientRect();
        const inView = r.bottom > 0 && r.right > 0 && r.top < 2000 && r.left < 1000 && r.width > 0 && r.height > 0;
        entries.push({ target, isIntersecting: inView, intersectionRatio: inView ? 1 : 0 });
      }
      if (entries.length) io.callback(entries, io);
    }
  }

  const defaultComputed = {
    visibility: 'visible', display: 'block', opacity: '1', filter: 'none',
    transform: 'none', scale: 'none', translate: 'none', rotate: 'none', offsetPath: 'none',
    maskImage: 'none', webkitMaskImage: 'none', clipPath: 'none', position: 'static',
    overflowX: 'visible', overflowY: 'visible',
    borderLeftWidth: '0', borderRightWidth: '0', borderTopWidth: '0', borderBottomWidth: '0',
    paddingLeft: '0', paddingRight: '0', paddingTop: '0', paddingBottom: '0',
    borderRadius: '0', objectFit: 'fill', objectPosition: '50% 50%'
  };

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

  function makeStyle() {
    const entries = new Map();
    const style = {
      setProperty(name, value, priority = '') {
        const key = String(name).toLowerCase();
        if (String(value) === '') entries.delete(key);
        else entries.set(key, { value: String(value), priority });
      },
      getPropertyValue: name => entries.get(String(name).toLowerCase())?.value ?? '',
      getPropertyPriority: name => entries.get(String(name).toLowerCase())?.priority ?? '',
      removeProperty(name) {
        const key = String(name).toLowerCase();
        const old = entries.get(key)?.value ?? '';
        entries.delete(key);
        return old;
      },
      item: index => [...entries.keys()][index] ?? '',
      get cssText() { return [...entries].map(([k, v]) => `${k}:${v.value}`).join(';'); },
      set cssText(text) {
        entries.clear();
        for (const part of String(text || '').split(';')) {
          const colon = part.indexOf(':');
          if (colon >= 0) entries.set(part.slice(0, colon).trim().toLowerCase(), { value: part.slice(colon + 1).trim(), priority: '' });
        }
      }
    };
    return new Proxy(style, {
      get(target, prop, receiver) {
        if (prop === 'length') return entries.size;
        if (typeof prop === 'string' && /^(0|[1-9]\d*)$/.test(prop)) {
          const keys = [...entries.keys()];
          return Number(prop) < keys.length ? keys[Number(prop)] : undefined;
        }
        return Reflect.get(target, prop, receiver);
      }
    });
  }

  function HTMLImageElement() {}
  function HTMLCanvasElement() {}

  let docEl;
  const makeNode = (tag = 'div') => {
    const children = [];
    const attributes = new Map();
    const listeners = new Map();
    let ownClassName = '';
    const node = {
      tagName: tag.toUpperCase(),
      children, attributes, listeners,
      parent: null,
      style: makeStyle(),
      dataset: {},
      hidden: false, disabled: false, checked: false, value: '', type: '', title: '',
      src: '', currentSrc: '', srcset: '', alt: '',
      width: 400, height: 600,
      get className() { return ownClassName; },
      set className(value) { ownClassName = String(value); },
      get parentElement() { return node.parent && node.parent.tagName !== 'SHADOW' ? node.parent : null; },
      get isConnected() {
        let cur = node;
        while (cur) {
          if (cur === docEl) return true;
          cur = cur.parent || cur.host || null;
        }
        return false;
      },
      classList: {
        contains(name) { return node.className.split(/\s+/).filter(Boolean).includes(name); },
        add(...names) { const s = new Set(node.className.split(/\s+/).filter(Boolean)); for (const n of names) s.add(n); node.className = [...s].join(' '); },
        remove(...names) { const s = new Set(node.className.split(/\s+/).filter(Boolean)); for (const n of names) s.delete(n); node.className = [...s].join(' '); },
        toggle(name, force) { const has = this.contains(name); const next = force === undefined ? !has : Boolean(force); if (next) this.add(name); else this.remove(name); return next; }
      },
      append(...items) {
        for (const item of items) {
          if (item && typeof item === 'object' && 'parent' in item) { item.remove?.(); item.parent = node; }
          children.push(item);
        }
      },
      prepend(...items) {
        for (let i = items.length - 1; i >= 0; i -= 1) {
          const item = items[i];
          if (item && typeof item === 'object' && 'parent' in item) { item.remove?.(); item.parent = node; }
          children.unshift(item);
        }
      },
      replaceChildren(...items) {
        for (const child of children) if (child && typeof child === 'object' && 'parent' in child) child.parent = null;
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
      addEventListener(event, callback, options) {
        const capture = typeof options === 'boolean' ? options : Boolean(options?.capture);
        if (!listeners.has(event)) listeners.set(event, []);
        const list = listeners.get(event);
        if (!list.some(entry => entry.callback === callback && entry.capture === capture)) list.push({ callback, capture });
      },
      removeEventListener(event, callback, options) {
        const capture = typeof options === 'boolean' ? options : Boolean(options?.capture);
        const list = listeners.get(event);
        if (!list) return;
        const idx = list.findIndex(entry => entry.callback === callback && entry.capture === capture);
        if (idx >= 0) list.splice(idx, 1);
      },
      dispatchEvent(event) {
        const path = [];
        for (let cur = node; cur; cur = cur.parent) path.push(cur);
        if (path.at(-1) === docEl) path.push(document);
        let stopped = false, stoppedImmediate = false, defaultPrevented = false;
        const ev = {
          bubbles: true, cancelable: true, isTrusted: true,
          target: node, currentTarget: null, ...event,
          get defaultPrevented() { return defaultPrevented; },
          preventDefault() { if (ev.cancelable !== false) defaultPrevented = true; },
          stopPropagation() { stopped = true; },
          stopImmediatePropagation() { stopped = true; stoppedImmediate = true; },
          composedPath: () => [...path]
        };
        const runTarget = (target, capture) => {
          ev.currentTarget = target;
          const map = target === document ? documentListeners : target.listeners;
          const raw = map?.get(ev.type) || [];
          for (const entry of [...raw]) {
            const c = typeof entry === 'function' ? false : entry.capture;
            const cb = typeof entry === 'function' ? entry : entry.callback;
            if (c !== capture) continue;
            cb(ev);
            if (stoppedImmediate) return;
          }
        };
        for (let i = path.length - 1; i > 0 && !stopped; i -= 1) runTarget(path[i], true);
        if (!stopped) {
          ev.currentTarget = node;
          for (const entry of [...(node.listeners.get(ev.type) || [])]) {
            entry.callback(ev);
            if (stoppedImmediate) break;
          }
        }
        if (ev.bubbles !== false) {
          for (let i = 1; i < path.length && !stopped; i += 1) runTarget(path[i], false);
        }
        if (!stopped && ev.bubbles !== false && path.includes(document)) {
          for (const entry of [...(windowListeners.get(ev.type) || [])]) {
            const cb = typeof entry === 'function' ? entry : entry.callback;
            cb(ev);
            if (stoppedImmediate) break;
          }
        }
        return !defaultPrevented;
      },
      click(extra = {}) { return node.dispatchEvent({ type: 'click', ...extra }); },
      focus(options) {
        focusCalls.push({ node, options });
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
      getBoundingClientRect: () => ({ left: 0, top: 0, right: 400, bottom: 300, width: 400, height: 300 }),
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
    if (tag.toLowerCase() === 'img') Object.setPrototypeOf(node, HTMLImageElement.prototype);
    if (tag.toLowerCase() === 'canvas') Object.setPrototypeOf(node, HTMLCanvasElement.prototype);
    let ownText = '';
    Object.defineProperty(node, 'textContent', {
      get() { return children.length ? children.map(child => (typeof child === 'string' ? child : child?.textContent ?? '')).join('') : ownText; },
      set(value) { children.length = 0; ownText = String(value); }
    });
    return node;
  };

  docEl = makeNode('html');
  const body = makeNode('body');
  docEl.append(body);
  const imgs = initialImages.map((entry, index) => {
    const img = makeNode(typeof entry === 'object' && entry.tag ? entry.tag : 'img');
    if (typeof entry === 'object' && entry.tag === 'canvas') {
      img.width = entry.width ?? 400;
      img.height = entry.height ?? 600;
      img.toDataURL = entry.toDataURL || (() => `data:image/png;base64,${Buffer.from('canvas-' + index).toString('base64')}`);
    } else {
      const src = typeof entry === 'string' ? entry : entry.src;
      img.src = /^(?:https?:|data:)/.test(src) ? src : `data:image/png;base64,${src}`;
      img.currentSrc = typeof entry === 'object' && entry.currentSrc ? entry.currentSrc : img.src;
      if (typeof entry === 'object' && entry.srcset) img.srcset = entry.srcset;
    }
    const top = typeof entry === 'object' && entry.top !== undefined ? entry.top : index * 320;
    img.getBoundingClientRect = () => ({ left: 0, top, right: 400, bottom: top + 300, width: 400, height: 300 });
    body.append(img);
    return img;
  });

  const document = {
    documentElement: docEl,
    body,
    images: imgs,
    hidden: false,
    createElement: makeNode,
    createElementNS: (_, tag) => makeNode(tag),
    addEventListener(event, callback, options) {
      const capture = typeof options === 'boolean' ? options : Boolean(options?.capture);
      if (!documentListeners.has(event)) documentListeners.set(event, []);
      documentListeners.get(event).push({ callback, capture });
    },
    removeEventListener(event, callback, options) {
      const capture = typeof options === 'boolean' ? options : Boolean(options?.capture);
      const list = documentListeners.get(event);
      if (!list) return;
      const idx = list.findIndex(entry => entry.callback === callback && entry.capture === capture);
      if (idx >= 0) list.splice(idx, 1);
    }
  };

  const sentMessages = [];
  let nextJobSeq = 0;
  const jobMap = new Map();
  let fetchHandler = async url => `data:image/png;base64,${Buffer.from(url).toString('base64')}`;
  let pollHandler = async () => ({ status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Đã dịch' }] } });

  const chrome = {
    storage: {
      local: {
        async get(key) {
          if (key === 'settings') return { settings: structuredClone(storedSettings) };
          return {};
        }
      },
      onChanged: { addListener(fn) { onStorageChanged = fn; } }
    },
    runtime: {
      id: 'id',
      onMessage: { addListener(fn) { onMessage = fn; } },
      async sendMessage(msg) {
        sentMessages.push(structuredClone(msg));
        if (msg.type === 'FRAME' || msg.type === 'LEAVE') return { ok: true, data: {} };
        if (msg.type === 'BEGIN_TURN') return { ok: true, data: { stopGen: 0 } };
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: structuredClone(translator) } };
        if (msg.type === 'FETCH_IMAGE') return { ok: true, data: { image: await fetchHandler(msg.url) } };
        if (msg.type === 'CREATE_JOB') {
          nextJobSeq += 1;
          const id = `00000000-0000-4000-8000-${String(nextJobSeq).padStart(12, '0')}`;
          jobMap.set(id, msg.image);
          return { ok: true, data: { id, status: 'queued' } };
        }
        if (msg.type === 'POLL_JOB') return { ok: true, data: await pollHandler(msg.id, jobMap.get(msg.id)) };
        if (msg.type === 'CANCEL_JOB') return { ok: true, data: {} };
        return { ok: false, error: 'unexpected' };
      }
    }
  };

  const decodedBitmaps = [];
  const renderCalls = [];
  let decodeHandler = async () => ({ width: 400, height: 600, closed: false, close() { this.closed = true; } });
  let renderSmallText = 0;

  const context = vm.createContext({
    document, chrome, crypto, Intl, URL, structuredClone,
    performance: { now: () => nowPerfMs },
    location: { hostname: 'comic.example', href: 'https://comic.example/' },
    Node: { DOCUMENT_POSITION_FOLLOWING: 4 },
    HTMLImageElement, HTMLCanvasElement,
    MutationObserver: FakeMutationObserver,
    ResizeObserver: class { observe() {} unobserve() {} },
    IntersectionObserver: FakeIntersectionObserver,
    addEventListener(event, callback, options) {
      const capture = typeof options === 'boolean' ? options : Boolean(options?.capture);
      if (!windowListeners.has(event)) windowListeners.set(event, []);
      windowListeners.get(event).push({ callback, capture });
    },
    removeEventListener(event, callback, options) {
      const capture = typeof options === 'boolean' ? options : Boolean(options?.capture);
      const list = windowListeners.get(event);
      if (!list) return;
      const idx = list.findIndex(entry => entry.callback === callback && entry.capture === capture);
      if (idx >= 0) list.splice(idx, 1);
    },
    requestAnimationFrame(cb) { rafCallbacks.push(cb); },
    setTimeout(fn, ms, ...args) {
      if (harnessState.closed) return 0;
      const handle = globalThis.setTimeout((...cbArgs) => { liveTimers.delete(handle); fn(...cbArgs); }, ms, ...args);
      liveTimers.add(handle);
      return handle;
    },
    clearTimeout(handle) { liveTimers.delete(handle); globalThis.clearTimeout(handle); },
    getComputedStyle: node => ({ ...defaultComputed, ...(computedStyles.get(node) || {}) }),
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
    async prepareResult() { return () => {}; },
    render(bitmap, regions) {
      const canvas = makeNode('canvas');
      canvas.width = bitmap.width;
      canvas.height = bitmap.height;
      renderCalls.push({ regions: structuredClone(regions), canvas });
      return { canvas, smallText: renderSmallText };
    }
  };
  context.MangaLens.imageSources = {
    ignore() {},
    scan: () => ({ sources: imgs.filter(el => el.isConnected).map(element => ({ element })), roots: [] }),
    of: el => ({
      element: el,
      kind: el instanceof HTMLCanvasElement ? 'canvas' : 'image',
      get valid() { return el instanceof HTMLCanvasElement ? el.width > 0 && el.height > 0 : Boolean(el.currentSrc || el.src); },
      complete: true,
      get naturalWidth() { return el instanceof HTMLCanvasElement ? el.width : 400; },
      get naturalHeight() { return el instanceof HTMLCanvasElement ? el.height : 600; },
      get currentSrc() { return el instanceof HTMLCanvasElement ? `canvas:0:${el.width}x${el.height}` : (el.currentSrc || el.src); },
      get src() { return el instanceof HTMLCanvasElement ? `canvas:0:${el.width}x${el.height}` : (el.currentSrc || el.src); },
      get isConnected() { return el.isConnected; },
      get parentElement() { return el.parentElement; },
      getBoundingClientRect: el.getBoundingClientRect,
      compareDocumentPosition: other => (imgs.indexOf(el) < imgs.indexOf(other.element) ? 4 : 2),
      pixels() { return el instanceof HTMLCanvasElement ? el.toDataURL('image/png') : null; }
    })
  };

  vm.runInContext(overlay, context);
  // vm contexts look up globals such as Math through an interceptor, about 50x slower than a
  // browser; the image fingerprint loops over every character, so bind Math as a parameter.
  vm.runInContext(`(Math => {\n${content}\n})(globalThis.Math);`, context);
  await flush();

  const root = shadow.children.find(node => node.className === 'ml ml-overlay');
  const sendMessage = msg => {
    let reply;
    onMessage(msg, { id: 'id' }, res => { reply = res; });
    return structuredClone(reply);
  };
  const sendPage = (action, extra = {}) => sendMessage({ type: 'PAGE', action, ...extra });
  const drainRaf = () => {
    for (let i = 0; i < 100 && rafCallbacks.length; i += 1) {
      const batch = rafCallbacks.splice(0);
      for (const cb of batch) cb();
    }
    assert.equal(rafCallbacks.length, 0, 'requestAnimationFrame queue did not drain within 100 frames');
  };
  const runLayout = () => {
    for (const entry of windowListeners.get('transitionend') || []) entry.callback();
    drainRaf();
  };
  const setComputed = (node, patch) => computedStyles.set(node, { ...(computedStyles.get(node) || {}), ...patch });

  return {
    docEl, body, shadow, root, imgs, sentMessages, decodedBitmaps, renderCalls, focusCalls, makeNode,
    setFetchHandler(fn) { fetchHandler = fn; },
    setPollHandler(fn) { pollHandler = fn; },
    setDecodeHandler(fn) { decodeHandler = fn; },
    setRenderSmallText(n) { renderSmallText = n; },
    setPerfNow(ms) { nowPerfMs = ms; },
    setComputed, triggerIntersections, sendMessage, sendPage, runLayout, drainRaf,
    fireSettingsChange: (patch = {}) => { storedSettings = { ...storedSettings, ...patch }; return onStorageChanged({ settings: {} }, 'local'); },
    items: () => root.querySelectorAll('.ml-item')
  };
}

// ---- Toolbar focus tests ----

test('toolbar redraw keeps focus by data-key, falls back to first control when gone, and does not steal focus', async () => {
  const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
  const jobGate = gate();
  const poll2Gate = gate();
  let polls = 0;
  h.setPollHandler(async () => {
    polls += 1;
    if (polls === 1) return { status: 'running', label: 'Bước 1' };
    poll2Gate.resolve();
    await bounded(jobGate.promise, 'jobGate');
    return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } };
  });

  const bar = h.items()[0].querySelector('.ml-toolbar');
  const translateBtn = bar.querySelector('[data-key="translate"]');
  assert.equal(Boolean(translateBtn), true, 'translate button must have data-key="translate"');
  translateBtn.focus();
  translateBtn.click();
  await flush();

  // Busy mode: stop button focused, and remains focused across label tick redraw.
  const stopBtn1 = bar.querySelector('[data-key="stop"]');
  assert.equal(Boolean(stopBtn1), true, 'busy toolbar must have data-key="stop"');
  assert.equal(h.shadow.activeElement === stopBtn1, true, 'focus moves to stop when translate transitions to busy');

  // Wait for poll #2 (after content.js's 1 s poll delay) so the label tick redraws while busy.
  await bounded(poll2Gate.promise, 'poll #2');
  await flush();
  const stopBtn2 = bar.querySelector('[data-key="stop"]');
  assert.equal(h.shadow.activeElement === stopBtn2, true, 'focus stays on stop across label tick redraw');

  // Job finishes: stop key is gone, falls back to first control (original).
  jobGate.resolve();
  await flush();
  const originalBtn = bar.querySelector('[data-key="original"]');
  assert.equal(Boolean(originalBtn), true, 'done toolbar must have data-key="original"');
  assert.equal(h.shadow.activeElement === originalBtn, true, 'falls back to first control when previous key is gone');

  // Redraw when focus is elsewhere must NOT steal focus.
  const outside = h.makeNode('button');
  h.root.append(outside);
  outside.focus();
  assert.equal(h.shadow.activeElement === outside, true, 'outside element is focused');
  await bounded(Promise.resolve(h.fireSettingsChange({ interface: 'en' })), 'fireSettingsChange');
  await flush();
  assert.equal(h.shadow.activeElement === outside, true, 'redraw does not steal focus from outside the toolbar');
});

test('closing the more menu after a toolbar redraw focuses the live more control', async () => {
  const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
  const bar = h.items()[0].querySelector('.ml-toolbar');
  bar.querySelector('[data-key="translate"]').click();
  await flush();

  const oldMore = bar.querySelector('[data-key="more"]');
  assert.equal(Boolean(oldMore), true, 'done toolbar must have data-key="more"');
  oldMore.click();
  await flush();

  const menu = h.root.querySelector('.ml-menu');
  assert.equal(Boolean(menu), true, 'menu opened');

  // Trigger a toolbar redraw while the menu is open (replaces oldMore with a new node).
  await bounded(Promise.resolve(h.fireSettingsChange({ interface: 'en' })), 'fireSettingsChange');
  await flush();
  const liveMore = bar.querySelector('[data-key="more"]');
  assert.equal(liveMore !== oldMore, true, 'redraw replaced the more button');

  menu.dispatchEvent({ type: 'keydown', key: 'Escape' });
  await flush();
  assert.equal(h.shadow.activeElement === liveMore, true, 'closing menu focuses the live more control');
});

// ---- Warning notice tests ----

test('done state with warnings shows has-notice and data-key="notice" opening text dialog with small-text line; no warnings shows none', async () => {
  const h = await setupPageHarness({
    initialImages: ['https://comic.example/warn.png', 'https://comic.example/clean.png']
  });
  let idx = 0;
  h.setPollHandler(async () => {
    idx += 1;
    if (idx === 1) {
      h.setRenderSmallText(1);
      return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'A', automatic: true }], warnings: ['Đang dùng CPU thay GPU.'] } };
    }
    h.setRenderSmallText(0);
    return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'B', automatic: false }], warnings: [] } };
  });

  h.items()[0].querySelector('.ml-toolbar').querySelector('button').click();
  await flush();
  const bar0 = h.items()[0].querySelector('.ml-toolbar');
  assert.equal(bar0.classList.contains('has-notice'), true, 'toolbar with warnings must have has-notice class');
  const noticeBtn = bar0.querySelector('[data-key="notice"]');
  assert.equal(Boolean(noticeBtn), true, 'toolbar with warnings must have data-key="notice" control');

  noticeBtn.click();
  await flush();
  const dialog = h.root.querySelector('.ml-dialog');
  assert.equal(Boolean(dialog), true, 'clicking notice control opens text dialog');
  assert.match(dialog.textContent, /Đang dùng CPU thay GPU/);
  assert.match(dialog.textContent, /Một số vùng chữ nhỏ/);

  // Second image: no warnings and smallText = 0
  h.items()[1].querySelector('.ml-toolbar').querySelector('button').click();
  await flush();
  const bar1 = h.items()[1].querySelector('.ml-toolbar');
  assert.equal(bar1.classList.contains('has-notice'), false, 'toolbar without warnings has no has-notice class');
  assert.equal(bar1.querySelector('[data-key="notice"]') === null, true, 'toolbar without warnings has no notice control');
});

// ---- Context menu translation tests ----

test('TRANSLATE_IMAGE requires a fresh (<10s), single-use trusted contextmenu matching source (and rejects srcset src fallback)', async () => {
  const h = await setupPageHarness({
    initialImages: [
      'https://comic.example/plain.png',
      { src: 'https://comic.example/fallback.png', srcset: 'https://comic.example/hi.png 2x', currentSrc: 'https://comic.example/hi.png' }
    ]
  });
  const [plainImg, srcsetImg] = h.imgs;

  // 1. No recorded contextmenu -> ok: false
  assert.equal(h.sendMessage({ type: 'TRANSLATE_IMAGE', url: 'https://comic.example/plain.png' }).ok, false);

  // 2. Plain img trusted contextmenu -> ok: true, used once
  plainImg.dispatchEvent({ type: 'contextmenu', isTrusted: true });
  assert.equal(h.sendMessage({ type: 'TRANSLATE_IMAGE', url: 'https://comic.example/plain.png' }).ok, true);
  assert.equal(h.sendMessage({ type: 'TRANSLATE_IMAGE', url: 'https://comic.example/plain.png' }).ok, false, 'record is consumed on first use');

  // 3. Recorded element whose source changed since contextmenu -> ok: false
  plainImg.dispatchEvent({ type: 'contextmenu', isTrusted: true });
  plainImg.src = 'https://comic.example/changed.png';
  plainImg.currentSrc = 'https://comic.example/changed.png';
  assert.equal(h.sendMessage({ type: 'TRANSLATE_IMAGE', url: 'https://comic.example/changed.png' }).ok, false);

  // 4. srcset image with srcUrl = its src fallback -> ok: false
  srcsetImg.dispatchEvent({ type: 'contextmenu', isTrusted: true });
  assert.equal(h.sendMessage({ type: 'TRANSLATE_IMAGE', url: 'https://comic.example/fallback.png' }).ok, false);

  // 5. Record older than 10s -> ok: false
  plainImg.dispatchEvent({ type: 'contextmenu', isTrusted: true });
  h.setPerfNow(1000 + 10_500);
  assert.equal(h.sendMessage({ type: 'TRANSLATE_IMAGE', url: 'https://comic.example/changed.png' }).ok, false);
});

// ---- Memory budget & eviction tests ----

test('keeps canvas bytes <= 512 MiB, preserves visible canvases, re-renders evicted without FETCH_IMAGE, and marks repainted evicted canvas stale', async () => {
  const images = [];
  for (let i = 0; i < 36; i += 1) {
    images.push({
      src: `https://comic.example/page-${i}.png`,
      top: i < 2 ? i * 320 : 5000 + i * 320
    });
  }
  const h = await setupPageHarness({ initialImages: images });
  // 2048 x 2048 x 4 = 16 MiB per canvas; 36 * 16 MiB = 576 MiB > 512 MiB budget.
  h.setDecodeHandler(async () => ({ width: 2048, height: 2048, closed: false, close() { this.closed = true; } }));
  await h.triggerIntersections();
  h.runLayout();

  for (let i = 0; i < 36; i += 1) {
    h.items()[i].querySelector('.ml-toolbar').querySelector('button').click();
  }
  await flush(30);
  h.runLayout();

  const totalBytes = h.items().reduce((sum, item) => {
    const c = item.querySelector('canvas');
    return sum + (c ? c.width * c.height * 4 : 0);
  }, 0);
  assert.equal(totalBytes <= 512 * 1024 * 1024, true, `kept canvas bytes (${totalBytes}) must be <= 512 MiB`);
  assert.equal(Boolean(h.items()[0].querySelector('canvas')), true, 'visible image 0 keeps its canvas');
  assert.equal(Boolean(h.items()[1].querySelector('canvas')), true, 'visible image 1 keeps its canvas');

  // Find an evicted offscreen image and scroll it back into view
  const evictedIdx = h.items().findIndex((item, idx) => idx >= 2 && !item.querySelector('canvas'));
  assert.ok(evictedIdx >= 2, 'at least one offscreen image was evicted');
  const fetchesBefore = h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').length;
  const rendersBefore = h.renderCalls.length;

  h.imgs[evictedIdx].getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 300, width: 400, height: 300 });
  h.triggerIntersections();
  h.runLayout();
  await flush(20);

  assert.equal(h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').length, fetchesBefore, 're-rendering evicted picture does not send FETCH_IMAGE');
  assert.ok(h.renderCalls.length > rendersBefore, 'evicted picture is re-rendered when shown again');
});

test('evicted canvas-source picture whose pixels changed becomes stale (overlay hidden, result kept)', async () => {
  let canvasPixels = 'data:image/png;base64,' + Buffer.from('pixels-v1').toString('base64');
  const images = [
    { tag: 'canvas', width: 2048, height: 2048, top: 5000, toDataURL: () => canvasPixels }
  ];
  for (let i = 0; i < 34; i += 1) {
    images.push({ src: `https://comic.example/fill-${i}.png`, top: i < 2 ? i * 320 : 8000 + i * 320 });
  }
  const h = await setupPageHarness({ initialImages: images });
  h.setDecodeHandler(async () => ({ width: 2048, height: 2048, closed: false, close() { this.closed = true; } }));
  h.triggerIntersections();
  h.runLayout();

  // Translate the canvas first, then the 34 filler images to evict the offscreen canvas.
  h.items()[0].querySelector('.ml-toolbar').querySelector('button').click();
  await flush();
  for (let i = 1; i < 35; i += 1) {
    h.items()[i].querySelector('.ml-toolbar').querySelector('button').click();
  }
  await flush(30);
  h.runLayout();
  assert.equal(h.items()[0].querySelector('canvas') === null, true, 'offscreen canvas state was evicted');

  // Repaint the canvas pixels and scroll it back into view
  canvasPixels = 'data:image/png;base64,' + Buffer.from('pixels-v2-changed').toString('base64');
  h.imgs[0].getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 300, width: 400, height: 300 });
  h.triggerIntersections();
  h.runLayout();
  await flush(20);

  // State becomes stale: overlay hidden, result kept (not reset to idle 'Dịch' button)
  const pic = h.items()[0].querySelector('canvas');
  assert.ok(!pic || pic.hidden === true, 'stale picture overlay must be hidden');
  const barText = h.items()[0].querySelector('.ml-toolbar').textContent;
  assert.match(barText, /Ảnh đã đổi/, 'stale toolbar status says Ảnh đã đổi');
});

// ---- Transform / placeable tests ----

test('rotated or flipped image hides overlay with toolbar reason; plain scale stays shown', async () => {
  const h = await setupPageHarness({
    initialImages: ['https://comic.example/rot.png', 'https://comic.example/flip.png', 'https://comic.example/scale.png']
  });
  for (let i = 0; i < 3; i += 1) {
    h.items()[i].querySelector('.ml-toolbar').querySelector('button').click();
  }
  await flush();

  // 1. rotate(90deg) on image
  h.setComputed(h.imgs[0], { transform: 'matrix(0, 1, -1, 0, 0, 0)' });
  // 2. scaleX(-1) on ancestor
  const wrapper = h.makeNode('div');
  h.body.append(wrapper);
  wrapper.append(h.imgs[1]);
  h.setComputed(wrapper, { transform: 'matrix(-1, 0, 0, 1, 0, 0)' });
  // 3. plain positive scale
  h.setComputed(h.imgs[2], { transform: 'matrix(2, 0, 0, 1.5, 0, 0)' });

  h.runLayout();
  await flush();

  const c0 = h.items()[0].querySelector('canvas');
  assert.equal(Boolean(c0) && c0.hidden === true, true, 'rotated image canvas is hidden');
  assert.equal(Boolean(h.items()[0].querySelector('.ml-toolbar').querySelector('.ml-toolbar-status')), true, 'rotated image toolbar explains why');

  const c1 = h.items()[1].querySelector('canvas');
  assert.equal(Boolean(c1) && c1.hidden === true, true, 'flipped ancestor image canvas is hidden');
  assert.equal(Boolean(h.items()[1].querySelector('.ml-toolbar').querySelector('.ml-toolbar-status')), true, 'flipped ancestor toolbar explains why');

  const c2 = h.items()[2].querySelector('canvas');
  assert.equal(Boolean(c2) && c2.hidden === false, true, 'plain positive scale image canvas stays shown');
});

// ---- Background / Sync / Pairing harness (modeled on tests/extension-sync.test.mjs) ----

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
const SECRET = '1'.repeat(64);
const CLIENT_KEY = sha(SECRET);
const EXT_SENDER = { id: 'id', url: 'chrome-extension://id/popup.html' };

function storageArea(backing, hooks = {}) {
  return {
    async get(keys) {
      if (keys === null || keys === undefined) return structuredClone(backing);
      if (typeof keys === 'string') return { [keys]: backing[keys] === undefined ? undefined : structuredClone(backing[keys]) };
      if (Array.isArray(keys)) {
        const out = {};
        for (const k of keys) out[k] = backing[k] === undefined ? undefined : structuredClone(backing[k]);
        return out;
      }
      const out = {};
      for (const [k, fallback] of Object.entries(keys)) out[k] = backing[k] === undefined ? structuredClone(fallback) : structuredClone(backing[k]);
      return out;
    },
    async set(values) {
      if (hooks.beforeSet) await hooks.beforeSet(values);
      for (const [k, v] of Object.entries(values)) backing[k] = structuredClone(v);
    },
    async remove(keys) {
      if (hooks.beforeRemove) await hooks.beforeRemove(keys);
      for (const k of Array.isArray(keys) ? keys : [keys]) delete backing[k];
    }
  };
}

async function setupBackground({ apps = {}, stored = {}, localHooks = {}, now = null } = {}) {
  const listener = { addListener() {} };
  let onMessage;
  const local = storageArea(stored, localHooks);
  const session = storageArea({});
  const chrome = {
    runtime: { getURL: () => 'chrome-extension://id/', id: 'id', onMessage: { addListener(fn) { onMessage = fn; } }, onInstalled: listener },
    contextMenus: { onClicked: listener },
    storage: { local, session, onChanged: listener },
    declarativeNetRequest: { async updateSessionRules() {} }
  };
  const fetch = async (url, init = {}) => {
    const { port, pathname } = new URL(url);
    const headers = Object.fromEntries(Object.entries(init.headers || {}).map(([k, v]) => [k.toLowerCase(), v]));
    const app = apps[port];
    if (!app) throw new TypeError('Failed to fetch');
    return app.handle(init.method || 'GET', pathname, headers, init.body);
  };
  const context = vm.createContext({ URL, Intl, chrome, AbortSignal, crypto, TextEncoder, TextDecoder, fetch, btoa });
  if (typeof now === 'function') vm.runInContext('fn => { Date.now = fn; }', context)(now);
  vm.runInContext(await source('common.js'), context);
  vm.runInContext(await source('background.js'), context);
  const receive = (message, sender = EXT_SENDER) => bounded(new Promise(resolve => {
    assert.equal(onMessage(message, sender, resolve), true);
  }), `background receive(${message?.type || 'unknown'})`);
  return { stored, receive };
}

function fakeApp(port, { session = 'a'.repeat(32), paired = [], preferences = { source: 'ja', target: 'vi', interface: 'vi', theme: 'auto', revision: 1 } } = {}) {
  const app = {
    session, paired: [...paired], pending: null, code: null, request: null,
    preferences: structuredClone(preferences),
    putBodies: [],
    getPrefsCount: 0,
    onPutPreferences: null
  };
  const json = (status, body) => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });
  const sealed = (client, tag, status, answer) => new Response(
    sealNode(sealKeyOf(client, 'reply', app.session), `reply\n${tag}\n${status}`, JSON.stringify(answer)),
    { status, headers: { 'content-type': 'application/octet-stream' } }
  );
  const find = id => app.paired.find(client => hmac(client, 'manga-lens v4 id') === id);
  app.handle = async (method, path, headers, body) => {
    if (headers['x-manga-client'] !== 'extension-v5') return json(403, { code: 'client-version', error: 'version' });
    if (path === '/v5/hello') {
      const client = find(headers['x-manga-id']);
      const reply = { service: 'manga-lens', apiVersion: 5, sessionId: app.session, port, paired: Boolean(client) };
      if (client) reply.proof = hmac(hmac(client, 'manga-lens v4 app'), `hello\n${headers['x-manga-nonce']}\n${app.session}\n${port}`);
      return json(200, reply);
    }
    if (path === '/v5/pair/start') {
      const key = headers['x-manga-key'];
      if (app.paired.includes(key)) return json(200, { status: 'paired' });
      if (app.pending !== key) {
        app.pending = key;
        app.code = newCode();
        app.request = randomBytes(8).toString('hex');
      }
      return json(202, { status: 'pending', expiresIn: 120, request: app.request });
    }
    if (path === '/v5/pair/confirm') {
      const key = headers['x-manga-key'], nonce = headers['x-manga-nonce'], req = headers['x-manga-pair-request'];
      if (key !== app.pending) return json(410, { code: 'pair-stale', error: 'stale' });
      if (req !== app.request) return json(409, { code: 'pair-old-code', error: 'old code' });
      const pk = hmac(key, `manga-lens v4 pair\n${app.code}`);
      app.pending = null; app.request = null;
      if (headers['x-manga-pair-proof'] !== hmac(pk, `client\n${nonce}\n${app.session}`)) return json(403, { code: 'pair-code', error: 'wrong code' });
      app.paired.push(key);
      return json(200, { status: 'paired', proof: hmac(pk, `app\n${nonce}\n${app.session}`) });
    }
    const client = find(headers['x-manga-id']);
    const tag = client && tagOf(client, method, path, app.session);
    if (!client || headers['x-manga-auth'] !== tag) return json(403, { code: 'auth', error: 'auth' });
    const plain = body === undefined ? null : openNode(sealKeyOf(client, 'request', app.session), `${method}\n${path}\n${app.session}`, body).toString();
    if (path === '/v5/health') {
      return sealed(client, tag, 200, {
        service: 'manga-lens', apiVersion: 5, version: '0.25.17',
        installationId: 'c'.repeat(32), sessionId: app.session, ready: true,
        queue: { pending: 0, limit: 12 }, preferences: structuredClone(app.preferences), translator: { mode: 'local' }
      });
    }
    if (method === 'GET' && path === '/v5/preferences') {
      app.getPrefsCount += 1;
      return sealed(client, tag, 200, structuredClone(app.preferences));
    }
    if (method === 'PUT' && path === '/v5/preferences') {
      const change = JSON.parse(plain);
      app.putBodies.push(change);
      if (app.onPutPreferences) {
        const override = await app.onPutPreferences(change);
        if (override) return sealed(client, tag, override.status ?? 400, override.body);
      }
      for (const k of ['source', 'target', 'interface']) if (change[k] !== undefined) app.preferences[k] = change[k];
      app.preferences.revision += 1;
      return sealed(client, tag, 200, structuredClone(app.preferences));
    }
    return sealed(client, tag, 200, {});
  };
  return app;
}

// ---- Background pairing tests ----

test('background PAIR_CONFIRM resolves paired even if remove(PAIRING) throws after secret is saved, and stale candidate is cleaned at next pairStart', async () => {
  const app = fakeApp(8767);
  let throwOnRemove = true;
  const b = await setupBackground({
    apps: { 8767: app },
    localHooks: {
      beforeRemove(keys) {
        if (throwOnRemove && (keys === 'pairing' || (Array.isArray(keys) && keys.includes('pairing')))) {
          throw new Error('disk write failed');
        }
      }
    }
  });

  const started = await b.receive({ type: 'PAIR_START' });
  assert.equal(started.ok, true);
  assert.equal(started.data.status, 'pending');

  const confirmed = await b.receive({ type: 'PAIR_CONFIRM', code: app.code, request: started.data.request });
  assert.equal(confirmed.ok, true, 'PAIR_CONFIRM must resolve ok even when remove(pairing) throws');
  assert.equal(confirmed.data.status, 'paired');
  assert.equal(Boolean(b.stored.secret), true, 'secret is saved');
  assert.equal(Boolean(b.stored.pairing), true, 'stale pairing record remains because remove threw');
  assert.equal(b.stored.pairing.secret, b.stored.secret);

  // Next PAIR_START cleans up the stale pairing candidate whose secret === stored.secret
  throwOnRemove = false;
  const nextStart = await b.receive({ type: 'PAIR_START' });
  assert.equal(nextStart.ok, true);
  assert.equal(b.stored.pairing === undefined, true, 'stale pairing candidate matching stored secret is removed');
});

// ---- Popup & Welcome DOM helper ----

function pageDom() {
  const nodes = new Map();
  const docListeners = new Map();
  const stub = () => {
    const children = [], attributes = new Map(), listeners = new Map();
    return {
      children, attributes, listeners, dataset: {}, className: '',
      textContent: '', value: '', checked: false, hidden: false, disabled: false,
      append(...items) { children.push(...items); },
      replaceChildren(...items) { children.splice(0, children.length, ...items); },
      setAttribute(k, v) { attributes.set(k, String(v)); },
      removeAttribute(k) { attributes.delete(k); },
      addEventListener(ev, cb) { listeners.set(ev, cb); },
      focus() {},
      querySelector() { return stub(); }
    };
  };
  const get = id => {
    if (!nodes.has(id)) nodes.set(id, stub());
    return nodes.get(id);
  };
  const document = {
    hidden: false,
    title: 'Manga Lens',
    documentElement: stub(),
    getElementById: get,
    createElement: stub,
    querySelectorAll: () => [],
    addEventListener(ev, cb) {
      if (!docListeners.has(ev)) docListeners.set(ev, []);
      docListeners.get(ev).push(cb);
    },
    dispatch(ev) {
      for (const cb of [...(docListeners.get(ev.type) || [])]) cb(ev);
    }
  };
  return { get, document };
}

// ---- Popup & welcome pairing tests ----

test('popup pair-code error followed by STATUS unpaired sends no PAIR_START and keeps error until Thử lại', async () => {
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  const { get, document } = pageDom();
  let onStorageChanged = null;
  let currentSettings = { interface: 'vi', sourceLanguage: 'ja', targetLanguage: 'vi', enabled: true };
  const sent = [];
  const chrome = {
    storage: {
      local: { async get() { return { settings: currentSettings }; } },
      onChanged: { addListener(fn) { onStorageChanged = fn; } }
    },
    tabs: { async query() { return [{ id: 7 }]; } },
    runtime: {
      async sendMessage(msg) {
        sent.push(structuredClone(msg));
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'unpaired' } };
        if (msg.type === 'PAIR_START') return { ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } };
        if (msg.type === 'PAIR_CONFIRM') return { ok: false, code: 'pair-code', error: 'Mã chưa đúng' };
        return { ok: true, data: {} };
      }
    }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval() {} });
  vm.runInContext(common, context);
  vm.runInContext(popup, context);
  await flush(25);

  const startsAfterInit = sent.filter(m => m.type === 'PAIR_START').length;
  assert.equal(startsAfterInit, 1);

  get('pair-input').value = 'K7QM-4XPA-9RT2';
  await bounded(get('pair-form').listeners.get('submit')({ preventDefault() {} }), 'popup pair-form submit');
  await flush(25);
  assert.equal(get('notice').hidden, false);
  // A known code is drawn from its key, in the language of the moment.
  const pairCodeText = lang => context.MangaLensTexts[lang][context.MangaLens.PAIR_TEXT['pair-code']];
  assert.equal(get('notice-text').textContent, pairCodeText('vi'));

  // A STATUS unpaired arrives (triggered via settings refresh): no PAIR_START sent, error stays
  currentSettings = { ...currentSettings, interface: 'en' };
  onStorageChanged({ settings: {} }, 'local');
  await flush(25);
  assert.equal(sent.filter(m => m.type === 'PAIR_START').length, startsAfterInit, 'no PAIR_START sent while pair-code error is shown');
  assert.equal(get('notice').hidden, false);
  assert.equal(get('notice-text').textContent, pairCodeText('en'), 'the error follows the new interface language');

  // Pressing Thử lại clears the error and asks PAIR_START
  get('retry').listeners.get('click')();
  await flush(25);
  assert.equal(sent.filter(m => m.type === 'PAIR_START').length, startsAfterInit + 1);
});

test('popup confirm error arriving after STATUS connected leaves only connected status', async () => {
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  const { get, document } = pageDom();
  const confirmGate = gate();
  let onStorageChanged = null;
  let connected = false;
  const chrome = {
    storage: {
      local: { async get() { return { settings: { interface: 'vi', sourceLanguage: 'ja', targetLanguage: 'vi', enabled: true } }; } },
      onChanged: { addListener(fn) { onStorageChanged = fn; } }
    },
    tabs: { async query() { return [{ id: 7 }]; } },
    runtime: {
      async sendMessage(msg) {
        if (msg.type === 'STATUS') {
          return connected
            ? { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } }
            : { ok: true, data: { state: 'unpaired' } };
        }
        if (msg.type === 'PAIR_START') return { ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } };
        if (msg.type === 'PAIR_CONFIRM') {
          await bounded(confirmGate.promise, 'confirmGate');
          return { ok: false, code: 'pair-code', error: 'Mã chưa đúng' };
        }
        return { ok: true, data: {} };
      }
    }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval() {} });
  vm.runInContext(common, context);
  vm.runInContext(popup, context);
  await flush(25);

  get('pair-input').value = 'K7QM-4XPA-9RT2';
  const confirmPromise = bounded(get('pair-form').listeners.get('submit')({ preventDefault() {} }), 'popup pair-form submit');
  await flush(25);

  // App becomes connected while confirm is in flight
  connected = true;
  onStorageChanged({ secret: {} }, 'local');
  await flush(25);
  assert.equal(get('status').textContent, 'Đã kết nối');
  assert.equal(get('notice').hidden, true);

  // Now confirm settles with error: must not overwrite connected status with alarm notice
  confirmGate.resolve();
  await confirmPromise;
  await flush(25);
  assert.equal(get('status').textContent, 'Đã kết nối');
  assert.equal(get('notice').hidden, true, 'connected popup must not show alarm notice from late confirm error');
});

test('popup SET_LANGUAGES error is shown in #settings-error, not #notice', async () => {
  const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
  const { get, document } = pageDom();
  const chrome = {
    storage: {
      local: { async get() { return { settings: { interface: 'vi', sourceLanguage: 'ja', targetLanguage: 'vi', enabled: true } }; } },
      onChanged: { addListener() {} }
    },
    tabs: { async query() { return [{ id: 7 }]; } },
    runtime: {
      async sendMessage(msg) {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'connected', ready: true, translator: { mode: 'local' } } };
        if (msg.type === 'SET_LANGUAGES') return { ok: false, code: 'action', error: 'Lỗi cài đặt ngôn ngữ' };
        return { ok: true, data: {} };
      }
    }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval() {} });
  vm.runInContext(common, context);
  vm.runInContext(popup, context);
  await flush(25);
  assert.equal(get('notice').hidden, true);

  get('sourceLanguage').value = 'ja';
  get('targetLanguage').value = 'en';
  await bounded(get('targetLanguage').listeners.get('change')(), 'popup targetLanguage change');
  await flush(25);

  assert.equal(get('settings-error').hidden, false, '#settings-error must be shown on SET_LANGUAGES error');
  assert.match(get('settings-error').textContent, /Lỗi cài đặt ngôn ngữ/);
  assert.equal(get('notice').hidden, true, '#notice must stay hidden on SET_LANGUAGES error');
});

test('welcome redraws conflict in new language on visibilitychange after hidden tab, and visibilitychange while busy triggers recheck', async () => {
  const [common, welcome] = await Promise.all([source('common.js'), source('welcome.js')]);
  const { get, document } = pageDom();
  let currentSettings = { interface: 'vi' };
  let onStorageChanged = null;
  let statusCalls = 0;
  let statusGate = null;
  const chrome = {
    storage: {
      local: { async get(key) { return key === 'settings' ? { settings: currentSettings } : {}; } },
      onChanged: { addListener(fn) { onStorageChanged = fn; } }
    },
    runtime: {
      async sendMessage(msg) {
        if (msg.type === 'STATUS') {
          statusCalls += 1;
          if (statusGate) await bounded(statusGate.promise, 'statusGate');
          return { ok: true, data: { state: 'unpaired' } };
        }
        if (msg.type === 'PAIR_START') return { ok: false, code: 'pairing-conflict', error: 'Hai extension cùng xin kết nối.' };
        return { ok: true, data: {} };
      }
    }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval() {}, window: { close() {} } });
  vm.runInContext(common, context);
  vm.runInContext(welcome, context);
  await flush(25);

  assert.match(get('pair-text').textContent, /Hai extension/);

  // Tab hidden + language changes to en, then tab becomes visible -> conflict redrawn in English
  document.hidden = true;
  currentSettings = { interface: 'en' };
  onStorageChanged({ settings: {} }, 'local');
  await flush(25);

  document.hidden = false;
  document.dispatch({ type: 'visibilitychange' });
  await flush(25);
  assert.match(get('pair-text').textContent, /Two extensions asked to connect at the same time/);

  // visibilitychange while busy triggers a recheck
  statusGate = gate();
  const beforeBusy = statusCalls;
  get('retry').listeners.get('click')();
  await flush(10);
  assert.equal(statusCalls, beforeBusy + 1);
  document.dispatch({ type: 'visibilitychange' });
  await flush(10);
  const g = statusGate;
  statusGate = null;
  g.resolve();
  await flush(25);
  assert.equal(statusCalls, beforeBusy + 2, 'visibilitychange while busy triggered a recheck');
});

// ---- Language & interface sync tests ----

test('popup and welcome send positive integer `at` in SET_LANGUAGES and SET_INTERFACE', async () => {
  // Popup SET_LANGUAGES
  {
    const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
    const { get, document } = pageDom();
    const sent = [];
    const chrome = {
      storage: { local: { async get() { return { settings: { interface: 'vi', sourceLanguage: 'ja', targetLanguage: 'vi', enabled: true } }; } }, onChanged: { addListener() {} } },
      tabs: { async query() { return [{ id: 7 }]; } },
      runtime: { async sendMessage(msg) { sent.push(structuredClone(msg)); return { ok: true, data: { interface: 'vi', sourceLanguage: 'ja', targetLanguage: 'en', enabled: true } }; } }
    };
    const context = vm.createContext({ document, chrome, Intl, setInterval() {} });
    vm.runInContext(common, context);
    vm.runInContext(popup, context);
    await flush(20);
    get('sourceLanguage').value = 'ja';
    get('targetLanguage').value = 'en';
    await bounded(get('targetLanguage').listeners.get('change')(), 'popup targetLanguage change');
    await flush(20);
    const msg = sent.find(m => m.type === 'SET_LANGUAGES');
    assert.equal(Boolean(msg), true, 'SET_LANGUAGES sent');
    assert.ok(Number.isSafeInteger(msg.at) && msg.at > 0, 'SET_LANGUAGES carries positive safe integer at');
  }

  // Welcome SET_INTERFACE
  {
    const [common, welcome] = await Promise.all([source('common.js'), source('welcome.js')]);
    const { document } = pageDom();
    const enBtn = document.createElement('button');
    enBtn.dataset = { interface: 'en' };
    document.querySelectorAll = () => [enBtn];
    const sent = [];
    const chrome = {
      storage: { local: { async get(k) { return k === 'settings' ? { settings: { interface: 'vi' } } : {}; } }, onChanged: { addListener() {} } },
      runtime: { async sendMessage(msg) { sent.push(structuredClone(msg)); return { ok: true, data: { interface: 'en' } }; } }
    };
    const context = vm.createContext({ document, chrome, Intl, setInterval() {}, window: { close() {} } });
    vm.runInContext(common, context);
    vm.runInContext(welcome, context);
    await flush(20);
    enBtn.listeners.get('click')();
    await flush(20);
    const msg = sent.find(m => m.type === 'SET_INTERFACE');
    assert.equal(Boolean(msg), true, 'SET_INTERFACE sent');
    assert.ok(Number.isSafeInteger(msg.at) && msg.at > 0, 'SET_INTERFACE carries positive safe integer at');
  }
});

test('worker ignores older SET_LANGUAGES (at <= languagesAt) and sends one group per PUT', async () => {
  const app = fakeApp(8767, {
    paired: [CLIENT_KEY],
    preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'auto', revision: 1, changedAt: { languages: 100, interface: 100 } }
  });
  const b = await setupBackground({
    apps: { 8767: app },
    now: () => 5000,
    stored: {
      secret: SECRET,
      settings: { sourceLanguage: 'ja', targetLanguage: 'vi', interface: 'vi', languagesPending: false, interfacePending: false, languagesAt: 1000, interfaceAt: 1000 }
    }
  });

  // Older/equal at is ignored
  const ignored = await b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'ko', at: 1000 });
  assert.equal(ignored.ok, true);
  assert.equal(ignored.data.targetLanguage, 'vi');
  assert.equal(b.stored.settings.targetLanguage, 'vi');

  // Newer at is accepted
  const newer = await b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: 2000 });
  assert.equal(newer.ok, true);
  assert.equal(b.stored.settings.targetLanguage, 'en');
  assert.equal(b.stored.settings.languagesAt, 2000);

  // Both groups pending -> one group per PUT
  app.putBodies.length = 0;
  b.stored.settings.languagesPending = true;
  b.stored.settings.languagesAt = 3000;
  b.stored.settings.interfacePending = true;
  b.stored.settings.interface = 'en';
  b.stored.settings.interfaceAt = 4000;
  await b.receive({ type: 'STATUS' });
  assert.equal(app.putBodies.length, 2, 'one group per PUT');
  assert.deepEqual(app.putBodies[0], { source: 'ja', target: 'en', languagesAt: 3000 });
  assert.deepEqual(app.putBodies[1], { interface: 'en', interfaceAt: 4000 });
});

test('PUT reply changedAt >= pending stamp clears pending and adopts app value; lower keeps pending', async () => {
  const app = fakeApp(8767, {
    paired: [CLIENT_KEY],
    preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'auto', revision: 1, changedAt: { languages: 100, interface: 100 } }
  });
  const b = await setupBackground({
    apps: { 8767: app },
    now: () => 6000,
    stored: {
      secret: SECRET,
      settings: { sourceLanguage: 'ja', targetLanguage: 'en', interface: 'vi', languagesPending: true, languagesAt: 5000, interfacePending: false, interfaceAt: 0 }
    }
  });

  // Case 1: app returns changedAt.languages < 5000 -> keep pending
  app.onPutPreferences = async () => ({
    status: 200,
    body: { source: 'ja', target: 'fr', interface: 'vi', theme: 'auto', revision: 2, changedAt: { languages: 4000, interface: 100 } }
  });
  await b.receive({ type: 'STATUS' });
  assert.equal(b.stored.settings.languagesPending, true, 'lower changedAt keeps pending');
  assert.equal(b.stored.settings.targetLanguage, 'en');

  // Case 2: app returns changedAt.languages >= 5000 -> clears pending and adopts app value
  app.onPutPreferences = async () => ({
    status: 200,
    body: { source: 'ja', target: 'fr', interface: 'vi', theme: 'auto', revision: 3, changedAt: { languages: 5000, interface: 100 } }
  });
  await b.receive({ type: 'STATUS' });
  assert.equal(b.stored.settings.languagesPending, false, 'changedAt >= pending stamp clears pending');
  assert.equal(b.stored.settings.targetLanguage, 'fr', 'adopts app value');
});

test('preferences-future clears pending only if stamp still equals stamp sent', async () => {
  const app = fakeApp(8767, {
    paired: [CLIENT_KEY],
    preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'auto', revision: 1, changedAt: { languages: 100, interface: 100 } }
  });
  const putStarted = gate();
  const putRelease = gate();
  app.onPutPreferences = async change => {
    if (change.languagesAt === 2000) {
      putStarted.resolve();
      await bounded(putRelease.promise, 'putRelease');
      return { status: 400, body: { code: 'preferences-future', error: 'future' } };
    }
    return null;
  };
  const b = await setupBackground({
    apps: { 8767: app },
    now: () => 5000,
    stored: {
      secret: SECRET,
      settings: { sourceLanguage: 'ja', targetLanguage: 'en', interface: 'vi', languagesPending: true, languagesAt: 2000, interfacePending: false, interfaceAt: 0 }
    }
  });

  // Case A: newer click updates stamp while PUT is in flight -> preferences-future must NOT clear newer pending
  const syncPromise = b.receive({ type: 'STATUS' });
  await bounded(putStarted.promise, 'putStarted (PUT /v5/preferences with languagesAt === 2000)');
  // Hold the subsequent discover() PUT in SET_LANGUAGES or let it run after; either way,
  // before the 400 settles, languagesAt is already updated to 5000.
  app.onPutPreferences = async change => {
    if (change.languagesAt === 5000) return { status: 500, body: { code: 'internal', error: 'temporary' } };
    return { status: 400, body: { code: 'preferences-future', error: 'future' } };
  };
  const setPromise = b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'ko', at: 5000 });
  await flush(10);
  putRelease.resolve();
  await bounded(syncPromise, 'syncPromise');
  await bounded(setPromise, 'setPromise');
  assert.equal(b.stored.settings.languagesAt, 5000);
  assert.equal(b.stored.settings.targetLanguage, 'ko');
  assert.equal(b.stored.settings.languagesPending, true, 'newer click pending survives preferences-future of older stamp');

  // Case B: no newer click -> preferences-future clears pending for that group
  app.onPutPreferences = async () => ({ status: 400, body: { code: 'preferences-future', error: 'future' } });
  b.stored.settings.languagesPending = true;
  b.stored.settings.languagesAt = 999999;
  await b.receive({ type: 'STATUS' });
  assert.equal(b.stored.settings.languagesPending, false, 'preferences-future clears pending when stamp matches sent');
});

test('older app without changedAt receives unstamped PUT body; pre-upgrade pending without stamp is sent without stamp', async () => {
  // 1. Health snapshot without changedAt -> old body (no stamps)
  {
    const app = fakeApp(8767, {
      paired: [CLIENT_KEY],
      preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'auto', revision: 1 }
    });
    const b = await setupBackground({
      apps: { 8767: app },
      now: () => 5000,
      stored: {
        secret: SECRET,
        settings: { sourceLanguage: 'ja', targetLanguage: 'en', interface: 'vi', languagesPending: true, languagesAt: 5000, interfacePending: false, interfaceAt: 0 }
      }
    });
    await b.receive({ type: 'STATUS' });
    assert.deepEqual(app.putBodies[0], { source: 'ja', target: 'en' }, 'older app without changedAt gets unstamped body');
  }

  // 2. Pre-upgrade pending flag without stamp -> sent without stamp even to new app
  {
    const app = fakeApp(8767, {
      paired: [CLIENT_KEY],
      preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'auto', revision: 1, changedAt: { languages: 100, interface: 100 } }
    });
    const b = await setupBackground({
      apps: { 8767: app },
      now: () => 5000,
      stored: {
        secret: SECRET,
        settings: { sourceLanguage: 'ja', targetLanguage: 'en', interface: 'vi', languagesPending: true, interfacePending: false }
      }
    });
    await b.receive({ type: 'STATUS' });
    assert.deepEqual(app.putBodies[0], { source: 'ja', target: 'en' }, 'pre-upgrade unstamped pending is sent without stamp');
  }
});

// ---- Font redraw tests ----

test('font change does not re-read URL picture without kept bytes (keeps canvas), but re-reads canvas locally', async () => {
  let canvasReadCount = 0;
  const canvasDataUrl = 'data:image/png;base64,' + Buffer.from('local-canvas-v1').toString('base64');
  const h = await setupPageHarness({
    initialImages: [
      { src: 'https://comic.example/dropped-url.png', top: 5000 },
      { src: 'https://comic.example/filler-1.png', top: 0 },
      { src: 'https://comic.example/filler-2.png', top: 320 },
      { src: 'https://comic.example/filler-3.png', top: 640 },
      { tag: 'canvas', width: 400, height: 600, top: 960, toDataURL: () => { canvasReadCount += 1; return canvasDataUrl; } }
    ]
  });
  const bigDataUrl = 'data:image/png;base64,' + 'A'.repeat(90 * 1024 * 1024);
  h.setFetchHandler(async url => (url.includes('filler-') ? bigDataUrl : `data:image/png;base64,${Buffer.from(url).toString('base64')}`));
  h.triggerIntersections();
  h.runLayout();

  // Translate offscreen URL picture first, then 3 huge fillers (> 256 MB SOURCE_BUDGET) and the canvas picture.
  h.items()[0].querySelector('[data-key="translate"]').click();
  await flush(20);
  for (let i = 1; i <= 4; i += 1) {
    h.items()[i].querySelector('[data-key="translate"]').click();
  }
  await flush(30);
  h.runLayout();

  const urlCanvasBefore = h.items()[0].querySelector('canvas');
  assert.equal(Boolean(urlCanvasBefore), true, 'URL picture still has its rendered canvas');
  const fetchesBefore = h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').length;
  const canvasReadsBefore = canvasReadCount;
  const rendersBefore = h.renderCalls.length;

  await bounded(Promise.resolve(h.fireSettingsChange({ fontFamily: 'serif' })), 'fireSettingsChange');
  await flush(25);

  assert.equal(h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').length, fetchesBefore, 'URL picture without kept bytes must not send FETCH_IMAGE on font change');
  assert.equal(h.items()[0].querySelector('canvas') === urlCanvasBefore, true, 'URL picture without kept bytes keeps its canvas');
  assert.equal(canvasReadCount > canvasReadsBefore, true, 'canvas-source picture is re-read locally via toDataURL');
  assert.equal(h.renderCalls.length > rendersBefore, true, 'canvas-source picture is re-rendered on font change');
});

test('stale picture without kept bytes refuses editor and keeps result/hand edit; with kept bytes opens editor', async () => {
  // Part 1: stale without kept bytes
  {
    let canvasPixels = 'data:image/png;base64,' + Buffer.from('g2-v1').toString('base64');
    const images = [
      { tag: 'canvas', width: 2048, height: 2048, top: 0, toDataURL: () => canvasPixels }
    ];
    for (let i = 1; i <= 34; i += 1) {
      images.push({ src: `https://comic.example/g2-fill-${i}.png`, top: 8000 + i * 320 });
    }
    const h = await setupPageHarness({ initialImages: images });
    const bigDataUrl = 'data:image/png;base64,' + 'A'.repeat(86 * 1024 * 1024);
    h.setFetchHandler(async url => (/g2-fill-[123]\.png$/.test(url) ? bigDataUrl : `data:image/png;base64,${Buffer.from(url).toString('base64')}`));
    h.setDecodeHandler(async () => ({ width: 2048, height: 2048, closed: false, close() { this.closed = true; } }));
    h.triggerIntersections();
    h.runLayout();

    // Translate canvas picture and add a hand edit via editor.
    h.items()[0].querySelector('[data-key="translate"]').click();
    await flush(20);
    h.items()[0].querySelector('[data-key="more"]').click();
    await flush();
    h.root.querySelector('.ml-menu').querySelectorAll('button')[0].click();
    await flush(20);
    const editor = h.root.querySelector('.ml-editor');
    assert.equal(Boolean(editor), true, 'editor opens before picture becomes stale');
    const translatedField = editor.querySelectorAll('textarea')[1];
    translatedField.value = 'Bản dịch sửa tay';
    translatedField.dispatchEvent({ type: 'input' });
    editor.querySelector('.ml-editor-actions').querySelector('.primary').click();
    await flush(20);

    // Move canvas picture offscreen, then show and translate 34 fillers (> 512 MiB CANVAS_BUDGET and > 256 MB SOURCE_BUDGET),
    // and move them offscreen so the canvas picture has the oldest lastShown.
    h.imgs[0].getBoundingClientRect = () => ({ left: 0, top: 5000, right: 400, bottom: 5300, width: 400, height: 300 });
    h.triggerIntersections();
    h.runLayout();
    h.setPerfNow(2000);
    for (let i = 1; i <= 34; i += 1) {
      h.imgs[i].getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 300, width: 400, height: 300 });
    }
    h.triggerIntersections();
    h.runLayout();
    for (let i = 1; i <= 34; i += 1) {
      h.items()[i].querySelector('[data-key="translate"]').click();
    }
    await flush(30);
    for (let i = 1; i <= 34; i += 1) {
      h.imgs[i].getBoundingClientRect = () => ({ left: 0, top: 8000 + i * 320, right: 400, bottom: 8300 + i * 320, width: 400, height: 300 });
    }
    h.triggerIntersections();
    h.runLayout();
    assert.equal(h.items()[0].querySelector('canvas') === null, true, 'canvas was evicted');

    // Repaint canvas and bring back into view -> stale without kept bytes.
    canvasPixels = 'data:image/png;base64,' + Buffer.from('g2-v2-changed').toString('base64');
    h.imgs[0].getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 300, width: 400, height: 300 });
    h.triggerIntersections();
    h.runLayout();
    await flush(25);

    const doneBefore = h.sendPage('SUMMARY').done;
    h.items()[0].querySelector('[data-key="more"]').click();
    await flush();
    h.root.querySelector('.ml-menu').querySelectorAll('button')[0].click();
    await flush(20);

    assert.equal(h.root.querySelector('.ml-editor') === null, true, 'editor must not open for stale picture without kept bytes');
    assert.equal(h.sendPage('SUMMARY').done, doneBefore, 'summary done count stays unchanged');
    assert.match(h.items()[0].querySelector('.ml-toolbar').textContent, /Ảnh đã đổi/);

    // Hand edit is still preserved in Xem chữ.
    h.items()[0].querySelector('[data-key="more"]').click();
    await flush();
    h.root.querySelector('.ml-menu').querySelectorAll('button')[1].click();
    await flush(20);
    assert.match(h.root.querySelector('.ml-dialog').textContent, /Bản dịch sửa tay/);
  }

  // Part 2: stale with kept bytes -> editor opens
  {
    let canvasPixels = 'data:image/png;base64,' + Buffer.from('g2-kept-v1').toString('base64');
    const images = [
      { tag: 'canvas', width: 2048, height: 2048, top: 0, toDataURL: () => canvasPixels }
    ];
    for (let i = 1; i <= 34; i += 1) {
      images.push({ src: `https://comic.example/g2-small-${i}.png`, top: 8000 + i * 320 });
    }
    const h = await setupPageHarness({ initialImages: images });
    h.setDecodeHandler(async () => ({ width: 2048, height: 2048, closed: false, close() { this.closed = true; } }));
    h.triggerIntersections();
    h.runLayout();

    h.items()[0].querySelector('[data-key="translate"]').click();
    await flush(20);
    h.imgs[0].getBoundingClientRect = () => ({ left: 0, top: 5000, right: 400, bottom: 5300, width: 400, height: 300 });
    h.triggerIntersections();
    h.runLayout();

    h.setPerfNow(2000);
    for (let i = 1; i <= 34; i += 1) {
      h.imgs[i].getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 300, width: 400, height: 300 });
    }
    h.triggerIntersections();
    h.runLayout();
    for (let i = 1; i <= 34; i += 1) {
      h.items()[i].querySelector('[data-key="translate"]').click();
    }
    await flush(30);
    for (let i = 1; i <= 34; i += 1) {
      h.imgs[i].getBoundingClientRect = () => ({ left: 0, top: 8000 + i * 320, right: 400, bottom: 8300 + i * 320, width: 400, height: 300 });
    }
    h.triggerIntersections();
    h.runLayout();
    assert.equal(h.items()[0].querySelector('canvas') === null, true, 'canvas was evicted while source bytes stay within budget');

    canvasPixels = 'data:image/png;base64,' + Buffer.from('g2-kept-v2-changed').toString('base64');
    h.imgs[0].getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 300, width: 400, height: 300 });
    h.triggerIntersections();
    h.runLayout();
    await flush(25);

    h.items()[0].querySelector('[data-key="more"]').click();
    await flush();
    h.root.querySelector('.ml-menu').querySelectorAll('button')[0].click();
    await flush(20);
    assert.equal(Boolean(h.root.querySelector('.ml-editor')), true, 'editor opens for stale picture when kept bytes exist');
  }
});

test('400 preferences-future fetches GET /v5/preferences, adopts fresh desktop change, and reports refusal only to matching at', async () => {
  const app = fakeApp(8767, {
    paired: [CLIENT_KEY],
    preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'auto', revision: 1, changedAt: { languages: 100, interface: 100 } }
  });
  const putStarted = gate();
  const putRelease = gate();
  app.onPutPreferences = async change => {
    if (change.languagesAt === 5000) {
      putStarted.resolve();
      await bounded(putRelease.promise, 'putRelease');
      return { status: 400, body: { code: 'preferences-future', error: 'future stamp' } };
    }
    return null;
  };
  const b = await setupBackground({
    apps: { 8767: app },
    now: () => 5000,
    stored: {
      secret: SECRET,
      settings: { sourceLanguage: 'ja', targetLanguage: 'vi', interface: 'vi', languagesPending: false, interfacePending: false, languagesAt: 0, interfaceAt: 0 }
    }
  });

  // Sub-case A: desktop changes target to 'fr' between earlier health and the 400 refusal -> GET /v5/preferences adopts 'fr', caller gets ok:false.
  const callRefused = b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: 5000 });
  await bounded(putStarted.promise, 'putStarted (5000)');
  app.preferences = { source: 'ja', target: 'fr', interface: 'vi', theme: 'auto', revision: 2, changedAt: { languages: 1500, interface: 100 } };
  putRelease.resolve();
  const resRefused = await bounded(callRefused, 'callRefused');

  assert.equal(app.getPrefsCount >= 1, true, 'worker sends GET /v5/preferences after 400 preferences-future');
  assert.equal(b.stored.settings.targetLanguage, 'fr', 'extension adopts fresh desktop change from GET /v5/preferences');
  assert.equal(resRefused.ok, false, 'SET_LANGUAGES caller with matching at receives refusal');

  // Sub-case B: a caller with another at (7000) does NOT receive the refusal of an older stamp (6000).
  const put6Started = gate();
  const put6Release = gate();
  app.onPutPreferences = async change => {
    if (change.languagesAt === 6000) {
      put6Started.resolve();
      await bounded(put6Release.promise, 'put6Release');
      return { status: 400, body: { code: 'preferences-future', error: 'future stamp 6000' } };
    }
    if (change.languagesAt === 7000) {
      return { status: 500, body: { code: 'internal', error: 'temporary' } };
    }
    return null;
  };
  const call6 = b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: 6000 });
  await bounded(put6Started.promise, 'put6Started (6000)');
  const call7 = b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'ko', at: 7000 });
  await flush(10);
  put6Release.resolve();
  const [res6, res7] = await Promise.all([bounded(call6, 'call6'), bounded(call7, 'call7')]);
  assert.equal(res6.ok, false, 'caller with refused stamp 6000 receives refusal');
  assert.equal(res7.ok, true, 'caller with another stamp 7000 does NOT receive refusal of 6000');
});

test('older app without changedAt does not clear pending flag of newer same-value click t2 while t1 PUT is in flight', async () => {
  const app = fakeApp(8767, {
    paired: [CLIENT_KEY],
    preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'auto', revision: 1 }
  });
  const put1Started = gate();
  const put1Release = gate();
  let putIndex = 0;
  app.onPutPreferences = async () => {
    putIndex += 1;
    if (putIndex === 1) {
      put1Started.resolve();
      await bounded(put1Release.promise, 'put1Release');
      return null;
    }
    return { status: 500, body: { code: 'internal', error: 'temporary' } };
  };
  const b = await setupBackground({
    apps: { 8767: app },
    now: () => 5000,
    stored: {
      secret: SECRET,
      settings: { sourceLanguage: 'ja', targetLanguage: 'vi', interface: 'vi', languagesPending: false, interfacePending: false, languagesAt: 0, interfaceAt: 0 }
    }
  });

  const p1 = b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: 1000 });
  await bounded(put1Started.promise, 'put1Started');
  const p2 = b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: 2000 });
  await flush(10);
  put1Release.resolve();
  await Promise.all([bounded(p1, 'p1'), bounded(p2, 'p2')]);

  assert.equal(app.putBodies.length >= 2, true, 'a second PUT is sent for t2 even with the same value');
  assert.equal(b.stored.settings.languagesPending, true, 'first PUT reply did not clear pending flag of t2');
});

test('plain img with src !== currentSrc rejects TRANSLATE_IMAGE for src and accepts currentSrc', async () => {
  const h = await setupPageHarness({
    initialImages: [
      { src: 'https://comic.example/new.png', currentSrc: 'https://comic.example/old.png' }
    ]
  });
  const img = h.imgs[0];

  img.dispatchEvent({ type: 'contextmenu', isTrusted: true });
  assert.equal(h.sendMessage({ type: 'TRANSLATE_IMAGE', url: 'https://comic.example/new.png' }).ok, false, 'plain img must reject url matching src when src !== currentSrc');

  img.dispatchEvent({ type: 'contextmenu', isTrusted: true });
  assert.equal(h.sendMessage({ type: 'TRANSLATE_IMAGE', url: 'https://comic.example/old.png' }).ok, true, 'plain img accepts url matching recorded currentSrc');
});

test('FONTS.*.css use only generic families and ui-kit/overlay.css uses generic font-family for dialog and editor text', async () => {
  const [common, overlayCss] = await Promise.all([
    source('common.js'),
    readFile(new URL('../ui-kit/overlay.css', import.meta.url), 'utf8')
  ]);
  const context = vm.createContext({ Intl });
  vm.runInContext(common, context);
  const { FONTS } = context.MangaLens;
  const generic = new Set(['sans-serif', 'serif', 'cursive', 'monospace']);

  for (const key of ['sans', 'serif', 'comic']) {
    assert.equal(typeof FONTS[key]?.css, 'string');
    assert.equal(/["']/.test(FONTS[key].css), false, `FONTS.${key}.css must not contain quoted font names`);
    assert.equal(generic.has(FONTS[key].css.trim()), true, `FONTS.${key}.css must be a generic family keyword`);
  }

  // Extract rules mentioning .ml-dialog or .ml-editor (including .ml-editor-side / textarea / input)
  const blocks = [...overlayCss.matchAll(/([^{}]+)\{([^{}]*)\}/g)];
  const textBlocks = blocks.filter(([, sel]) => /\.ml-dialog|\.ml-editor|\.ml-field/.test(sel));
  const fontDecls = textBlocks.flatMap(([, sel, body]) =>
    [...body.matchAll(/font-family\s*:\s*([^;]+)/gi)].map(m => ({ sel: sel.trim(), value: m[1].trim() }))
  );
  assert.equal(fontDecls.length > 0, true, 'ui-kit/overlay.css must declare font-family for dialog/editor text');
  for (const decl of fontDecls) {
    assert.equal(/["']/.test(decl.value), false, `${decl.sel} font-family must not contain quoted font names`);
    assert.equal(generic.has(decl.value), true, `${decl.sel} font-family (${decl.value}) must be a generic family keyword`);
  }
});

test('popup asking phase hides or disables pair form; welcome visibilitychange during early-return askToPair runs queued recheck', async () => {
  // 1. Popup in phase 'asking'
  {
    const [common, popup] = await Promise.all([source('common.js'), source('popup.js')]);
    const { get, document } = pageDom();
    const pairGate = gate();
    let onStorageChanged = null;
    const chrome = {
      storage: {
        local: { async get() { return { settings: { interface: 'vi', sourceLanguage: 'ja', targetLanguage: 'vi', enabled: true } }; } },
        onChanged: { addListener(fn) { onStorageChanged = fn; } }
      },
      tabs: { async query() { return [{ id: 7 }]; } },
      runtime: {
        async sendMessage(msg) {
          if (msg.type === 'STATUS') return { ok: true, data: { state: 'unpaired' } };
          if (msg.type === 'PAIR_START') {
            await bounded(pairGate.promise, 'pairGate');
            return { ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } };
          }
          return { ok: true, data: {} };
        }
      }
    };
    const context = vm.createContext({ document, chrome, Intl, setInterval() {} });
    vm.runInContext(common, context);
    vm.runInContext(popup, context);
    await flush(25);
    onStorageChanged({ settings: {} }, 'local');
    await flush(15);

    const formHidden = get('pair-form').hidden === true;
    const controlsDisabled = get('pair-input').disabled === true && get('pair-submit').disabled === true;
    assert.equal(formHidden || controlsDisabled, true, 'in asking phase, pair form must be hidden or input and submit disabled');

    pairGate.resolve();
    await flush(25);
    assert.equal(get('pair-form').hidden, false);
    assert.equal(get('pair-input').disabled, false);
    assert.equal(get('pair-submit').disabled, false);
  }

  // 2. Welcome visibilitychange during check() whose askToPair returns early still runs queued recheck
  {
    const [common, welcome] = await Promise.all([source('common.js'), source('welcome.js')]);
    const { document } = pageDom();
    let hideOnce = false;
    Object.defineProperty(document, 'hidden', {
      configurable: true,
      get() {
        if (hideOnce) { hideOnce = false; return true; }
        return false;
      }
    });
    const statusGate = gate();
    let statusCalls = 0;
    const chrome = {
      storage: {
        local: { async get(k) { return k === 'settings' ? { settings: { interface: 'vi' } } : {}; } },
        onChanged: { addListener() {} }
      },
      runtime: {
        async sendMessage(msg) {
          if (msg.type === 'STATUS') {
            statusCalls += 1;
            if (statusCalls === 1) await bounded(statusGate.promise, 'statusGate');
            return { ok: true, data: { state: 'unpaired' } };
          }
          if (msg.type === 'PAIR_START') return { ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } };
          return { ok: true, data: {} };
        }
      }
    };
    const context = vm.createContext({ document, chrome, Intl, setInterval() {}, window: { close() {} } });
    vm.runInContext(common, context);
    vm.runInContext(welcome, context);
    await flush(15);
    assert.equal(statusCalls, 1);

    // visibilitychange while STATUS #1 is in flight queues recheck
    document.dispatch({ type: 'visibilitychange' });
    // Next read of document.hidden inside askToPair() returns true so askToPair returns { status: 'hidden' } early
    hideOnce = true;
    statusGate.resolve();
    await flush(25);
    assert.equal(statusCalls, 2, 'queued recheck from visibilitychange must run even when askToPair returns early');
  }
});

// ---- Preference reversion and pinned canvas retention ----

test('refused change reverts to the last app snapshot when the follow-up GET fails', async () => {
  const runCase = async (label, getStatus, getBody) => {
    const app = fakeApp(8767, {
      paired: [CLIENT_KEY],
      preferences: { source: 'ja', target: 'vi', interface: 'vi', theme: 'auto', revision: 1, changedAt: { languages: 100, interface: 100 } }
    });
    app.onPutPreferences = async () => ({
      status: 400,
      body: { code: 'preferences-future', error: 'future stamp' }
    });
    const origHandle = app.handle;
    app.handle = async (method, path, headers, body) => {
      if (method === 'GET' && path === '/v5/preferences') {
        app.getPrefsCount += 1;
        const tag = tagOf(CLIENT_KEY, method, path, app.session);
        return new Response(
          sealNode(sealKeyOf(CLIENT_KEY, 'reply', app.session), `reply\n${tag}\n${getStatus}`, JSON.stringify(getBody)),
          { status: getStatus, headers: { 'content-type': 'application/octet-stream' } }
        );
      }
      return origHandle(method, path, headers, body);
    };
    const b = await setupBackground({
      apps: { 8767: app },
      now: () => 5000,
      stored: {
        secret: SECRET,
        settings: { sourceLanguage: 'ja', targetLanguage: 'vi', interface: 'vi', languagesPending: false, interfacePending: false, languagesAt: 0, interfaceAt: 0 }
      }
    });

    const res = await b.receive({ type: 'SET_LANGUAGES', sourceLanguage: 'ja', targetLanguage: 'en', at: 5000 });
    assert.equal(res.ok, false, `${label}: SET_LANGUAGES reports refusal`);
    assert.equal(res.code, 'preferences-future', `${label}: refusal code is preferences-future`);
    assert.equal(app.getPrefsCount, 1, `${label}: follow-up GET /v5/preferences was sent`);
    assert.equal(b.stored.settings.languagesPending, false, `${label}: languagesPending is cleared`);
    assert.equal(b.stored.settings.targetLanguage, 'vi', `${label}: targetLanguage reverts to last app snapshot`);
    assert.equal(b.stored.settings.sourceLanguage, 'ja', `${label}: sourceLanguage remains ja`);
  };

  await runCase('GET 500', 500, { code: 'internal', error: 'get failed' });
  await runCase('GET 200 non-shared', 200, {});
});

test('a picture pinned by the editor or by being on screen is never evicted from canvas memory', async () => {
  const images = [];
  for (let i = 0; i < 36; i += 1) {
    images.push({ src: `https://comic.example/m-e3-${i}.png`, top: 0 });
  }
  const h = await setupPageHarness({ initialImages: images });
  // 2048 x 2048 x 4 = 16 MiB per canvas; 36 * 16 MiB = 576 MiB > 512 MiB budget.
  h.setDecodeHandler(async () => ({ width: 2048, height: 2048, closed: false, close() { this.closed = true; } }));
  h.triggerIntersections();
  h.runLayout();

  const canvases = [];
  for (let i = 0; i < 36; i += 1) {
    h.items()[i].querySelector('[data-key="translate"]').click();
    await flush(15);
    const canvas = h.items()[i].querySelector('canvas');
    assert.equal(Boolean(canvas), true, `picture ${i} has a canvas right after translation`);
    canvases.push(canvas);
  }

  const rendersAfterAll = h.renderCalls.length;
  assert.equal(rendersAfterAll, 36, 'all 36 pictures rendered once');

  h.triggerIntersections();
  h.runLayout();
  await flush(20);

  for (let i = 0; i < 36; i += 1) {
    assert.equal(h.items()[i].querySelector('canvas') === canvases[i], true, `on-screen picture ${i} keeps its exact canvas object`);
  }
  assert.equal(h.renderCalls.length, rendersAfterAll, 'no extra render calls happened after translations finished');
});
