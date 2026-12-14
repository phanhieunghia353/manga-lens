import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import vm from 'node:vm';

const rawSource = file => readFile(new URL(`../extension/${file}`, import.meta.url), 'utf8');
const source = async file => file === 'common.js'
  ? (await Promise.all(['text/vi.js', 'text/en.js', 'common.js'].map(rawSource))).join('\n')
  : rawSource(file);
const flush = async (turns = 25) => { for (let i = 0; i < turns; i += 1) await new Promise(setImmediate); };

/** A flat fake page: every id answers with a node that keeps text and listeners. */
function pageDom() {
  const nodes = new Map();
  const stub = () => {
    const children = [], attributes = new Map(), listeners = new Map();
    let ownText = '';
    const node = {
      children, attributes, listeners, dataset: {}, className: '', value: '', checked: false, hidden: false, disabled: false,
      append(...items) { children.push(...items); },
      replaceChildren(...items) { children.splice(0, children.length, ...items); },
      setAttribute(k, v) { attributes.set(k, String(v)); },
      getAttribute(k) { return attributes.get(k) ?? null; },
      removeAttribute(k) { attributes.delete(k); },
      addEventListener(ev, cb) { listeners.set(ev, cb); },
      focus() {},
      querySelector() { return stub(); }
    };
    Object.defineProperty(node, 'textContent', {
      get() { return children.length ? children.map(c => (typeof c === 'string' ? c : c?.textContent ?? '')).join('') : ownText; },
      set(value) { children.length = 0; ownText = String(value); }
    });
    return node;
  };
  const get = id => { if (!nodes.has(id)) nodes.set(id, stub()); return nodes.get(id); };
  const document = { hidden: false, title: 'Manga Lens', documentElement: stub(), getElementById: get, createElement: stub, querySelectorAll: () => [], addEventListener() {} };
  return { get, document };
}

/**
 * The real popup.js on a fake page. `answers[type]` gives each background answer
 * (a function of the message, may return a promise); `switchTo(lang)` changes the
 * interface language the way another page does (storage change).
 */
async function popupHarness(answers) {
  const [common, popup] = await Promise.all([source('common.js'), rawSource('popup.js')]);
  const { get, document } = pageDom();
  let settings = { interface: 'vi' };
  let onChanged = null;
  const chrome = {
    storage: {
      local: { async get(key) { return key === 'settings' ? { settings } : {}; }, async set() {} },
      onChanged: { addListener(fn) { onChanged = fn; } }
    },
    runtime: {
      async sendMessage(msg) {
        const answer = answers[msg.type];
        return answer ? answer(msg) : { ok: true, data: {} };
      },
      getURL: path => path,
      openOptionsPage() {}
    }
  };
  const context = vm.createContext({ document, chrome, Intl, URL, setInterval() {}, window: { close() {} } });
  vm.runInContext(common, context);
  vm.runInContext(popup, context);
  await flush();
  return {
    get,
    texts: context.MangaLensTexts,
    PAIR_TEXT: context.MangaLens.PAIR_TEXT,
    async switchTo(lang) { settings = { interface: lang }; onChanged({ settings: {} }, 'local'); await flush(); },
    async submit(code) { get('pair-input').value = code; get('pair-form').listeners.get('submit')({ preventDefault() {} }); await flush(); }
  };
}

const unpaired = () => ({ ok: true, data: { state: 'unpaired' } });
// The catalogs, for answers the background gives before the harness exists.
const catalog = async () => { const c = vm.createContext({ URL, Intl }); vm.runInContext(await source('common.js'), c); return c.MangaLensTexts; };
const never = () => new Promise(() => {});

test('the popup draws a pairing refusal by its code, in the language of the moment', async t => {
  await t.test('pair-format in the form follows a language change', async () => {
    let status = unpaired;
    const h = await popupHarness({
      STATUS: () => status(),
      PAIR_START: () => ({ ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } }),
      PAIR_CONFIRM: () => ({ ok: false, code: 'pair-format', error: h.texts.vi[h.PAIR_TEXT['pair-format']] })
    });
    await h.submit('12');
    const key = h.PAIR_TEXT['pair-format'];
    assert.equal(h.get('notice-text').textContent, h.texts.vi[key], 'the format refusal shows in Vietnamese first');
    assert.equal(h.get('pair-form').hidden, false, 'the form stays for another try');
    // The status read the change starts never answers here: what shows is the redraw itself.
    status = never;
    await h.switchTo('en');
    assert.equal(h.get('notice-text').textContent, h.texts.en[key], 'after the switch the format refusal is in English');
    assert.equal(h.get('pair-form').hidden, false, 'the form is still shown after the switch');
    assert.equal(h.get('pair-input').disabled, false, 'the code box can be typed in after the switch');
    assert.equal(h.get('pair-submit').disabled, false, 'Pair can be pressed after the switch');
  });

  for (const code of ['pair-stale', 'pair-proof', 'pairing-locked']) {
    await t.test(`a stopped refusal (${code}) follows a language change`, async () => {
      let status = unpaired;
      const vi = (await catalog()).vi;
      const h = await popupHarness({
        STATUS: () => status(),
        PAIR_START: () => ({ ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } }),
        PAIR_CONFIRM: () => ({ ok: false, code, error: 'app text in Vietnamese' })
      });
      await h.submit('K7QM-4XPA-9RT2');
      const key = h.PAIR_TEXT[code];
      assert.equal(h.get('notice-text').textContent, vi[key], `${code} is drawn from its key`);
      status = never;
      await h.switchTo('en');
      assert.equal(h.get('notice-text').textContent, h.texts.en[key], `${code} is in English after the switch`);
      assert.equal(h.get('pair-form').hidden, true, `${code} stops the request (no form)`);
      assert.equal(h.get('notice-actions').hidden, false, `${code} offers Retry`);
    });
  }

  await t.test('a stopped refusal (pair-code) follows a language change', async () => {
    let status = unpaired;
    const h = await popupHarness({
      STATUS: () => status(),
      PAIR_START: () => ({ ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } }),
      PAIR_CONFIRM: () => ({ ok: false, code: 'pair-code', error: h.texts.vi[h.PAIR_TEXT['pair-code']] })
    });
    await h.submit('K7QM-4XPA-9RT2');
    const key = h.PAIR_TEXT['pair-code'];
    assert.equal(h.get('notice-text').textContent, h.texts.vi[key], 'the wrong-code refusal shows in Vietnamese first');
    status = never;
    await h.switchTo('en');
    assert.equal(h.get('notice-text').textContent, h.texts.en[key], 'after the switch the wrong-code refusal is in English');
  });

  await t.test('client-version from PAIR_START follows a language change', async () => {
    let status = unpaired;
    const vi = (await catalog()).vi;
    const h = await popupHarness({
      STATUS: () => status(),
      PAIR_START: () => ({ ok: false, code: 'client-version', error: vi.extensionDoesNotMatchVersion })
    });
    assert.equal(h.get('notice-text').textContent, h.texts.vi.extensionDoesNotMatchVersion, 'client-version shows in Vietnamese first');
    status = never;
    await h.switchTo('en');
    assert.equal(h.get('notice-text').textContent, h.texts.en.extensionDoesNotMatchVersion, 'after the switch client-version is in English');
  });

  await t.test('an unknown code keeps the text it came with', async () => {
    let status = unpaired;
    const h = await popupHarness({
      STATUS: () => status(),
      PAIR_START: () => ({ ok: false, code: 'http', error: 'App said X' })
    });
    assert.equal(h.get('notice-text').textContent, 'App said X', 'an unknown code shows the app text');
    status = never;
    await h.switchTo('en');
    assert.equal(h.get('notice-text').textContent, 'App said X', 'an unknown code keeps the app text after the switch');
  });

  await t.test('pairing-conflict stays drawn from its key', async () => {
    let status = unpaired;
    const h = await popupHarness({
      STATUS: () => status(),
      PAIR_START: () => ({ ok: false, code: 'pairing-conflict', error: 'whatever' })
    });
    assert.equal(h.get('notice-text').textContent, h.texts.vi.twoExtensionsAskedConnectSame, 'conflict in Vietnamese');
    status = never;
    await h.switchTo('en');
    assert.equal(h.get('notice-text').textContent, h.texts.en.twoExtensionsAskedConnectSame, 'conflict in English after the switch');
  });
});

test('MangaLens.problemText draws a kept problem and never throws', async () => {
  const context = vm.createContext({ URL, Intl });
  vm.runInContext(await source('common.js'), context);
  const { problemText, PAIR_TEXT, setLanguage } = context.MangaLens;
  const texts = context.MangaLensTexts;
  assert.equal(typeof problemText, 'function', 'MangaLens.problemText is exported');
  setLanguage('en');
  assert.equal(problemText(null), '', 'null gives an empty text');
  assert.equal(problemText(undefined), '', 'undefined gives an empty text');
  for (const [code, key] of Object.entries(PAIR_TEXT)) {
    assert.equal(problemText({ code, message: 'ignored' }), texts.en[key], `${code} is drawn from its key`);
  }
  assert.equal(problemText({ code: 'client-version', message: 'old' }), texts.en.extensionDoesNotMatchVersion, 'client-version is drawn from its key');
  setLanguage('vi');
  assert.equal(problemText({ code: 'pair-stale' }), texts.vi[PAIR_TEXT['pair-stale']], 'the language of the moment is used');
  assert.equal(problemText({ code: 'http', message: 'App said X' }), 'App said X', 'an unknown code keeps its message');
  assert.equal(problemText({ code: 'http' }), '', 'no message gives an empty text');
  assert.equal(problemText({ code: 'http', message: 42 }), '', 'a message that is not a string gives an empty text');
  assert.equal(problemText({ code: 'toString', message: 'm' }), 'm', 'an inherited property name is not a known code');
  for (const odd of [42, 'pair-code', true, [], () => {}]) {
    assert.doesNotThrow(() => problemText(odd), `problemText(${typeof odd}) does not throw`);
  }
  const hostile = { get code() { throw new Error('boom'); }, message: 'm' };
  assert.doesNotThrow(() => problemText(hostile), 'a throwing getter does not escape');
  assert.equal(Object.keys(PAIR_TEXT).length, 7, 'PAIR_TEXT keeps exactly its 7 codes');

  const welcome = await rawSource('welcome.js');
  assert.doesNotMatch(welcome, /(?:const|let|var|function)\s+problemText\b/, 'welcome.js no longer defines its own problemText');
  assert.match(welcome, /\{[^}]*\bproblemText\b[^}]*\}\s*=\s*MangaLens/, 'welcome.js takes problemText from MangaLens');
});

test('the welcome page draws client-version from its key, also after a language change', async () => {
  const [common, welcome] = await Promise.all([source('common.js'), rawSource('welcome.js')]);
  const texts = await catalog();
  const { get, document } = pageDom();
  let settings = { interface: 'vi' };
  let onChanged = null;
  const chrome = {
    storage: {
      local: { async get(key) { return key === 'settings' ? { settings } : {}; } },
      onChanged: { addListener(fn) { onChanged = fn; } }
    },
    runtime: {
      async sendMessage(msg) {
        if (msg.type === 'STATUS') return { ok: true, data: { state: 'unpaired' } };
        if (msg.type === 'PAIR_START') return { ok: true, data: { status: 'pending', expiresIn: 120, request: '1'.repeat(16) } };
        if (msg.type === 'PAIR_CONFIRM') return { ok: false, code: 'client-version', error: texts.vi.extensionDoesNotMatchVersion };
        return { ok: true, data: {} };
      }
    }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval() {}, window: { close() {} } });
  vm.runInContext(common, context);
  vm.runInContext(welcome, context);
  await flush();
  get('pair-input').value = 'K7QM-4XPA-9RT2';
  await get('pair-form').listeners.get('submit')({ preventDefault() {} });
  await flush();
  assert.ok(get('pair-text').textContent.includes(texts.vi.extensionDoesNotMatchVersion), 'welcome shows client-version in Vietnamese');
  settings = { interface: 'en' };
  onChanged({ settings: {} }, 'local');
  await flush();
  assert.ok(get('pair-text').textContent.includes(texts.en.extensionDoesNotMatchVersion), 'welcome shows client-version in English after the switch');
});

/** The region editor of overlay.js on a small fake DOM. */
async function editorHarness(regions) {
  const [common, rendererSrc, overlaySrc] = await Promise.all([source('common.js'), source('renderer.js'), source('overlay.js')]);
  const matches = (node, selector) => selector.split(',').some(part => {
    const token = part.trim();
    if (!token) return false;
    if (token.startsWith('.')) return node.classList.contains(token.slice(1));
    return node.tagName === token.toUpperCase();
  });
  let document;
  const makeNode = (tag = 'div') => {
    const children = [], attributes = new Map(), listeners = new Map();
    let ownClass = '', ownText = '';
    const node = {
      tagName: tag.toUpperCase(), children, attributes, listeners, parent: null, style: { cssText: '' }, dataset: {},
      hidden: false, disabled: false, checked: false, value: '', type: '', title: '',
      get className() { return ownClass; },
      set className(value) { ownClass = String(value); },
      classList: {
        contains: name => ownClass.split(/\s+/).includes(name),
        add: (...names) => { ownClass = [...new Set([...ownClass.split(/\s+/).filter(Boolean), ...names])].join(' '); },
        remove: (...names) => { ownClass = ownClass.split(/\s+/).filter(n => n && !names.includes(n)).join(' '); },
        toggle(name, force) { const next = force === undefined ? !this.contains(name) : Boolean(force); if (next) this.add(name); else this.remove(name); return next; }
      },
      append(...items) { for (const item of items) { if (item && typeof item === 'object' && 'parent' in item) { item.remove?.(); item.parent = node; } children.push(item); } },
      replaceChildren(...items) { for (const c of children) if (c && typeof c === 'object' && 'parent' in c) c.parent = null; children.length = 0; node.append(...items); },
      remove() { if (!node.parent) return; const i = node.parent.children.indexOf(node); if (i >= 0) node.parent.children.splice(i, 1); node.parent = null; },
      setAttribute(k, v) { attributes.set(k, String(v)); },
      getAttribute(k) { return attributes.get(k) ?? null; },
      removeAttribute(k) { attributes.delete(k); },
      addEventListener(ev, cb) { if (!listeners.has(ev)) listeners.set(ev, []); listeners.get(ev).push(cb); },
      dispatch(ev, event) { for (const cb of listeners.get(ev) || []) cb(event); },
      focus() {},
      setPointerCapture() {},
      getRootNode() { return document; },
      closest(selector) { for (let n = node; n && n.classList; n = n.parent) if (matches(n, selector)) return n; return null; },
      querySelectorAll(selector) {
        const out = [];
        const walk = parent => { for (const c of parent.children) { if (!c || typeof c !== 'object' || !('tagName' in c)) continue; if (matches(c, selector)) out.push(c); walk(c); } };
        walk(node);
        return out;
      },
      querySelector(selector) { return node.querySelectorAll(selector)[0] || null; },
      getBoundingClientRect: () => ({ left: 0, top: 0, right: 1000, bottom: 1000, width: 1000, height: 1000 }),
      getClientRects: () => [node.getBoundingClientRect()]
    };
    Object.defineProperty(node, 'textContent', {
      get() { return children.length ? children.map(c => (typeof c === 'string' ? c : c?.textContent ?? '')).join('') : ownText; },
      set(value) { children.length = 0; ownText = String(value); }
    });
    return node;
  };
  const root = makeNode('div');
  document = { documentElement: makeNode('html'), activeElement: null, createElement: makeNode, createElementNS: (_, tag) => makeNode(tag) };
  document.documentElement.append(root);
  const context = vm.createContext({ document, URL, Intl, structuredClone, setTimeout, clearTimeout });
  vm.runInContext(common, context);
  vm.runInContext(rendererSrc, context);
  const translationNotice = context.MangaLens.renderer.translationNotice;
  context.MangaLens.icons = {};
  context.MangaLens.renderer = { translationNotice, render: () => ({ canvas: makeNode('canvas'), smallText: 0 }) };
  vm.runInContext(overlaySrc, context);
  const { setLanguage, overlay, t } = context.MangaLens;
  setLanguage('vi');
  const box = overlay.editor(root, {
    bitmap: { width: 1000, height: 1000, close() {} },
    result: { regions, warnings: [] },
    font: () => 'sans', onApply() {}, onClose() {}, canDownload: () => true
  });
  const toast = box.querySelector('.ml-editor-side').querySelectorAll('p').at(-1);
  const layer = box.querySelector('.ml-regions');
  const add = box.querySelector('.ml-editor-actions').querySelectorAll('button')[0];
  const pointer = (type, x, y) => layer.dispatch(type, { button: 0, clientX: x, clientY: y, pointerId: 1, target: layer, preventDefault() {} });
  return { box, toast, layer, add, pointer, setLanguage, t, texts: context.MangaLensTexts };
}

const region = (id, x = 10) => ({ id, box: [x, 20, 100, 50], original: 'A', translated: 'B', background: '#ffffff', color: '#171717', paintBackground: true });

test('relabel shows the status of the last draw, also mid-gesture and at the 300-region limit', async t => {
  await t.test('during an add gesture the count stays that of the last draw', async () => {
    const h = await editorHarness([region('r1')]);
    const count = (lang, n) => h.texts[lang].textRegionCount.replace('{n}', String(n));
    assert.equal(h.toast.textContent, count('vi', 1), 'one region before the gesture');
    for (const cb of h.add.listeners.get('click') || []) cb({ preventDefault() {}, stopPropagation() {}, isTrusted: true });
    h.pointer('pointerdown', 500, 500);
    assert.equal(h.toast.textContent, count('vi', 1), 'the status waits for the gesture to end');
    h.setLanguage('en');
    h.box.relabel();
    assert.equal(h.toast.textContent, count('en', 1), 'relabel mid-gesture keeps the count of the last draw');
    const labels = () => JSON.stringify([h.box.getAttribute('aria-label'), h.box.querySelector('.ml-heading').textContent,
      ...h.box.querySelector('.ml-editor-actions').querySelectorAll('button').map(b => b.textContent),
      ...h.box.querySelector('.ml-region-list').querySelectorAll('button').map(b => b.getAttribute('aria-label'))]);
    const once = labels();
    assert.ok(once.includes(h.texts.en.editTextRegions), 'the labels are in English after relabel');
    h.box.relabel();
    assert.equal(h.toast.textContent, count('en', 1), 'relabel twice gives the same status');
    assert.equal(labels(), once, 'relabel twice gives the same labels');
    h.pointer('pointerup', 600, 600);
    assert.equal(h.toast.textContent, count('en', 2), 'the next draw shows the new count');
  });

  await t.test('the 300-region warning survives relabel', async () => {
    const h = await editorHarness(Array.from({ length: 300 }, (_, i) => region(`r${i}`, i % 900)));
    for (const cb of h.add.listeners.get('click') || []) cb({ preventDefault() {}, stopPropagation() {}, isTrusted: true });
    h.pointer('pointerdown', 500, 500);
    assert.equal(h.toast.textContent, h.texts.vi.most300TextRegions, 'the limit warning shows in Vietnamese');
    h.setLanguage('en');
    h.box.relabel();
    assert.equal(h.toast.textContent, h.texts.en.most300TextRegions, 'the limit warning shows in English after relabel');
  });
});

test('background.js gives every pairing refusal of its own a code', async () => {
  // Source-level: loading background.js needs the whole MV3 fake of
  // tests/extension.test.mjs and an app; the two refusals are local throws.
  const background = await rawSource('background.js');
  const confirm = background.slice(background.indexOf('async function confirmPairing'), background.indexOf('async function confirmPairing') + 3000);
  const format = confirm.indexOf("new AppError(t(PAIR_TEXT['pair-format']), 'pair-format')");
  const network = confirm.indexOf('await open(');
  const proof = confirm.indexOf("new AppError(t(PAIR_TEXT['pair-proof']), 'pair-proof')");
  assert.notEqual(format, -1, 'a bad code format throws pair-format');
  assert.ok(format < network, 'pair-format is thrown before any request');
  assert.ok(proof > network, 'pair-proof is thrown after the answer is checked');
  assert.match(background, /throw new AppError\(t\('extensionDoesNotMatchVersion'\), 'client-version'\)/, 'client-version keeps its code');
});
