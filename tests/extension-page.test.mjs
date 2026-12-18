import test, { afterEach } from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import vm from 'node:vm';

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

/** Content-script harness modeled on setupFontHarness in tests/extension.test.mjs,
    with CSSOM-like host inline styles, per-node computed styles, live DOM tree
    parentElement/isConnected, and capture/target/bubble event dispatch through shadow. */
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
  const rafCallbacks = [];
  const focusCalls = [];
  const windowListeners = new Map();
  const documentListeners = new Map();
  const computedStyles = new WeakMap();
  const mutationObservers = [];

  class FakeMutationObserver {
    constructor(callback) {
      this.callback = callback;
      this.targets = [];
      this.records = [];
      this.scheduled = false;
      mutationObservers.push(this);
    }
    observe(target, options = {}) {
      this.targets.push({ target, options });
    }
    disconnect() {
      this.targets.length = 0;
      this.records.length = 0;
    }
    takeRecords() {
      return this.records.splice(0);
    }
  }

  function notifyAttributeMutation(node, attributeName) {
    for (const mo of mutationObservers) {
      const matched = mo.targets.some(({ target, options }) => {
        if (!options.attributes) return false;
        if (Array.isArray(options.attributeFilter) && !options.attributeFilter.includes(attributeName)) return false;
        return target === node || (options.subtree && typeof target.contains === 'function' && target.contains(node));
      });
      if (!matched) continue;
      mo.records.push({ type: 'attributes', target: node, attributeName });
      if (!mo.scheduled) {
        mo.scheduled = true;
        queueMicrotask(() => {
          mo.scheduled = false;
          const batch = mo.takeRecords();
          if (batch.length) mo.callback(batch, mo);
        });
      }
    }
  }

  const defaultComputed = {
    visibility: 'visible',
    display: 'block',
    opacity: '1',
    filter: 'none',
    transform: 'none',
    scale: 'none',
    translate: 'none',
    rotate: 'none',
    offsetPath: 'none',
    maskImage: 'none',
    webkitMaskImage: 'none',
    clipPath: 'none',
    position: 'static',
    overflowX: 'visible',
    overflowY: 'visible',
    borderLeftWidth: '0',
    borderRightWidth: '0',
    borderTopWidth: '0',
    borderBottomWidth: '0',
    paddingLeft: '0',
    paddingRight: '0',
    paddingTop: '0',
    paddingBottom: '0',
    borderRadius: '0',
    objectFit: 'fill',
    objectPosition: '50% 50%',
    backgroundColor: 'rgba(0, 0, 0, 0)',
    perspective: 'none',
    backdropFilter: 'none',
    contain: 'none',
    willChange: 'auto',
    contentVisibility: 'visible'
  };

  const INLINE_COMPUTED_MAP = [
    ['visibility', 'visibility'],
    ['display', 'display'],
    ['opacity', 'opacity'],
    ['filter', 'filter'],
    ['transform', 'transform'],
    ['scale', 'scale'],
    ['translate', 'translate'],
    ['rotate', 'rotate'],
    ['offset-path', 'offsetPath'],
    ['mask-image', 'maskImage'],
    ['-webkit-mask-image', 'webkitMaskImage'],
    ['clip-path', 'clipPath'],
    ['zoom', 'zoom']
  ];

  function inlineComputed(node) {
    const out = {};
    const style = node?.style;
    if (!style || typeof style.getPropertyValue !== 'function') return out;
    for (const [cssName, jsName] of INLINE_COMPUTED_MAP) {
      const value = style.getPropertyValue(cssName);
      if (value) out[jsName] = value === 'initial' ? (defaultComputed[jsName] ?? '') : value;
    }
    return out;
  }

  function makeStyle(onMutate) {
    const entries = new Map();
    const setCalls = [];
    const style = {
      setCalls,
      setProperty(name, value, priority = '') {
        const key = String(name).toLowerCase();
        const raw = String(value);
        const prio = priority === 'important' ? 'important' : '';
        setCalls.push({ name: key, value: raw, priority: prio });
        if (key === 'all') {
          // Real browser CSSOM does not automatically wipe other inline declarations
          // appended after `all` (or custom/non-all properties).
          if (raw === '') entries.delete('all');
          else entries.set('all', { value: raw, priority: prio });
          onMutate?.();
          return;
        }
        // Mirror browser CSSOM: once a longhand differs from 'all', 'all' no longer serializes,
        // and 'inset: 0' normalizes to '0px'.
        const stored = key === 'inset' && raw === '0' ? '0px' : raw;
        const all = entries.get('all');
        if (all && (stored !== all.value || prio !== all.priority)) entries.delete('all');
        if (stored === '') entries.delete(key);
        else entries.set(key, { value: stored, priority: prio });
        onMutate?.();
      },
      getPropertyValue(name) {
        return entries.get(String(name).toLowerCase())?.value ?? '';
      },
      getPropertyPriority(name) {
        return entries.get(String(name).toLowerCase())?.priority ?? '';
      },
      removeProperty(name) {
        const key = String(name).toLowerCase();
        const old = entries.get(key)?.value ?? '';
        const deleted = entries.delete(key);
        if (deleted) onMutate?.();
        return old;
      },
      item(index) {
        return [...entries.keys()][index] ?? '';
      },
      get cssText() {
        return [...entries].map(([k, v]) => `${k}:${v.value}${v.priority ? ' !important' : ''}`).join(';');
      },
      set cssText(text) {
        entries.clear();
        for (const part of String(text || '').split(';')) {
          const colon = part.indexOf(':');
          if (colon < 0) continue;
          const k = part.slice(0, colon).trim().toLowerCase();
          let v = part.slice(colon + 1).trim();
          const important = /!important$/i.test(v);
          if (important) v = v.replace(/!important$/i, '').trim();
          if (k && v) entries.set(k, { value: v, priority: important ? 'important' : '' });
        }
        onMutate?.();
      }
    };
    return new Proxy(style, {
      get(target, prop, receiver) {
        if (prop === 'length') return entries.size;
        if (typeof prop === 'string' && /^(0|[1-9]\d*)$/.test(prop)) {
          const keys = [...entries.keys()];
          const idx = Number(prop);
          return idx < keys.length ? keys[idx] : undefined;
        }
        return Reflect.get(target, prop, receiver);
      }
    });
  }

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

  let docEl;
  const makeNode = (tag = 'div') => {
    const children = [];
    const attributes = new Map();
    const listeners = new Map();
    let ownClassName = '';
    const node = {
      tagName: tag.toUpperCase(),
      children,
      attributes,
      listeners,
      parent: null,
      style: null,
      dataset: {},
      hidden: false,
      disabled: false,
      checked: false,
      value: '',
      type: '',
      title: '',
      get className() { return ownClassName; },
      set className(value) {
        ownClassName = String(value);
        notifyAttributeMutation(node, 'class');
      },
      src: '',
      currentSrc: '',
      alt: '',
      width: 400,
      height: 600,
      get parentElement() {
        return node.parent && node.parent.tagName !== 'SHADOW' ? node.parent : null;
      },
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
      setAttribute(key, value) {
        attributes.set(key, String(value));
        if (key === 'style' || key === 'class' || key === 'open') notifyAttributeMutation(node, key);
      },
      getAttribute(key) { return attributes.get(key) ?? null; },
      removeAttribute(key) {
        attributes.delete(key);
        if (key === 'style' || key === 'class' || key === 'open') notifyAttributeMutation(node, key);
      },
      addEventListener(event, callback, options) {
        const capture = typeof options === 'boolean' ? options : Boolean(options?.capture);
        if (!listeners.has(event)) listeners.set(event, []);
        const list = listeners.get(event);
        if (!list.some(entry => entry.callback === callback && entry.capture === capture)) {
          list.push({ callback, capture });
        }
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
        let stopped = false, stoppedImmediate = false, defaultPrevented = false;
        const ev = {
          bubbles: true,
          cancelable: true,
          isTrusted: true,
          target: node,
          currentTarget: null,
          ...event,
          get defaultPrevented() { return defaultPrevented; },
          preventDefault() { if (ev.cancelable !== false) defaultPrevented = true; },
          stopPropagation() { stopped = true; },
          stopImmediatePropagation() { stopped = true; stoppedImmediate = true; },
          composedPath: () => [...path]
        };
        const run = (target, capture) => {
          ev.currentTarget = target;
          for (const entry of [...(target.listeners.get(ev.type) || [])]) {
            if (entry.capture !== capture) continue;
            entry.callback(ev);
            if (stoppedImmediate) return;
          }
        };
        // Capture phase from shadow/root down to target's parent.
        for (let i = path.length - 1; i > 0 && !stopped; i -= 1) run(path[i], true);
        // Target phase.
        if (!stopped) {
          ev.currentTarget = node;
          for (const entry of [...(node.listeners.get(ev.type) || [])]) {
            entry.callback(ev);
            if (stoppedImmediate) break;
          }
        }
        // Bubble phase up to shadow/root.
        if (ev.bubbles !== false) {
          for (let i = 1; i < path.length && !stopped; i += 1) run(path[i], false);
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
    node.style = makeStyle(() => notifyAttributeMutation(node, 'style'));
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
    const img = makeNode('img');
    img.src = /^(?:https?:|data:)/.test(entry) ? entry : `data:image/png;base64,${entry}`;
    img.currentSrc = img.src;
    img.getBoundingClientRect = () => ({ left: 0, top: index * 320, right: 400, bottom: index * 320 + 300, width: 400, height: 300 });
    body.append(img);
    return img;
  });

  let topModals = [];
  let fullscreenEl = null;
  const document = {
    documentElement: docEl,
    body,
    images: imgs,
    hidden: false,
    get fullscreenElement() { return fullscreenEl; },
    querySelectorAll(selector) {
      return String(selector).includes(':modal') ? [...topModals] : [];
    },
    createElement: makeNode,
    createElementNS: (_, tag) => makeNode(tag),
    addEventListener(event, cb) {
      if (!documentListeners.has(event)) documentListeners.set(event, []);
      documentListeners.get(event).push(cb);
    },
    removeEventListener(event, cb) {
      const list = documentListeners.get(event);
      if (!list) return;
      const idx = list.indexOf(cb);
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

  const context = vm.createContext({
    document,
    chrome,
    crypto,
    Intl,
    URL,
    structuredClone,
    atob: globalThis.atob,
    btoa: globalThis.btoa,
    location: { hostname: 'comic.example', href: 'https://comic.example/' },
    Node: { DOCUMENT_POSITION_FOLLOWING: 4 },
    HTMLImageElement: function HTMLImageElement() {},
    MutationObserver: FakeMutationObserver,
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
    getComputedStyle: node => ({ ...defaultComputed, ...inlineComputed(node), ...(computedStyles.get(node) || {}) }),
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
    render(bitmap, regions, options) {
      const canvas = makeNode('canvas');
      renderCalls.push({ regions: structuredClone(regions), options: structuredClone(options), canvas });
      return { canvas, smallText: 0 };
    }
  };
  context.MangaLens.imageSources = {
    ignore() {},
    scan: () => ({ sources: imgs.filter(el => el.isConnected).map(element => ({ element })), roots: [] }),
    of: el => ({
      element: el,
      kind: 'image',
      get valid() { return Boolean(el.currentSrc || el.src); },
      complete: true,
      naturalWidth: 400,
      naturalHeight: 600,
      get currentSrc() { return el.currentSrc || el.src; },
      get src() { return el.currentSrc || el.src; },
      get isConnected() { return el.isConnected; },
      get parentElement() { return el.parentElement; },
      getBoundingClientRect: el.getBoundingClientRect,
      compareDocumentPosition: other => (imgs.indexOf(el) < imgs.indexOf(other.element) ? 4 : 2)
    })
  };

  vm.runInContext(overlay, context);
  // vm contexts look up globals such as Math through an interceptor, about 50x slower than a
  // browser; the image fingerprint loops over every character, so bind Math as a parameter.
  vm.runInContext(`(Math => {\n${content}\n})(globalThis.Math);`, context);

  const flush = async (turns = 12) => {
    for (let i = 0; i < turns; i += 1) await new Promise(setImmediate);
  };
  await flush();

  const host = shadow.host;
  const root = shadow.children.find(node => node.className === 'ml ml-overlay');
  const sendPage = (action, extra = {}) => {
    let reply;
    onMessage({ type: 'PAGE', action, ...extra }, { id: 'id' }, res => { reply = res; });
    return structuredClone(reply);
  };
  const summary = () => sendPage('SUMMARY');
  const items = () => root.querySelectorAll('.ml-item');
  const fireSettingsChange = (patch = {}) => {
    storedSettings = { ...storedSettings, ...patch };
    return onStorageChanged({ settings: {} }, 'local');
  };
  const drainRaf = () => {
    let ran = 0;
    while (rafCallbacks.length) {
      rafCallbacks.shift()();
      ran += 1;
    }
    return ran;
  };
  const runLayout = () => {
    for (const cb of windowListeners.get('transitionend') || []) cb();
    drainRaf();
  };
  const gate = () => {
    let resolve;
    const promise = new Promise(res => { resolve = res; });
    return { promise, resolve };
  };
  const setComputed = (node, patch) => {
    computedStyles.set(node, { ...(computedStyles.get(node) || {}), ...patch });
  };
  const clearComputed = node => { computedStyles.delete(node); };
  const dispatchDocument = (type, extra = {}) => {
    const ev = { type, isTrusted: true, ...extra };
    for (const cb of [...(documentListeners.get(type) || [])]) cb(ev);
  };

  const setTopLayer = ({ modals = [], fullscreen = null } = {}) => {
    topModals = [...modals];
    fullscreenEl = fullscreen;
  };

  return {
    docEl, body, host, shadow, root, imgs, sentMessages, decodedBitmaps, renderCalls, focusCalls, makeNode,
    setFetchHandler(fn) { fetchHandler = fn; },
    setPollHandler(fn) { pollHandler = fn; },
    setDecodeHandler(fn) { decodeHandler = fn; },
    setElementsFromPoint(fn) {
      if (fn) document.elementsFromPoint = fn;
      else delete document.elementsFromPoint;
    },
    setTopLayer, setComputed, clearComputed, dispatchDocument, flush, sendPage, summary, items, fireSettingsChange, runLayout, drainRaf, rafCount: () => rafCallbacks.length, gate
  };
}

// ---- Queued or in-flight images whose source changes or DOM node detaches ----

// runBatch records each item's source and rechecks current(state, source) before fetching.
test('a queued batch image whose src changes before its turn is skipped without fetching or submitting', async () => {
  const h = await setupPageHarness({
    initialImages: ['https://comic.example/1.png', 'https://comic.example/2.png', 'https://comic.example/3.png']
  });
  // runBatch runs two concurrent workers: hold jobs 1 and 2 so image 3 waits in the queue.
  const gates = [h.gate(), h.gate()];
  let polls = 0;
  h.setPollHandler(async () => {
    const idx = polls++;
    if (idx < 2) await gates[idx].promise;
    return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } };
  });

  const reply = h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } });
  assert.equal(reply.queued, 3);
  await h.flush();
  assert.equal(h.summary().busy, 2);

  // Page reuses the third <img> element for another image before its batch turn arrives.
  h.imgs[2].src = 'https://comic.example/3-swapped.png';
  h.imgs[2].currentSrc = h.imgs[2].src;
  gates[0].resolve();
  gates[1].resolve();
  await h.flush();

  const fetched = h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').map(m => m.url);
  assert.deepEqual(fetched, ['https://comic.example/1.png', 'https://comic.example/2.png']);
  assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 2);
  // The summary also names this document's page token (checked in the frame tests).
  const { page, ...counts } = structuredClone(h.summary());
  assert.match(page, /^[a-f0-9]{32}$/);
  assert.deepEqual(counts, { count: 3, visible: 3, busy: 0, done: 2, enabled: true, translatorRejections: 0 });
  const bar3 = h.items()[2].querySelector('.ml-toolbar');
  assert.equal(bar3.className, 'ml-toolbar');
  assert.equal(bar3.querySelector('button').textContent, 'Dịch');
});

// runBatch and start() verify img.isConnected so a detached queued image is skipped.
test('a queued batch image removed from the DOM before its turn is skipped without sticking in busy', async () => {
  const h = await setupPageHarness({
    initialImages: ['https://comic.example/1.png', 'https://comic.example/2.png', 'https://comic.example/3.png']
  });
  const gates = [h.gate(), h.gate()];
  let polls = 0;
  h.setPollHandler(async () => {
    const idx = polls++;
    if (idx < 2) await gates[idx].promise;
    return { status: 'done', result: { regions: [{ id: 'r1', box: [0, 0, 100, 100], translated: 'Xong' }] } };
  });

  const reply = h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } });
  assert.equal(reply.queued, 3);
  await h.flush();

  // Page removes the third <img> before its turn and before layout() runs.
  h.imgs[2].remove();
  assert.equal(h.imgs[2].isConnected, false);
  gates[0].resolve();
  gates[1].resolve();
  await h.flush();

  const fetched = h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').map(m => m.url);
  assert.deepEqual(fetched, ['https://comic.example/1.png', 'https://comic.example/2.png']);
  assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 2);
  assert.equal(h.summary().busy, 0);
  assert.equal(h.summary().done, 2);
});

// start() rechecks current(state, expectedSource) after readImage() and captures source on re-translate.
test('changing src while start() awaits FETCH_IMAGE skips CREATE_JOB and restores idle/done mode', async () => {
  // Subcase 1: untranslated (idle) image swaps src while FETCH_IMAGE is in flight.
  {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/a.png'] });
    const fetchGate = h.gate();
    h.setFetchHandler(async url => {
      await fetchGate.promise;
      return `data:image/png;base64,${Buffer.from(url).toString('base64')}`;
    });

    h.items()[0].querySelector('.ml-toolbar').querySelector('button').click();
    await h.flush();
    assert.equal(h.summary().busy, 1);
    assert.deepEqual(h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').map(m => m.url), ['https://comic.example/a.png']);

    h.imgs[0].src = 'https://comic.example/b.png';
    h.imgs[0].currentSrc = h.imgs[0].src;
    fetchGate.resolve();
    await h.flush();

    assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0);
    assert.equal(h.summary().busy, 0);
    assert.equal(h.summary().done, 0);
    assert.equal(h.items()[0].querySelector('.ml-toolbar').querySelector('button').textContent, 'Dịch');
    assert.equal(h.decodedBitmaps.at(-1).closed, true);
  }

  // Subcase 2: already translated (done) image re-translating via menu swaps src mid-fetch -> restores done.
  {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/v1.png'] });
    h.items()[0].querySelector('.ml-toolbar').querySelector('button').click();
    await h.flush();
    assert.equal(h.summary().done, 1);
    assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1);

    const fetchGate = h.gate();
    h.setFetchHandler(async url => {
      await fetchGate.promise;
      return `data:image/png;base64,${Buffer.from(url).toString('base64')}`;
    });
    h.items()[0].querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
    h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Dịch lại từ ảnh gốc')).click();
    await h.flush();
    assert.equal(h.summary().busy, 1);

    h.imgs[0].src = 'https://comic.example/v2.png';
    h.imgs[0].currentSrc = h.imgs[0].src;
    fetchGate.resolve();
    await h.flush();

    assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1, 'no second job after src changed');
    assert.equal(h.summary().busy, 0);
    assert.equal(h.summary().done, 1, 'restores prior done mode without sticking in busy');
    assert.equal(h.decodedBitmaps.at(-1).closed, true);
  }

  // Subcase 3: menu opened on m1.png, src swaps to m2.png before clicking "Dịch lại" -> ignored.
  {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/m1.png'] });
    h.items()[0].querySelector('.ml-toolbar').querySelector('button').click();
    await h.flush();
    h.items()[0].querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
    h.imgs[0].src = 'https://comic.example/m2.png';
    h.imgs[0].currentSrc = h.imgs[0].src;
    h.sentMessages.length = 0;

    h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Dịch lại từ ảnh gốc')).click();
    await h.flush();
    assert.equal(h.sentMessages.filter(m => m.type === 'FETCH_IMAGE' || m.type === 'CREATE_JOB').length, 0);
    assert.equal(h.summary().busy, 0);
  }
});

// layout() sets state.selected = true when an image's source changes.
test('language change and disable preserve selected=false, while source change in layout() sets selected=true', async () => {
  const h = await setupPageHarness({
    initialImages: ['https://comic.example/1.png', 'https://comic.example/2.png']
  });
  h.sendPage('OPEN_PANEL');
  const firstCheckbox = () => h.root.querySelector('.ml-panel-list').querySelector('input');
  const runButton = () => h.root.querySelector('.ml-panel-actions').querySelector('button');

  assert.equal(firstCheckbox().checked, true);
  assert.equal(runButton().textContent, 'Dịch 2 ảnh đã chọn');

  // Uncheck the first image.
  firstCheckbox().checked = false;
  firstCheckbox().dispatchEvent({ type: 'change' });
  assert.equal(firstCheckbox().checked, false);
  assert.equal(runButton().textContent, 'Dịch 1 ảnh đã chọn');

  // Language change calls reset(): must keep selected=false.
  await h.fireSettingsChange({ targetLanguage: 'en' });
  await h.flush();
  assert.equal(firstCheckbox().checked, false);
  assert.equal(runButton().textContent, 'Dịch 1 ảnh đã chọn');

  // Disabling calls reset(): re-enabling must still keep selected=false.
  await h.fireSettingsChange({ enabled: false });
  await h.fireSettingsChange({ enabled: true });
  await h.flush();
  h.sendPage('OPEN_PANEL');
  assert.equal(firstCheckbox().checked, false);
  assert.equal(runButton().textContent, 'Dịch 1 ảnh đã chọn');

  // Source change in layout() resets the image as a new picture: selected becomes true.
  h.imgs[0].src = 'https://comic.example/1-replaced.png';
  h.imgs[0].currentSrc = h.imgs[0].src;
  h.runLayout();
  assert.equal(firstCheckbox().checked, true);
  assert.equal(runButton().textContent, 'Dịch 2 ảnh đã chọn');
});

// ---- Invisible, masked, filtered, clipped or reparented host cannot be clicked ----

// The shadow root capture gate usable() blocks events when the host is hidden, masked, clipped, filtered, or reparented.
test('trusted clicks and overlay events are blocked when host is obscured, masked, filtered, clipped or moved', async () => {
  const attacks = [
    ['host opacity 0', h => h.setComputed(h.host, { opacity: '0' })],
    ['host opacity 0.49', h => h.setComputed(h.host, { opacity: '0.49' })],
    ['html opacity 0.1', h => h.setComputed(h.docEl, { opacity: '0.1' })],
    ['html filter opacity(20%)', h => h.setComputed(h.docEl, { filter: 'opacity(20%)' })],
    ['host filter opacity(0.2)', h => h.setComputed(h.host, { filter: 'opacity(0.2)' })],
    ['combined host+html opacity 0.49', h => { h.setComputed(h.host, { opacity: '0.7' }); h.setComputed(h.docEl, { opacity: '0.7' }); }],
    ['host visibility hidden', h => h.setComputed(h.host, { visibility: 'hidden' })],
    ['host display none', h => h.setComputed(h.host, { display: 'none' })],
    ['host mask-image', h => h.setComputed(h.host, { maskImage: 'linear-gradient(transparent, transparent)' })],
    ['host -webkit-mask-image', h => h.setComputed(h.host, { webkitMaskImage: 'url(#hide)' })],
    ['host filter url(#x)', h => h.setComputed(h.host, { filter: 'url(#x)' })],
    ['host clip-path', h => h.setComputed(h.host, { clipPath: 'inset(100%)' })],
    ['html mask-image', h => h.setComputed(h.docEl, { maskImage: 'linear-gradient(transparent, transparent)' })],
    ['html -webkit-mask-image', h => h.setComputed(h.docEl, { webkitMaskImage: 'url(#hide)' })],
    ['html clip-path', h => h.setComputed(h.docEl, { clipPath: 'inset(100%)' })],
    ['host filter blur', h => h.setComputed(h.host, { filter: 'blur(40px)' })],
    ['host transform scale', h => h.setComputed(h.host, { transform: 'matrix(0.01, 0, 0, 0.01, 0, 0)' })],
    ['host scale', h => { h.host.style.setProperty('scale', '0.01', 'important'); h.setComputed(h.host, { scale: '0.01' }); }],
    ['host translate', h => { h.host.style.setProperty('translate', '2000px 0px', 'important'); h.setComputed(h.host, { translate: '2000px 0px' }); }],
    ['host rotate', h => { h.host.style.setProperty('rotate', '90deg', 'important'); h.setComputed(h.host, { rotate: '90deg' }); }],
    ['host offset-path', h => { h.host.style.setProperty('offset-path', 'path("M 0 0 L 100 100")', 'important'); h.setComputed(h.host, { offsetPath: 'path("M 0 0 L 100 100")' }); }],
    ['host zoom', h => h.setComputed(h.host, { zoom: '0.01' })],
    ['host reparented into a div', h => { const wrap = h.makeNode('div'); h.body.append(wrap); wrap.append(h.host); }],
    ['host detached from DOM', h => h.host.remove()]
  ];

  for (const [label, attack] of attacks) {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    h.sentMessages.length = 0;
    attack(h);
    const translateBtn = h.items()[0].querySelector('.ml-toolbar').querySelector('button');
    const allowed = translateBtn.click();
    await h.flush();
    assert.equal(allowed, false, `${label}: click must be defaultPrevented`);
    assert.deepEqual(
      h.sentMessages.filter(m => ['STATUS', 'FETCH_IMAGE', 'CREATE_JOB'].includes(m.type)),
      [],
      `${label}: must not start translation`
    );
    assert.equal(h.summary().busy, 0, `${label}: must stay idle`);
  }

  // Also verify change, pointerdown, keydown and input are stopped at the shadow capture gate.
  const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
  h.items()[0].querySelector('.ml-toolbar').querySelector('button').click();
  await h.flush();
  assert.equal(h.summary().done, 1);

  h.sendPage('OPEN_PANEL');
  h.items()[0].querySelector('.ml-toolbar').querySelector('.ml-icon-button').click();
  assert.ok(h.root.querySelector('.ml-menu'), 'menu opens while host is usable');

  h.setComputed(h.host, { opacity: '0' });
  const cb = h.root.querySelector('.ml-panel-list').querySelector('input');
  cb.checked = false;
  assert.equal(cb.dispatchEvent({ type: 'change' }), false, 'change is blocked');
  // overlay.js registers shadow capture pointerdown after attachShadow; the usable() gate must stop it first.
  assert.equal(h.root.dispatchEvent({ type: 'pointerdown' }), false, 'pointerdown is blocked');
  assert.ok(h.root.querySelector('.ml-menu'), 'inOverlay capture listener did not run');
  assert.equal(h.root.querySelector('.ml-menu').dispatchEvent({ type: 'keydown', key: 'Escape' }), false, 'keydown is blocked');
  assert.ok(h.root.querySelector('.ml-menu'), 'Escape did not close menu while host hidden');

  // Reopen editor while usable, then hide host and verify input on editor textarea is blocked.
  h.clearComputed(h.host);
  h.sendPage('CLOSE_PANEL');
  h.sendPage('OPEN_PANEL');
  assert.equal(h.root.querySelector('.ml-panel-list').querySelector('input').checked, true, 'blocked change did not flip selected');
  h.root.querySelector('.ml-menu').querySelectorAll('button').find(b => b.textContent.includes('Sửa vùng chữ')).click();
  await h.flush();
  const editor = h.root.querySelector('.ml-editor');
  assert.ok(editor);
  const rendersBefore = h.renderCalls.length;
  h.setComputed(h.host, { opacity: '0' });
  const translatedBox = editor.querySelectorAll('textarea')[1];
  translatedBox.value = 'Should not apply';
  assert.equal(translatedBox.dispatchEvent({ type: 'input' }), false, 'input is blocked');
  assert.equal(h.renderCalls.length, rendersBefore, 'blocked input did not update editor preview');
});

// Mask or clip-path on <html> and opacity: 0 on the host block overlay clicks.
test('normal host, faded .ml-toolbar CSS, and <html> dark-mode filter url() allow clicks, while <html> mask/clip and obscuring host block them', async () => {
  const h = await setupPageHarness({
    initialImages: ['https://comic.example/1.png', 'https://comic.example/2.png']
  });
  // Overlay's own non-hovered toolbar opacity:0 and dark-mode filter url() on <html> (Dark Reader Filter+) must not block.
  h.setComputed(h.items()[0].querySelector('.ml-toolbar'), { opacity: '0' });
  h.setComputed(h.docEl, { filter: 'url(#dark-mode) invert(1)' });

  h.items()[0].querySelector('.ml-toolbar').querySelector('button').click();
  await h.flush();
  assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1);
  assert.equal(h.summary().done, 1);

  // Mask or clip-path on <html> must block clicking the second image.
  for (const patch of [
    { filter: 'url(#dark-mode) invert(1)', maskImage: 'url(#root-mask)' },
    { filter: 'url(#dark-mode) invert(1)', webkitMaskImage: 'url(#root-mask)' },
    { filter: 'url(#dark-mode) invert(1)', clipPath: 'inset(0)' }
  ]) {
    h.setComputed(h.docEl, patch);
    assert.equal(h.items()[1].querySelector('.ml-toolbar').querySelector('button').click(), false);
    await h.flush();
    assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1);
    assert.equal(h.summary().done, 1);
  }

  // Restore <html> to dark-mode filter only, then obscure the host itself.
  h.clearComputed(h.docEl);
  h.setComputed(h.docEl, { filter: 'url(#dark-mode) invert(1)' });
  h.setComputed(h.host, { opacity: '0' });
  assert.equal(h.items()[1].querySelector('.ml-toolbar').querySelector('button').click(), false);
  await h.flush();
  assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1);
  assert.equal(h.summary().done, 1);

  // Restoring host allows clicking the second image normally (including when individual
  // transform/motion properties are empty or absent, as on older engines).
  h.clearComputed(h.host);
  h.setComputed(h.host, { scale: '', translate: undefined, rotate: '', offsetPath: undefined });
  h.items()[1].querySelector('.ml-toolbar').querySelector('button').click();
  await h.flush();
  assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 2);
  assert.equal(h.summary().done, 2);
});

// host.style applies properties with !important and layout() restores tampered inline styles.
test('host inline style uses important setProperty with all:initial first, restores drift on layout, and skips clean layouts', async () => {
  const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });

  const expectedOrder = [
    { name: 'all', value: 'initial', priority: 'important' },
    { name: 'position', value: 'fixed', priority: 'important' },
    { name: 'inset', value: '0', priority: 'important' },
    { name: 'z-index', value: '2147483647', priority: 'important' },
    { name: 'pointer-events', value: 'none', priority: 'important' },
    { name: 'opacity', value: '1', priority: 'important' },
    { name: 'visibility', value: 'visible', priority: 'important' },
    { name: 'display', value: 'block', priority: 'important' }
  ];
  assert.deepEqual(structuredClone(h.host.style.setCalls), expectedOrder);

  // Clean layouts must not rewrite host.style unconditionally (even with browser-like inset:'0px' and cleared 'all').
  h.runLayout();
  h.runLayout();
  assert.equal(h.host.style.setCalls.length, expectedOrder.length);

  // Page tampers with opacity value and priority -> next layout restores all:initial + all properties.
  h.host.style.setProperty('opacity', '0', '');
  const beforeRestore = h.host.style.setCalls.length;
  h.runLayout();
  assert.equal(h.host.style.getPropertyValue('opacity'), '1');
  assert.equal(h.host.style.getPropertyPriority('opacity'), 'important');
  assert.deepEqual(structuredClone(h.host.style.setCalls.slice(beforeRestore)), expectedOrder);

  // Subsequent clean layout writes nothing.
  const afterRestore = h.host.style.setCalls.length;
  h.runLayout();
  assert.equal(h.host.style.setCalls.length, afterRestore);

  // Page drops !important while keeping value -> restored.
  h.host.style.setProperty('display', 'block', '');
  h.runLayout();
  assert.equal(h.host.style.getPropertyValue('display'), 'block');
  assert.equal(h.host.style.getPropertyPriority('display'), 'important');

  // Page injects inline filter or individual transform/motion properties -> cleared by all:initial!important on next layout.
  for (const [prop, value] of [
    ['filter', 'url(#hide)'],
    ['scale', '0.01'],
    ['translate', '2000px 0px'],
    ['rotate', '90deg'],
    ['offset-path', 'path("M 0 0 L 100 100")']
  ]) {
    h.host.style.setProperty(prop, value, 'important');
    h.runLayout();
    assert.equal(h.host.style.getPropertyValue(prop), '', `${prop} cleared on layout`);
    const afterPropRestore = h.host.style.setCalls.length;
    h.runLayout();
    assert.equal(h.host.style.setCalls.length, afterPropRestore, `clean layout after clearing ${prop} writes nothing`);
  }
});

test('OPEN_PANEL reports opened true only while host is attached and usable', async () => {
  const normal = await setupPageHarness();
  assert.equal(normal.sendPage('OPEN_PANEL').opened, true);
  assert.equal(normal.root.querySelector('.ml-panel').hidden, false);

  const detached = await setupPageHarness();
  detached.host.remove();
  assert.equal(detached.sendPage('OPEN_PANEL').opened, false);
  assert.equal(detached.root.querySelector('.ml-panel').hidden, true);

  const faded = await setupPageHarness();
  faded.host.style.setProperty('opacity', '0', 'important');
  faded.setComputed(faded.host, { opacity: '0' });
  assert.equal(faded.sendPage('OPEN_PANEL').opened, false);
  assert.equal(faded.root.querySelector('.ml-panel').hidden, true);

  // When host becomes usable again, the panel must stay closed (not self-open).
  faded.clearComputed(faded.host);
  faded.runLayout();
  assert.equal(faded.root.querySelector('.ml-panel').hidden, true);
});

test('untrusted visibilitychange does not send STATUS, while trusted visibilitychange does', async () => {
  const h = await setupPageHarness();
  h.sentMessages.length = 0;

  h.dispatchDocument('visibilitychange', { isTrusted: false });
  await h.flush();
  assert.deepEqual(h.sentMessages.filter(m => m.type === 'STATUS'), []);

  h.dispatchDocument('visibilitychange', { isTrusted: true });
  await h.flush();
  assert.equal(h.sentMessages.filter(m => m.type === 'STATUS').length, 1);
});

// usable() also checks transform, scale, translate, rotate, offsetPath, and zoom on <html>.
test('transform, scale, translate, rotate, offset-path and zoom on <html> block overlay actions and OPEN_PANEL, while filter url() and default zoom on <html> remain allowed', async () => {
  const htmlAttacks = [
    ['html transform', { transform: 'matrix(1, 0, 0, 1, 120, 0)' }],
    ['html scale', { scale: '0.5' }],
    ['html translate', { translate: '80px 0px' }],
    ['html rotate', { rotate: '10deg' }],
    ['html offset-path', { offsetPath: 'path("M 0 0 L 100 100")' }],
    ['html zoom 0.5', { zoom: '0.5' }],
    ['html zoom 1.5', { zoom: '1.5' }]
  ];

  for (const [label, patch] of htmlAttacks) {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    h.sentMessages.length = 0;
    h.setComputed(h.docEl, patch);

    const translateBtn = h.items()[0].querySelector('.ml-toolbar').querySelector('button');
    assert.equal(translateBtn.click(), false, `${label}: click must be blocked`);
    await h.flush();
    assert.deepEqual(
      h.sentMessages.filter(m => ['STATUS', 'FETCH_IMAGE', 'CREATE_JOB'].includes(m.type)),
      [],
      `${label}: must not start translation`
    );
    assert.equal(h.summary().busy, 0, `${label}: must stay idle`);
    assert.equal(h.sendPage('OPEN_PANEL').opened, false, `${label}: OPEN_PANEL must decline`);
    assert.equal(h.root.querySelector('.ml-panel').hidden, true, `${label}: panel must stay closed`);
  }

  // Dark Reader Filter+ mode (filter: url(...) on <html>) and default zoom: 1 must remain allowed.
  const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
  h.setComputed(h.docEl, { filter: 'url(#dark-reader) invert(1)', zoom: '1' });
  assert.equal(h.sendPage('OPEN_PANEL').opened, true, 'filter url() + zoom 1 on <html> allows OPEN_PANEL');
  assert.equal(h.root.querySelector('.ml-panel').hidden, false);

  const translateBtn = h.items()[0].querySelector('.ml-toolbar').querySelector('button');
  translateBtn.click();
  await h.flush();
  assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1);
  assert.equal(h.summary().done, 1);
});

test('panel refresh() restores checkbox focus with preventScroll true', async () => {
  const h = await setupPageHarness({
    initialImages: ['https://comic.example/1.png', 'https://comic.example/2.png']
  });
  h.sendPage('OPEN_PANEL');

  const firstCheckbox = h.root.querySelector('.ml-panel-list').querySelector('input');
  firstCheckbox.focus();
  assert.equal(h.shadow.activeElement, firstCheckbox);

  // Trigger refresh() via checkbox state change.
  const beforeChange = h.focusCalls.length;
  firstCheckbox.checked = false;
  firstCheckbox.dispatchEvent({ type: 'change' });
  const restoredAfterChange = h.root.querySelector('.ml-panel-list').querySelector('input');
  assert.notEqual(restoredAfterChange, firstCheckbox);
  assert.equal(h.shadow.activeElement, restoredAfterChange);
  const changeFocusCalls = h.focusCalls.slice(beforeChange);
  assert.equal(changeFocusCalls.length, 1);
  assert.equal(changeFocusCalls[0].node, restoredAfterChange);
  assert.deepEqual(structuredClone(changeFocusCalls[0].options), { preventScroll: true });

  // Trigger refresh() via OPEN_PANEL while checkbox has focus.
  const beforeReopen = h.focusCalls.length;
  assert.equal(h.sendPage('OPEN_PANEL').opened, true);
  const restoredAfterReopen = h.root.querySelector('.ml-panel-list').querySelector('input');
  const reopenFocusCalls = h.focusCalls.slice(beforeReopen);
  const restoredCall = reopenFocusCalls.find(call => call.node === restoredAfterReopen);
  assert.ok(restoredCall, 'refresh() during OPEN_PANEL restores focus to the rebuilt checkbox');
  assert.deepEqual(structuredClone(restoredCall.options), { preventScroll: true });
  assert.ok(reopenFocusCalls.every(call => call.options?.preventScroll === true), 'all focus calls during reopen use preventScroll: true');
});

// styleHost() removes foreign inline declarations after all:initial, and the host attribute observer triggers layout().
test('styleHost() removes foreign inline filter/scale after all, restores usable() true, and host attribute MutationObserver triggers layout on a still page', async () => {
  const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
  // Drain the initial startup layout so rafCallbacks is empty and the page is completely still.
  h.drainRaf();
  assert.equal(h.rafCount(), 0, 'no layout pending on still page');

  // Page appends inline filter: blur(9px) !important and scale: 0.01 !important on host after `all`.
  h.host.style.setProperty('filter', 'blur(9px)', 'important');
  h.host.style.setProperty('scale', '0.01', 'important');
  assert.equal(h.host.style.getPropertyValue('filter'), 'blur(9px)');
  assert.equal(h.host.style.getPropertyValue('scale'), '0.01');

  // Before the scheduled layout runs, host is unusable: click is blocked and OPEN_PANEL declines.
  const translateBtn = () => h.items()[0].querySelector('.ml-toolbar').querySelector('button');
  assert.equal(translateBtn().click(), false, 'click blocked while host has inline filter/scale');
  assert.equal(h.sendPage('OPEN_PANEL').opened, false, 'OPEN_PANEL declines while host has inline filter/scale');
  assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 0);

  // Flush microtasks WITHOUT triggering resize/scroll/transitionend: MutationObserver on host schedules layout.
  await h.flush();
  assert.ok(h.rafCount() >= 1, 'host style mutation alone schedules layout on a still page');

  // Run only the scheduled rAF callback(s): styleHost() removes filter & scale and rewrites extension styles.
  const ran = h.drainRaf();
  assert.ok(ran >= 1);
  assert.equal(h.host.style.getPropertyValue('filter'), '', 'inline filter removed');
  assert.equal(h.host.style.getPropertyValue('scale'), '', 'inline scale removed');
  assert.equal(h.host.style.getPropertyValue('opacity'), '1');
  assert.equal(h.host.style.getPropertyPriority('opacity'), 'important');

  // styleHost()'s own restore must drain its mutation records and not loop into another layout frame.
  await h.flush();
  assert.equal(h.rafCount(), 0, 'host restore does not schedule a redundant layout');

  // usable() is true again: OPEN_PANEL opens and clicking Dịch translates normally.
  assert.equal(h.sendPage('OPEN_PANEL').opened, true, 'OPEN_PANEL succeeds once host style is restored');
  h.sendPage('CLOSE_PANEL');
  translateBtn().click();
  await h.flush();
  assert.equal(h.sentMessages.filter(m => m.type === 'CREATE_JOB').length, 1);
  assert.equal(h.summary().done, 1);

  // Mutating host class attribute alone on a still page also schedules layout.
  h.drainRaf();
  assert.equal(h.rafCount(), 0);
  h.host.className = 'page-injected-hide';
  await h.flush();
  assert.ok(h.rafCount() >= 1, 'host class mutation alone schedules layout on a still page');
  h.drainRaf();
});

// ---- Which ancestors clip a picture, and covered pictures ----

test('Clip: non-clipping ancestors: display values that cannot clip leave image unclipped and queued', async () => {
  const nonClippingDisplays = [
    'inline',
    'contents',
    'none',
    'table',
    'inline-table',
    'table-row',
    'table-row-group',
    'table-header-group',
    'table-footer-group',
    'table-column',
    'table-column-group',
    'ruby',
    'ruby-text',
    'math',
    'inline list-item'
  ];

  for (const display of nonClippingDisplays) {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const ancestor = h.makeNode('div');
    ancestor.getBoundingClientRect = () => (
      display === 'contents' || display === 'none'
        ? { left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0 }
        : { left: 0, top: 280, right: 400, bottom: 298, width: 400, height: 18 }
    );
    h.setComputed(ancestor, { display, overflowX: 'hidden', overflowY: 'hidden' });
    ancestor.append(h.imgs[0]);
    h.body.append(ancestor);

    h.runLayout();
    const item = h.items()[0];
    assert.equal(item.style.clipPath, 'inset(0px 0px 0px 0px)', `display "${display}" must not clip`);
    assert.equal(item.querySelector('.ml-toolbar').style.top, '8px', `display "${display}" toolbar top`);

    const reply = h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } });
    assert.equal(reply.queued, 1, `display "${display}" must still queue the image`);
  }
});

test('Clip: clipping ancestors: display values that can clip clip to ancestor rect and skip when fully outside', async () => {
  const clippingDisplays = [
    'block',
    'inline-block',
    'flex',
    'inline-flex',
    'grid',
    'inline-grid',
    'flow-root',
    'list-item',
    'table-cell',
    'table-caption',
    '-webkit-box',
    '-webkit-inline-box',
    'flow-root list-item',
    'block ruby',
    'block math'
  ];

  for (const display of clippingDisplays) {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const ancestor = h.makeNode('div');
    ancestor.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 150, width: 400, height: 150 });
    h.setComputed(ancestor, { display, overflowX: 'hidden', overflowY: 'hidden' });
    ancestor.append(h.imgs[0]);
    h.body.append(ancestor);

    h.runLayout();
    const item = h.items()[0];
    assert.equal(item.style.clipPath, 'inset(0px 0px 150px 0px)', `display "${display}" must clip bottom 150px`);

    const reply = h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } });
    assert.equal(reply.queued, 1, `display "${display}" with visible area > 0 must queue`);
  }

  // Ancestor rect fully outside the image queues nothing.
  const outside = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
  const outer = outside.makeNode('div');
  outer.getBoundingClientRect = () => ({ left: 500, top: 0, right: 600, bottom: 100, width: 100, height: 100 });
  outside.setComputed(outer, { display: 'block', overflowX: 'hidden', overflowY: 'hidden' });
  outer.append(outside.imgs[0]);
  outside.body.append(outer);
  outside.runLayout();
  assert.equal(outside.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } }).queued, 0);
});

test('Clip: per axis: overflowX hidden and overflowY visible clips only left and right', async () => {
  const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
  const ancestor = h.makeNode('div');
  ancestor.getBoundingClientRect = () => ({ left: 20, top: 30, right: 350, bottom: 150, width: 330, height: 120 });
  h.setComputed(ancestor, { display: 'block', overflowX: 'hidden', overflowY: 'visible' });
  ancestor.append(h.imgs[0]);
  h.body.append(ancestor);

  h.runLayout();
  const item = h.items()[0];
  assert.equal(item.style.clipPath, 'inset(0px 50px 0px 20px)');
  assert.equal(item.querySelector('.ml-toolbar').style.top, '8px');
  assert.equal(item.querySelector('.ml-toolbar').style.right, '58px');
});

test('Clip: the cut is at the inside of the border', async () => {
  const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
  const ancestor = h.makeNode('div');
  ancestor.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 200, width: 400, height: 200 });
  h.setComputed(ancestor, {
    display: 'block',
    overflowX: 'hidden',
    overflowY: 'hidden',
    borderLeftWidth: '10px',
    borderTopWidth: '20px',
    borderRightWidth: '30px',
    borderBottomWidth: '40px'
  });
  ancestor.append(h.imgs[0]);
  h.body.append(ancestor);

  h.runLayout();
  assert.equal(h.items()[0].style.clipPath, 'inset(20px 30px 140px 10px)');
  assert.equal(h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } }).queued, 1);
});

test('Containing block, absolute: skips non-containing ancestors until containing block, then clips above it', async () => {
  const setupAbs = async () => {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    h.setComputed(h.imgs[0], { position: 'absolute' });
    return h;
  };

  // Static block ancestor with overflow hidden and tiny rect -> not clipped.
  {
    const h = await setupAbs();
    const anc = h.makeNode('div');
    anc.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 150, width: 400, height: 150 });
    h.setComputed(anc, { display: 'block', position: 'static', overflowX: 'hidden', overflowY: 'hidden' });
    anc.append(h.imgs[0]);
    h.body.append(anc);
    h.runLayout();
    assert.equal(h.items()[0].style.clipPath, 'inset(0px 0px 0px 0px)');
  }

  // Same ancestor with position relative -> clipped.
  {
    const h = await setupAbs();
    const anc = h.makeNode('div');
    anc.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 150, width: 400, height: 150 });
    h.setComputed(anc, { display: 'block', position: 'relative', overflowX: 'hidden', overflowY: 'hidden' });
    anc.append(h.imgs[0]);
    h.body.append(anc);
    h.runLayout();
    assert.equal(h.items()[0].style.clipPath, 'inset(0px 0px 150px 0px)');
  }

  // Same ancestor with transform -> clipped.
  {
    const h = await setupAbs();
    const anc = h.makeNode('div');
    anc.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 150, width: 400, height: 150 });
    h.setComputed(anc, {
      display: 'block',
      position: 'static',
      transform: 'matrix(1, 0, 0, 1, 0, 0)',
      overflowX: 'hidden',
      overflowY: 'hidden'
    });
    anc.append(h.imgs[0]);
    h.body.append(anc);
    h.runLayout();
    assert.equal(h.items()[0].style.clipPath, 'inset(0px 0px 150px 0px)');
  }

  // Relative block between image and static overflow ancestor -> clipped by overflow ancestor.
  {
    const h = await setupAbs();
    const overflowAnc = h.makeNode('div');
    overflowAnc.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 150, width: 400, height: 150 });
    h.setComputed(overflowAnc, { display: 'block', position: 'static', overflowX: 'hidden', overflowY: 'hidden' });
    const relBlock = h.makeNode('div');
    relBlock.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 300, width: 400, height: 300 });
    h.setComputed(relBlock, { display: 'block', position: 'relative' });
    relBlock.append(h.imgs[0]);
    overflowAnc.append(relBlock);
    h.body.append(overflowAnc);
    h.runLayout();
    assert.equal(h.items()[0].style.clipPath, 'inset(0px 0px 150px 0px)');
  }

  // display: contents; position: relative between image and static overflow ancestor -> does not count, not clipped.
  {
    const h = await setupAbs();
    const overflowAnc = h.makeNode('div');
    overflowAnc.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 150, width: 400, height: 150 });
    h.setComputed(overflowAnc, { display: 'block', position: 'static', overflowX: 'hidden', overflowY: 'hidden' });
    const contentsRel = h.makeNode('div');
    contentsRel.getBoundingClientRect = () => ({ left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0 });
    h.setComputed(contentsRel, { display: 'contents', position: 'relative' });
    contentsRel.append(h.imgs[0]);
    overflowAnc.append(contentsRel);
    h.body.append(overflowAnc);
    h.runLayout();
    assert.equal(h.items()[0].style.clipPath, 'inset(0px 0px 0px 0px)');
  }

  // After reaching the containing block, ancestors above it clip again while static ones below it are skipped.
  {
    const h = await setupAbs();
    const outerOverflow = h.makeNode('div');
    outerOverflow.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 200, width: 400, height: 200 });
    h.setComputed(outerOverflow, { display: 'block', position: 'static', overflowX: 'hidden', overflowY: 'hidden' });
    const cb = h.makeNode('div');
    cb.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 300, width: 400, height: 300 });
    h.setComputed(cb, { display: 'block', position: 'relative' });
    const innerOverflow = h.makeNode('div');
    innerOverflow.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 50, width: 400, height: 50 });
    h.setComputed(innerOverflow, { display: 'block', position: 'static', overflowX: 'hidden', overflowY: 'hidden' });
    innerOverflow.append(h.imgs[0]);
    cb.append(innerOverflow);
    outerOverflow.append(cb);
    h.body.append(outerOverflow);
    h.runLayout();
    assert.equal(h.items()[0].style.clipPath, 'inset(0px 0px 100px 0px)');
  }
});

test('Containing block, fixed: skips ancestors unless one holds fixed descendants', async () => {
  const setupFixed = async (ancPatch) => {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    h.setComputed(h.imgs[0], { position: 'fixed' });
    const anc = h.makeNode('div');
    anc.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 150, width: 400, height: 150 });
    h.setComputed(anc, { display: 'block', overflowX: 'hidden', overflowY: 'hidden', ...ancPatch });
    anc.append(h.imgs[0]);
    h.body.append(anc);
    h.runLayout();
    return h.items()[0].style.clipPath;
  };

  assert.equal(await setupFixed({ position: 'static' }), 'inset(0px 0px 0px 0px)', 'static ancestor');
  assert.equal(await setupFixed({ position: 'relative' }), 'inset(0px 0px 0px 0px)', 'relative ancestor');

  const holders = [
    ['transform', { transform: 'matrix(1, 0, 0, 1, 0, 0)' }],
    ['translate', { translate: '10px 0px' }],
    ['rotate', { rotate: '5deg' }],
    ['scale', { scale: '1.1' }],
    ['perspective', { perspective: '500px' }],
    ['filter', { filter: 'blur(1px)' }],
    ['backdropFilter', { backdropFilter: 'blur(2px)' }],
    ['contain paint', { contain: 'paint' }],
    ['contain layout', { contain: 'layout' }],
    ['contain strict', { contain: 'strict' }],
    ['contain content', { contain: 'content' }],
    ['willChange transform', { willChange: 'transform' }],
    ['willChange perspective', { willChange: 'perspective' }],
    ['willChange filter', { willChange: 'filter' }],
    ['contentVisibility auto', { contentVisibility: 'auto' }]
  ];

  for (const [label, patch] of holders) {
    assert.equal(await setupFixed(patch), 'inset(0px 0px 150px 0px)', `${label} must hold fixed and clip`);
  }
});

test('Top layer: a modal, open popover or fullscreen box is clipped by itself only', async () => {
  const setupDialog = async (matchesFn) => {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const anc = h.makeNode('div');
    anc.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 100, width: 400, height: 100 });
    h.setComputed(anc, {
      display: 'block',
      transform: 'matrix(1, 0, 0, 1, 0, 0)',
      overflowX: 'hidden',
      overflowY: 'hidden'
    });
    const dialog = h.makeNode('dialog');
    dialog.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 200, width: 400, height: 200 });
    h.setComputed(dialog, { display: 'block', position: 'fixed', overflowX: 'hidden', overflowY: 'hidden' });
    dialog.matches = matchesFn;
    dialog.append(h.imgs[0]);
    anc.append(dialog);
    h.body.append(anc);
    h.runLayout();
    return h.items()[0].style.clipPath;
  };

  assert.equal(await setupDialog(selector => selector === ':modal'), 'inset(0px 0px 100px 0px)', ':modal');
  assert.equal(await setupDialog(selector => selector === ':popover-open'), 'inset(0px 0px 100px 0px)', ':popover-open');
  assert.equal(
    await setupDialog(selector => {
      if (selector === ':fullscreen') return true;
      throw new Error(`unsupported selector: ${selector}`);
    }),
    'inset(0px 0px 100px 0px)',
    ':fullscreen with throwing other selectors'
  );
  assert.equal(await setupDialog(() => false), 'inset(0px 0px 200px 0px)', 'control: matches false');

  {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    h.imgs[0].matches = selector => selector === ':fullscreen';
    const anc = h.makeNode('div');
    anc.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 100, width: 400, height: 100 });
    h.setComputed(anc, { display: 'block', overflowX: 'hidden', overflowY: 'hidden' });
    anc.append(h.imgs[0]);
    h.body.append(anc);
    h.runLayout();
    assert.equal(h.items()[0].style.clipPath, 'inset(0px 0px 0px 0px)', 'image itself :fullscreen');
  }

  {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    h.setComputed(h.imgs[0], { position: 'fixed' });
    const anc = h.makeNode('div');
    anc.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 100, width: 400, height: 100 });
    h.setComputed(anc, {
      display: 'block',
      transform: 'matrix(1, 0, 0, 1, 0, 0)',
      overflowX: 'hidden',
      overflowY: 'hidden'
    });
    const dialog = h.makeNode('dialog');
    dialog.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 200, width: 400, height: 200 });
    h.setComputed(dialog, { display: 'block', position: 'fixed', overflowX: 'hidden', overflowY: 'hidden' });
    dialog.matches = selector => selector === ':modal';
    dialog.append(h.imgs[0]);
    anc.append(dialog);
    h.body.append(anc);
    h.runLayout();
    assert.equal(
      h.items()[0].style.clipPath,
      'inset(0px 0px 0px 0px)',
      'fixed image in non-holding :modal dialog is not clipped by dialog or transformed ancestor'
    );
  }
});

test('Shadow root: shadow-root image in a clipping ancestor agrees between layout and TRANSLATE_VISIBLE', async () => {
  const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
  const ancestor = h.makeNode('div');
  ancestor.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 150, width: 400, height: 150 });
  h.setComputed(ancestor, { display: 'block', overflowX: 'hidden', overflowY: 'hidden' });
  const shadowHost = h.makeNode('div');
  shadowHost.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 300, width: 400, height: 300 });
  const sr = shadowHost.attachShadow();
  sr.append(h.imgs[0]);
  ancestor.append(shadowHost);
  h.body.append(ancestor);

  h.runLayout();
  assert.equal(h.items()[0].style.clipPath, 'inset(0px 0px 150px 0px)');
  assert.equal(h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } }).queued, 1);
});

test('Covered: covered image skips TRANSLATE_VISIBLE while uncovered queues and layout keeps item shown', async () => {
  const h = await setupPageHarness({
    initialImages: ['https://comic.example/1.png', 'https://comic.example/2.png']
  });
  const backdrop = h.makeNode('div');
  h.body.append(backdrop);
  h.setComputed(backdrop, { backgroundColor: 'rgba(0, 0, 0, 0.8)' });
  h.setElementsFromPoint((_x, y) => (y < 300 ? [backdrop, h.imgs[0]] : [h.imgs[1]]));

  h.runLayout();
  assert.equal(h.items()[0].hidden, false);
  assert.equal(h.items()[1].hidden, false);

  const reply = h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } });
  assert.equal(reply.queued, 1);
  await h.flush();

  const fetched = h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').map(m => m.url);
  assert.deepEqual(fetched, ['https://comic.example/2.png']);
  h.runLayout();
  assert.equal(h.items()[0].hidden, false);
});

test('Covered: alpha table: backgroundColor parsing determines whether an element covers', async () => {
  const cases = [
    ['rgb(0, 0, 0)', true],
    ['rgba(0, 0, 0, 0.6)', true],
    ['rgb(0 0 0 / 70%)', true],
    ['color(srgb 0 0 0 / 0.9)', true],
    ['oklch(0.2 0 0)', true],
    ['hsl(0, 0%, 0%)', true],
    ['transparent', false],
    ['rgba(0, 0, 0, 0)', false],
    ['rgba(0, 0, 0, 0.4)', false],
    ['rgb(0 0 0 / 40%)', false],
    ['garbage', false]
  ];

  for (const [color, shouldCover] of cases) {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const backdrop = h.makeNode('div');
    h.body.append(backdrop);
    h.setComputed(backdrop, { backgroundColor: color });
    h.setElementsFromPoint(() => [backdrop, h.imgs[0]]);
    const expected = shouldCover ? 0 : 1;
    assert.equal(
      h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } }).queued,
      expected,
      `backgroundColor "${color}" expected queued=${expected}`
    );
  }
});

test('Covered: effective opacity: opaque backdrop with opacity 0.3 on itself or its parent is not a cover', async () => {
  // Opacity 0.3 on backdrop itself.
  {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const backdrop = h.makeNode('div');
    h.body.append(backdrop);
    h.setComputed(backdrop, { backgroundColor: 'rgb(0, 0, 0)', opacity: '0.3' });
    h.setElementsFromPoint(() => [backdrop, h.imgs[0]]);
    assert.equal(h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } }).queued, 1);
  }

  // Opacity 0.3 on backdrop's parent.
  {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const parent = h.makeNode('div');
    const backdrop = h.makeNode('div');
    parent.append(backdrop);
    h.body.append(parent);
    h.setComputed(parent, { opacity: '0.3' });
    h.setComputed(backdrop, { backgroundColor: 'rgb(0, 0, 0)', opacity: '1' });
    h.setElementsFromPoint(() => [backdrop, h.imgs[0]]);
    assert.equal(h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } }).queued, 1);
  }
});

test('Covered: element types: img, canvas, video and picture with opaque background never count as covers', async () => {
  for (const tag of ['img', 'canvas', 'video', 'picture']) {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const cover = h.makeNode(tag);
    h.body.append(cover);
    h.setComputed(cover, { backgroundColor: 'rgb(0, 0, 0)' });
    h.setElementsFromPoint(() => [cover, h.imgs[0]]);
    assert.equal(
      h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } }).queued,
      1,
      `<${tag}> must not count as a cover`
    );
  }
});

test('Covered: count: samples 9 points of visible box; 4 covered queues, 5 covered skips', async () => {
  const expectedPoints = [
    [200, 300], [400, 300], [600, 300],
    [200, 500], [400, 500], [600, 500],
    [200, 700], [400, 700], [600, 700]
  ];
  const pointKey = ([x, y]) => `${x},${y}`;
  const expectedSet = new Set(expectedPoints.map(pointKey));
  const fourCorners = [
    [200, 300], [600, 300],
    [200, 700], [600, 700]
  ];
  const fivePoints = [...fourCorners, [400, 500]];

  const setupBox = async (coveredPoints) => {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    h.imgs[0].getBoundingClientRect = () => (
      { left: 100, top: 200, right: 700, bottom: 1100, width: 600, height: 900 }
    );
    const clipAnc = h.makeNode('div');
    clipAnc.getBoundingClientRect = () => ({ left: 100, top: 200, right: 700, bottom: 800, width: 600, height: 600 });
    h.setComputed(clipAnc, { display: 'block', overflowX: 'hidden', overflowY: 'hidden' });
    clipAnc.append(h.imgs[0]);
    h.body.append(clipAnc);

    const backdrop = h.makeNode('div');
    h.body.append(backdrop);
    h.setComputed(backdrop, { backgroundColor: 'rgb(0, 0, 0)' });

    const coveredSet = new Set(coveredPoints.map(pointKey));
    const calls = [];
    h.setElementsFromPoint((x, y) => {
      calls.push([x, y]);
      return coveredSet.has(pointKey([x, y])) ? [backdrop, h.imgs[0]] : [h.imgs[0]];
    });

    const reply = h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } });
    return { queued: reply.queued, calls };
  };

  const assertCalls = (calls) => {
    assert.ok(calls.length > 0 && calls.length % 9 === 0, `expected positive multiple of 9 calls, got ${calls.length}`);
    for (const pt of calls) {
      assert.ok(expectedSet.has(pointKey(pt)), `unexpected sample point ${pt}`);
    }
    assert.deepEqual(new Set(calls.map(pointKey)), expectedSet);
  };

  const four = await setupBox(fourCorners);
  assert.equal(four.queued, 1, '4 covered points -> still queued');
  assertCalls(four.calls);

  const five = await setupBox(fivePoints);
  assert.equal(five.queued, 0, '5 covered points -> not queued');
  assertCalls(five.calls);
});

test('Covered: fail-open: missing API, missing target and host do not cover; opaque ancestor does', async () => {
  // 1. elementsFromPoint absent -> queued.
  {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    assert.equal(h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } }).queued, 1);
  }

  // 2. elementsFromPoint returns a list without the image -> queued.
  {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const backdrop = h.makeNode('div');
    h.body.append(backdrop);
    h.setComputed(backdrop, { backgroundColor: 'rgb(0, 0, 0)' });
    h.setElementsFromPoint(() => [backdrop]);
    assert.equal(h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } }).queued, 1);
  }

  // 3. Overlay host before the image -> ignored.
  {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    h.setComputed(h.host, { backgroundColor: 'rgb(0, 0, 0)' });
    h.setElementsFromPoint(() => [h.host, h.imgs[0]]);
    assert.equal(h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } }).queued, 1);
  }

  // 4. Opaque ancestor of the image before it in the list -> covers.
  {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const anc = h.makeNode('div');
    anc.append(h.imgs[0]);
    h.body.append(anc);
    h.setComputed(anc, { backgroundColor: 'rgb(0, 0, 0)' });
    h.setElementsFromPoint(() => [anc, h.imgs[0]]);
    assert.equal(h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } }).queued, 0);
  }
});

test('Covered: shadow target: outermost shadow host acts as target in elementsFromPoint', async () => {
  const setupShadow = async (listFn) => {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const shadowHost = h.makeNode('div');
    h.body.append(shadowHost);
    const sr = shadowHost.attachShadow();
    sr.append(h.imgs[0]);
    const backdrop = h.makeNode('div');
    h.body.append(backdrop);
    h.setComputed(backdrop, { backgroundColor: 'rgb(0, 0, 0)' });
    h.setElementsFromPoint(() => listFn(backdrop, shadowHost));
    return h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } }).queued;
  };

  assert.equal(await setupShadow((backdrop, host) => [backdrop, host]), 0, '[opaque backdrop, host] -> covered');
  assert.equal(await setupShadow((backdrop, host) => [host, backdrop]), 1, '[host, opaque backdrop] -> not covered');
});

test('Clip rule structure: overflowX and overflowY each appear once in extension/content.js', async () => {
  const src = await rawSource('content.js');
  assert.equal(src.match(/\boverflowX\b/g)?.length ?? 0, 1);
  assert.equal(src.match(/\boverflowY\b/g)?.length ?? 0, 1);
});

// ---- The label of an image sent to the app comes from its bytes ----

const pngPayload = () => Buffer.concat([
  Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
  Buffer.alloc(16, 0x01)
]).toString('base64');

const jpegPayload = () => Buffer.concat([
  Buffer.from([0xff, 0xd8, 0xff, 0xe0]),
  Buffer.alloc(20, 0x02)
]).toString('base64');

const webpPayload = () => Buffer.concat([
  Buffer.from('RIFF', 'ascii'),
  Buffer.from([0x18, 0x00, 0x00, 0x00]),
  Buffer.from('WEBPVP8 ', 'ascii'),
  Buffer.alloc(8, 0x03)
]).toString('base64');

async function submitWithFetch(dataUrl) {
  const h = await setupPageHarness();
  h.setFetchHandler(async () => dataUrl);
  const reply = h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } });
  assert.equal(reply.queued, 1);
  await h.flush();
  const job = h.sentMessages.find(m => m.type === 'CREATE_JOB');
  assert.ok(job, 'expected CREATE_JOB to be sent');
  return job.image;
}

test('Image label: WebP bytes labelled image/jpeg are sent as image/webp with identical payload', async () => {
  const b64 = webpPayload();
  assert.equal(
    await submitWithFetch(`data:image/jpeg;base64,${b64}`),
    `data:image/webp;base64,${b64}`
  );
});

test('Image label: PNG bytes labelled image/webp are sent as image/png with identical payload', async () => {
  const b64 = pngPayload();
  assert.equal(
    await submitWithFetch(`data:image/webp;base64,${b64}`),
    `data:image/png;base64,${b64}`
  );
});

test('Image label: JPEG bytes labelled image/png are sent as image/jpeg with identical payload', async () => {
  const b64 = jpegPayload();
  assert.equal(
    await submitWithFetch(`data:image/png;base64,${b64}`),
    `data:image/jpeg;base64,${b64}`
  );
});

test('Image label: PNG bytes labelled image/gif are sent as image/png without re-encoding', async () => {
  const b64 = pngPayload();
  assert.equal(
    await submitWithFetch(`data:image/gif;base64,${b64}`),
    `data:image/png;base64,${b64}`
  );
});

test('Image label: correctly labelled PNG, JPEG and WebP images are sent unchanged', async () => {
  for (const [mime, b64] of [
    ['image/png', pngPayload()],
    ['image/jpeg', jpegPayload()],
    ['image/webp', webpPayload()]
  ]) {
    const url = `data:${mime};base64,${b64}`;
    assert.equal(await submitWithFetch(url), url, `expected ${mime} to stay unchanged`);
  }
});

test('Image label: unknown bytes labelled image/png are sent unchanged', async () => {
  const b64 = Buffer.from('not an image at all, just text....', 'ascii').toString('base64');
  const url = `data:image/png;base64,${b64}`;
  assert.equal(await submitWithFetch(url), url);
});

test('Image label: data: source on the page is relabelled from its bytes without FETCH_IMAGE', async () => {
  const b64 = webpPayload();
  const h = await setupPageHarness();
  h.imgs[0].src = `data:image/jpeg;base64,${b64}`;
  h.imgs[0].currentSrc = h.imgs[0].src;
  const reply = h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } });
  assert.equal(reply.queued, 1);
  await h.flush();
  assert.equal(h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').length, 0);
  const job = h.sentMessages.find(m => m.type === 'CREATE_JOB');
  assert.ok(job, 'expected CREATE_JOB to be sent');
  assert.equal(job.image, `data:image/webp;base64,${b64}`);
});

// ---- Fixed holders, paint containment, client box, base64 whitespace ----

test('Fixed holder: checks exact will-change and contain tokens', async t => {
  const cases = [
    ['willChange transform-origin (not held)', { willChange: 'transform-origin' }, 'inset(0px 0px 0px 0px)'],
    ['willChange auto (not held)', { willChange: 'auto' }, 'inset(0px 0px 0px 0px)'],
    ['willChange opacity, transform (held)', { willChange: 'opacity, transform' }, 'inset(0px 0px 150px 0px)'],
    ['willChange filter-x (not held)', { willChange: 'filter-x' }, 'inset(0px 0px 0px 0px)'],
    ['contain inline-size layout (held)', { contain: 'inline-size layout' }, 'inset(0px 0px 150px 0px)'],
    ['contain style (not held)', { contain: 'style' }, 'inset(0px 0px 0px 0px)'],
    ['contain size (not held)', { contain: 'size' }, 'inset(0px 0px 0px 0px)']
  ];

  for (const [label, patch, expected] of cases) {
    await t.test(label, async () => {
      const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
      h.setComputed(h.imgs[0], { position: 'fixed' });
      const anc = h.makeNode('div');
      anc.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 150, width: 400, height: 150 });
      h.setComputed(anc, { display: 'block', overflowX: 'hidden', overflowY: 'hidden', ...patch });
      anc.append(h.imgs[0]);
      h.body.append(anc);
      h.runLayout();
      assert.equal(h.items()[0].style.clipPath, expected);
    });
  }
});

test('Paint containment: clips block ancestors even with overflow visible, not inline', async t => {
  const cases = [
    ['contain paint', { display: 'block', contain: 'paint' }, 'inset(0px 0px 150px 0px)'],
    ['contain strict', { display: 'block', contain: 'strict' }, 'inset(0px 0px 150px 0px)'],
    ['contain content', { display: 'block', contain: 'content' }, 'inset(0px 0px 150px 0px)'],
    ['contentVisibility auto', { display: 'block', contentVisibility: 'auto' }, 'inset(0px 0px 150px 0px)'],
    ['contain none', { display: 'block', contain: 'none' }, 'inset(0px 0px 0px 0px)'],
    ['inline with contain paint', { display: 'inline', contain: 'paint' }, 'inset(0px 0px 0px 0px)']
  ];

  for (const [label, patch, expected] of cases) {
    await t.test(label, async () => {
      const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
      const anc = h.makeNode('div');
      anc.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 150, width: 400, height: 150 });
      h.setComputed(anc, { overflowX: 'visible', overflowY: 'visible', ...patch });
      anc.append(h.imgs[0]);
      h.body.append(anc);
      h.runLayout();
      assert.equal(h.items()[0].style.clipPath, expected);
    });
  }
});

test('Client box: a clipping ancestor uses scaled client box when client metrics are present', async t => {
  await t.test('unscaled client box (sx = sy = 1)', async () => {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const anc = h.makeNode('div');
    anc.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 200, width: 400, height: 200 });
    anc.offsetWidth = 400;
    anc.offsetHeight = 200;
    anc.clientLeft = 5;
    anc.clientTop = 5;
    anc.clientWidth = 375;
    anc.clientHeight = 190;
    h.setComputed(anc, { display: 'block', overflowX: 'hidden', overflowY: 'hidden' });
    anc.append(h.imgs[0]);
    h.body.append(anc);
    h.runLayout();
    assert.equal(h.items()[0].style.clipPath, 'inset(5px 20px 105px 5px)');
  });

  await t.test('scaled client box (sx = sy = 0.5)', async () => {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const anc = h.makeNode('div');
    anc.getBoundingClientRect = () => ({ left: 0, top: 0, right: 200, bottom: 100, width: 200, height: 100 });
    anc.offsetWidth = 400;
    anc.offsetHeight = 200;
    anc.clientLeft = 5;
    anc.clientTop = 5;
    anc.clientWidth = 375;
    anc.clientHeight = 190;
    h.setComputed(anc, { display: 'block', overflowX: 'hidden', overflowY: 'hidden' });
    anc.append(h.imgs[0]);
    h.body.append(anc);
    h.runLayout();
    assert.equal(h.items()[0].style.clipPath, 'inset(2.5px 210px 202.5px 2.5px)');
  });
});

test('Image label: CREATE_JOB strips ASCII whitespace from relabelled base64 and keeps unknown bytes unchanged', async t => {
  await t.test('WebP bytes with internal whitespace labelled image/jpeg are relabelled and stripped', async () => {
    const b64 = webpPayload();
    const withWs = b64.match(/.{1,8}/g).join('\n ');
    assert.equal(
      await submitWithFetch(`data:image/jpeg;base64,${withWs}`),
      `data:image/webp;base64,${b64}`
    );
  });

  await t.test('WebP bytes with leading whitespace before signature labelled image/jpeg are relabelled and stripped', async () => {
    const b64 = webpPayload();
    assert.equal(
      await submitWithFetch(`data:image/jpeg;base64,\n \t\r\f${b64}`),
      `data:image/webp;base64,${b64}`
    );
  });

  await t.test('unknown bytes with whitespace labelled image/png are sent unchanged', async () => {
    const b64 = Buffer.from('not an image at all, just text....', 'ascii').toString('base64');
    const withWs = b64.match(/.{1,8}/g).join('\n ');
    const url = `data:image/png;base64,${withWs}`;
    assert.equal(await submitWithFetch(url), url);
  });
});

// ---- The overlay inside a modal dialog or the fullscreen element ----

test('Top-layer overlay: modal dialog moves host into M, hides outside items, and TRANSLATE_VISIBLE queues only images inside M', async () => {
  const h = await setupPageHarness({
    initialImages: ['https://comic.example/1.png', 'https://comic.example/2.png']
  });
  const M = h.makeNode('dialog');
  M.append(h.imgs[0]);
  h.body.append(M);

  h.setTopLayer({ modals: [M] });
  h.runLayout();

  assert.equal(h.host.parentElement, M);
  assert.equal(h.items()[0].hidden, false);
  assert.equal(h.items()[1].hidden, true);

  const reply = h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } });
  assert.equal(reply.queued, 1);
  await h.flush();
  assert.deepEqual(
    h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').map(m => m.url),
    ['https://comic.example/1.png']
  );
});

test('Top-layer overlay: closing the modal moves host back to docEl last child, shows outside items, and TRANSLATE_VISIBLE queues both', async () => {
  const h = await setupPageHarness({
    initialImages: ['https://comic.example/1.png', 'https://comic.example/2.png']
  });
  const M = h.makeNode('dialog');
  M.append(h.imgs[0]);
  h.body.append(M);

  h.setTopLayer({ modals: [M] });
  h.runLayout();
  assert.equal(h.host.parentElement, M);
  assert.equal(h.items()[1].hidden, true);

  h.setTopLayer({});
  h.runLayout();

  assert.equal(h.host.parentElement, h.docEl);
  assert.equal(h.docEl.children.at(-1), h.host);
  assert.equal(h.items()[0].hidden, false);
  assert.equal(h.items()[1].hidden, false);

  const reply = h.sendPage('TRANSLATE_VISIBLE', { translator: { mode: 'local' } });
  assert.equal(reply.queued, 2);
  await h.flush();
  assert.deepEqual(
    h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').map(m => m.url),
    ['https://comic.example/1.png', 'https://comic.example/2.png']
  );
});

test('Top-layer overlay: fullscreen DIV hosts overlay, while IMG or VIDEO fullscreenElement keeps host under docEl', async t => {
  await t.test('DIV fullscreenElement moves host into F', async () => {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const F = h.makeNode('div');
    F.append(h.imgs[0]);
    h.body.append(F);

    h.setTopLayer({ fullscreen: F });
    h.runLayout();
    assert.equal(h.host.parentElement, F);
  });

  await t.test('IMG fullscreenElement keeps host under docEl', async () => {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    h.setTopLayer({ fullscreen: h.imgs[0] });
    h.runLayout();
    assert.equal(h.host.parentElement, h.docEl);
  });

  await t.test('VIDEO fullscreenElement keeps host under docEl', async () => {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const video = h.makeNode('video');
    h.body.append(video);
    h.setTopLayer({ fullscreen: video });
    h.runLayout();
    assert.equal(h.host.parentElement, h.docEl);
  });
});

test('Top-layer overlay: modal is preferred over fullscreen, and the last of several modals is used', async () => {
  const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
  const F = h.makeNode('div');
  const A = h.makeNode('dialog');
  const B = h.makeNode('dialog');
  h.body.append(F, A, B);

  h.setTopLayer({ modals: [A], fullscreen: F });
  h.runLayout();
  assert.equal(h.host.parentElement, A);

  h.setTopLayer({ modals: [A, B], fullscreen: F });
  h.runLayout();
  assert.equal(h.host.parentElement, B);
});

test('Top-layer overlay: removing the modal containing the host returns host to docEl and keeps it usable', async () => {
  const h = await setupPageHarness({
    initialImages: ['https://comic.example/1.png', 'https://comic.example/2.png']
  });
  const M = h.makeNode('dialog');
  M.append(h.imgs[0]);
  h.body.append(M);

  h.setTopLayer({ modals: [M] });
  h.runLayout();
  assert.equal(h.host.parentElement, M);
  const item2 = h.items()[1];

  M.remove();
  h.setTopLayer({});
  h.runLayout();

  assert.equal(h.host.parentElement, h.docEl);
  assert.equal(item2.hidden, false);

  const translateBtn = item2.querySelector('.ml-toolbar').querySelector('button');
  translateBtn.click();
  await h.flush();
  assert.deepEqual(
    h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').map(m => m.url),
    ['https://comic.example/2.png']
  );
});

test('Top-layer overlay: page moving or removing host by itself is not repaired and stays unusable', async t => {
  await t.test('page appends host into non-modal div P -> stays in P and clicks do nothing', async () => {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    const P = h.makeNode('div');
    h.body.append(P);

    P.append(h.host);
    h.runLayout();

    assert.equal(h.host.parentElement, P);
    const translateBtn = h.items()[0].querySelector('.ml-toolbar').querySelector('button');
    translateBtn.click();
    await h.flush();
    assert.deepEqual(h.sentMessages.filter(m => m.type === 'FETCH_IMAGE'), []);
  });

  await t.test('page removes host while no top box -> stays disconnected after runLayout', async () => {
    const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
    h.host.remove();
    assert.equal(h.host.isConnected, false);

    h.runLayout();
    assert.equal(h.host.isConnected, false);
    assert.equal(h.host.parentElement, null);
  });
});

test('Top-layer overlay: page moves host from top box B into non-top modal A -> host stays in A and overlay is unusable', async () => {
  const h = await setupPageHarness({
    initialImages: ['https://comic.example/1.png', 'https://comic.example/2.png']
  });
  const A = h.makeNode('dialog');
  const B = h.makeNode('dialog');
  A.append(h.imgs[0]);
  B.append(h.imgs[1]);
  h.body.append(A, B);

  h.setTopLayer({ modals: [A, B] });
  h.runLayout();
  assert.equal(h.host.parentElement, B);

  A.append(h.host);
  h.runLayout();

  assert.equal(h.host.parentElement, A);
  h.items()[0].querySelector('.ml-toolbar').querySelector('button').click();
  h.items()[1].querySelector('.ml-toolbar').querySelector('button').click();
  await h.flush();
  assert.deepEqual(h.sentMessages.filter(m => m.type === 'FETCH_IMAGE'), []);
});

test('Top-layer overlay: computed filter on host ancestor M makes overlay unusable, while filter on documentElement keeps it usable', async () => {
  const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
  const M = h.makeNode('dialog');
  M.append(h.imgs[0]);
  h.body.append(M);

  h.setTopLayer({ modals: [M] });
  h.runLayout();
  assert.equal(h.host.parentElement, M);

  h.setComputed(M, { filter: 'blur(2px)' });
  const translateBtn = h.items()[0].querySelector('.ml-toolbar').querySelector('button');
  translateBtn.click();
  await h.flush();
  assert.deepEqual(h.sentMessages.filter(m => m.type === 'FETCH_IMAGE'), []);

  h.clearComputed(M);
  h.setComputed(h.docEl, { filter: 'url(#dark-reader) invert(1)' });
  translateBtn.click();
  await h.flush();
  assert.deepEqual(
    h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').map(m => m.url),
    ['https://comic.example/1.png']
  );
});

test('Top-layer overlay: boxes around the top box do not count, the top box itself does', async () => {
  const h = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
  const W = h.makeNode('div');
  h.setComputed(W, { transform: 'matrix(1, 0, 0, 1, 0, 0)', opacity: '0.1', filter: 'blur(1px)' });
  const M = h.makeNode('dialog');
  M.append(h.imgs[0]);
  W.append(M);
  h.body.append(W);

  h.setTopLayer({ modals: [M] });
  h.runLayout();
  assert.equal(h.host.parentElement, M);

  h.items()[0].querySelector('.ml-toolbar').querySelector('button').click();
  await h.flush();
  assert.deepEqual(
    h.sentMessages.filter(m => m.type === 'FETCH_IMAGE').map(m => m.url),
    ['https://comic.example/1.png']
  );

  const h2 = await setupPageHarness({ initialImages: ['https://comic.example/1.png'] });
  const secondWrapper = h2.makeNode('div');
  h2.setComputed(secondWrapper, { transform: 'matrix(1, 0, 0, 1, 0, 0)', opacity: '0.1', filter: 'blur(1px)' });
  const secondDialog = h2.makeNode('dialog');
  secondDialog.append(h2.imgs[0]);
  secondWrapper.append(secondDialog);
  h2.body.append(secondWrapper);

  h2.setTopLayer({ modals: [secondDialog] });
  h2.runLayout();
  assert.equal(h2.host.parentElement, secondDialog);

  h2.setComputed(secondDialog, { transform: 'matrix(1, 0, 0, 1, 0, 0)' });
  h2.items()[0].querySelector('.ml-toolbar').querySelector('button').click();
  await h2.flush();
  assert.deepEqual(h2.sentMessages.filter(m => m.type === 'FETCH_IMAGE'), []);
});
