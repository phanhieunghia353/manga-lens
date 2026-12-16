/* Service worker on Chromium, background scripts on Firefox. The only part of
   the extension that talks to the app (API v5). */
if (typeof importScripts === 'function') importScripts('text/vi.js', 'text/en.js', 'common.js');
(() => {
  'use strict';
  const {
    api,
    LANGUAGES,
    READABLE,
    FONTS,
    DEFAULTS,
    t,
    setLanguage,
    settings,
    loadSettings,
    isPrivateHost,
    isRasterImage,
    readLimited,
    validateTranslator
  } = MangaLens;
  const CLIENT = 'extension-v5';
  /** The language this extension reads its texts in, sent with every request
      to the app (`X-Manga-Language`): the app answers its texts in it. Read
      from storage each time, so a restarted worker never sends a stale one.
      Never throws: when the settings cannot be read the header is left out and
      the app answers in its own language, so a request (such as a DELETE after
      the page was left) is never held back by it. */
  const languageHeader = async () => {
    try {
      return { 'X-Manga-Language': (await loadSettings()).interface === 'en' ? 'en' : 'vi' };
    } catch {
      return {};
    }
  };
  const PORTS = Object.freeze([8767, 8768, 8769, 8770]);
  const owners = api.storage.session || api.storage.local;
  const extensionBase = api.runtime.getURL('');

  // ---- Who is who (crates/core/src/pairing.rs has the same functions) ----
  // This install's secret: 32 random bytes in extension storage that pages and
  // other extensions cannot read. The app keeps only its SHA-256, the client
  // key. Neither travels once paired: the app proves itself to a fresh nonce
  // before anything is sent, requests carry a tag, and every body and every
  // answer is encrypted (seal.rs has the same packets).
  const encoder = new TextEncoder();
  const toHex = buffer => [...new Uint8Array(buffer)].map(byte => byte.toString(16).padStart(2, '0')).join('');
  const randomHex = () => toHex(crypto.getRandomValues(new Uint8Array(32)));
  const randomHex16 = () => toHex(crypto.getRandomValues(new Uint8Array(16)));
  const hex64 = value => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value);
  const hex16 = value => typeof value === 'string' && /^[a-f0-9]{16}$/.test(value);
  const sha256 = async data => toHex(await crypto.subtle.digest('SHA-256', typeof data === 'string' ? encoder.encode(data) : data));
  async function sign(key, message) {
    const material = await crypto.subtle.importKey(
      'raw',
      encoder.encode(key),
      { name: 'HMAC', hash: 'SHA-256' },
      false,
      ['sign']
    );
    return toHex(await crypto.subtle.sign('HMAC', material, encoder.encode(message)));
  }
  /** Compares two proofs without stopping at the first difference. */
  function same(a, b) {
    if (typeof a !== 'string' || typeof b !== 'string' || a.length !== b.length) return false;
    let diff = 0;
    for (let i = 0; i < a.length; i++) diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
    return diff === 0;
  }
  const idOf = client => sign(client, 'manga-lens v4 id');
  const helloProof = async (client, nonce, session, port) =>
    sign(await sign(client, 'manga-lens v4 app'), `hello\n${nonce}\n${session}\n${port}`);
  const requestTag = async (client, method, path, session) =>
    sign(await sign(client, 'manga-lens v4 request'), `${method}\n${path}\n${session}`);
  // ---- Protocol v5: AES-256-GCM, one key per direction and app session ----
  // Packet: 12-byte random nonce, then ciphertext and its 16-byte tag. The
  // associated data binds a request to its method, path and session, and an
  // answer to the request's tag and its HTTP status.
  const fromHex = hex => new Uint8Array(hex.match(/../g).map(byte => parseInt(byte, 16)));
  const sealKey = async (client, label, session) =>
    crypto.subtle.importKey(
      'raw',
      fromHex(await sign(client, `${label}\n${session}`)),
      'AES-GCM',
      false,
      ['encrypt', 'decrypt']
    );
  const requestKey = (client, session) => sealKey(client, 'manga-lens v5 seal request', session);
  const replyKey = (client, session) => sealKey(client, 'manga-lens v5 seal reply', session);
  /** `nonce` is given only by the shared test vectors: it must never repeat. */
  async function sealPacket(key, aad, plain, nonce = crypto.getRandomValues(new Uint8Array(12))) {
    const body = new Uint8Array(
      await crypto.subtle.encrypt(
        { name: 'AES-GCM', iv: nonce, additionalData: encoder.encode(aad) },
        key,
        plain
      )
    );
    const packet = new Uint8Array(12 + body.length);
    packet.set(nonce);
    packet.set(body, 12);
    return packet;
  }
  /** The plaintext of a packet; throws on any packet that does not open. */
  async function openPacket(key, aad, packet) {
    const bytes = new Uint8Array(packet);
    if (bytes.length < 28) throw new Error('short packet');
    return new Uint8Array(
      await crypto.subtle.decrypt(
        { name: 'AES-GCM', iv: bytes.subarray(0, 12), additionalData: encoder.encode(aad) },
        key,
        bytes.subarray(12)
      )
    );
  }
  const pairKey = (client, code) => sign(client, `manga-lens v4 pair\n${code}`);
  const pairClientProof = async (client, code, nonce, session) =>
    sign(await pairKey(client, code), `client\n${nonce}\n${session}`);
  const pairAppProof = async (client, code, nonce, session) => sign(await pairKey(client, code), `app\n${nonce}\n${session}`);

  /** The paired secret's client key and name, or null before the first pairing. */
  async function identity() {
    const { secret } = await api.storage.local.get('secret');
    if (!hex64(secret)) return null;
    const client = await sha256(secret);
    return { client, id: await idOf(client) };
  }

  class AppError extends Error {
    constructor(message, code, status = null) {
      super(message);
      this.code = code;
      this.status = status;
    }
  }
  const noApp = () => new AppError(t('appNotFoundOpenManga'), 'no-app');
  // The app is not there to take a language change; the change waits for it.
  const UNREACHABLE = Object.freeze(['no-app', 'many', 'not-paired', 'client-version', 'unverified']);

  const unverified = () => new AppError(t('couldNotVerifyMangaLens'), 'unverified');

  /** A request to the app found by discover() (`app.base`, `app.sessionId`,
      `app.me`): tagged, its body sealed, and its answer counts only when it
      opens with this browser's key for this request and its status. */
  async function call(app, route, method = 'GET', body, { beforeSend } = {}) {
    const tag = await requestTag(app.me.client, method, route, app.sessionId);
    const language = await languageHeader();
    const packet = body === undefined ? undefined
      : await sealPacket(
        await requestKey(app.me.client, app.sessionId),
        `${method}\n${route}\n${app.sessionId}`,
        encoder.encode(JSON.stringify(body))
      );
    if (beforeSend) {
      const finalCheck = await beforeSend();
      if (typeof finalCheck === 'function') finalCheck();
    }
    let response, bytes;
    try {
      response = await fetch(app.base + route, {
        method,
        headers: {
          'X-Manga-Client': CLIENT,
          ...language,
          'X-Manga-Id': app.me.id,
          'X-Manga-Auth': tag,
          ...(packet ? { 'Content-Type': 'application/octet-stream' } : {})
        },
        body: packet,
        signal: AbortSignal.timeout(route === '/v5/jobs' ? 60000 : 10000),
        cache: 'no-store', credentials: 'omit', redirect: 'error'
      });
      bytes = await response.arrayBuffer();
    } catch { throw noApp(); }
    // Does not open: the app restarted (a new session) or something else answers here.
    let plain;
    try {
      plain = await openPacket(
        await replyKey(app.me.client, app.sessionId),
        `reply\n${tag}\n${response.status}`,
        bytes
      );
    } catch {
      throw unverified();
    }
    let data = null;
    try { data = JSON.parse(new TextDecoder().decode(plain)); } catch { /* checked below */ }
    if (!response.ok)
      throw new AppError(
        data?.error || t('appAnsweredHttpError', { status: response.status }),
        data?.code || 'http',
        response.status
      );
    if (!data) throw new AppError(t('appReturnedInvalidData'), 'invalid');
    return data;
  }

  /** Open routes (hello, pairing): plain JSON, checked by the caller. */
  async function open(base, route, method, headers) {
    const language = await languageHeader();
    let response;
    try {
      response = await fetch(base + route, {
        method,
        headers: { 'X-Manga-Client': CLIENT, ...language, ...headers },
        signal: AbortSignal.timeout(10000),
        cache: 'no-store',
        credentials: 'omit',
        redirect: 'error'
      });
    } catch { throw noApp(); }
    const data = await response.json().catch(() => null);
    if (!response.ok)
      throw new AppError(
        data?.error || t('appAnsweredHttpError', { status: response.status }),
        data?.code || 'http',
        response.status
      );
    if (!data) throw new AppError(t('appReturnedInvalidData'), 'invalid');
    return data;
  }

  const hex32 = value => typeof value === 'string' && /^[a-f0-9]{32}$/.test(value);
  const isHealth = h =>
    h?.service === 'manga-lens'
    && h.apiVersion === 5
    && hex32(h.installationId)
    && hex32(h.sessionId)
    && typeof h.ready === 'boolean';
  const PAIR_ERRORS = Object.freeze(['client-version']);

  /** One port, with a fresh nonce and no secret: an app that proves it knows
      this browser, one that does not (yet), a version mismatch, or nothing. */
  async function probe(port, me) {
    const base = `http://127.0.0.1:${port}`, nonce = randomHex();
    try {
      const language = await languageHeader();
      const response = await fetch(base + '/v5/hello', {
        headers: {
          'X-Manga-Client': CLIENT,
          ...language,
          'X-Manga-Nonce': nonce,
          ...(me ? { 'X-Manga-Id': me.id } : {})
        },
        signal: AbortSignal.timeout(1500), cache: 'no-store', credentials: 'omit', redirect: 'error'
      });
      const data = await response.json().catch(() => null);
      if (
        response.ok
        && data?.service === 'manga-lens'
        && data.apiVersion === 5
        && typeof data.sessionId === 'string'
        && data.sessionId.length <= 64
        && data.port === port
      ) {
        // The port is in the proof: an app on another port cannot answer for this one.
        const verified = Boolean(me)
          && data.paired === true
          && same(data.proof, await helloProof(me.client, nonce, data.sessionId, port));
        return { base, port, sessionId: data.sessionId, verified };
      }
      if (response.status === 403 && PAIR_ERRORS.includes(data?.code)) return { base, port, code: data.code };
    } catch { /* nothing on this port */ }
    return null;
  }

  /** The one app on this machine that proves it knows this browser.
      `allowUnpaired` returns the only app answering, for the popup to pair
      with. Every contact with a paired app brings the preferences in line. */
  async function discover(allowUnpaired = false) {
    const me = await identity();
    const found = (await Promise.all(PORTS.map(port => probe(port, me)))).filter(Boolean);
    const verified = found.filter(app => app.verified);
    if (verified.length > 1) throw new AppError(t('severalMangaLensAppsOpen'), 'many');
    if (verified.length === 1) {
      // Anything else answering on the other ports cannot prove itself, and is ignored.
      const app = { ...verified[0], me, healthSeq: ++prefSeq };
      app.health = await call(app, '/v5/health');
      if (!isHealth(app.health) || app.health.sessionId !== app.sessionId) throw unverified();
      app.health.translator = validateTranslator(app.health.translator);
      await syncPreferences(app);
      return app;
    }
    if (!found.length) throw noApp();
    const mismatch = found.find(app => app.code);
    if (mismatch && found.length === 1) throw new AppError(t('extensionDoesNotMatchVersion'), mismatch.code);
    // Pairing needs exactly one app answering: with two, the user cannot tell
    // which one shows the code.
    if (found.length > 1) throw new AppError(t('severalMangaLensAppsOpen'), 'many');
    if (allowUnpaired) return { ...found[0], code: 'not-paired' };
    throw new AppError(t('browserNotPairedAppOpen'), 'not-paired');
  }

  /** Serializes async turns; a failed turn rejects only its own caller. */
  function makeQueue() {
    let turn = Promise.resolve();
    return step => {
      const run = turn.then(step);
      turn = run.then(() => undefined, () => undefined);
      return run;
    };
  }
  const settingsTurn = makeQueue();
  const prefsTurn = makeQueue();
  const readSettings = () => settingsTurn(loadSettings);
  function updateSettings(build) {
    return settingsTurn(async () => {
      const current = await loadSettings();
      const change = build(current);
      if (!change) return current;
      const next = settings({ ...current, ...change });
      await api.storage.local.set({ settings: next });
      return next;
    });
  }

  // The app owns the preferences (crates/core/src/preferences.rs). The
  // extension keeps the last copy, so pages draw in the right language and
  // colors while the app is closed.
  const fromApp = shared => ({
    sourceLanguage: shared.source,
    targetLanguage: shared.target,
    interface: shared.interface,
    theme: shared.theme,
    languagesPending: false,
    interfacePending: false
  });
  const isShared = value => Boolean(value && typeof value === 'object'
    && READABLE.includes(value.source)
    && Object.hasOwn(LANGUAGES, value.target)
    && value.target !== value.source
    && ['vi', 'en'].includes(value.interface)
    && ['auto', 'light', 'dark'].includes(value.theme)
    && Number.isSafeInteger(value.revision) && value.revision >= 0);

  // Watermark of the latest adopted app preferences in this worker's lifetime:
  // `seq` is taken before every GET health and PUT so an older reply never
  // overwrites a newer one, even across an app restart (new sessionId).
  let prefSeq = 0;
  let prefMark = null;
  // Refusals by group and click time, kept until the call that made that
  // click reads its own (a later refusal of the same group never replaces it).
  const refusals = new Map();
  const REFUSALS_KEPT = 32;
  function keepRefusal(group, stamp, error) {
    refusals.set(`${group}:${stamp}`, { message: error.message, code: error.code });
    while (refusals.size > REFUSALS_KEPT) refusals.delete(refusals.keys().next().value);
  }
  function takeRefusal(group, stamp) {
    const key = `${group}:${stamp}`;
    const refusal = refusals.get(key);
    refusals.delete(key);
    return refusal;
  }
  const REFUSED_PREFS = Object.freeze(['preferences-future', 'language', 'preferences', 'input']);
  const MAX_FUTURE_MS = 120_000;
  const isStamp = value => Number.isSafeInteger(value) && value >= 0;
  const changedAtOf = shared => {
    const stamps = shared?.changedAt;
    if (!stamps || typeof stamps !== 'object' || Array.isArray(stamps)) return null;
    if (!isStamp(stamps.languages) || !isStamp(stamps.interface)) return null;
    return { languages: stamps.languages, interface: stamps.interface };
  };
  function validateIntentAt(at) {
    if (!Number.isSafeInteger(at) || at <= 0 || at > Date.now() + MAX_FUTURE_MS) {
      throw new AppError(t('invalidAction'), 'action');
    }
    return at;
  }

  function newerPreferences(sessionId, revision, seq) {
    if (!prefMark) return true;
    if (sessionId === prefMark.sessionId) return revision >= prefMark.revision;
    return seq > prefMark.seq;
  }

  function matchesSentIntent(current, sent) {
    if (!sent) return false;
    if (sent.group === 'languages') {
      if (!current.languagesPending) return false;
      if (sent.localStamp > 0) return current.languagesAt === sent.localStamp;
      return current.languagesAt === 0
        && current.sourceLanguage === sent.body.source
        && current.targetLanguage === sent.body.target;
    }
    if (sent.group === 'interface') {
      if (!current.interfacePending) return false;
      if (sent.localStamp > 0) return current.interfaceAt === sent.localStamp;
      return current.interfaceAt === 0 && current.interface === sent.body.interface;
    }
    return false;
  }

  function shouldTakeGroup(current, group, stamps, sent) {
    const pending = group === 'languages' ? current.languagesPending : current.interfacePending;
    if (!pending) return true;
    const at = group === 'languages' ? current.languagesAt : current.interfaceAt;
    if (stamps !== null && at > 0 && stamps[group] >= at) return true;
    if (!sent || sent.group !== group) return false;
    if (!matchesSentIntent(current, sent)) return false;
    if (sent.refused) return true;
    return stamps === null || at === 0;
  }

  /** The app refused `sent`: its pending flag clears and the refused value is
      never kept (a job would carry it). The group goes back to `fallback`, the
      last snapshot the app gave, when there is one. */
  function refusedChange(current, sent, fallback) {
    const isLanguages = sent.group === 'languages';
    const change = { [isLanguages ? 'languagesPending' : 'interfacePending']: false };
    // A click time later than this clock (refused as preferences-future) must
    // not stay as the group's mark: every later click would look older.
    const atKey = isLanguages ? 'languagesAt' : 'interfaceAt';
    if (current[atKey] > Date.now()) change[atKey] = Date.now();
    if (isShared(fallback)) {
      if (isLanguages) Object.assign(change, { sourceLanguage: fallback.source, targetLanguage: fallback.target });
      else change.interface = fallback.interface;
    }
    return settings({ ...current, ...change });
  }
  function clearRefusedPending(sent, fallback = null) {
    return settingsTurn(async () => {
      const current = await loadSettings();
      if (!matchesSentIntent(current, sent)) return current;
      const key = sent.group === 'languages' ? 'languagesPending' : 'interfacePending';
      if (!current[key]) return current;
      const next = refusedChange(current, sent, fallback);
      await api.storage.local.set({ settings: next });
      return next;
    });
  }

  /** Adopts an app snapshot inside `settingsTurn`, keeping any group whose
      local pending choice is newer than what the app has settled. */
  function adopt(shared, sessionId, seq, sent = null) {
    if (!isShared(shared)) return sent?.refused ? clearRefusedPending(sent) : readSettings();
    const stamps = changedAtOf(shared);
    return settingsTurn(async () => {
      const current = await loadSettings();
      if (!newerPreferences(sessionId, shared.revision, seq)) {
        if (sent?.refused && matchesSentIntent(current, sent)) {
          const key = sent.group === 'languages' ? 'languagesPending' : 'interfacePending';
          if (current[key]) {
            const next = refusedChange(current, sent, shared);
            await api.storage.local.set({ settings: next });
            return next;
          }
        }
        return current;
      }
      const takeLanguages = shouldTakeGroup(current, 'languages', stamps, sent);
      const takeInterface = shouldTakeGroup(current, 'interface', stamps, sent);
      const change = {
        ...(takeLanguages ? { sourceLanguage: shared.source, targetLanguage: shared.target, languagesPending: false } : {}),
        ...(takeInterface ? { interface: shared.interface, interfacePending: false } : {}),
        theme: shared.theme
      };
      const next = settings({ ...current, ...change });
      const changed = Object.keys(next).some(key => current[key] !== next[key]);
      if (changed) await api.storage.local.set({ settings: next });
      prefMark = {
        sessionId,
        revision: shared.revision,
        seq: prefMark && prefMark.sessionId === sessionId ? Math.max(prefMark.seq, seq) : seq
      };
      return changed ? next : current;
    });
  }

  /** A change made while the app was closed goes to the app first, one group
      per PUT (languages, then interface); otherwise the app's copy wins.
      Serialized so two PUTs never fly at once. */
  function syncPreferences(app) {
    return prefsTurn(async () => {
      const supportsStamps = changedAtOf(app.health.preferences) !== null;
      const current = await readSettings();
      if (!current.languagesPending && !current.interfacePending) {
        return adopt(app.health.preferences, app.sessionId, app.healthSeq, null);
      }
      const groups = [];
      if (current.languagesPending) {
        const stamped = supportsStamps && current.languagesAt > 0;
        groups.push({
          group: 'languages',
          localStamp: current.languagesAt,
          body: {
            source: current.sourceLanguage,
            target: current.targetLanguage,
            ...(stamped ? { languagesAt: current.languagesAt } : {})
          }
        });
      }
      if (current.interfacePending) {
        const stamped = supportsStamps && current.interfaceAt > 0;
        groups.push({
          group: 'interface',
          localStamp: current.interfaceAt,
          body: {
            interface: current.interface,
            ...(stamped ? { interfaceAt: current.interfaceAt } : {})
          }
        });
      }
      let latest = current;
      let snapshot = app.health.preferences, snapshotSeq = app.healthSeq;
      for (const item of groups) {
        const putSeq = ++prefSeq;
        let updated;
        try {
          updated = await call(app, '/v5/preferences', 'PUT', item.body);
        } catch (error) {
          if (UNREACHABLE.includes(error.code)) throw error;
          if (error.status === 400 && REFUSED_PREFS.includes(error.code)) {
            // Reconcile refusals against a fresh authenticated snapshot, never the pre-PUT health.
            keepRefusal(item.group, item.localStamp, error);
            const getSeq = ++prefSeq;
            let fresh;
            try {
              fresh = await call(app, '/v5/preferences', 'GET');
            } catch (getError) {
              latest = await clearRefusedPending(item, snapshot);
              if (UNREACHABLE.includes(getError.code)) throw getError;
              continue;
            }
            if (isShared(fresh)) {
              snapshot = fresh;
              snapshotSeq = getSeq;
              app.health.preferences = fresh;
              latest = await adopt(fresh, app.sessionId, getSeq, { ...item, refused: true });
            } else {
              latest = await clearRefusedPending(item, snapshot);
            }
            continue;
          }
          // Temporary error (408, 500, ...): keep the pending flag for the next contact.
          latest = await adopt(snapshot, app.sessionId, snapshotSeq, null);
          continue;
        }
        if (isShared(updated)) {
          snapshot = updated;
          snapshotSeq = putSeq;
          app.health.preferences = updated;
        }
        latest = await adopt(updated, app.sessionId, putSeq, item);
      }
      return latest;
    });
  }

  /** Popup: the comic's language and the target. Kept and marked pending, then
      sent; it stays pending when the app cannot take it now. */
  async function setLanguages(message) {
    const { sourceLanguage, targetLanguage } = message;
    if (
      !READABLE.includes(sourceLanguage)
      || !Object.hasOwn(LANGUAGES, targetLanguage)
      || targetLanguage === sourceLanguage
    ) {
      throw new AppError(t('invalidAction'), 'action');
    }
    const at = validateIntentAt(message.at);
    let accepted = false;
    const saved = await updateSettings(current => {
      if (at <= current.languagesAt) return null;
      accepted = true;
      return { sourceLanguage, targetLanguage, languagesPending: true, languagesAt: at };
    });
    if (!accepted) return saved;
    try {
      await discover();
    } catch (error) {
      if (!UNREACHABLE.includes(error.code)) throw error;
    }
    const refusal = takeRefusal('languages', at);
    if (refusal) {
      throw new AppError(refusal.message, refusal.code || 'preferences');
    }
    return readSettings();
  }

  /** Welcome page: the interface language, before or after the app is found.
      Kept at once (the page turns), sent to the app when it can take it. */
  async function setInterface(message) {
    if (!['vi', 'en'].includes(message.interface)) throw new AppError(t('invalidAction'), 'action');
    const at = validateIntentAt(message.at);
    let accepted = false;
    const saved = await updateSettings(current => {
      if (at <= current.interfaceAt) return null;
      accepted = true;
      return { interface: message.interface, interfacePending: true, interfaceAt: at };
    });
    if (!accepted) return saved;
    setLanguage(saved.interface);
    try {
      await discover();
    } catch (error) {
      if (!UNREACHABLE.includes(error.code)) throw error;
    }
    const refusal = takeRefusal('interface', at);
    if (refusal) {
      throw new AppError(refusal.message, refusal.code || 'preferences');
    }
    return readSettings();
  }

  /** Extension pages (popup, options): browser-only settings written through the
      same queue as preference sync so concurrent edits never overwrite each other. */
  function setSettings(message) {
    const change = message?.change;
    if (!change || typeof change !== 'object' || Array.isArray(change)) {
      throw new AppError(t('invalidAction'), 'action');
    }
    const patch = {};
    for (const key of Reflect.ownKeys(change)) {
      const value = change[key];
      if (key === 'enabled') {
        if (typeof value !== 'boolean') throw new AppError(t('invalidAction'), 'action');
        patch.enabled = value;
      } else if (key === 'minWidth' || key === 'minHeight') {
        if (!Number.isInteger(value)) throw new AppError(t('invalidAction'), 'action');
        patch[key] = value;
      } else if (key === 'fontFamily') {
        if (typeof value !== 'string' || !Object.hasOwn(FONTS, value)) throw new AppError(t('invalidAction'), 'action');
        patch.fontFamily = value;
      } else {
        throw new AppError(t('invalidAction'), 'action');
      }
    }
    return updateSettings(() => (Object.keys(patch).length ? patch : null));
  }

  /** Any page that becomes visible: bring the copy in line if the app is there. */
  async function sync() {
    try { await discover(); } catch { /* the app is closed: the kept copy stands */ }
    return readSettings();
  }

  async function status(allowUnpaired = true) {
    try {
      const app = await discover(allowUnpaired);
      if (app.code === 'not-paired') return { state: 'unpaired' };
      return { state: 'connected', ready: app.health.ready, version: app.health.version, translator: app.health.translator };
    } catch (error) {
      return { state: error.code, message: error.message };
    }
  }

  // ---- Pairing: the app shows a code in its window; the user types it here ----
  // One candidate secret per {session, base}: kept across code expiry (no timer
  // renewal that could conflict with ourselves), and never reused once a confirm
  // has been sent with an unknown outcome (`confirming: true`).
  const PAIRING = 'pairing';
  async function cleanStalePairing() {
    try {
      const { secret } = await api.storage.local.get('secret');
      if (!hex64(secret)) return;
      const { [PAIRING]: pairing } = await api.storage.local.get(PAIRING);
      if (pairing?.secret === secret) await api.storage.local.remove(PAIRING);
    } catch { /* retried on next pairing turn */ }
  }
  async function candidate(fresh, session, base) {
    const { pairing } = await api.storage.local.get(PAIRING);
    if (
      !fresh
      && hex64(pairing?.secret)
      && pairing.session === session
      && pairing.base === base
      && pairing.confirming === false
    ) return pairing.secret;
    const secret = randomHex();
    await api.storage.local.set({ [PAIRING]: { secret, session, base, confirming: false } });
    return secret;
  }

  // Pairing answers in this page's language: a browser not paired yet has not
  // taken the app's language, and the app writes its own messages in it.
  const { PAIR_TEXT } = MangaLens;
  const pairError = error =>
    Object.hasOwn(PAIR_TEXT, error.code) ? new AppError(t(PAIR_TEXT[error.code]), error.code) : error;

  // Pairing steps run one after another, from every page of this browser (the
  // popup and the welcome page share this worker). Each step looks for the app
  // again once its turn comes, so a step queued behind a pairing that just
  // succeeded finds this browser paired and asks for nothing, so concurrent
  // checks cannot ask the app for a new code while a typed code is being sent.
  const inTurn = makeQueue();

  /** Popup and welcome page: ask the app to show a code. */
  const pairStart = message => inTurn(() => startPairing(message));
  async function startPairing(message) {
    await cleanStalePairing();
    const app = await discover(true);
    if (app.code !== 'not-paired') return { status: 'paired' };
    let answer = await askApp(app, message?.fresh === true);
    if (answer.status === 'paired') {
      // The app has paired a key this browser never kept (it stopped between
      // the app's answer and saving the secret). Without the app's proof that
      // key is of no use: drop it and ask with a new one, once.
      answer = await askApp(app, true);
      if (answer.status === 'paired') throw unverified();
    }
    // A waiting request always carries its id: without it no
    // code could be confirmed, so this is an app of another version.
    if (answer.status === 'pending' && !hex16(answer.request)) {
      throw new AppError(t('extensionDoesNotMatchVersion'), 'client-version');
    }
    return {
      status: answer.status === 'pending' ? 'pending' : 'unknown',
      expiresIn: answer.expiresIn,
      ...(hex16(answer.request) ? { request: answer.request } : {})
    };
  }

  async function askApp(app, fresh) {
    const key = await sha256(await candidate(fresh, app.sessionId, app.base));
    return open(app.base, '/v5/pair/start', 'POST', { 'X-Manga-Key': key })
      .catch(error => { throw pairError(error); });
  }

  // The code the app shows: 12 letters with no 0, 1, I or O (pairing.rs
  // CODE_ALPHABET), shown in groups of four. Typed in any case, with spaces or
  // dashes; anything else is refused here and costs no try in the app.
  const CODE = /^[23456789ABCDEFGHJKLMNPQRSTUVWXYZ]{12}$/;
  const normalCode = typed => String(typed ?? '').toUpperCase().replace(/[\s-]/g, '');

  /** Popup and welcome page: the code the user typed from the app window. */
  const pairConfirm = message => inTurn(() => confirmPairing(message));
  async function confirmPairing(message) {
    await cleanStalePairing();
    const code = normalCode(message?.code);
    if (!CODE.test(code)) throw new AppError(t(PAIR_TEXT['pair-format']), 'pair-format');
    const app = await discover(true);
    if (app.code !== 'not-paired') return { status: 'paired' };
    const { pairing } = await api.storage.local.get(PAIRING);
    const request = message?.request;
    if (
      !hex16(request)
      || !hex64(pairing?.secret)
      || pairing.confirming !== false
      || pairing.session !== app.sessionId
      || pairing.base !== app.base
    ) {
      throw new AppError(t(PAIR_TEXT['pair-stale']), 'pair-stale');
    }
    // Persist confirming: true before sending so an unknown outcome never lets
    // any tab offer a key the app may have paired.
    await api.storage.local.set({
      [PAIRING]: { secret: pairing.secret, session: pairing.session, base: pairing.base, confirming: true }
    });
    const key = await sha256(pairing.secret), nonce = randomHex();
    let answer;
    try {
      answer = await open(app.base, '/v5/pair/confirm', 'POST', {
        'X-Manga-Key': key,
        'X-Manga-Nonce': nonce,
        'X-Manga-Pair-Proof': await pairClientProof(key, code, nonce, app.sessionId),
        'X-Manga-Pair-Request': request
      });
    } catch (error) {
      if (error.code === 'pair-old-code' && error.status === 409) {
        // The app checked no code and paired nothing; keep the candidate.
        await api.storage.local.set({
          [PAIRING]: { secret: pairing.secret, session: pairing.session, base: pairing.base, confirming: false }
        });
      } else if (['pair-code', 'pair-stale'].includes(error.code)) {
        // A wrong or stale code ends this request; the next one starts afresh.
        await api.storage.local.remove(PAIRING);
      }
      throw pairError(error);
    }
    if (answer.status !== 'paired' || !same(answer.proof, await pairAppProof(key, code, nonce, app.sessionId))) {
      throw new AppError(t(PAIR_TEXT['pair-proof']), 'pair-proof');
    }
    await api.storage.local.set({ secret: pairing.secret });
    try { await api.storage.local.remove(PAIRING); }
    catch { /* stale candidate matching stored secret is cleaned on the next pairing turn */ }
    return { status: 'paired' };
  }

  // ---- No request of the background to this machine or the local network ----
  // The browser itself blocks them, before they are sent and at every
  // redirect: session rules apply to requests outside any tab, so pages in
  // the user's own network keep loading. The app's ports are
  // the one exception. Session rules end with the browser, so they are set on
  // every start, and no image is read until they are in place.
  const PRIVATE_ADDRESS = '^https?://(localhost|[^/:?#]*\\.localhost|127\\.|10\\.|0\\.|169\\.254\\.|192\\.168\\.|172\\.(1[6-9]|2[0-9]|3[01])\\.|100\\.(6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\\.|\\[)';
  const APP_ADDRESS = '^http://127\\.0\\.0\\.1:(876[7-9]|8770)/';
  const GUARD = Object.freeze([
    { id: 1, priority: 1, action: { type: 'block' }, condition: { regexFilter: PRIVATE_ADDRESS, tabIds: [-1] } },
    { id: 2, priority: 2, action: { type: 'allow' }, condition: { regexFilter: APP_ADDRESS, tabIds: [-1] } }
  ]);
  const guarded = (async () => {
    try {
      await api.declarativeNetRequest.updateSessionRules({
        removeRuleIds: GUARD.map(rule => rule.id),
        addRules: GUARD
      });
      return true;
    } catch { return false; }
  })();

  /** Reads an image with the page's cookies. Never from this machine or the
      local network: an image of a page in the user's own network is read by
      the page's content script instead (content.js readHere). */
  async function fetchImage(url) {
    const target = new URL(url);
    if (!['http:', 'https:'].includes(target.protocol)) throw new AppError(t('imageAddressCannotRead'), 'image');
    if (!(await guarded)) throw new AppError(t('extensionCouldNotTurnIts'), 'image-guard');
    const allowed = address => !isPrivateHost(new URL(address).hostname);
    if (!allowed(target.href)) throw new AppError(t('pagePointsImageLocalNetwork'), 'image');
    const response = await fetch(
      target.href,
      { credentials: 'include', signal: AbortSignal.timeout(20000), cache: 'default' }
    );
    // fetch follows only http(s) redirects; the final address is checked as well.
    if (!['http:', 'https:'].includes(new URL(response.url).protocol) || !allowed(response.url)) {
      await response.body?.cancel();
      throw new AppError(t('imageRedirectsLocalNetworkExtension'), 'image');
    }
    if (!response.ok) throw new AppError(t('couldNotLoadImageHttp', { status: response.status }), 'image');
    const mime = (response.headers.get('content-type') || '').split(';')[0].trim().toLowerCase();
    if (!isRasterImage(mime)) {
      await response.body?.cancel();
      throw new AppError(t('addressDoesNotReturnImage'), 'image');
    }
    const chunks = await readLimited(response, () => new AppError(t('imageLargerThan20Mb'), 'image'));
    const size = chunks.reduce((total, chunk) => total + chunk.byteLength, 0);
    const bytes = new Uint8Array(size);
    let offset = 0;
    for (const chunk of chunks) {
      bytes.set(chunk, offset);
      offset += chunk.length;
    }
    let binary = '';
    for (let i = 0; i < bytes.length; i += 32768) binary += String.fromCharCode(...bytes.subarray(i, i + 32768));
    return { image: `data:${mime};base64,${btoa(binary)}` };
  }

  // Each session entry has its own key so concurrent updates never clobber one
  // another: job:<id>, left:<tabId>:<frameId>:<page>, closed:<tabId>,
  // stop:<tabId>, stopRequest:<tabId>, cancel:<tabId>:<frameId>:<page>:<submission>,
  // cancelJob:<id>, frame:<tabId>:<frameId>.
  const JOB_PREFIX = 'job:';
  const LEFT_PREFIX = 'left:';
  const CLOSED_PREFIX = 'closed:';
  const STOP_PREFIX = 'stop:';
  const STOP_REQUEST_PREFIX = 'stopRequest:';
  const CANCEL_PREFIX = 'cancel:';
  const CANCEL_JOB_PREFIX = 'cancelJob:';
  const FRAME_PREFIX = 'frame:';
  const MARK_TTL = 5 * 60 * 1000;
  const WHO_TIMEOUT_MS = 2000;
  const FRAME_REPLY_MS = 5000;
  const MAX_VISIBLE = 40;
  const JOB_ID = /^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$/;
  const leftKey = (tabId, frameId, page) => `${LEFT_PREFIX}${tabId}:${frameId}:${page}`;
  const closedKey = tabId => `${CLOSED_PREFIX}${tabId}`;
  const stopKey = tabId => `${STOP_PREFIX}${tabId}`;
  const stopRequestKey = tabId => `${STOP_REQUEST_PREFIX}${tabId}`;
  // A request not yet turned into a pending stop mark (see advanceStopGen).
  const isOpenStopRequest = record => Boolean(record) && !validStopGen(record.consumedGen);
  const cancelKey = (tabId, frameId, page, submission) =>
    `${CANCEL_PREFIX}${tabId}:${frameId}:${page}:${submission}`;
  const cancelJobKey = id => `${CANCEL_JOB_PREFIX}${id}`;
  const frameKey = (tabId, frameId) => `${FRAME_PREFIX}${tabId}:${frameId}`;
  // Synchronous in-memory mirrors for the final check immediately before fetch():
  // storage marks still persist across service worker restarts.
  const closedTabs = new Set();
  const leftPages = new Set();
  const stopGens = new Map();
  // Synchronous receipt counter of valid popup STOP_ALL commands per tab, so an
  // in-flight TRANSLATE_VISIBLE stops sending to further frames immediately.
  const stopReceipts = new Map();
  // Synchronous pending STOP_ALL tokens per tab: active from receipt until the
  // queued STOP_ALL turn advances stopGen, blocking any earlier-turn CREATE_JOB.
  // If a Stop fails before committing a new gen, failedPendingStops keeps the
  // barrier closed until a later Stop succeeds (or the tab closes).
  const pendingStops = new Map();
  const failedPendingStops = new Set();
  const stopRequestTurns = new Map();
  // Synchronous in-memory cancellations for CREATE_JOB submissions not yet given a job ID.
  const cancelledSubmissions = new Map();
  const leftTag = (tabId, frameId, page) => `${tabId}:${frameId}:${page}`;
  const submissionTag = (tabId, frameId, page, submission) => `${tabId}:${frameId}:${page}:${submission}`;
  const stopBarrierTripped = (tabId, receipt) =>
    closedTabs.has(tabId) || (receipt !== undefined && (stopReceipts.get(tabId) || 0) > receipt);
  function addPendingStop(tabId) {
    const token = Symbol('stop');
    let set = pendingStops.get(tabId);
    if (!set) {
      set = new Set();
      pendingStops.set(tabId, set);
    }
    set.add(token);
    return token;
  }
  function releasePendingStop(tabId, token) {
    const set = pendingStops.get(tabId);
    if (!set) return;
    set.delete(token);
    if (!set.size) pendingStops.delete(tabId);
  }
  function commitPendingStop(tabId, token) {
    releasePendingStop(tabId, token);
    failedPendingStops.delete(tabId);
  }
  function failPendingStopIfActive(tabId, token) {
    const set = pendingStops.get(tabId);
    if (!set || !set.has(token)) return;
    set.delete(token);
    if (!set.size) pendingStops.delete(tabId);
    if (!closedTabs.has(tabId)) failedPendingStops.add(tabId);
  }
  const hasPendingStop = tabId => (pendingStops.get(tabId)?.size || 0) > 0 || failedPendingStops.has(tabId);
  function stopRequestTurnFor(tabId) {
    let queue = stopRequestTurns.get(tabId);
    if (!queue) {
      queue = makeQueue();
      stopRequestTurns.set(tabId, queue);
    }
    return queue;
  }
  function writeStopRequest(tabId) {
    const id = randomHex16();
    stopRequestTurnFor(tabId)(async () => {
      if (closedTabs.has(tabId)) return;
      const key = stopRequestKey(tabId);
      await owners.set({ [key]: { at: Date.now(), id } });
      if (closedTabs.has(tabId)) {
        const current = (await owners.get(key))[key];
        if (current?.id === id) await owners.remove(key).catch(() => {});
      }
    }).catch(() => {});
    return id;
  }
  function clearStopRequest(tabId, expectedId) {
    return stopRequestTurnFor(tabId)(async () => {
      const key = stopRequestKey(tabId);
      const current = (await owners.get(key))[key];
      if (!current || current.id !== expectedId) return;
      await owners.remove(key);
    }).catch(() => {});
  }
  function pruneCancelledSubmissions(now = Date.now()) {
    for (const [key, entry] of cancelledSubmissions) {
      if (now - entry.at >= MARK_TTL) cancelledSubmissions.delete(key);
    }
  }
  function clearCancelledSubmissionsForTab(tabId) {
    for (const [key, entry] of cancelledSubmissions) {
      if (entry.tabId === tabId) cancelledSubmissions.delete(key);
    }
  }
  function clearCancelledSubmissionsForPage(tabId, frameId, page) {
    for (const [key, entry] of cancelledSubmissions) {
      if (entry.tabId === tabId && entry.frameId === frameId && entry.page === page)
        cancelledSubmissions.delete(key);
    }
  }
  function noteStopGenInMemory(tabId, gen) {
    if (validTabId(tabId) && !closedTabs.has(tabId) && validStopGen(gen) && gen > (stopGens.get(tabId) || 0)) {
      stopGens.set(tabId, gen);
    }
  }
  const frameTurns = new Map();
  function frameTurnFor(tabId) {
    let queue = frameTurns.get(tabId);
    if (!queue) {
      queue = makeQueue();
      frameTurns.set(tabId, queue);
    }
    return queue;
  }
  const validTabId = value => Number.isSafeInteger(value) && value >= 0;
  const validSince = value => typeof value === 'number' && Number.isFinite(value) && value > 0;
  const validStopGen = value => Number.isSafeInteger(value) && value >= 0;
  const stopGenOf = mark => (Number.isSafeInteger(mark?.gen) && mark.gen > 0 ? mark.gen : 0);
  const stoppedError = gen => {
    const error = new AppError(t('noTaskPageWasFound'), 'stopped');
    error.stopGen = gen;
    return error;
  };
  const markActive = (mark, now = Date.now()) =>
    Boolean(mark && typeof mark.at === 'number' && Number.isFinite(mark.at) && now - mark.at < MARK_TTL);
  const noPage = () => new AppError(t('pageCannotTranslatedOpenComic'), 'no-page');
  class FrameError extends Error {
    constructor(code) {
      super(code);
      this.code = code;
    }
  }

  async function readAllOwners() {
    const all = await owners.get(null);
    return all && typeof all === 'object' ? all : {};
  }

  const markAt = (now = Date.now()) => ({ at: now });

  async function pruneMarks(now = Date.now()) {
    const all = await readAllOwners();
    const expired = [];
    for (const [key, value] of Object.entries(all)) {
      if (
        !key.startsWith(LEFT_PREFIX)
        && !key.startsWith(CLOSED_PREFIX)
        && !key.startsWith(CANCEL_PREFIX)
        && !key.startsWith(CANCEL_JOB_PREFIX)
      ) continue;
      if (!markActive(value, now)) expired.push(key);
    }
    if (expired.length) await Promise.allSettled(expired.map(key => owners.remove(key)));
  }

  async function recordMark(key, now = Date.now()) {
    await owners.set({ [key]: markAt(now) });
    await pruneMarks(now).catch(() => {});
  }

  async function readStopMark(tabId) {
    const key = stopKey(tabId);
    if (startupPending) {
      const reqKey = stopRequestKey(tabId);
      const [sRes, rRes] = await Promise.all([owners.get(key), owners.get(reqKey)]);
      const mark = sRes?.[key];
      return { gen: stopGenOf(mark), pending: mark?.pending === true, requested: isOpenStopRequest(rRes?.[reqKey]) };
    }
    const mark = (await owners.get(key))[key];
    return { gen: stopGenOf(mark), pending: mark?.pending === true, requested: false };
  }

  async function currentStopGen(tabId) {
    const { gen: storedGen } = await readStopMark(tabId);
    return Math.max(storedGen, stopGens.get(tabId) || 0);
  }

  async function advanceStopGen(tabId, onCommitted = null, stopRequestId = undefined) {
    const key = stopKey(tabId);
    const storedGen = stopGenOf((await owners.get(key))[key]);
    const next = Math.max(storedGen, stopGens.get(tabId) || 0) + 1;
    // Commit to memory synchronously before awaiting storage so any in-flight
    // createJob finishing its storage reads sees the new gen before fetch().
    noteStopGenInMemory(tabId, next);
    // The durable request of this Stop becomes the pending mark in ONE write
    // serialized on the tab's stop-request queue, preserving its id so a later
    // cleanup never deletes a newer Stop request.
    await stopRequestTurnFor(tabId)(async () => {
      const values = { [key]: { gen: next, pending: true } };
      const srKey = stopRequestKey(tabId);
      const currentReq = (await owners.get(srKey))[srKey];
      if (currentReq && currentReq.id === stopRequestId) {
        values[srKey] = {
          at: Date.now(),
          ...(currentReq.id !== undefined ? { id: currentReq.id } : {}),
          consumedGen: next
        };
      }
      await owners.set(values);
    });
    onCommitted?.(next);
    try {
      const cKey = closedKey(tabId);
      if (closedTabs.has(tabId) || markActive((await owners.get(cKey))[cKey]))
        await owners.remove(key).catch(() => {});
    } catch { /* ignore cleanup error after committing gen */ }
    return next;
  }

  async function clearPendingStop(tabId, gen) {
    if (!Number.isSafeInteger(gen) || gen <= 0) return;
    const key = stopKey(tabId), cKey = closedKey(tabId);
    const [sRes, cRes] = await Promise.all([owners.get(key), owners.get(cKey)]);
    const current = sRes[key];
    if (stopGenOf(current) !== gen) return;
    if (markActive(cRes[cKey])) {
      await owners.remove(key).catch(() => {});
      return;
    }
    if (current.pending !== false) {
      await owners.set({ [key]: { gen, pending: false } });
      try {
        if (markActive((await owners.get(cKey))[cKey])) await owners.remove(key).catch(() => {});
      } catch { /* ignore cleanup error after clearing pending */ }
    }
  }

  async function leavePage(tabId, frameId, page, onlyIfRegistered = false) {
    // Write the leave mark first so an in-flight createJob or a restarted
    // worker sees it even if removal or job cancellation is interrupted.
    // When the page itself sends LEAVE (onlyIfRegistered === false), commit
    // the mark immediately outside frameTurnFor(tabId) so a slow WHO in the
    // same tab never delays blocking an in-flight createJob.
    let markedAt = null;
    let markError = null;
    if (!onlyIfRegistered) {
      leftPages.add(leftTag(tabId, frameId, page));
      clearCancelledSubmissionsForPage(tabId, frameId, page);
      markedAt = Date.now();
      try {
        await owners.set({ [leftKey(tabId, frameId, page)]: markAt(markedAt) });
      } catch (error) {
        markError = error;
      }
    }
    let left = !onlyIfRegistered;
    try {
      left = await frameTurnFor(tabId)(async () => {
        const fKey = frameKey(tabId, frameId);
        const current = (await owners.get(fKey))[fKey];
        const matches = current?.page === page;
        if (onlyIfRegistered && !matches) return false;
        const now = markedAt ?? Date.now();
        if (onlyIfRegistered) {
          leftPages.add(leftTag(tabId, frameId, page));
          clearCancelledSubmissionsForPage(tabId, frameId, page);
          try {
            await owners.set({ [leftKey(tabId, frameId, page)]: markAt(now) });
          } catch (error) {
            markError = error;
          }
        }
        if (matches) await owners.remove(fKey).catch(() => {});
        await pruneMarks(now).catch(() => {});
        return true;
      });
    } catch (error) {
      if (!markError) markError = error;
      if (onlyIfRegistered) throw markError;
    }
    if (!left) return;
    await cancelMatchingJobs(owner => owner?.tabId === tabId && owner?.frameId === frameId && owner?.page === page);
    if (markError) throw markError;
  }

  const cancellingJobs = new Map();
  function cancelOwnedJob(key, owner, me) {
    const inflight = cancellingJobs.get(key);
    if (inflight) return inflight;
    const run = (async () => {
      const id = key.slice(JOB_PREFIX.length);
      try {
        if (me && owner?.base && owner?.sessionId && JOB_ID.test(id)) {
          await call({ base: owner.base, sessionId: owner.sessionId, me }, `/v5/jobs/${id}`, 'DELETE');
        }
      } catch {
        // The page or tab is gone; the app may already be closed or have finished the job.
      } finally {
        await owners.remove(key).catch(() => {});
        if (JOB_ID.test(id)) await owners.remove(cancelJobKey(id)).catch(() => {});
        cancellingJobs.delete(key);
      }
    })();
    cancellingJobs.set(key, run);
    return run;
  }

  async function cancelMatchingJobs(predicate) {
    const all = await readAllOwners();
    const matches = [];
    for (const [key, value] of Object.entries(all)) {
      if (key.startsWith(JOB_PREFIX) && predicate(value)) matches.push([key, value]);
    }
    if (!matches.length) return;
    const me = await identity().catch(() => null);
    await Promise.allSettled(matches.map(([key, owner]) => cancelOwnedJob(key, owner, me)));
  }

  async function frameState(tabId, frameId, page) {
    if (!hex32(page)) return 'page-left';
    const now = Date.now();
    const cKey = closedKey(tabId), lKey = leftKey(tabId, frameId, page), fKey = frameKey(tabId, frameId);
    const [cRes, lRes, fRes] = await Promise.all([owners.get(cKey), owners.get(lKey), owners.get(fKey)]);
    if (markActive(cRes[cKey], now) || markActive(lRes[lKey], now)) return 'page-left';
    const frame = fRes[fKey];
    if (!frame || !hex32(frame.page)) return 'unregistered';
    return frame.page === page ? 'ok' : 'page-left';
  }

  async function isJobStopped(owner) {
    if (!validStopGen(owner?.stopGen)) return false;
    return (await readStopMark(owner.tabId)).gen > owner.stopGen;
  }

  async function isJobCancelled(owner, id = null) {
    if (id && JOB_ID.test(id)) {
      const jKey = cancelJobKey(id);
      if (markActive((await owners.get(jKey))[jKey])) return true;
    }
    if (
      !validTabId(owner?.tabId)
      || !Number.isInteger(owner?.frameId)
      || !hex32(owner?.page)
      || !hex32(owner?.submission)
    ) {
      return false;
    }
    const key = cancelKey(owner.tabId, owner.frameId, owner.page, owner.submission);
    return markActive((await owners.get(key))[key]);
  }

  async function runStopAll(tabId, { stopToken = null, stopRequestId = undefined } = {}) {
    try {
      // Advance the tab's stop generation first (updating memory before writing
      // storage) so any in-flight createJob or worker restart sees it immediately.
      const stopGen = await advanceStopGen(tabId, () => {
        if (stopToken) commitPendingStop(tabId, stopToken);
      }, stopRequestId).catch(() => null);
      const hadOwnedJobs = await countOwnedJobs(tabId).catch(() => 0);
      await broadcastStop(tabId, stopGen);
      await cancelMatchingJobs(
        owner => owner?.tabId === tabId
          && (stopGen === null || !validStopGen(owner.stopGen) || owner.stopGen < stopGen)
      ).catch(() => {});
      if (stopGen !== null) {
        await clearPendingStop(tabId, stopGen).catch(() => {});
        await clearStopRequest(tabId, stopRequestId);
      }
      return { stopGen, hadOwnedJobs };
    } finally {
      if (stopToken) failPendingStopIfActive(tabId, stopToken);
    }
  }

  async function resumePendingStop(tabId, gen, isTabGone) {
    const key = stopKey(tabId), cKey = closedKey(tabId);
    const [sRes, cRes] = await Promise.all([owners.get(key), owners.get(cKey)]);
    const current = sRes[key];
    if (!current || current.pending !== true || stopGenOf(current) !== gen) return;
    if (markActive(cRes[cKey]) || await isTabGone(tabId)) {
      const latest = (await owners.get(key))[key];
      if (latest && stopGenOf(latest) === gen) await owners.remove(key).catch(() => {});
      return;
    }
    await broadcastStop(tabId, gen);
    await cancelMatchingJobs(owner => owner?.tabId === tabId && validStopGen(owner.stopGen) && owner.stopGen < gen);
    await clearPendingStop(tabId, gen);
  }

  async function replayStopRequest(tabId, isTabGone, stopToken, expectedId) {
    try {
      const srKey = stopRequestKey(tabId), cKey = closedKey(tabId);
      const [srRes, cRes] = await Promise.all([owners.get(srKey), owners.get(cKey)]);
      const record = srRes?.[srKey];
      if (!record || record.id !== expectedId) {
        if (stopToken) releasePendingStop(tabId, stopToken);
        return;
      }
      // Already turned into stop:<tab> {gen, pending}: resumePendingStop finishes it.
      if (!isOpenStopRequest(record)) {
        noteStopGenInMemory(tabId, record.consumedGen);
        if (stopToken) releasePendingStop(tabId, stopToken);
        await clearStopRequest(tabId, expectedId);
        return;
      }
      if (closedTabs.has(tabId) || markActive(cRes[cKey]) || await isTabGone(tabId)) {
        if (stopToken) releasePendingStop(tabId, stopToken);
        await clearStopRequest(tabId, expectedId);
        return;
      }
      await runStopAll(tabId, { stopToken, stopRequestId: expectedId });
    } finally {
      if (stopToken) failPendingStopIfActive(tabId, stopToken);
    }
  }

  /** Resumes interrupted STOP_ALL marks and orphan job cleanup after a service
      worker restart: replays any pending stop:<tabId> or durable stopRequest:<tabId>
      through the tab's queue (or removes it if the tab closed), and cancels any
      stored job whose frame registration is missing or no longer matches owner.page,
      whose page/tab already left, whose submission was cancelled, whose tab was
      stopped after the job's stop generation, or whose tab no longer exists. */
  async function sweepOrphanJobs() {
    let all = {};
    const pendingStopsOnDisk = [];
    const stopRequestsOnDisk = [];
    const hasTabsGet = typeof api.tabs?.get === 'function';
    const tabGone = new Map();
    const isTabGone = tabId => {
      if (!hasTabsGet) return Promise.resolve(false);
      if (!tabGone.has(tabId)) {
        tabGone.set(tabId, (async () => {
          try { return !(await api.tabs.get(tabId)); } catch { return true; }
        })());
      }
      return tabGone.get(tabId);
    };
    const pendingTasks = [];
    try {
      all = await readAllOwners();
      for (const [key, value] of Object.entries(all)) {
        if (key.startsWith(STOP_PREFIX)) {
          const raw = key.slice(STOP_PREFIX.length);
          if (!/^(0|[1-9]\d*)$/.test(raw)) continue;
          const tabId = Number(raw);
          if (!validTabId(tabId)) continue;
          const gen = stopGenOf(value);
          if (gen > 0) noteStopGenInMemory(tabId, gen);
          if (value?.pending === true && gen > 0) pendingStopsOnDisk.push({ tabId, gen });
        } else if (key.startsWith(STOP_REQUEST_PREFIX)) {
          const raw = key.slice(STOP_REQUEST_PREFIX.length);
          if (!/^(0|[1-9]\d*)$/.test(raw)) continue;
          const tabId = Number(raw);
          if (!validTabId(tabId)) continue;
          stopRequestsOnDisk.push({ tabId, open: isOpenStopRequest(value), id: value?.id });
        }
      }
      for (const { tabId, gen } of pendingStopsOnDisk) {
        pendingTasks.push(pageTurnFor(tabId)(() => resumePendingStop(tabId, gen, isTabGone)).catch(() => {}));
      }
      for (const { tabId, open, id } of stopRequestsOnDisk) {
        const stopToken = open ? addPendingStop(tabId) : null;
        pendingTasks.push(pageTurnFor(tabId)(() => replayStopRequest(tabId, isTabGone, stopToken, id)).catch(() => {}));
      }
    } finally {
      startupPending = false;
      for (const item of queuedBeforeStartup.splice(0)) {
        pageTurnFor(item.tabId)(item.step).then(item.resolve, item.reject);
      }
    }
    const candidates = [];
    for (const [key, value] of Object.entries(all)) {
      if (!key.startsWith(JOB_PREFIX)) continue;
      if (!value || typeof value !== 'object' || !Number.isInteger(value.tabId) || !Number.isInteger(value.frameId)) continue;
      candidates.push([key, value]);
    }
    if (candidates.length) {
      const orphans = [];
      await Promise.allSettled(candidates.map(async ([key, owner]) => {
        const id = key.slice(JOB_PREFIX.length);
        if ((await frameState(owner.tabId, owner.frameId, owner.page)) !== 'ok'
          || await isJobStopped(owner)
          || await isJobCancelled(owner, id)
          || await isTabGone(owner.tabId)) {
          orphans.push([key, owner]);
        }
      }));
      if (orphans.length) {
        const me = await identity().catch(() => null);
        await Promise.allSettled(orphans.map(([key, owner]) => cancelOwnedJob(key, owner, me)));
      }
    }
    if (pendingTasks.length) await Promise.allSettled(pendingTasks);
  }

  /** Asks the frame's currently routed document for its page token, bounded by
      WHO_TIMEOUT_MS so an unresponsive frame never stalls frameTurnFor(tabId). */
  async function askFramePage(tabId, frameId) {
    if (typeof api.tabs?.sendMessage !== 'function') return { status: 'error' };
    let timer = null;
    let ask;
    try {
      ask = Promise.resolve(api.tabs.sendMessage(tabId, { type: 'PAGE', action: 'WHO' }, { frameId }))
        .then(
          reply => (hex32(reply?.page) ? { status: 'reply', page: reply.page } : { status: 'error' }),
          () => ({ status: 'error' })
        );
    } catch {
      return { status: 'error' };
    }
    try {
      const timeout = new Promise(resolve => {
        timer = setTimeout(() => resolve({ status: 'timeout' }), WHO_TIMEOUT_MS);
      });
      return await Promise.race([ask, timeout]);
    } finally {
      if (timer !== null) clearTimeout(timer);
    }
  }

  // A job belongs to the tab, frame, document and page that created it, in one app session.
  function ownerKey(id) {
    if (!JOB_ID.test(id || '')) throw new AppError(t('invalidTaskId'), 'job');
    return `${JOB_PREFIX}${id}`;
  }
  async function ownedJob(message, sender) {
    if (!hex32(message?.page)) throw new AppError(t('invalidAction'), 'action');
    const key = ownerKey(message.id), owner = (await owners.get(key))[key];
    if (!owner || owner.tabId !== sender.tab.id || owner.frameId !== sender.frameId
      || (owner.documentId && owner.documentId !== sender.documentId)
      || owner.page !== message.page) {
      throw new AppError(t('noTaskPageWasFound'), 'job');
    }
    return owner;
  }

  async function registerFrame(message, sender) {
    if (!hex32(message?.page) || !validSince(message?.since)) throw new AppError(t('invalidAction'), 'action');
    const tabId = sender.tab.id, frameId = sender.frameId, page = message.page, since = message.since;
    const fKey = frameKey(tabId, frameId), cKey = closedKey(tabId), lKey = leftKey(tabId, frameId, page);
    const outcome = await frameTurnFor(tabId)(async () => {
      const [fRes, cRes, lRes] = await Promise.all([owners.get(fKey), owners.get(cKey), owners.get(lKey)]);
      const now = Date.now();
      if (
        closedTabs.has(tabId)
        || leftPages.has(leftTag(tabId, frameId, page))
        || markActive(cRes[cKey], now)
        || markActive(lRes[lKey], now)
      ) {
        // Sender's page or tab already left: keep current registration untouched,
        // write no marks for other pages, skip WHO, and cancel only sender's jobs.
        return { cancelPage: page, rejected: true };
      }
      const prev = fRes[fKey];
      const prevPage = hex32(prev?.page) ? prev.page : null;
      const prevSince = validSince(prev?.since) ? prev.since : 0;
      if (prevPage && prevPage !== page) {
        const who = await askFramePage(tabId, frameId);
        if (who.status === 'timeout') {
          throw new AppError(t('pageCannotTranslatedOpenComic'), 'unverified-frame');
        }
        const live = who.status === 'reply' ? who.page : null;
        const stale = live ? live !== page : since <= prevSince;
        if (stale) {
          // Late FRAME from an earlier page: keep the newer registration untouched,
          // mark this stale page left, reject with page-left, and cancel only its own jobs.
          leftPages.add(leftTag(tabId, frameId, page));
          clearCancelledSubmissionsForPage(tabId, frameId, page);
          await recordMark(lKey);
          return { cancelPage: page, rejected: true };
        }
      }
      const writeAt = Date.now();
      const replaced = Boolean(prevPage && prevPage !== page);
      const nextFrame = { page, since: prevPage === page ? Math.max(prevSince, since) : since };
      if (replaced) {
        // Write the replaced page's leave mark and the new registration together so a
        // worker stop right after this write never leaves the new page blocked.
        leftPages.add(leftTag(tabId, frameId, prevPage));
        clearCancelledSubmissionsForPage(tabId, frameId, prevPage);
        await owners.set({ [leftKey(tabId, frameId, prevPage)]: markAt(writeAt), [fKey]: nextFrame });
        await pruneMarks(writeAt).catch(() => {});
      } else {
        await owners.set({ [fKey]: nextFrame });
      }
      return { cancelPage: replaced ? prevPage : null, rejected: false };
    });
    if (outcome.cancelPage) {
      await cancelMatchingJobs(
        owner => owner?.tabId === tabId && owner?.frameId === frameId && owner?.page === outcome.cancelPage
      );
    }
    if (outcome.rejected) {
      throw new AppError(t('noTaskPageWasFound'), 'page-left');
    }
    const { gen: stopGen } = await readStopMark(tabId);
    return { stopGen };
  }

  async function beginTurn(sender) {
    if (!validTabId(sender.tab?.id)) throw new AppError(t('invalidRequestSource'), 'sender');
    return { stopGen: await currentStopGen(sender.tab.id) };
  }

  async function cancelSubmission(message, sender) {
    if (!hex32(message?.submission) || !hex32(message?.page) || !validTabId(sender.tab?.id)) {
      throw new AppError(t('invalidAction'), 'action');
    }
    const tabId = sender.tab.id, frameId = sender.frameId, page = message.page, submission = message.submission;
    const documentId = sender.documentId || null;
    const now = Date.now();
    // Record synchronously before any await so an in-flight createJob's final check before fetch() sees it immediately.
    pruneCancelledSubmissions(now);
    cancelledSubmissions.set(
      submissionTag(tabId, frameId, page, submission),
      { tabId, frameId, page, documentId, at: now }
    );
    let markError = null;
    try {
      await recordMark(cancelKey(tabId, frameId, page, submission), now);
    } catch (error) {
      markError = error;
    }
    await cancelMatchingJobs(owner => owner?.tabId === tabId
      && owner?.frameId === frameId
      && (!owner.documentId || owner.documentId === sender.documentId)
      && owner?.page === page
      && owner?.submission === submission);
    if (markError) throw markError;
    return {};
  }

  async function leaveFrame(message, sender) {
    if (!hex32(message?.page)) throw new AppError(t('invalidAction'), 'action');
    await leavePage(sender.tab.id, sender.frameId, message.page, false);
    return {};
  }

  async function tabRemoved(tabId) {
    if (!validTabId(tabId)) return;
    // Record synchronously before any await so an in-flight createJob never POSTs.
    closedTabs.add(tabId);
    stopGens.delete(tabId);
    stopReceipts.delete(tabId);
    pendingStops.delete(tabId);
    failedPendingStops.delete(tabId);
    clearCancelledSubmissionsForTab(tabId);
    // Drop the tab's PAGE queue entry right away; any turns already queued keep their own chain reference.
    pageTurns.delete(tabId);
    // Write the closed mark immediately (outside any frame queue) so any in-flight
    // createJob sees it right away and never POSTs to the app.
    let markError = null;
    try {
      await recordMark(closedKey(tabId));
    } catch (error) {
      markError = error;
    }
    const tabStopReqTurn = stopRequestTurnFor(tabId);
    stopRequestTurns.delete(tabId);
    try {
      await tabStopReqTurn(() => owners.remove(stopRequestKey(tabId)).catch(() => {}));
    } catch { /* ignore */ }
    // Grab the tab's frame queue before dropping its Map entry so any registerFrame
    // that started before closed:<tab> was committed finishes before cleanup removes frame:<tab>:*.
    const tabFrameTurn = frameTurnFor(tabId);
    frameTurns.delete(tabId);
    try {
      await tabFrameTurn(async () => {
        const all = await readAllOwners();
        const framePrefix = `${FRAME_PREFIX}${tabId}:`;
        const stale = Object.keys(all).filter(key => key.startsWith(framePrefix));
        const sKey = stopKey(tabId);
        if (Object.hasOwn(all, sKey)) stale.push(sKey);
        if (stale.length) await Promise.allSettled(stale.map(key => owners.remove(key)));
      });
    } catch (error) {
      if (!markError) markError = error;
    }
    await cancelMatchingJobs(owner => owner?.tabId === tabId);
    if (markError) throw markError;
  }

  async function createJob(message, sender) {
    let posted = false;
    try {
      // Capture what was shown at the click, before discovery or any other await.
      const translator = validateTranslator(message.translator);
      const page = message?.page;
      const stopGen = message?.stopGen;
      const rawSubmission = message?.submission;
      if (!hex32(page) || !validStopGen(stopGen) || (rawSubmission !== undefined && !hex32(rawSubmission))) {
        throw new AppError(t('invalidAction'), 'action');
      }
      const submission = rawSubmission ?? null;
      const senderDocId = sender.documentId || null;
      const isSubmissionCancelled = () => {
        if (!submission) return false;
        const entry = cancelledSubmissions.get(submissionTag(sender.tab.id, sender.frameId, page, submission));
        return Boolean(entry && entry.documentId === senderDocId);
      };
      const checkMemory = () => {
        if (closedTabs.has(sender.tab.id) || leftPages.has(leftTag(sender.tab.id, sender.frameId, page))) {
          throw new AppError(t('noTaskPageWasFound'), 'page-left');
        }
        if (isSubmissionCancelled()) {
          throw new AppError(t('noTaskPageWasFound'), 'cancelled');
        }
        const memStopGen = stopGens.get(sender.tab.id) || 0;
        if (memStopGen > stopGen) throw stoppedError(memStopGen);
        if (hasPendingStop(sender.tab.id)) throw stoppedError(Math.max(memStopGen, stopGen) + 1);
      };
      // Refuse jobs belonging to a translation turn started before the tab's latest STOP_ALL.
      checkMemory();
      const initialStop = await readStopMark(sender.tab.id);
      if (initialStop.gen > stopGen) throw stoppedError(initialStop.gen);
      if (initialStop.requested) throw stoppedError(Math.max(initialStop.gen, stopGen) + 1);
      const requireRegistered = async () => {
        const state = await frameState(sender.tab.id, sender.frameId, page);
        if (state === 'page-left') throw new AppError(t('noTaskPageWasFound'), 'page-left');
        if (state === 'unregistered') throw new AppError(t('pageCannotTranslatedOpenComic'), 'unregistered');
        checkMemory();
      };
      const checkPrePost = async () => {
        const [state, stop] = await Promise.all([
          frameState(sender.tab.id, sender.frameId, page),
          readStopMark(sender.tab.id)
        ]);
        if (state === 'page-left') throw new AppError(t('noTaskPageWasFound'), 'page-left');
        if (state === 'unregistered') throw new AppError(t('pageCannotTranslatedOpenComic'), 'unregistered');
        if (stop.gen > stopGen) throw stoppedError(stop.gen);
        if (stop.requested) throw stoppedError(Math.max(stop.gen, stopGen) + 1);
        checkMemory();
        // Returned to call() so it runs synchronously in the same turn right before fetch().
        return checkMemory;
      };
      await requireRegistered();
      const app = await discover();
      if (!app.health.ready) throw new AppError(t('modelsNotReadyOpenManga'), 'not-ready');
      if (!translator || !app.health.translator) {
        const error = new AppError(t('appsTranslationMethodUnknownCheck'), 'translator-unknown');
        error.translator = app.health.translator;
        throw error;
      }
      const { sourceLanguage, targetLanguage } = await readSettings();
      await checkPrePost();
      let job;
      try {
        job = await call(
          app,
          '/v5/jobs',
          'POST',
          {
            image: message.image,
            sourceLanguage,
            targetLanguage,
            bypassCache: message.bypassCache === true,
            translator
          },
          { beforeSend: checkPrePost }
        );
      } catch (error) {
        if (error.code === 'translator-changed') {
          error.translator = await discover().then(next => next.health.translator, () => null);
        }
        throw error;
      }
      posted = true;
      const key = ownerKey(job.id);
      const owner = {
        tabId: sender.tab.id, frameId: sender.frameId, documentId: senderDocId, page,
        base: app.base, sessionId: app.sessionId, stopGen,
        ...(submission ? { submission } : {})
      };
      let postState, postStop;
      try {
        // Write the owner before re-checking leave/close/stop/cancel marks so concurrent LEAVE/onRemoved/STOP_ALL/CANCEL_SUBMISSION cannot miss it.
        await owners.set({ [key]: owner });
        [postState, postStop] = await Promise.all([
          frameState(sender.tab.id, sender.frameId, page),
          readStopMark(sender.tab.id)
        ]);
      } catch (error) {
        await cancelOwnedJob(key, owner, app.me);
        throw error;
      }
      const memLeft = closedTabs.has(sender.tab.id) || leftPages.has(leftTag(sender.tab.id, sender.frameId, page));
      const subCancelled = isSubmissionCancelled();
      const effectiveStopGen = Math.max(postStop.gen, stopGens.get(sender.tab.id) || 0);
      const stopPending = hasPendingStop(sender.tab.id) || postStop.requested;
      if (memLeft || postState !== 'ok' || subCancelled || effectiveStopGen > stopGen || stopPending) {
        await cancelOwnedJob(key, owner, app.me);
        if (memLeft) throw new AppError(t('noTaskPageWasFound'), 'page-left');
        if (postState === 'unregistered') throw new AppError(t('pageCannotTranslatedOpenComic'), 'unregistered');
        if (postState !== 'ok') throw new AppError(t('noTaskPageWasFound'), 'page-left');
        if (subCancelled) throw new AppError(t('noTaskPageWasFound'), 'cancelled');
        throw stoppedError(effectiveStopGen > stopGen ? effectiveStopGen : Math.max(effectiveStopGen, stopGen) + 1);
      }
      return job;
    } catch (error) {
      if (error && typeof error === 'object') error.posted = posted;
      throw error;
    }
  }

  async function pollJob(message, sender, cancel) {
    const owner = await ownedJob(message, sender), key = ownerKey(message.id);
    const cancelMarkKey = cancel ? cancelJobKey(message.id) : null;
    if (cancelMarkKey) await recordMark(cancelMarkKey).catch(() => {});
    const me = await identity();
    let job;
    try {
      if (!me) throw unverified();
      // Tagged for the session that took the job: after a restart the app
      // refuses it without a proof, and so does anything else on that port.
      job = await call(
        { base: owner.base, sessionId: owner.sessionId, me },
        `/v5/jobs/${message.id}`,
        cancel ? 'DELETE' : 'GET'
      );
    } catch (error) {
      if (error.code !== 'unverified') throw error;
      await owners.remove(key);
      if (cancelMarkKey) await owners.remove(cancelMarkKey).catch(() => {});
      throw new AppError(t('appRestartedEarlierTaskEnded'), 'restarted');
    }
    if (['done', 'error', 'cancelled'].includes(job.status)) {
      await owners.remove(key);
      if (cancelMarkKey) await owners.remove(cancelMarkKey).catch(() => {});
    }
    // Bắt đầu ticks its last step once a page has really been translated.
    if (job.status === 'done') await api.storage.local.set({ translatedOnce: true });
    return job;
  }

  // ---- Multi-frame page commands from the popup ----
  async function framesOf(tabId) {
    const all = await readAllOwners();
    const prefix = `${FRAME_PREFIX}${tabId}:`;
    const found = new Map();
    for (const [key, value] of Object.entries(all)) {
      if (!key.startsWith(prefix)) continue;
      const raw = key.slice(prefix.length);
      if (!/^(0|[1-9]\d*)$/.test(raw)) continue;
      const frameId = Number(raw);
      if (!Number.isSafeInteger(frameId)) continue;
      found.set(frameId, hex32(value?.page) ? value.page : null);
    }
    if (!found.has(0)) found.set(0, null);
    return [...found.entries()].sort((a, b) => a[0] - b[0]).map(([frameId, page]) => ({ frameId, page }));
  }

  async function sendToFrame(tabId, frame, payload) {
    const markUnreachable = async () => {
      if (frame.page) {
        // Block in-flight CREATE_JOB for this (tab, frame, page) synchronously
        // before waiting on frameTurnFor(tabId) to update storage.
        leftPages.add(leftTag(tabId, frame.frameId, frame.page));
        clearCancelledSubmissionsForPage(tabId, frame.frameId, frame.page);
        await leavePage(tabId, frame.frameId, frame.page, true).catch(() => {});
      }
      throw new FrameError('unreachable');
    };
    let send;
    try {
      send = Promise.resolve(api.tabs.sendMessage(tabId, payload, { frameId: frame.frameId }));
    } catch {
      await markUnreachable();
    }
    const SEND_FAILED = Symbol('send-failed');
    const guardedSend = send.catch(() => SEND_FAILED);
    const TIMEOUT = Symbol('timeout');
    let timer = null;
    let outcome;
    try {
      const timeout = new Promise(resolve => {
        timer = setTimeout(() => resolve(TIMEOUT), FRAME_REPLY_MS);
      });
      outcome = await Promise.race([guardedSend, timeout]);
    } finally {
      if (timer !== null) clearTimeout(timer);
    }
    if (outcome === TIMEOUT) throw new FrameError('slow');
    if (outcome !== SEND_FAILED && outcome && typeof outcome === 'object') return outcome;
    await markUnreachable();
  }

  const nonNeg = value => (typeof value === 'number' && Number.isFinite(value) && value > 0 ? value : 0);

  function combineSummaries(results) {
    if (!results.length) throw noPage();
    const primary = results.find(item => item.frameId === 0) || results[0];
    let count = 0, busy = 0, done = 0, translatorRejections = 0;
    for (const { reply } of results) {
      count += nonNeg(reply.count);
      busy += nonNeg(reply.busy);
      done += nonNeg(reply.done);
      translatorRejections += nonNeg(reply.translatorRejections);
    }
    return { count, busy, done, enabled: Boolean(primary.reply.enabled), translatorRejections };
  }

  async function countOwnedJobs(tabId) {
    const all = await readAllOwners();
    let count = 0;
    for (const [key, value] of Object.entries(all)) {
      if (key.startsWith(JOB_PREFIX) && value?.tabId === tabId) count += 1;
    }
    return count;
  }

  // Serializes state-changing PAGE commands (TRANSLATE_VISIBLE, STOP_ALL, OPEN_PANEL)
  // per tab in the exact order runtime.onMessage receives them, taking a slot
  // synchronously before any await so a slow tab never blocks another tab.
  const QUEUED_PAGE_ACTIONS = Object.freeze(['TRANSLATE_VISIBLE', 'STOP_ALL', 'OPEN_PANEL']);
  const pageTurns = new Map();
  let startupPending = true;
  const queuedBeforeStartup = [];
  function pageTurnFor(tabId) {
    let queue = pageTurns.get(tabId);
    if (!queue) {
      queue = makeQueue();
      pageTurns.set(tabId, queue);
    }
    return queue;
  }
  function enqueuePageCommand(tabId, step) {
    if (!startupPending) return pageTurnFor(tabId)(step);
    return new Promise((resolve, reject) => {
      queuedBeforeStartup.push({ tabId, step, resolve, reject });
    });
  }

  /** Broadcasts STOP_ALL to every frame in the tab without frameId, bounded by
      FRAME_REPLY_MS; ignores errors/timeouts and never leaves any frame. */
  async function broadcastStop(tabId, stopGen) {
    if (typeof api.tabs?.sendMessage !== 'function') return;
    let send;
    try {
      const payload = validStopGen(stopGen)
        ? { type: 'PAGE', action: 'STOP_ALL', stopGen }
        : { type: 'PAGE', action: 'STOP_ALL' };
      send = Promise.resolve(api.tabs.sendMessage(tabId, payload));
    } catch {
      return;
    }
    const done = send.catch(() => undefined);
    let timer = null;
    try {
      const timeout = new Promise(resolve => {
        timer = setTimeout(() => resolve(), FRAME_REPLY_MS);
      });
      await Promise.race([done, timeout]);
    } finally {
      if (timer !== null) clearTimeout(timer);
    }
  }

  async function summarizeTab(tabId, replies, hadOwnedJobs = 0) {
    const ownedJobs = await countOwnedJobs(tabId);
    if (!replies.length) {
      if (ownedJobs > 0 || hadOwnedJobs > 0) {
        return { count: 0, busy: 0, done: 0, enabled: false, translatorRejections: 0, ownedJobs, noFrames: true };
      }
      throw noPage();
    }
    return { ...combineSummaries(replies), ownedJobs };
  }

  async function pageCommand(message, stopReceipt, stopToken = null, stopRequestId = undefined) {
    if (
      !['SUMMARY', 'OPEN_PANEL', 'TRANSLATE_VISIBLE', 'STOP_ALL'].includes(message.action)
      || !validTabId(message.tabId)
    ) {
      throw new AppError(t('invalidAction'), 'action');
    }
    const tabId = message.tabId;
    if (message.action === 'STOP_ALL') {
      const { hadOwnedJobs } = await runStopAll(tabId, { stopToken, stopRequestId });
      const frames = await framesOf(tabId);
      const settled = await Promise.allSettled(
        frames.map(frame =>
          sendToFrame(tabId, frame, { type: 'PAGE', action: 'SUMMARY' })
            .then(reply => ({ frameId: frame.frameId, reply }))
        )
      );
      return summarizeTab(
        tabId,
        settled.filter(item => item.status === 'fulfilled').map(item => item.value),
        hadOwnedJobs
      );
    }
    if (message.action === 'SUMMARY') {
      if (typeof api.tabs?.sendMessage === 'function') {
        try {
          Promise.resolve(api.tabs.sendMessage(tabId, { type: 'PAGE', action: 'ANNOUNCE' })).catch(() => {});
        } catch { /* ignore */ }
      }
      const frames = await framesOf(tabId);
      const settled = await Promise.allSettled(
        frames.map(frame =>
          sendToFrame(tabId, frame, { type: 'PAGE', action: 'SUMMARY' })
            .then(reply => ({ frameId: frame.frameId, reply }))
        )
      );
      const replies = settled.filter(item => item.status === 'fulfilled').map(item => item.value);
      return summarizeTab(tabId, replies);
    }
    const frames = await framesOf(tabId);
    if (message.action === 'TRANSLATE_VISIBLE') {
      const translator = validateTranslator(message.translator);
      const stopGen = await currentStopGen(tabId);
      let remaining = MAX_VISIBLE;
      const replies = [];
      for (let i = 0; i < frames.length; i += 1) {
        if (remaining <= 0 || stopBarrierTripped(tabId, stopReceipt)) {
          const rest = await Promise.allSettled(
            frames.slice(i).map(frame =>
              sendToFrame(tabId, frame, { type: 'PAGE', action: 'SUMMARY' })
                .then(reply => ({ frameId: frame.frameId, reply }))
            )
          );
          for (const item of rest) if (item.status === 'fulfilled') replies.push(item.value);
          break;
        }
        const frame = frames[i];
        const sentLimit = remaining;
        try {
          const reply = await sendToFrame(
            tabId,
            frame,
            { type: 'PAGE', action: 'TRANSLATE_VISIBLE', translator, limit: sentLimit, stopGen }
          );
          replies.push({ frameId: frame.frameId, reply });
          const queued = Number.isInteger(reply.queued) && reply.queued > 0 ? reply.queued : 0;
          remaining = Math.max(0, remaining - queued);
        } catch (error) {
          // A timed-out frame may still process the request and queue up to sentLimit images;
          // treat its allocated budget as spent so subsequent frames only receive SUMMARY.
          if (error instanceof FrameError && error.code === 'slow') {
            remaining = Math.max(0, remaining - sentLimit);
          }
        }
      }
      const summary = combineSummaries(replies);
      return { ...summary, ownedJobs: await countOwnedJobs(tabId) };
    }
    // OPEN_PANEL: query SUMMARY, rank by visible desc; on visible > 0 ties by
    // count desc then frame 0 then frameId; on visible === 0 ties prefer frame 0
    // if it has images (count > 0), otherwise count desc then frame 0 / frameId.
    const unreachable = new Set();
    const settled = await Promise.allSettled(
      frames.map(frame => sendToFrame(tabId, frame, { type: 'PAGE', action: 'SUMMARY' })
        .then(reply => ({ frame, reply }), error => {
          if (error instanceof FrameError && error.code === 'unreachable') unreachable.add(frame.frameId);
          throw error;
        }))
    );
    const alive = settled.filter(item => item.status === 'fulfilled').map(item => item.value);
    if (!alive.length) throw noPage();
    alive.sort((a, b) => {
      const av = nonNeg(a.reply.visible), bv = nonNeg(b.reply.visible);
      if (av !== bv) return bv - av;
      const ac = nonNeg(a.reply.count), bc = nonNeg(b.reply.count);
      if (av === 0) {
        const aMain = a.frame.frameId === 0 && ac > 0;
        const bMain = b.frame.frameId === 0 && bc > 0;
        if (aMain !== bMain) return aMain ? -1 : 1;
      }
      if (ac !== bc) return bc - ac;
      if (a.frame.frameId !== b.frame.frameId) {
        if (a.frame.frameId === 0) return -1;
        if (b.frame.frameId === 0) return 1;
      }
      return a.frame.frameId - b.frame.frameId;
    });
    let opened = null;
    const declined = [];
    const slowTried = [];
    for (const item of alive) {
      try {
        const reply = await sendToFrame(tabId, item.frame, { type: 'PAGE', action: 'OPEN_PANEL' });
        if (reply.opened === true) {
          opened = { frameId: item.frame.frameId, reply };
          break;
        }
        declined.push({ frameId: item.frame.frameId, reply });
      } catch (error) {
        if (error instanceof FrameError && error.code === 'slow') slowTried.push(item.frame);
        else if (error instanceof FrameError && error.code === 'unreachable') unreachable.add(item.frame.frameId);
      }
    }
    if (opened) {
      const currentFrames = await framesOf(tabId);
      const others = currentFrames.filter(
        frame => frame.frameId !== opened.frameId && (frame.page !== null || !unreachable.has(frame.frameId))
      );
      const closed = await Promise.allSettled(
        others.map(frame =>
          sendToFrame(tabId, frame, { type: 'PAGE', action: 'CLOSE_PANEL' })
            .then(reply => ({ frameId: frame.frameId, reply }))
        )
      );
      const replies = [opened, ...closed.filter(item => item.status === 'fulfilled').map(item => item.value)];
      const summary = combineSummaries(replies);
      return { ...summary, ownedJobs: await countOwnedJobs(tabId), opened: true };
    }
    const closedSlow = slowTried.length
      ? await Promise.allSettled(
          slowTried.map(frame =>
            sendToFrame(tabId, frame, { type: 'PAGE', action: 'CLOSE_PANEL' })
              .then(reply => ({ frameId: frame.frameId, reply }))
          )
        )
      : [];
    const replies = [...declined, ...closedSlow.filter(item => item.status === 'fulfilled').map(item => item.value)];
    const summary = combineSummaries(replies);
    return { ...summary, ownedJobs: await countOwnedJobs(tabId), opened: false };
  }

  const fromExtensionPage = sender => typeof sender.url === 'string' && sender.url.startsWith(extensionBase);
  const fromPage = sender =>
    Boolean(sender.tab?.id !== undefined && Number.isInteger(sender.frameId) && /^https?:/.test(sender.url || ''));
  const isValidPageSender = sender => Boolean(
    sender?.id === api.runtime.id
    && !fromExtensionPage(sender)
    && fromPage(sender)
    && validTabId(sender.tab.id)
  );
  function queuedTabId(message, sender) {
    if (sender?.id !== api.runtime.id) return null;
    if (
      fromExtensionPage(sender)
      && message.type === 'PAGE'
      && QUEUED_PAGE_ACTIONS.includes(message.action)
      && validTabId(message.tabId)
    ) {
      return message.tabId;
    }
    if (!fromExtensionPage(sender) && fromPage(sender) && message.type === 'BEGIN_TURN' && validTabId(sender.tab.id)) {
      return sender.tab.id;
    }
    return null;
  }

  async function dispatch(message, sender, stopReceipt, stopToken = null, stopRequestId = undefined) {
    if (sender.id !== api.runtime.id) throw new AppError(t('invalidRequestSource'), 'sender');
    if (fromExtensionPage(sender)) {
      switch (message.type) {
        case 'STATUS': return status();
        case 'PAIR_START': return pairStart(message);
        case 'PAIR_CONFIRM': return pairConfirm(message);
        case 'SET_LANGUAGES': return setLanguages(message);
        case 'SET_INTERFACE': return setInterface(message);
        case 'SET_SETTINGS': return setSettings(message);
        case 'SYNC': return sync();
        case 'OPEN_OPTIONS':
          await api.runtime.openOptionsPage();
          return {};
        case 'PAGE': return pageCommand(message, stopReceipt, stopToken, stopRequestId);
        default: throw new AppError(t('unsupportedCommand'), 'type');
      }
    }
    if (!fromPage(sender)) throw new AppError(t('invalidRequestSource'), 'sender');
    switch (message.type) {
      case 'STATUS': return status(false);
      case 'FETCH_IMAGE': return fetchImage(message.url);
      case 'BEGIN_TURN': return beginTurn(sender);
      case 'CREATE_JOB': return createJob(message, sender);
      case 'POLL_JOB': return pollJob(message, sender, false);
      case 'CANCEL_JOB': return pollJob(message, sender, true);
      case 'CANCEL_SUBMISSION': return cancelSubmission(message, sender);
      case 'FRAME': return registerFrame(message, sender);
      case 'LEAVE': return leaveFrame(message, sender);
      case 'OPEN_OPTIONS':
        await api.runtime.openOptionsPage();
        return {};
      default: throw new AppError(t('unsupportedCommand'), 'type');
    }
  }

  // A service worker can stop at any time: the language is read again before
  // each message instead of being trusted from an earlier start. Reading
  // settings is only for UI text; a storage error falls back to the default.
  async function handle(message, sender, stopReceipt, stopToken = null, stopRequestId = undefined) {
    let language = DEFAULTS.interface;
    try {
      language = (await loadSettings()).interface;
    } catch { /* fall back to the default interface language */ }
    setLanguage(language);
    return dispatch(message, sender, stopReceipt, stopToken, stopRequestId);
  }

  api.runtime.onMessage.addListener((message, sender, sendResponse) => {
    if (!message || typeof message.type !== 'string') return false;
    // Update the synchronous Stop barrier and durable stopRequest before any
    // await or queueing so a running TRANSLATE_VISIBLE stops sending to further
    // frames and any in-flight CREATE_JOB from an earlier turn never POSTs.
    let stopReceipt;
    let stopToken = null;
    let stopRequestId;
    if (
      sender?.id === api.runtime.id
      && fromExtensionPage(sender)
      && message.type === 'PAGE'
      && validTabId(message.tabId)
    ) {
      if (message.action === 'STOP_ALL') {
        stopReceipt = (stopReceipts.get(message.tabId) || 0) + 1;
        stopReceipts.set(message.tabId, stopReceipt);
        stopToken = addPendingStop(message.tabId);
        stopRequestId = writeStopRequest(message.tabId);
      } else if (message.action === 'TRANSLATE_VISIBLE') {
        stopReceipt = stopReceipts.get(message.tabId) || 0;
      }
    }
    // Valid LEAVE, CANCEL_SUBMISSION and CANCEL_JOB run straight into their
    // mark/cancel flows without awaiting loadSettings().
    const pageSenderOk = isValidPageSender(sender);
    let run;
    if (message.type === 'LEAVE' && pageSenderOk && hex32(message.page)) {
      run = leaveFrame(message, sender);
    } else if (
      message.type === 'CANCEL_SUBMISSION'
      && pageSenderOk
      && hex32(message.submission)
      && hex32(message.page)
    ) {
      run = cancelSubmission(message, sender);
    } else if (
      message.type === 'CANCEL_JOB'
      && pageSenderOk
      && hex32(message.page)
      && JOB_ID.test(message.id || '')
    ) {
      run = pollJob(message, sender, true);
    } else {
      const queuedTab = queuedTabId(message, sender);
      run = queuedTab !== null
        ? enqueuePageCommand(queuedTab, async () => {
          try {
            return await handle(message, sender, stopReceipt, stopToken, stopRequestId);
          } finally {
            if (stopToken) failPendingStopIfActive(queuedTab, stopToken);
          }
        })
        : handle(message, sender, stopReceipt, stopToken, stopRequestId);
    }
    run.then(
      data => sendResponse({ ok: true, data }),
      error => sendResponse({
        ok: false, error: error.message || t('unknownError'), code: error.code || 'unknown',
        ...(Object.hasOwn(error, 'translator') ? { translator: error.translator } : {}),
        ...(Object.hasOwn(error, 'stopGen') ? { stopGen: error.stopGen } : {}),
        ...(Object.hasOwn(error, 'posted') ? { posted: Boolean(error.posted) } : {})
      })
    );
    return true;
  });

  api.tabs?.onRemoved?.addListener(tabId => { void tabRemoved(tabId).catch(() => {}); });

  const MENU = 'manga-lens-translate';
  api.runtime.onInstalled.addListener(async details => {
    // A new install opens Bắt đầu once; an update does not.
    if (details?.reason === 'install') api.tabs.create({ url: api.runtime.getURL('welcome.html') }).catch(() => {});
    try {
      setLanguage((await loadSettings()).interface);
      await api.contextMenus.removeAll();
      api.contextMenus.create({ id: MENU, title: t('translateImageMangaLens'), contexts: ['image'] });
    } catch { /* no menu: right-click translation is unavailable, the buttons still work */ }
  });
  // The menu is the one text the browser draws: renamed when the language changes.
  api.storage.onChanged.addListener((changes, area) => {
    const next = changes.settings?.newValue, before = changes.settings?.oldValue;
    if (area !== 'local' || !next || next.interface === before?.interface) return;
    setLanguage(next.interface);
    api.contextMenus.update(MENU, { title: t('translateImageMangaLens') }).catch(() => {});
  });
  api.contextMenus.onClicked.addListener((info, tab) => {
    if (info?.menuItemId !== MENU || !validTabId(tab?.id)) return;
    const tabId = tab.id;
    const frameId = Number.isInteger(info.frameId) && info.frameId >= 0 ? info.frameId : 0;
    const url = info.srcUrl;
    const fKey = frameKey(tabId, frameId);
    let pageRead;
    try {
      pageRead = Promise.resolve(owners.get(fKey)).then(
        res => (hex32(res?.[fKey]?.page) ? res[fKey].page : null),
        () => null
      );
    } catch {
      return;
    }
    enqueuePageCommand(tabId, async () => {
      const page = await pageRead;
      if (!page || closedTabs.has(tabId)) return;
      const stopGen = await currentStopGen(tabId);
      if (closedTabs.has(tabId) || typeof api.tabs?.sendMessage !== 'function') return;
      try {
        Promise.resolve(
          api.tabs.sendMessage(tabId, { type: 'TRANSLATE_IMAGE', url, stopGen, page }, { frameId })
        ).catch(() => {});
      } catch { /* ignore */ }
    }).catch(() => {});
  });

  void sweepOrphanJobs().catch(() => {});

  // For tests (Node vm): the pure checks.
  globalThis.MangaLensBackground = {
    isPrivateHost,
    isHealth,
    isShared,
    fromApp,
    sign,
    sha256,
    idOf,
    helloProof,
    requestTag,
    requestKey,
    replyKey,
    sealPacket,
    openPacket,
    pairClientProof,
    pairAppProof,
    normalCode,
    discover,
    call,
    pairStart,
    pairConfirm,
    pollJob,
    fetchImage,
    guarded,
    GUARD
  };
})();
