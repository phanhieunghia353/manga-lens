/* Shared by the background, the content scripts and the extension pages. */
(() => {
  'use strict';
  const api = globalThis.browser || globalThis.chrome;

  // The codes the app accepts (crates/core/src/language.rs). The app owns the
  // two languages (crates/core/src/preferences.rs); this is the last copy it sent.
  const LANGUAGES = Object.freeze({
    ja: 'japanese', vi: 'vietnamese', en: 'english', ko: 'korean', zh: 'chinese',
    fr: 'french', de: 'german', es: 'spanish', th: 'thai', id: 'indonesian'
  });
  // Languages the app's text reader reads (crates/core/src/preferences.rs READABLE).
  const READABLE = Object.freeze(['ja']);
  const INTERFACES = Object.freeze(['vi', 'en']);
  const THEMES = Object.freeze(['auto', 'light', 'dark']);

  // Every text lives in the extension's own catalog, one file per language
  // (text/vi.js, text/en.js, loaded just before this file); the code names a
  // key. tests/extension-text.test.mjs checks both files have every key used.
  const TEXTS = Object.freeze({
    vi: globalThis.MangaLensTexts?.vi || {},
    en: globalThis.MangaLensTexts?.en || {}
  });

  let interfaceLanguage = 'vi';
  /** The interface language from now on: 'vi' or 'en'. */
  function setLanguage(code) { interfaceLanguage = code === 'en' ? 'en' : 'vi'; }
  /** The text of `key` in the interface language (Vietnamese when that
      language lacks it), with {name} filled from the own properties of
      `values`. A key no language has comes back as it is, unfilled. Never
      throws: a key or value that cannot become a string leaves its place as
      it was. */
  function t(key, values = {}) {
    let name;
    try { name = String(key); } catch { return ''; }
    const own = TEXTS[interfaceLanguage];
    const chosen = Object.hasOwn(own, name) ? own[name] : Object.hasOwn(TEXTS.vi, name) ? TEXTS.vi[name] : null;
    if (chosen === null) return name;
    const given = values !== null && typeof values === 'object' ? values : {};
    return chosen.replace(/\{(\w+)\}/g, (match, field) => {
      try { return Object.hasOwn(given, field) ? String(given[field]) : match; } catch { return match; }
    });
  }
  // A pairing refusal from the app, by its code, so a page can draw it in the
  // language of the moment (background.js, welcome.js).
  const PAIR_TEXT = Object.freeze({
    'pair-format': 'codeHas12LettersDigits',
    'pair-proof': 'couldNotVerifyAppOtherProgram',
    'pair-code': 'codeWrongSoAppEnded',
    'pair-old-code': 'codeBelongsOlderRequestType',
    'pair-stale': 'pairingRequestExpiredPressPair',
    'pairing-conflict': 'twoExtensionsAskedConnectSame',
    'pairing-locked': 'appPausedPairingAfterSeveral'
  });
  // A refusal the extension itself makes, drawn from its key too.
  const LOCAL_TEXT = Object.freeze({ 'client-version': 'extensionDoesNotMatchVersion' });
  /** A problem kept as { code, message }: a known code is drawn in the
   *  language of the moment; any other keeps the text it came with (the app
   *  wrote it in the language of the request). Never throws. */
  function problemText(problem) {
    try {
      if (!problem || typeof problem !== 'object') return '';
      const { code, message } = problem;
      if (typeof code === 'string' && Object.hasOwn(PAIR_TEXT, code)) return t(PAIR_TEXT[code]);
      if (typeof code === 'string' && Object.hasOwn(LOCAL_TEXT, code)) return t(LOCAL_TEXT[code]);
      return typeof message === 'string' ? message : '';
    } catch {
      return '';
    }
  }
  const languageName = code => t(LANGUAGES[code] || code);
  const FONTS = Object.freeze({
    sans: { label: 'fontSansSerif', css: 'sans-serif' },
    serif: { label: 'fontSerif', css: 'serif' },
    comic: { label: 'fontHandwritten', css: 'cursive' }
  });
  // interface and theme come from the app; languagesPending marks a
  // language change made while the app was closed, sent at the next contact.
  // Before the app has said anything, the interface follows the browser's own
  // language: Vietnamese for a Vietnamese browser, English for any other.
  const BROWSER_INTERFACE = (() => {
    const language = String(api?.i18n?.getUILanguage?.() || globalThis.navigator?.language || 'vi').toLowerCase();
    return language.startsWith('vi') ? 'vi' : 'en';
  })();
  // interfacePending: a language chosen on the welcome page, sent to the app
  // at the next contact (the app then shows it too).
  const DEFAULTS = Object.freeze({
    enabled: true,
    sourceLanguage: 'ja',
    targetLanguage: 'vi',
    fontFamily: 'sans',
    minWidth: 240,
    minHeight: 240,
    interface: BROWSER_INTERFACE,
    theme: 'auto',
    languagesPending: false,
    interfacePending: false,
    languagesAt: 0,
    interfaceAt: 0
  });
  const MIN_SIDE = 64, MAX_SIDE = 2000;

  const side = (value, fallback) => Number.isInteger(value) ? Math.max(MIN_SIDE, Math.min(MAX_SIDE, value)) : fallback;
  const stamp = value => Number.isSafeInteger(value) && value >= 0 ? value : 0;

  /** Known keys only, each checked; any unknown key is dropped. */
  function settings(raw = {}) {
    const sourceLanguage = READABLE.includes(raw.sourceLanguage) ? raw.sourceLanguage : DEFAULTS.sourceLanguage;
    const targetLanguage = Object.hasOwn(LANGUAGES, raw.targetLanguage) && raw.targetLanguage !== sourceLanguage
      ? raw.targetLanguage
      : DEFAULTS.targetLanguage;
    return {
      enabled: typeof raw.enabled === 'boolean' ? raw.enabled : DEFAULTS.enabled,
      sourceLanguage,
      targetLanguage,
      fontFamily: Object.hasOwn(FONTS, raw.fontFamily) ? raw.fontFamily : DEFAULTS.fontFamily,
      minWidth: side(raw.minWidth, DEFAULTS.minWidth),
      minHeight: side(raw.minHeight, DEFAULTS.minHeight),
      interface: INTERFACES.includes(raw.interface) ? raw.interface : DEFAULTS.interface,
      theme: THEMES.includes(raw.theme) ? raw.theme : DEFAULTS.theme,
      languagesPending: raw.languagesPending === true,
      interfacePending: raw.interfacePending === true,
      languagesAt: stamp(raw.languagesAt),
      interfaceAt: stamp(raw.interfaceAt)
    };
  }

  /** The interface language and light or dark of `settings` on `element`
      (a page's <html>, or the overlay's root inside its Shadow DOM). */
  function applyLook(settings, element) {
    setLanguage(settings.interface);
    element.lang = settings.interface;
    if (settings.theme === 'auto') delete element.dataset.theme;
    else element.dataset.theme = settings.theme;
  }

  /** An extension page in the interface language: every [data-i18n] text,
      [data-i18n-label] label and the title (<html data-title>), each from the
      catalog key on the node, so it can run again after a language change. */
  function translatePage(document) {
    for (const node of document.querySelectorAll('[data-i18n]'))
      if (node.dataset?.i18n) node.textContent = t(node.dataset.i18n);
    for (const node of document.querySelectorAll('[data-i18n-label]'))
      if (node.dataset?.i18nLabel) node.setAttribute('aria-label', t(node.dataset.i18nLabel));
    const title = document.documentElement?.dataset?.title;
    if (title) document.title = t(title);
  }

  async function loadSettings() {
    return settings((await api.storage.local.get('settings')).settings);
  }

  /** Saves at once (the design has no Save button). */
  async function saveSettings(change) {
    const next = settings({ ...await loadSettings(), ...change });
    await api.storage.local.set({ settings: next });
    return next;
  }

  /** A request to the background; its errors come back with the app's message. */
  async function message(type, payload = {}) {
    const response = await api.runtime.sendMessage({ type, ...payload });
    if (!response?.ok) {
      const error = new Error(response?.error || t('extensionWasJustUpdatedReload'));
      error.code = response?.code || 'extension';
      if (response && Object.hasOwn(response, 'translator'))
        error.translator = validateTranslator(response.translator);
      throw error;
    }
    return response.data;
  }

  /** Only the view returned by sealed health, with no other API settings. */
  function validateTranslator(value) {
    if (!value || typeof value !== 'object' || Array.isArray(value) || !Object.hasOwn(value, 'mode')) return null;
    const fields = Reflect.ownKeys(value).length;
    if (value.mode === 'local' && fields === 1) return value;
    if (value.mode !== 'api' || fields !== 2 || !Object.hasOwn(value, 'host')) return null;
    const { host } = value;
    if (typeof host !== 'string') return null;
    // An IPv6 literal comes bracketed, as the app's URL parser writes it (e.g. [::1]).
    const ipv6 = /^\[[0-9a-f:.]{2,45}\]$/i.test(host);
    return host.length > 0
      && host.length <= 2 * 253
      && [...host].length <= 253
      && (ipv6 || !/[\/:\s\p{White_Space}]/u.test(host))
      ? value
      : null;
  }

  function translatorLabel(view) {
    if (view?.mode === 'local') return t('translatingComputer');
    if (view?.mode === 'api') return t('translatingThroughApi', { host: view.host });
    return '';
  }

  // Loopback and private ranges (IPv4 literals, IPv6 literals, localhost names).
  // A name that resolves to such an address is not caught: only the name is seen.
  function isPrivateHost(hostname) {
    // A URL writes ::ffff:127.0.0.1 as ::ffff:7f00:1, and keeps a final dot.
    const host = hostname.replace(/^\[|\]$/g, '').toLowerCase().replace(/\.$/, '')
      .replace(
        /^::ffff:([0-9a-f]{1,4}):([0-9a-f]{1,4})$/,
        (_, high, low) => [high, low]
          .map(part => parseInt(part, 16))
          .map(part => `${part >> 8}.${part & 255}`)
          .join('.')
      );
    if (host === 'localhost' || host.endsWith('.localhost')) return true;
    const v4 = host.match(/^(?:::ffff:)?(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/);
    if (v4) {
      const [a, b] = [Number(v4[1]), Number(v4[2])];
      return a === 0 || a === 10 || a === 127
        || (a === 169 && b === 254)
        || (a === 172 && b >= 16 && b <= 31)
        || (a === 192 && b === 168)
        || (a === 100 && b >= 64 && b <= 127);
    }
    if (host.includes(':'))
      return host === '::' || host === '::1' || /^f[cd]/.test(host) || /^fe[89ab]/.test(host);
    return false;
  }

  const MAX_IMAGE = 20 * 1024 * 1024;
  // Pixels only. SVG is a document: the app does not read it, and its text must
  // not travel to a page through the background.
  const RASTER = Object.freeze([
    'image/png', 'image/jpeg', 'image/jpg', 'image/pjpeg', 'image/webp',
    'image/gif', 'image/avif', 'image/bmp', 'image/x-ms-bmp', 'image/apng',
    'image/jxl', 'image/x-icon', 'image/vnd.microsoft.icon'
  ]);
  const isRasterImage = mime => RASTER.includes(mime);
  /** The chunks of a response, at most 20 MB: refused as soon as it is known to be larger. */
  async function readLimited(response, tooLarge) {
    if (Number(response.headers.get('content-length')) > MAX_IMAGE) {
      await response.body?.cancel();
      throw tooLarge();
    }
    if (!response.body) return [];
    const reader = response.body.getReader(), chunks = [];
    let size = 0;
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) return chunks;
        size += value.byteLength;
        if (size > MAX_IMAGE) throw tooLarge();
        chunks.push(value);
      }
    } finally { await reader.cancel().catch(() => {}); }
  }

  globalThis.MangaLens = {
    api, LANGUAGES, READABLE, FONTS, DEFAULTS, MIN_SIDE, MAX_SIDE, TEXTS,
    PAIR_TEXT, problemText, t, setLanguage, languageName, applyLook,
    translatePage, settings, loadSettings, saveSettings, message,
    validateTranslator, translatorLabel, isPrivateHost, isRasterImage,
    readLimited
  };
})();
