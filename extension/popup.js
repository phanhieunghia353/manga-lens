/* The toolbar popup: connection, this page, languages. The app owns the
   languages: a change goes to it (SET_LANGUAGES) and comes back with the
   interface language and theme the app shows. */
(() => {
  'use strict';
  const {
    api, LANGUAGES, READABLE, problemText, t, languageName,
    applyLook, translatePage, loadSettings, message, translatorLabel
  } = MangaLens;
  const $ = id => document.getElementById(id);
  const SHORT = {
    'no-app': 'appNotFound',
    many: 'severalAppsOpen',
    'client-version': 'wrongVersion',
    unpaired: 'notPaired'
  };
  const validTabId = value => Number.isSafeInteger(value) && value >= 0;
  // Bind every PAGE command of this popup instance to the tab it opened on.
  const targetTab = (async () => {
    if (typeof api.tabs?.query !== 'function') return null;
    try {
      const tabs = await api.tabs.query({ active: true, currentWindow: true });
      const tab = Array.isArray(tabs) ? tabs[0] : null;
      return validTabId(tab?.id) ? tab.id : null;
    } catch {
      return null;
    }
  })();
  // A refusal is kept as { code, message } and drawn with problemText, so a
  // language change redraws it (common.js).
  const view = { connection: null, pair: 'idle', stop: null, formError: null };
  let page = null, shown = null, healthRequest = 0, pairToken = 0,
    pageRequest = 0, pageInFlight = 0, settingsRequest = 0;
  let pairRequest = null, confirming = false;

  function option(code, disabled = false) {
    const item = document.createElement('option');
    item.value = code;
    item.disabled = disabled;
    item.textContent = disabled
      ? `${languageName(code)} · ${t('readerCannotReadLanguage')}`
      : languageName(code);
    return item;
  }

  /** The kept settings on the page: languages, look, the switch. */
  function render(settings) {
    const relabel = shown?.interface !== settings.interface;
    applyLook(settings, document.documentElement);
    if (relabel) translatePage(document);
    // Every language is listed; the text reader reads Japanese only so far.
    $('sourceLanguage').replaceChildren(
      ...Object.keys(LANGUAGES).map(code => option(code, !READABLE.includes(code)))
    );
    $('targetLanguage').replaceChildren(
      ...Object.keys(LANGUAGES)
        .filter(code => code !== settings.sourceLanguage)
        .map(code => option(code))
    );
    $('sourceLanguage').value = settings.sourceLanguage;
    $('targetLanguage').value = settings.targetLanguage;
    $('languages-pending').hidden = !settings.languagesPending;
    $('enabled').checked = settings.enabled;
    shown = settings;
    if (relabel && view.connection) {
      draw();
      void refresh();
    }
  }

  function showTranslator(current = view) {
    const label = translatorLabel(current.connection?.state === 'connected' ? current.connection.translator : null);
    $('translator').textContent = label;
    $('translator').hidden = !label;
  }

  function showStatus(tone, text) {
    $('dot').className = `ml-dot${tone ? ` is-${tone}` : ''}`;
    $('status').textContent = text;
  }
  function showNotice(tone, text, { form = false, retry = false, disabled = !form } = {}) {
    $('notice').hidden = !text;
    $('notice').className = `ml-notice${tone === 'alarm' ? ' is-alarm' : ''}`;
    $('notice-text').textContent = text;
    $('pair-form').hidden = !form;
    $('pair-input').disabled = !form || disabled;
    $('pair-submit').disabled = !form || disabled;
    $('notice-actions').hidden = !retry;
    if (form && !disabled) $('pair-input').focus();
  }
  function showSettingsError(text = '') {
    $('settings-error').hidden = !text;
    $('settings-error').textContent = text;
  }

  /** One writer for #status, #notice, the form and retry, from `view`. */
  function draw(current = view) {
    showTranslator(current);
    const { connection } = current;
    if (!connection) return;
    if (connection.state === 'connected') {
      showStatus(connection.ready ? 'sound' : 'caution', t(connection.ready ? 'statusConnected' : 'loadingModels'));
      showNotice('', connection.ready ? '' : t('appLoadingModelsCanTranslate'));
    } else if (connection.state === 'unpaired') {
      if (current.pair === 'stopped' && current.stop) {
        showStatus('alarm', t(SHORT.unpaired));
        const text = current.stop.kind === 'conflict'
          ? t('twoExtensionsAskedConnectSame')
          : problemText(current.stop);
        showNotice('alarm', text, { form: false, retry: true });
      } else if (current.pair === 'asking') {
        showStatus('caution', t('askingCode'));
        showNotice('', '', { form: false, retry: false });
      } else if (current.pair === 'form' || current.pair === 'confirming') {
        const disabled = current.pair === 'confirming';
        showStatus('caution', t(SHORT.unpaired));
        if (current.formError)
          showNotice('alarm', problemText(current.formError), { form: true, retry: false, disabled });
        else showNotice('', t('barTopMangaLensApp'), { form: true, retry: false, disabled });
      } else {
        showStatus('caution', t(SHORT.unpaired));
        showNotice('', '', { form: false, retry: false });
      }
    } else {
      showStatus('alarm', t(SHORT[connection.state] || 'connectionError'));
      showNotice(
        'alarm',
        problemText({ code: connection.state, message: connection.message }),
        { form: false, retry: true }
      );
    }
  }

  function showPage() {
    const connection = view.connection;
    const connected = connection?.state === 'connected';
    const busy = page && typeof page.busy === 'number' && Number.isFinite(page.busy) && page.busy > 0
      ? page.busy
      : 0;
    const ownedJobs = page && typeof page.ownedJobs === 'number'
      && Number.isFinite(page.ownedJobs) && page.ownedJobs > 0
      ? page.ownedJobs
      : 0;
    const active = Math.max(busy, ownedJobs);
    if (!connected) {
      const hasActive = Boolean(page) && active > 0;
      $('page').hidden = !hasActive;
      if (!hasActive) return;
      $('summary').textContent = '';
      $('busy-sep').hidden = true;
      $('busy').hidden = false;
      $('busy-count').textContent = String(active);
      $('page-actions').hidden = true;
      return;
    }
    $('page').hidden = false;
    if (!page) {
      $('summary').textContent = t('pageCannotTranslatedOpenComic');
      $('busy').hidden = true;
      $('page-actions').hidden = true;
      return;
    }
    const noFrames = page.noFrames === true;
    $('page-actions').hidden = false;
    $('summary').textContent = noFrames
      ? t('pageCannotTranslatedOpenComic')
      : page.enabled
        ? t('imagesTranslated', { count: page.count, done: page.done })
        : t('translateButtonImagesOff');
    $('busy-sep').hidden = false;
    $('busy').hidden = !(active > 0);
    $('busy-count').textContent = String(active);
    $('translate').disabled = noFrames || !connection.ready || !page.enabled || !page.count;
    $('panel').disabled = noFrames || !page.enabled;
  }

  async function readPage(action = 'SUMMARY', translator = null) {
    const request = ++pageRequest;
    pageInFlight += 1;
    let next = null;
    try {
      const tabId = await targetTab;
      if (tabId !== null) {
        const payload = action === 'TRANSLATE_VISIBLE' ? { action, tabId, translator } : { action, tabId };
        next = await message('PAGE', payload).catch(() => null);
      }
    } finally {
      pageInFlight -= 1;
    }
    if (request !== pageRequest) return next;
    const previous = page;
    page = next;
    showPage();
    // The image shows the refusal. Refresh the popup's label for the next click too.
    if (previous && page?.translatorRejections > previous.translatorRejections) void refresh();
    return next;
  }

  /** Ask the app to show a code in its window; the user types it here. */
  async function pair(seenRequest = healthRequest) {
    const token = ++pairToken;
    // A refusal of the code typed for a request stays while that request does:
    // 'asking' does not draw it, and the answer below decides whether it stays.
    view.pair = 'asking';
    view.stop = null;
    draw();
    try {
      const answer = await message('PAIR_START');
      if (token !== pairToken || seenRequest !== healthRequest || view.connection?.state !== 'unpaired') return;
      if (answer.status === 'paired') {
        pairRequest = null;
        view.pair = 'idle';
        view.stop = null;
        view.formError = null;
        await refresh();
        return;
      }
      const nextRequest = typeof answer.request === 'string' ? answer.request : null;
      if (pairRequest !== nextRequest) {
        $('pair-input').value = '';
        pairRequest = nextRequest;
      }
      view.pair = 'form';
      view.stop = null;
      if (pairRequest === null || view.formError?.request !== pairRequest) view.formError = null;
      draw();
    } catch (error) {
      if (token !== pairToken || seenRequest !== healthRequest || view.connection?.state !== 'unpaired') return;
      pairRequest = null;
      view.pair = 'stopped';
      view.stop = error.code === 'pairing-conflict'
        ? { kind: 'conflict' }
        : { kind: 'error', code: error.code, message: error.message };
      view.formError = null;
      draw();
    }
  }

  async function confirmPairing(event) {
    event.preventDefault();
    if (confirming || view.pair !== 'form') return;
    confirming = true;
    const token = ++pairToken;
    view.pair = 'confirming';
    draw();
    const request = pairRequest;
    try {
      await message('PAIR_CONFIRM', { code: $('pair-input').value, request });
      if (token !== pairToken || view.connection?.state !== 'unpaired') return;
      pairRequest = null;
      view.pair = 'idle';
      view.stop = null;
      view.formError = null;
      await refresh();
    } catch (error) {
      if (token !== pairToken || view.connection?.state !== 'unpaired') return;
      if (error.code === 'pair-format') {
        view.pair = 'form';
        view.stop = null;
        view.formError = { code: error.code, message: error.message, request };
        draw();
      } else if (error.code === 'pair-old-code') {
        $('pair-input').value = '';
        view.pair = 'asking';
        view.stop = null;
        view.formError = null;
        draw();
        try {
          const next = await message('PAIR_START');
          if (token !== pairToken || view.connection?.state !== 'unpaired') return;
          if (next.status === 'paired') {
            pairRequest = null;
            view.pair = 'idle';
            view.stop = null;
            view.formError = null;
            await refresh();
          } else {
            const nextRequest = typeof next.request === 'string' ? next.request : null;
            if (pairRequest !== nextRequest) {
              $('pair-input').value = '';
              pairRequest = nextRequest;
            }
            view.pair = 'form';
            view.formError = { code: error.code, message: error.message, request: pairRequest };
            draw();
          }
        } catch (startError) {
          if (token !== pairToken || view.connection?.state !== 'unpaired') return;
          pairRequest = null;
          view.pair = 'stopped';
          view.stop = startError.code === 'pairing-conflict'
            ? { kind: 'conflict' }
            : { kind: 'error', code: startError.code, message: startError.message };
          view.formError = null;
          draw();
        }
      } else {
        // The confirm's answer is authoritative while still unpaired: a wrong or
        // stale code ended the request in the app; Thử lại asks for a new one.
        pairRequest = null;
        $('pair-input').value = '';
        view.pair = 'stopped';
        view.stop = error.code === 'pairing-conflict'
        ? { kind: 'conflict' }
        : { kind: 'error', code: error.code, message: error.message };
        view.formError = null;
        draw();
      }
    } finally {
      confirming = false;
      if (view.pair === 'confirming') {
        view.pair = 'idle';
        draw();
      }
    }
  }

  async function refresh(manual = false) {
    if (manual && !confirming) {
      pairToken += 1;
      view.pair = 'idle';
      view.stop = null;
      view.formError = null;
    }
    const request = ++healthRequest;
    const status = await message('STATUS').catch(error => ({ state: 'extension', message: error.message }));
    if (request !== healthRequest) return;
    view.connection = status;
    if (status.state === 'connected') {
      pairToken += 1;
      pairRequest = null;
      view.pair = 'idle';
      view.stop = null;
      view.formError = null;
      draw();
    } else if (status.state === 'unpaired') {
      if (view.pair === 'stopped' || confirming) {
        draw();
      } else {
        // A typed code is not being sent: ask the app for a code.
        void pair(request);
      }
    } else {
      pairToken += 1;
      pairRequest = null;
      view.pair = 'idle';
      view.stop = null;
      view.formError = null;
      draw();
    }
    await readPage();
  }

  $('retry').addEventListener('click', () => void refresh(true));
  $('pair-form').addEventListener('submit', event => void confirmPairing(event));
  $('pair-input').addEventListener('input', () => {
    if (view.pair === 'stopped') {
      view.pair = 'idle';
      view.stop = null;
    }
  });
  $('translate').addEventListener('click', () => void readPage('TRANSLATE_VISIBLE', view.connection?.translator));
  $('stop').addEventListener('click', () => void readPage('STOP_ALL'));
  $('panel').addEventListener('click', async () => {
    if ((await readPage('OPEN_PANEL'))?.opened === true) window.close();
  });
  $('options').addEventListener('click', () => {
    api.runtime.openOptionsPage();
    window.close();
  });
  // Bắt đầu stays one click away until a first page is translated.
  $('welcome').addEventListener('click', () => {
    api.tabs.create({ url: api.runtime.getURL('welcome.html') });
    window.close();
  });
  api.storage.local.get('translatedOnce').then(({ translatedOnce }) => {
    $('welcome').hidden = translatedOnce === true;
  });
  // A source the target equals moves the target to the first other language.
  async function chooseLanguages() {
    const request = ++settingsRequest;
    const sourceLanguage = $('sourceLanguage').value;
    let targetLanguage = $('targetLanguage').value;
    if (targetLanguage === sourceLanguage)
      targetLanguage = Object.keys(LANGUAGES).find(code => code !== sourceLanguage);
    const at = Date.now();
    showSettingsError('');
    try {
      const next = await message('SET_LANGUAGES', { sourceLanguage, targetLanguage, at });
      if (request === settingsRequest) render(next);
    } catch (error) {
      if (request === settingsRequest) showSettingsError(error.message);
      render(await loadSettings());
    }
  }
  for (const id of ['sourceLanguage', 'targetLanguage']) $(id).addEventListener('change', () => void chooseLanguages());
  $('enabled').addEventListener('change', async () => {
    const request = ++settingsRequest;
    showSettingsError('');
    try {
      const next = await message('SET_SETTINGS', { change: { enabled: $('enabled').checked } });
      if (request === settingsRequest) render(next);
    } catch (error) {
      if (request === settingsRequest) showSettingsError(error.message);
      render(await loadSettings());
    }
    await readPage();
  });

  // Changes from the app (each STATUS brings them) or from another page.
  api.storage.onChanged.addListener((changes, area) => {
    if (area !== 'local') return;
    if (changes.settings) void loadSettings().then(render);
    if (changes.secret) {
      if (!confirming) {
        view.pair = 'idle';
        view.stop = null;
        view.formError = null;
      }
      void refresh();
    }
  });

  loadSettings().then(settings => {
    render(settings);
    void refresh();
  });
  // While open, the page counts follow the translation regardless of app connection state.
  // Skip a poll tick while a previous page read is still in flight so a slow frame
  // never starves the popup; user actions call readPage() directly and send at once.
  setInterval(() => {
    if (pageInFlight > 0) return;
    void targetTab.then(tabId => {
      if (tabId !== null && pageInFlight === 0) void readPage();
    });
  }, 1000);
})();
