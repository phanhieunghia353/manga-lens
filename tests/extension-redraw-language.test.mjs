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

function pageDom() {
  const nodes = new Map();
  const docListeners = new Map();
  const stub = () => {
    const children = [], attributes = new Map(), listeners = new Map();
    let ownText = '';
    const node = {
      children, attributes, listeners, dataset: {}, className: '',
      value: '', checked: false, hidden: false, disabled: false,
      append(...items) { children.push(...items); },
      replaceChildren(...items) { children.splice(0, children.length, ...items); },
      setAttribute(k, v) { attributes.set(k, String(v)); },
      removeAttribute(k) { attributes.delete(k); },
      addEventListener(ev, cb) { listeners.set(ev, cb); },
      focus() {},
      querySelector() { return stub(); }
    };
    Object.defineProperty(node, 'textContent', {
      get() {
        return children.length
          ? children.map(child => (typeof child === 'string' ? child : child?.textContent ?? '')).join('')
          : ownText;
      },
      set(value) {
        children.length = 0;
        ownText = String(value);
      }
    });
    return node;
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

test('t() never throws, handles non-object values, non-string keys, unknown keys, and throwing value.toString', async () => {
  const context = vm.createContext({ URL, Intl });
  vm.runInContext(await source('common.js'), context);
  const { t, setLanguage } = context.MangaLens;
  const texts = context.MangaLensTexts;

  setLanguage('vi');
  const key = 'appAnsweredHttpError';
  assert.ok(texts.vi[key].includes('{status}'), 'catalog key appAnsweredHttpError has {status} placeholder');

  assert.equal(t(key, null), texts.vi[key], 't(key, null) returns text with {status} left in place');
  assert.equal(t(key, undefined), texts.vi[key], 't(key, undefined) returns text with {status} left in place');
  assert.equal(t(key, 5), texts.vi[key], 't(key, 5) returns text with {status} left in place');

  assert.equal(t(undefined), 'undefined', 't(undefined) returns "undefined"');
  assert.equal(t({}), '[object Object]', 't({}) does not throw and returns String({})');

  assert.equal(
    t('missing-{name}', { name: 'A' }),
    'missing-{name}',
    'unknown key containing placeholder is returned unchanged without filling {name}'
  );

  const throwingValue = { toString() { throw new Error('x'); } };
  assert.equal(
    t(key, { status: throwingValue }),
    texts.vi[key],
    'value whose toString throws leaves {status} in place and does not throw'
  );
});

test('MangaLens.PAIR_TEXT is frozen with exact keys, and welcome redraws known pairing errors in new language while keeping unknown codes', async () => {
  const [common, welcome] = await Promise.all([source('common.js'), source('welcome.js')]);
  const sharedCtx = vm.createContext({ URL, Intl });
  vm.runInContext(common, sharedCtx);
  const { PAIR_TEXT } = sharedCtx.MangaLens;
  const texts = sharedCtx.MangaLensTexts;

  assert.ok(PAIR_TEXT && typeof PAIR_TEXT === 'object', 'MangaLens.PAIR_TEXT exists');
  assert.equal(Object.isFrozen(PAIR_TEXT), true, 'MangaLens.PAIR_TEXT is frozen');
  assert.deepEqual(
    Object.keys(PAIR_TEXT).sort(),
    ['pair-format', 'pair-proof', 'pair-code', 'pair-old-code', 'pair-stale', 'pairing-conflict', 'pairing-locked'].sort(),
    'MangaLens.PAIR_TEXT maps exact pairing error codes'
  );
  for (const [code, catalogKey] of Object.entries(PAIR_TEXT)) {
    assert.equal(Object.hasOwn(texts.vi, catalogKey), true, `PAIR_TEXT[${code}] key ${catalogKey} exists in vi catalog`);
    assert.equal(Object.hasOwn(texts.en, catalogKey), true, `PAIR_TEXT[${code}] key ${catalogKey} exists in en catalog`);
  }

  // Known pairing error code ('pair-code') redraws in new language on storage change
  {
    const { get, document } = pageDom();
    let currentSettings = { interface: 'vi' };
    let onStorageChanged = null;
    const chrome = {
      storage: {
        local: { async get(key) { return key === 'settings' ? { settings: currentSettings } : {}; } },
        onChanged: { addListener(fn) { onStorageChanged = fn; } }
      },
      runtime: {
        async sendMessage(msg) {
          if (msg.type === 'STATUS') return { ok: true, data: { state: 'unpaired' } };
          if (msg.type === 'PAIR_START') return { ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } };
          if (msg.type === 'PAIR_CONFIRM') {
            return { ok: false, code: 'pair-code', error: texts.vi[PAIR_TEXT['pair-code']] };
          }
          return { ok: true, data: {} };
        }
      }
    };
    const context = vm.createContext({ document, chrome, Intl, setInterval() {}, window: { close() {} } });
    vm.runInContext(common, context);
    vm.runInContext(welcome, context);
    await flush(25);

    get('pair-input').value = 'K7QM-4XPA-9RT2';
    await bounded(get('pair-form').listeners.get('submit')({ preventDefault() {} }), 'welcome pair-form submit');
    await flush(25);

    const viText = texts.vi[PAIR_TEXT['pair-code']];
    const enText = texts.en[PAIR_TEXT['pair-code']];
    assert.ok(get('pair-text').textContent.includes(viText), 'pairing text shows Vietnamese catalog text after pair-code failure');

    currentSettings = { interface: 'en' };
    onStorageChanged({ settings: {} }, 'local');
    await flush(25);

    assert.ok(get('pair-text').textContent.includes(enText), 'pairing text shows English catalog text after language switch');
    assert.equal(get('pair-text').textContent.includes(viText), false, 'pairing text no longer shows Vietnamese text after language switch');
  }

  // Unknown error code ('http') keeps its message text across language switch
  {
    const { get, document } = pageDom();
    let currentSettings = { interface: 'vi' };
    let onStorageChanged = null;
    const chrome = {
      storage: {
        local: { async get(key) { return key === 'settings' ? { settings: currentSettings } : {}; } },
        onChanged: { addListener(fn) { onStorageChanged = fn; } }
      },
      runtime: {
        async sendMessage(msg) {
          if (msg.type === 'STATUS') return { ok: true, data: { state: 'unpaired' } };
          if (msg.type === 'PAIR_START') return { ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } };
          if (msg.type === 'PAIR_CONFIRM') {
            return { ok: false, code: 'http', error: 'Some app message' };
          }
          return { ok: true, data: {} };
        }
      }
    };
    const context = vm.createContext({ document, chrome, Intl, setInterval() {}, window: { close() {} } });
    vm.runInContext(common, context);
    vm.runInContext(welcome, context);
    await flush(25);

    get('pair-input').value = 'K7QM-4XPA-9RT2';
    await bounded(get('pair-form').listeners.get('submit')({ preventDefault() {} }), 'welcome unknown-code submit');
    await flush(25);

    assert.ok(get('pair-text').textContent.includes('Some app message'), 'unknown code keeps received message before switch');

    currentSettings = { interface: 'en' };
    onStorageChanged({ settings: {} }, 'local');
    await flush(25);

    assert.ok(get('pair-text').textContent.includes('Some app message'), 'unknown code keeps received message after language switch');
  }
});

test('options.js redraws out-of-range size help in new language and keeps alarm class until valid input', async () => {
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

  const nodes = new Map();
  const onChangedListeners = [];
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
        if (msg.type === 'SET_SETTINGS') {
          current = { ...current, ...msg.change };
          return { ok: true, data: structuredClone(current) };
        }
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
  const context = vm.createContext({ document, chrome, Intl, OffscreenCanvas, createImageBitmap: async () => ({ close() {} }) });
  vm.runInContext(common, context);
  context.MangaLens.renderer = { render() { return { canvas: {} }; } };
  vm.runInContext(options, context);
  await flush();

  const texts = context.MangaLensTexts;
  const format = (tpl, vars) => tpl.replace(/\{(\w+)\}/g, (m, k) => (Object.hasOwn(vars, k) ? String(vars[k]) : m));
  const expectedViRange = format(texts.vi.enterWholeNumberFrom, { min: 64, max: 2000 });
  const expectedEnRange = format(texts.en.enterWholeNumberFrom, { min: 64, max: 2000 });

  get('minWidth').value = '5';
  await get('minWidth').listeners.get('input')();
  await flush();
  assert.ok(get('sizes-help').className.split(/\s+/).includes('is-alarm'), 'sizes-help has is-alarm class for out-of-range size');
  assert.equal(get('sizes-help').textContent, expectedViRange, 'sizes-help shows Vietnamese range help');

  emitSettingsChange({ interface: 'en' });
  await flush();
  assert.ok(get('sizes-help').className.split(/\s+/).includes('is-alarm'), 'sizes-help keeps is-alarm class after language switch');
  assert.equal(get('sizes-help').textContent, expectedEnRange, 'sizes-help redraws range help in English after language switch');

  get('minWidth').value = '300';
  await get('minWidth').listeners.get('input')();
  await flush();
  assert.equal(get('sizes-help').textContent, texts.en.smallerImagesIconsAdsGet, 'sizes-help shows English general help after valid size');
});

test('overlay.editor relabel() updates labels in new language without touching draft, and content.js calls activeEditor?.relabel()', async () => {
  const [common, rendererSrc, overlaySrc, contentSrc] = await Promise.all([
    source('common.js'),
    source('renderer.js'),
    source('overlay.js'),
    rawSource('content.js')
  ]);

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
      style: { cssText: '' },
      dataset: {},
      hidden: false,
      disabled: false,
      checked: false,
      value: '',
      type: '',
      title: '',
      get className() { return ownClassName; },
      set className(value) { ownClassName = String(value); },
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
      focus() {},
      getRootNode() { return document; },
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
      getClientRects: () => [node.getBoundingClientRect()]
    };
    let ownText = '';
    Object.defineProperty(node, 'textContent', {
      get() {
        return children.length
          ? children.map(child => (typeof child === 'string' ? child : child?.textContent ?? '')).join('')
          : ownText;
      },
      set(value) {
        children.length = 0;
        ownText = String(value);
      }
    });
    return node;
  };

  docEl = makeNode('html');
  const root = makeNode('div');
  docEl.append(root);
  const document = {
    documentElement: docEl,
    activeElement: null,
    createElement: makeNode,
    createElementNS: (_, tag) => makeNode(tag)
  };

  const context = vm.createContext({ document, URL, Intl, structuredClone, setTimeout, clearTimeout });
  vm.runInContext(common, context);
  vm.runInContext(rendererSrc, context);
  const realTranslationNotice = context.MangaLens.renderer.translationNotice;
  context.MangaLens.icons = {};
  context.MangaLens.renderer = {
    translationNotice: realTranslationNotice,
    render() { return { canvas: makeNode('canvas'), smallText: 0 }; }
  };
  vm.runInContext(overlaySrc, context);

  const { setLanguage, overlay } = context.MangaLens;
  const texts = context.MangaLensTexts;

  setLanguage('vi');
  const applied = [];
  let closed = 0;
  const box = overlay.editor(root, {
    bitmap: { width: 400, height: 600, close() {} },
    result: {
      regions: [{ id: 'r1', box: [10, 20, 100, 50], original: 'Original A', translated: 'Translated B', background: '#ffffff', color: '#171717', paintBackground: true }],
      warnings: []
    },
    font: () => 'sans',
    onApply(draft, canvas, smallText) { applied.push({ draft, canvas, smallText }); },
    onClose() { closed += 1; },
    canDownload: () => true
  });

  assert.equal(box.getAttribute('aria-label'), texts.vi.editTextRegions, 'editor aria-label starts in Vietnamese');
  assert.equal(box.querySelector('.ml-heading').textContent, texts.vi.editTextRegions, 'editor heading starts in Vietnamese');

  // relabel keeps the region buttons themselves (a focused one stays
  // focused) and redraws the status line in the new language.
  const pickBefore = box.querySelector('.ml-region-list').querySelectorAll('button')[0];
  assert.equal(pickBefore.getAttribute('aria-label'), context.MangaLens.t('selectRegion', { n: 1 }), 'the region button is labelled in Vietnamese');

  setLanguage('en');
  assert.equal(typeof box.relabel, 'function', 'editor box exposes relabel()');
  box.relabel();
  const pickAfter = box.querySelector('.ml-region-list').querySelectorAll('button')[0];
  assert.equal(pickAfter, pickBefore, 'relabel keeps the same region button (focus is not lost)');
  assert.equal(pickAfter.getAttribute('aria-label'), texts.en.selectRegion.replace('{n}', '1'), 'relabel relabels the region button in place');
  const status = box.querySelectorAll('[role="status"]')[0] || box.querySelector('.ml-editor-side').querySelectorAll('p').at(-1);
  assert.equal(status.textContent, texts.en.textRegionCount.replace('{n}', '1'), 'relabel redraws the status line in English');

  assert.equal(box.getAttribute('aria-label'), texts.en.editTextRegions, 'relabel updates aria-label to English');
  assert.equal(box.querySelector('.ml-heading').textContent, texts.en.editTextRegions, 'relabel updates heading to English');

  const actionButtons = box.querySelector('.ml-editor-actions').querySelectorAll('button');
  assert.equal(actionButtons[0].textContent, texts.en.addTextRegion, 'relabel updates add button to English');
  assert.equal(actionButtons[1].textContent, texts.en.undo, 'relabel updates undo button to English');
  assert.equal(actionButtons[2].textContent, texts.en.redo, 'relabel updates redo button to English');
  assert.equal(actionButtons[4].textContent, texts.en.doneButton, 'relabel updates done button to English');

  assert.equal(applied.length, 0, 'relabel must not call onApply');
  assert.equal(box.querySelectorAll('.ml-region').length, 1, 'relabel preserves region count in canvas layer');
  assert.equal(box.querySelector('.ml-region-list').querySelectorAll('button').length, 1, 'relabel preserves region count in list');

  for (const cb of actionButtons[4].listeners.get('click') || []) {
    cb({ preventDefault() {}, stopPropagation() {}, isTrusted: true });
  }
  assert.equal(applied.length, 1, 'clicking done calls onApply once');
  assert.equal(closed, 1, 'clicking done calls onClose once');
  assert.deepEqual(applied[0].draft.regions.map(r => r.id), ['r1'], 'draft regions remain unchanged after relabel');
  assert.equal(applied[0].draft.regions[0].original, 'Original A', 'draft region original text unchanged after relabel');
  assert.equal(applied[0].draft.regions[0].translated, 'Translated B', 'draft region translated text unchanged after relabel');

  assert.match(
    contentSrc,
    /if\s*\(\s*relabel\s*\)\s*\{[^}]*activeEditor\?\.relabel\(\s*\)/,
    'content.js must call activeEditor?.relabel() in the relabel branch'
  );
});
