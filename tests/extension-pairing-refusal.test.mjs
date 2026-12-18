import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import vm from 'node:vm';

const rawSource = file => readFile(new URL(`../extension/${file}`, import.meta.url), 'utf8');
const source = async file => file === 'common.js'
  ? (await Promise.all(['text/vi.js', 'text/en.js', 'common.js'].map(rawSource))).join('\n')
  : rawSource(file);
const flush = async (turns = 25) => { for (let i = 0; i < turns; i += 1) await new Promise(setImmediate); };

function deferred() {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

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

async function welcomeHarness(answers) {
  const [common, welcome] = await Promise.all([source('common.js'), rawSource('welcome.js')]);
  const { get, document } = pageDom();
  let settings = { interface: 'vi' };
  let onChanged = null;
  const intervals = [];
  const chrome = {
    storage: {
      local: { async get(key) { return key === 'settings' ? { settings } : {}; } },
      onChanged: { addListener(fn) { onChanged = fn; } }
    },
    runtime: {
      async sendMessage(msg) {
        const answer = answers[msg.type];
        return answer ? answer(msg) : { ok: true, data: {} };
      }
    }
  };
  const context = vm.createContext({ document, chrome, Intl, setInterval(fn) { intervals.push(fn); }, window: { close() {} } });
  vm.runInContext(common, context);
  vm.runInContext(welcome, context);
  await flush();
  return {
    get,
    texts: context.MangaLensTexts,
    PAIR_TEXT: context.MangaLens.PAIR_TEXT,
    async switchTo(lang) { settings = { interface: lang }; onChanged({ settings: {} }, 'local'); await flush(); },
    async submit(code) { get('pair-input').value = code; get('pair-form').listeners.get('submit')({ preventDefault() {} }); await flush(); },
    async poll() { for (const fn of intervals) fn(); await flush(); }
  };
}

const unpaired = () => ({ ok: true, data: { state: 'unpaired' } });
const never = () => new Promise(() => {});

test('popup keeps a format refusal while its pairing request stays the same', async t => {
  await t.test('keeps pair-format refusal and input across a language switch on the same request', async () => {
    const h = await popupHarness({
      STATUS: () => unpaired(),
      PAIR_START: () => ({ ok: true, data: { status: 'pending', expiresIn: 120, request: 'req-1' } }),
      PAIR_CONFIRM: () => ({ ok: false, code: 'pair-format', error: h.texts.vi[h.PAIR_TEXT['pair-format']] })
    });
    assert.equal(h.get('pair-form').hidden, false);
    await h.submit('12');
    assert.equal(h.get('notice-text').textContent, h.texts.vi.codeHas12LettersDigits);

    await h.switchTo('en');
    assert.equal(h.get('notice-text').textContent, h.texts.en.codeHas12LettersDigits);
    assert.equal(h.get('pair-form').hidden, false);
    assert.equal(h.get('pair-input').disabled, false);
    assert.equal(h.get('pair-submit').disabled, false);
    assert.equal(h.get('pair-input').value, '12');
  });

  await t.test('clears pair-format refusal and input when PAIR_START returns a new request', async () => {
    let request = 'req-1';
    const h = await popupHarness({
      STATUS: () => unpaired(),
      PAIR_START: () => ({ ok: true, data: { status: 'pending', expiresIn: 120, request } }),
      PAIR_CONFIRM: () => ({ ok: false, code: 'pair-format', error: h.texts.vi[h.PAIR_TEXT['pair-format']] })
    });
    await h.submit('12');
    assert.equal(h.get('notice-text').textContent, h.texts.vi.codeHas12LettersDigits);

    request = 'req-2';
    await h.switchTo('en');
    assert.equal(h.get('notice-text').textContent, h.texts.en.barTopMangaLensApp);
    assert.equal(h.get('pair-input').value, '');
  });

  await t.test('keeps pair-format refusal when language changes while PAIR_CONFIRM is pending', async () => {
    const confirmHold = deferred();
    const statusHold = deferred();
    let status = unpaired;
    const h = await popupHarness({
      STATUS: () => status(),
      PAIR_START: () => ({ ok: true, data: { status: 'pending', expiresIn: 120, request: 'req-1' } }),
      PAIR_CONFIRM: () => confirmHold.promise
    });
    assert.equal(h.get('pair-form').hidden, false);

    await h.submit('12');
    status = () => statusHold.promise;
    await h.switchTo('en');

    confirmHold.resolve({ ok: false, code: 'pair-format', error: h.texts.vi[h.PAIR_TEXT['pair-format']] });
    await flush();

    statusHold.resolve(unpaired());
    await flush();

    assert.equal(h.get('notice-text').textContent, h.texts.en.codeHas12LettersDigits);
    assert.equal(h.get('pair-input').value, '12');
  });
});

test('status error with a known code is drawn from the catalog in the current language', async t => {
  await t.test('popup draws client-version from catalog and updates on language switch', async () => {
    let status = () => ({ ok: true, data: { state: 'client-version', message: 'APP-SAID-THIS' } });
    const h = await popupHarness({
      STATUS: () => status()
    });
    assert.equal(h.get('notice-text').textContent, h.texts.vi.extensionDoesNotMatchVersion);
    assert.notEqual(h.get('notice-text').textContent, 'APP-SAID-THIS');

    status = never;
    await h.switchTo('en');
    assert.equal(h.get('notice-text').textContent, h.texts.en.extensionDoesNotMatchVersion);
  });

  await t.test('popup keeps message for a status state without a catalog entry', async () => {
    const h = await popupHarness({
      STATUS: () => ({ ok: true, data: { state: 'app-error', message: 'APP-SAID-THIS' } })
    });
    assert.equal(h.get('notice-text').textContent, 'APP-SAID-THIS');
  });

  await t.test('welcome draws client-version from catalog and keeps other status messages', async () => {
    let status = () => ({ ok: true, data: { state: 'client-version', message: 'APP-SAID-THIS' } });
    const h = await welcomeHarness({
      STATUS: () => status()
    });
    assert.equal(h.get('app-text').textContent, h.texts.vi.extensionDoesNotMatchVersion);

    status = never;
    await h.switchTo('en');
    assert.equal(h.get('app-text').textContent, h.texts.en.extensionDoesNotMatchVersion);

    const noApp = await welcomeHarness({
      STATUS: () => ({ ok: true, data: { state: 'no-app' } })
    });
    assert.equal(noApp.get('app-text').textContent, noApp.texts.vi.appWasNotFoundOpen);

    const withMsg = await welcomeHarness({
      STATUS: () => ({ ok: true, data: { state: 'app-error', message: 'APP-SAID-THIS' } })
    });
    assert.equal(withMsg.get('app-text').textContent, 'APP-SAID-THIS');

    const noMsg = await welcomeHarness({
      STATUS: () => ({ ok: true, data: { state: 'app-error' } })
    });
    assert.equal(noMsg.get('app-text').textContent, noMsg.texts.vi.unknownError);
  });
});

test('welcome page forgets a refusal once paired', async () => {
  let status = unpaired;
  let request = 'req-1';
  const h = await welcomeHarness({
    STATUS: () => status(),
    PAIR_START: () => ({ ok: true, data: { status: 'pending', expiresIn: 120, request } }),
    PAIR_CONFIRM: () => ({ ok: false, code: 'pair-code', error: h.texts.vi.codeWrongSoAppEnded })
  });
  assert.equal(h.get('pair-form').hidden, false);

  await h.submit('K7QM-4XPA-9RT2');
  assert.ok(h.get('pair-text').textContent.includes(h.texts.vi.codeWrongSoAppEnded));

  status = () => ({ ok: true, data: { state: 'connected', ready: true } });
  await h.poll();
  assert.equal(h.get('step-pair').dataset.state, 'done');

  status = unpaired;
  request = 'req-9';
  await h.poll();
  assert.equal(h.get('pair-text').textContent.includes(h.texts.vi.codeWrongSoAppEnded), false);
  assert.equal(h.get('pair-text').textContent.includes(h.texts.en.codeWrongSoAppEnded), false);
});

test('welcome page ignores pairing-conflict from an older PAIR_START after Retry and re-checks', async () => {
  const pairGates = [];
  const h = await welcomeHarness({
    STATUS: () => unpaired(),
    PAIR_START: () => {
      const g = deferred();
      pairGates.push(g);
      return g.promise;
    }
  });
  assert.equal(pairGates.length, 1);

  // User presses Retry while the initial PAIR_START is still in flight.
  h.get('retry').listeners.get('click')();
  await flush();

  // The older PAIR_START answers with pairing-conflict: must not enter conflict state,
  // and must issue one new PAIR_START after the older check finishes.
  pairGates[0].resolve({ ok: false, code: 'pairing-conflict', error: h.texts.vi.twoExtensionsAskedConnectSame });
  await flush();

  assert.equal(pairGates.length, 2);
  assert.equal(h.get('pair-text').textContent.includes(h.texts.vi.twoExtensionsAskedConnectSame), false);

  // A pairing-conflict answer to the PAIR_START sent after Retry still enters conflict state
  // and stops further PAIR_START calls until the next Retry.
  pairGates[1].resolve({ ok: false, code: 'pairing-conflict', error: h.texts.vi.twoExtensionsAskedConnectSame });
  await flush();

  assert.equal(h.get('pair-text').textContent.includes(h.texts.vi.twoExtensionsAskedConnectSame), true);
  assert.equal(h.get('pair-form').hidden, true);

  await h.poll();
  assert.equal(pairGates.length, 2);

  h.get('retry').listeners.get('click')();
  await flush();
  assert.equal(pairGates.length, 3);
  pairGates[2].resolve({ ok: true, data: { status: 'pending', expiresIn: 120, request: 'req-3' } });
  await flush();
  assert.equal(h.get('pair-form').hidden, false);
});
