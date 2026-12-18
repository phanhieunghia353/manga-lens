/* Bắt đầu: opened once when the extension is installed (and from the popup
   until a first page is translated). Four steps, each ticked from what the
   extension sees: the app answers, this browser is paired, the models are
   ready, a page was translated. Nothing here is ticked by hand. */
(() => {
  'use strict';
  // A refusal is kept as { code, message } and drawn with problemText, in the
  // language of the moment for a known code (common.js).
  const { api, problemText, t, applyLook, translatePage, loadSettings, message } = MangaLens;
  const $ = id => document.getElementById(id);
  const STEPS = ['app', 'pair', 'model', 'translate'];
  let busy = false, recheck = false, shownLanguage = null, interfaceRequest = 0;

  function showSettingsError(text = '') {
    const node = $('settings-error');
    if (!node) return;
    node.hidden = !text;
    node.textContent = text;
  }

  /** Marks each step done, current (the first not done) or waiting. */
  function mark(doneCount) {
    STEPS.forEach((name, index) => {
      const step = $(`step-${name}`), done = index < doneCount, current = index === doneCount;
      step.dataset.state = done ? 'done' : current ? 'current' : 'waiting';
      step.setAttribute('aria-current', current ? 'step' : 'false');
      step.querySelector('.marker span').textContent = done ? '✓' : String(index + 1);
    });
  }

  function say(texts) {
    for (const [id, text] of Object.entries(texts)) $(id).textContent = text;
  }

  // Why the app is not reachable, in the words a person can act on.
  function noApp(state, detail) {
    if (state === 'no-app') return t('appWasNotFoundOpen');
    return problemText({ code: state, message: detail }) || t('unknownError');
  }

  /** Ask the app to show a code: tracks the current request id (clearing the
      input whenever it changes) and halts automatic polling on conflict. */
  async function askToPair() {
    // A hidden page asks nothing: the user left it (checked right before sending).
    if (document.hidden) return { status: 'hidden' };
    // A Retry pressed while this request waits makes its answer old news: the
    // check that Retry queued asks again and draws that answer instead.
    const retries = retryCount;
    try {
      const answer = await message('PAIR_START');
      if (retries !== retryCount) return { status: 'stale' };
      if (answer.status === 'paired') {
        pairRequest = null;
        return { status: 'paired' };
      }
      if (answer.status === 'pending') {
        const nextRequest = typeof answer.request === 'string' ? answer.request : null;
        if (pairRequest !== nextRequest) {
          $('pair-input').value = '';
          pairRequest = nextRequest;
        }
        return { status: 'pending' };
      }
      pairRequest = null;
      return { status: 'error', message: t('askingAppPair') };
    } catch (error) {
      if (retries !== retryCount) return { status: 'stale' };
      pairRequest = null;
      if (error.code === 'pairing-conflict') {
        pairConflict = true;
      }
      return { status: 'error', code: error.code, message: error.message };
    }
  }

  // The code the user typed from the app window; the page waits while it is
  // sent. A refusal stays shown, over the checks every 2 s, until the next try.
  let confirming = false, pairProblem = null, pairRequest = null, pairConflict = false, retryCount = 0;
  let lastView = null;

  /** Draws the stored state in the current interface language, independent of polling. */
  function drawView() {
    if (!lastView) return;
    const { status, translatedOnce, pairResult, conflict } = lastView;
    const texts = {
      'app-text': t('appRunsModelsComputerExtension'),
      'pair-text': t('eachBrowserProfilePairsOnce'),
      'model-text': t('appChooseGgufFileHave'),
      'translate-text': t('openComicPageHoverOver'),
      'foot-text': ''
    };
    let done = 0, form = false;
    if (status.state === 'connected') {
      done = 2;
      if (status.ready) {
        done = 3;
        if (translatedOnce === true) done = 4;
      } else texts['model-text'] = t('appLoadingItsModelsHas');
    } else if (status.state === 'unpaired') {
      done = 1;
      if (conflict) {
        form = false;
        texts['pair-text'] = t('twoExtensionsAskedConnectSame');
      } else if (pairResult) {
        const reason = pairResult.status === 'paired'
          ? t('askingAppPair')
          : problemText(pairResult);
        form = !reason;
        texts['pair-text'] = [problemText(pairProblem), reason || t('appNowShowsBrowserWants')]
          .filter(Boolean)
          .join(' ');
      }
    } else {
      texts['app-text'] = noApp(status.state, status.message);
    }
    if (done === 4) {
      texts['translate-text'] = t('imageHasBeenTranslated');
      texts['foot-text'] = t('doneNextTimeJustOpen');
    }
    if ($('pair-form').hidden !== !form) {
      $('pair-form').hidden = !form;
      if (form) $('pair-input').focus();
    }
    $('done').hidden = done !== 4;
    $('retry').hidden = done === 4;
    say(texts);
    mark(done);
  }

  async function confirmPairing(event) {
    event.preventDefault();
    if (confirming) return;
    confirming = true;
    pairProblem = null;
    $('pair-submit').disabled = true;
    const request = pairRequest;
    try {
      await message('PAIR_CONFIRM', { code: $('pair-input').value, request });
      pairProblem = null;
      pairRequest = null;
    } catch (error) {
      pairProblem = { code: error.code, message: error.message };
      if (error.code === 'pairing-conflict') {
        pairConflict = true;
      }
    } finally {
      confirming = false;
      $('pair-submit').disabled = false;
      $('pair-input').value = '';
    }
    if (busy) recheck = true;
    else await check();
  }

  // `again`: once, when pairing turned out done while this check waited.
  async function check(again = false) {
    if (busy || confirming || document.hidden) return;
    busy = true;
    let paired = false;
    try {
      const status = await message('STATUS').catch(error => ({ state: 'extension', message: error.message }));
      const { translatedOnce } = await api.storage.local.get('translatedOnce');
      if (confirming) return;
      let pairResult = null;
      if (status.state === 'connected') {
        pairRequest = null;
        pairConflict = false;
        pairProblem = null;
      } else if (status.state === 'unpaired') {
        if (!pairConflict) {
          pairResult = await askToPair();
          if (confirming || pairResult.status === 'hidden' || pairResult.status === 'stale') return;
          // Paired meanwhile: read the state again (below, once the busy flag
          // is cleared) instead of drawing an old one.
          paired = pairResult.status === 'paired' && !again;
        }
      } else {
        pairRequest = null;
      }
      if (!paired) {
        lastView = { status, translatedOnce, pairResult, conflict: pairConflict };
        drawView();
      }
    } finally {
      busy = false;
      if (paired) {
        recheck = false;
        await check(true);
      } else if (recheck && !confirming && !document.hidden) {
        recheck = false;
        await check();
      }
    }
  }

  async function render() {
    const settings = await loadSettings();
    applyLook(settings, document.documentElement);
    for (const button of document.querySelectorAll('[data-interface]'))
      button.setAttribute('aria-checked', String(button.dataset.interface === settings.interface));
    if (shownLanguage !== settings.interface) {
      shownLanguage = settings.interface;
      translatePage(document);
      drawView();
      // A check in flight drew its texts in the old language: draw again after it.
      if (busy) recheck = true;
      else void check();
    }
  }

  // The language comes first: chosen here, it is sent to the app too.
  for (const button of document.querySelectorAll('[data-interface]')) {
    button.addEventListener('click', async () => {
      const request = ++interfaceRequest;
      const at = Date.now();
      showSettingsError('');
      try {
        await message('SET_INTERFACE', { interface: button.dataset.interface, at });
        if (request === interfaceRequest) showSettingsError('');
      } catch (error) {
        if (request === interfaceRequest) showSettingsError(error.message);
      } finally {
        await render();
      }
    });
  }
  $('retry').addEventListener('click', () => {
    retryCount += 1;
    pairConflict = false;
    pairProblem = null;
    if (busy) recheck = true;
    else void check();
  });
  $('pair-form').addEventListener('submit', event => void confirmPairing(event));
  $('done').addEventListener('click', () => window.close());
  api.storage.onChanged.addListener((changes, area) => {
    if (area !== 'local') return;
    if (changes.settings) void render();
    if (changes.secret) {
      pairConflict = false;
      if (busy) recheck = true;
      else void check();
    }
    if (changes.translatedOnce && !pairConflict) {
      if (busy) recheck = true;
      else void check();
    }
  });
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) return;
    if (busy) recheck = true;
    else void check();
  });
  void render();
  // While open, each step follows what happens in the app and on pages.
  setInterval(() => { if (!pairConflict) void check(); }, 2000);
})();
