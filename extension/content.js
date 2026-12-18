/* Finds images on the page, lays one toolbar over each, and runs translation
   jobs through the background. The overlay lives in a closed Shadow DOM so the
   page cannot read translations or press its buttons. */
(() => {
  'use strict';
  if (globalThis.__mangaLensLoaded) return;
  globalThis.__mangaLensLoaded = true;
  const {
    api, t, message, loadSettings, applyLook, renderer, overlay, imageSources,
    isPrivateHost, isRasterImage, readLimited, validateTranslator, translatorLabel
  } = MangaLens;

  const HOST_STYLE = [
    ['position', 'fixed'],
    ['inset', '0'],
    ['z-index', '2147483647'],
    ['pointer-events', 'none'],
    ['opacity', '1'],
    ['visibility', 'visible'],
    ['display', 'block']
  ];
  const HOST_OWNED = new Set(['all', ...HOST_STYLE.map(([name]) => name)]);
  const HOST_INSET = new Set(['top', 'right', 'bottom', 'left']);
  const HOST_CLEAR = [
    'filter', 'clip-path', 'mask-image', '-webkit-mask-image', 'transform',
    'zoom', 'scale', 'translate', 'rotate', 'offset-path'
  ];

  // An image the reader can see. A page can lay transparent, hidden, tiny or
  // stacked images over the view so that one press spends API tokens on them,
  // or put an invisible image (and so its toolbar) over a button of its own.
  // Nothing can tell a picture under another layer of the page for sure, so one
  // press also starts at most MAX_VISIBLE pictures.
  const MIN_OPACITY = 0.5, MIN_SHOWN = 100, MAX_VISIBLE = 40, VISIBLE_RATIO = 0.01;
  const CANVAS_BUDGET = 512 * 1024 * 1024, SOURCE_BUDGET = 256 * 1024 * 1024,
    CONTEXT_TTL_MS = 10_000, TRANSFORM_EPS = 1e-6;
  const nowMono = () => (
    typeof performance !== 'undefined' && typeof performance.now === 'function' ? performance.now() : Date.now()
  );
  const parentOf = node => node.assignedSlot || node.parentElement || node.getRootNode().host || null;
  const set = value => Boolean(value) && value !== 'none';
  function isIdentityOrPositiveScale2d(a, b, c, d) {
    if (![a, b, c, d].every(Number.isFinite)) return false;
    const tol = TRANSFORM_EPS * Math.max(1, Math.abs(a), Math.abs(d));
    return a > TRANSFORM_EPS && d > TRANSFORM_EPS && Math.abs(b) <= tol && Math.abs(c) <= tol;
  }
  function transformPlaceable(value) {
    if (!value || value === 'none') return true;
    const m2 = /^matrix\(\s*([^)]+)\s*\)$/i.exec(value);
    if (m2) {
      const nums = m2[1].split(',').map(part => Number(part.trim()));
      if (nums.length !== 6 || !nums.every(Number.isFinite)) return false;
      return isIdentityOrPositiveScale2d(nums[0], nums[1], nums[2], nums[3]);
    }
    const m3 = /^matrix3d\(\s*([^)]+)\s*\)$/i.exec(value);
    if (m3) {
      const n = m3[1].split(',').map(part => Number(part.trim()));
      if (n.length !== 16 || !n.every(Number.isFinite)) return false;
      if ([n[2], n[3], n[6], n[7], n[8], n[9], n[11], n[14]].some(v => Math.abs(v) > TRANSFORM_EPS)) return false;
      if (Math.abs(n[10] - 1) > TRANSFORM_EPS || Math.abs(n[15] - 1) > TRANSFORM_EPS) return false;
      return isIdentityOrPositiveScale2d(n[0], n[1], n[4], n[5]);
    }
    return false;
  }
  function rotatePlaceable(value) {
    if (!value || value === 'none') return true;
    const match = /^([+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?)(deg|rad|grad|turn)$/i.exec(value.trim());
    return Boolean(match && Math.abs(Number(match[1])) <= TRANSFORM_EPS);
  }
  function scalePlaceable(value) {
    if (!value || value === 'none') return true;
    const parts = value.trim().split(/\s+/);
    if (parts.length < 1 || parts.length > 3) return false;
    const nums = parts.map(part => part.endsWith('%') ? Number(part.slice(0, -1)) / 100 : Number(part));
    if (!nums.every(Number.isFinite)) return false;
    if (nums[0] <= TRANSFORM_EPS) return false;
    if (nums.length >= 2 && nums[1] <= TRANSFORM_EPS) return false;
    if (nums.length === 3 && Math.abs(nums[2] - 1) > TRANSFORM_EPS) return false;
    return true;
  }
  function translatePlaceable(value) {
    if (!value || value === 'none') return true;
    const parts = value.trim().split(/\s+/);
    if (parts.length <= 2) return true;
    if (parts.length === 3) {
      const z = parseFloat(parts[2]);
      return Number.isFinite(z) && Math.abs(z) <= TRANSFORM_EPS;
    }
    return false;
  }
  /** True only when the image and every ancestor on its composed path use at most
      translations and positive scales (no rotation, flip, skew or 3D transform). */
  function placeable(state) {
    for (let node = state.img.element; node; node = parentOf(node)) {
      const css = getComputedStyle(node);
      if (!transformPlaceable(css.transform)) return false;
      if (!rotatePlaceable(css.rotate)) return false;
      if (!scalePlaceable(css.scale)) return false;
      if (!translatePlaceable(css.translate)) return false;
      if (set(css.offsetPath)) return false;
    }
    return true;
  }
  /** How opaque the page draws the element: its own opacity times that of everything around it. */
  function opacityOf(element) {
    let opacity = 1;
    for (let node = element; node; node = parentOf(node)) {
      const css = getComputedStyle(node), faded = Number(css.opacity);
      opacity *= Number.isFinite(faded) ? faded : 1;
      for (const [, amount, unit] of (css.filter || '').matchAll(/opacity\(\s*([\d.]+)(%?)\s*\)/gi))
        opacity *= Math.min(1, Number(amount) / (unit ? 100 : 1));
    }
    return opacity;
  }

  const host = document.createElement('div');
  function hostOrigin() {
    const rect = host.getBoundingClientRect();
    return {
      left: Number.isFinite(rect?.left) ? rect.left : 0,
      top: Number.isFinite(rect?.top) ? rect.top : 0,
      right: Number.isFinite(rect?.right) ? rect.right : innerWidth
    };
  }
  let hostObserver = null;
  function styleHost(force = false) {
    const { style } = host;
    const match = (name, value) => {
      const actual = style.getPropertyValue(name);
      return (value === '0' ? actual === '0' || actual === '0px' : actual === value)
        && style.getPropertyPriority(name) === 'important';
    };
    const hasForeign = () => {
      for (let i = 0; i < style.length; i += 1) {
        const name = style[i];
        if (!name || HOST_OWNED.has(name)) continue;
        if (HOST_INSET.has(name)) {
          if (!match(name, '0')) return true;
          continue;
        }
        if (style.getPropertyValue(name) !== 'initial' || style.getPropertyPriority(name) !== 'important') return true;
      }
      return HOST_CLEAR.some(name => {
        const actual = style.getPropertyValue(name);
        return Boolean(actual) && (actual !== 'initial' || style.getPropertyPriority(name) !== 'important');
      });
    };
    const all = style.getPropertyValue('all');
    const drifted = force
      || (all && (all !== 'initial' || style.getPropertyPriority('all') !== 'important'))
      || HOST_STYLE.some(([name, value]) => !match(name, value))
      || hasForeign();
    if (!drifted) return;
    if (typeof style.removeProperty === 'function') {
      const extra = [];
      for (let i = 0; i < style.length; i += 1) {
        const name = style[i];
        if (name && !HOST_OWNED.has(name)) extra.push(name);
      }
      for (const name of extra) style.removeProperty(name);
    }
    style.setProperty('all', 'initial', 'important');
    for (const [name, value] of HOST_STYLE) style.setProperty(name, value, 'important');
    hostObserver?.takeRecords?.();
  }
  const NO_CHILDREN = new Set(['IMG', 'VIDEO', 'CANVAS', 'IFRAME', 'OBJECT', 'EMBED', 'PICTURE']);
  /** The page's box in the browser's top layer that hides and blocks the rest of the page:
      the last open modal dialog, else the fullscreen element (one that can show children). */
  function topBox() {
    let modals = [];
    try {
      if (typeof document.querySelectorAll === 'function') modals = [...document.querySelectorAll(':modal')];
    } catch {
      modals = [];
    }
    if (modals.length) return modals[modals.length - 1];
    const full = document.fullscreenElement;
    if (full && full.getRootNode?.() === document && !NO_CHILDREN.has(String(full.tagName).toUpperCase())) return full;
    return null;
  }
  /** Where the overlay belongs now: in the top box while there is one (the browser draws it
      over everything and blocks clicks elsewhere), else under <html>. */
  const mountOf = () => topBox() || document.documentElement;
  // The top box the extension itself last put the host in (null: under <html>).
  let mountedIn = null;
  /** Moves the host to where it belongs, but only from where the extension put it: a host
      the page moved or removed stays where it is, and usable() keeps it off. A top box the
      page removed together with the host gives the host back. */
  function mountHost() {
    const target = mountOf(), parent = host.parentElement;
    if (parent === target) return;
    if (parent !== document.documentElement && (parent === null || parent !== mountedIn)) return;
    target.append(host);
    mountedIn = target === document.documentElement ? null : target;
  }
  /** Within `box`, following slots and shadow hosts. */
  function inside(box, element) {
    for (let node = element; node; node = parentOf(node)) if (node === box) return true;
    return false;
  }
  /** True only while the page has not hidden, masked, clipped, filtered, transformed or reparented the overlay host. */
  function usable() {
    const mount = mountOf();
    if (!host.isConnected || host.parentElement !== mount) return false;
    const own = getComputedStyle(host);
    if (own.visibility !== 'visible' || own.display === 'none') return false;
    // The host is `all: initial !important`: any filter on it was put there by
    // the page (a blur hides it as well as opacity). Do not block filter url()
    // on <html> because Dark Reader Filter+ mode uses it.
    if (set(own.filter)) return false;
    // Mask, clip, transform or zoom on host or any ancestor (up to <html>) can
    // hide the overlay or shift its fixed coordinate system away from images
    // while clicks still land. In a top box the walk ends at the box: the browser
    // draws the top layer apart from everything around it. A filter on any box
    // but <html> (Dark Reader) can hide it too.
    let opacity = 1;
    for (let node = host; node; node = parentOf(node)) {
      const css = node === host ? own : getComputedStyle(node);
      if (set(css.maskImage) || set(css.webkitMaskImage) || set(css.clipPath)) return false;
      if (set(css.transform) || set(css.scale) || set(css.translate) || set(css.rotate) || set(css.offsetPath))
        return false;
      if (css.zoom && Number(css.zoom) !== 1) return false;
      if (node !== host && node !== document.documentElement && set(css.filter)) return false;
      const faded = Number(css.opacity);
      opacity *= Number.isFinite(faded) ? faded : 1;
      for (const [, amount, unit] of (css.filter || '').matchAll(/opacity\(\s*([\d.]+)(%?)\s*\)/gi))
        opacity *= Math.min(1, Number(amount) / (unit ? 100 : 1));
      if (node === mount && mount !== document.documentElement) break;
    }
    return opacity >= MIN_OPACITY;
  }
  styleHost(true);
  const shadow = host.attachShadow({ mode: 'closed' });
  // One capture gate directly on the shadow root stops any interaction while the page hides the host.
  for (const name of ['click', 'pointerdown', 'change', 'keydown', 'input']) {
    shadow.addEventListener(name, event => {
      if (usable()) return;
      event.stopImmediatePropagation();
      event.preventDefault();
    }, true);
  }
  try {
    const sheet = new CSSStyleSheet();
    sheet.replaceSync(MangaLens.overlayCss);
    shadow.adoptedStyleSheets = [sheet];
  } catch {
    // Some engines refuse a sheet made in the content script's world.
    const style = document.createElement('style');
    style.textContent = MangaLens.overlayCss;
    shadow.append(style);
  }
  const root = overlay.el('div', 'ml ml-overlay');
  root.style.cssText = 'position:fixed;inset:0;pointer-events:none;background:none;';
  shadow.append(root);
  document.documentElement.append(host);
  imageSources.ignore(host);

  const states = new Map();
  let settings, framePending = false, scanPending = false, batchEpoch = 0, batchRunning = false, batchGen = null,
    batchStopCeiling = null, activeEditor = null, editing = null, activeDialog = null, dialogState = null,
    exporting = null;
  let canvasBytes = 0, sourceBytes = 0, exportsQueue = Promise.resolve(), lastContext = null;
  const pictureBytes = canvas => canvas ? (Number(canvas.width) || 0) * (Number(canvas.height) || 0) * 4 : 0;
  function clearCanvas(state) {
    if (!state.canvas) return;
    canvasBytes -= pictureBytes(state.canvas);
    state.canvas.width = 0;
    state.canvas.height = 0;
    state.canvas.remove();
    state.canvas = null;
  }
  function setCanvas(state, canvas) {
    clearCanvas(state);
    if (!canvas) return;
    state.canvas = canvas;
    state.evicted = false;
    canvasBytes += pictureBytes(canvas);
  }
  function clearSourceImage(state) {
    if (!state.sourceImage) return;
    sourceBytes -= state.sourceImage.length;
    state.sourceImage = null;
  }
  function setSourceImage(state, dataUrl) {
    clearSourceImage(state);
    if (typeof dataUrl !== 'string' || !dataUrl) return;
    state.sourceImage = dataUrl;
    sourceBytes += dataUrl.length;
  }
  const hasIO = typeof IntersectionObserver === 'function';
  const shownNow = state => !state.item.hidden && (!hasIO || state.onScreen);
  const isPinned = state => shownNow(state) || state.mode === 'busy' || editing === state
    || dialogState === state || exporting === state || state.redrawing;
  function trimPictures() {
    while (canvasBytes > CANVAS_BUDGET) {
      let victim = null;
      for (const state of states.values()) {
        if (!state.canvas || isPinned(state)) continue;
        if (!victim || state.lastShown < victim.lastShown) victim = state;
      }
      if (!victim) break;
      clearCanvas(victim);
      victim.evicted = true;
      if (!victim.sourceImage && victim.img.kind !== 'canvas' && victim.mode === 'done') draw(victim);
    }
    while (sourceBytes > SOURCE_BUDGET) {
      let victim = null;
      for (const state of states.values()) {
        if (!state.sourceImage || isPinned(state)) continue;
        if (!victim || state.lastShown < victim.lastShown) victim = state;
      }
      if (!victim) break;
      clearSourceImage(victim);
      if (victim.evicted && victim.mode === 'done') draw(victim);
    }
  }
  // The latest request to open the editor: an older one that ends later neither opens it nor reports.
  let editorRequest = 0;
  let translator = null, healthRequest = 0, translatorRejections = 0;
  // A fresh 32-hex token per page load, bfcache restore, or CREATE_JOB submission;
  // getRandomValues works on http pages too.
  function newToken() {
    const bytes = new Uint8Array(16);
    crypto.getRandomValues(bytes);
    return [...bytes].map(byte => byte.toString(16).padStart(2, '0')).join('');
  }
  let pageId = newToken(), pageSince = Date.now(), pageLeft = false, revivedFrom = null;
  const validStopGen = value => Number.isSafeInteger(value) && value >= 0;
  function requestTurn() {
    return message('BEGIN_TURN').then(
      data => {
        if (!validStopGen(data?.stopGen)) {
          return { ok: false, error: Object.assign(new Error(t('couldNotTranslateImage')), { code: 'unregistered' }) };
        }
        return { ok: true, stopGen: data.stopGen };
      },
      error => ({ ok: false, error })
    );
  }
  let registration = Promise.resolve({ ok: false, page: null });
  let registrationState = { status: 'failed', page: null };
  function announceFrame(page = pageId, since = pageSince, allowRevive = true) {
    if (pageLeft || page !== pageId) return Promise.resolve({ ok: false, page });
    registrationState = { status: 'pending', page };
    const attempt = message('FRAME', { page, since }).then(
      () => {
        if (registration === attempt) registrationState = { status: 'ok', page };
        return { ok: true, page };
      },
      error => {
        if (allowRevive && error?.code === 'page-left' && !pageLeft && page === pageId && registration === attempt) {
          if (recoverRevokedPage(page)) return registration;
        }
        if (registration === attempt) registrationState = { status: 'failed', page };
        return { ok: false, page, error };
      }
    );
    registration = attempt;
    return attempt;
  }
  function revive(force = false, { allowRevive = true, from = null } = {}) {
    if (!pageLeft && !force) return false;
    revivedFrom = from;
    pageId = newToken();
    pageSince = Math.max(Date.now(), pageSince + 1);
    pageLeft = false;
    announceFrame(pageId, pageSince, allowRevive);
    return true;
  }
  function recoverRevokedPage(stalePage) {
    if (pageLeft) return false;
    if (pageId === stalePage) return revive(true, { allowRevive: false, from: stalePage });
    return revivedFrom === stalePage;
  }
  const ordered = () => [...states.values()].sort((a, b) =>
    a.img.compareDocumentPosition(b.img) & Node.DOCUMENT_POSITION_FOLLOWING ? -1 : 1
  );
  const sourceOf = img => img.currentSrc || img.src;
  const current = (state, source) => state.img.isConnected && state.img.valid
    && states.get(state.img.element) === state && sourceOf(state.img) === source;
  /** A fingerprint of an image's content (the data URL that was read), to tell
      whether a source that kept its name (a canvas the page repainted, an
      address that now serves other bytes) still shows the image a result was
      made from. Not a security check. */
  function fingerprint(image) {
    let a = 0x811c9dc5, b = 0x9747b28c;
    for (let index = 0; index < image.length; index += 1) {
      const code = image.charCodeAt(index);
      a = Math.imul(a ^ code, 0x01000193);
      b = Math.imul(b ^ code, 0x5bd1e995);
      b ^= b >>> 15;
    }
    return `${image.length}:${(a >>> 0).toString(16)}:${(b >>> 0).toString(16)}`;
  }

  const hooks = {
    states: ordered,
    running: () => batchRunning,
    translator: () => translator,
    batch: (visibleOnly, shownTranslator) => void runBatch(visibleOnly, shownTranslator),
    translate: (state, shownTranslator) => {
      const currentSource = sourceOf(state.img);
      if (currentSource !== state.shownSource) {
        scheduleLayout();
        return;
      }
      void start(state, false, shownTranslator, currentSource);
    },
    retranslate: (state, shownTranslator) => {
      const currentSource = sourceOf(state.img);
      if (currentSource !== state.shownSource) {
        scheduleLayout();
        return;
      }
      void start(state, true, shownTranslator, currentSource);
    },
    stop: state => {
      cancel(state);
      setMode(state, state.result ? 'done' : 'idle');
    },
    show: (state, showing) => {
      state.showing = showing;
      state.exportError = '';
      state.editorError = '';
      state.placeable = placeable(state);
      if (state.canvas) {
        state.canvas.hidden = !showing || !state.placeable || state.stale;
      } else if (showing && state.evicted && state.result && !state.stale && state.placeable) {
        const needsExplicit = state.img.kind !== 'canvas' && !state.sourceImage;
        void freshen(state, { explicit: needsExplicit });
      }
      draw(state);
    },
    openText: state => { if (state.result) openTextDialog(state); },
    menu: (state, anchor, shownTranslator) => {
      // The menu stays open while the picture can go (a reset, a changed
      // image): then the items that act on the result do nothing.
      const source = sourceOf(state.img);
      const hasResult = run => () => { if (state.result) run(); };
      const noEdit = state.stale && !state.sourceImage;
      return overlay.openMenu(root, anchor, [
        {
          icon: 'square-pen',
          text: 'editTextRegions',
          ...(noEdit ? { title: t('imageChangedCannotOpenEditor') } : {}),
          run: hasResult(() => void openEditor(state))
        },
        { icon: 'text', text: 'showOriginalAndTranslation', run: hasResult(() => openTextDialog(state)) },
        { icon: 'download', text: 'downloadPng', run: hasResult(() => exportPicture(state)) },
        '-',
        {
          icon: 'rotate-ccw',
          text: 'translateAgainFromOriginal',
          title: translatorLabel(shownTranslator),
          run: () => {
            if (sourceOf(state.img) !== state.shownSource) {
              scheduleLayout();
              return;
            }
            void start(state, true, shownTranslator, source);
          }
        }
      ], hostOrigin(), state.toolbar);
    },
    edit: state => void openEditor(state)
  };
  const panel = overlay.createPanel(root, hooks);
  const PANEL_IO_MS = 1000;
  let panelCheckToken = 0;
  let cancelPanelCheck = null;
  function positionPanel(origin = hostOrigin()) {
    if (!panel.isOpen) return;
    Object.assign(panel.element.style, {
      top: `${-origin.top}px`,
      height: `${innerHeight}px`,
      bottom: 'auto',
      right: `${origin.right - innerWidth}px`
    });
  }
  function positionViewportBox(element, origin = hostOrigin()) {
    if (!element) return;
    Object.assign(element.style, {
      top: `${-origin.top}px`,
      left: `${-origin.left}px`,
      width: `${innerWidth}px`,
      height: `${innerHeight}px`,
      bottom: 'auto',
      right: 'auto'
    });
  }
  function openTextDialog(state) {
    activeDialog?.remove();
    const notice = renderer.translationNotice?.(state.result, state.smallText || 0) || '';
    const backdrop = overlay.textDialog(root, state.result, notice, () => {
      if (activeDialog === backdrop) {
        activeDialog = null;
        dialogState = null;
        trimPictures();
      }
      state.toolbar.querySelector('button')?.focus?.({ preventScroll: true });
    });
    activeDialog = backdrop;
    dialogState = state;
    positionViewportBox(activeDialog);
  }
  function closePanel() {
    panelCheckToken += 1;
    cancelPanelCheck?.();
    panel.open(false);
  }

  function draw(state) {
    overlay.drawToolbar(state, hooks, translator);
    panel.refresh();
  }

  function showTranslator(view) {
    if (translator?.mode === view?.mode && translator?.host === view?.host) return;
    translator = view;
    for (const state of states.values()) overlay.drawToolbar(state, hooks, translator);
    panel.refresh();
  }

  async function refreshTranslator() {
    const request = ++healthRequest;
    const status = await message('STATUS').catch(error => ({ state: error.code, message: error.message }));
    if (request === healthRequest)
      showTranslator(status.state === 'connected' ? validateTranslator(status.translator) : null);
    return status;
  }
  function setMode(state, mode, label = '', errorCode = '') {
    Object.assign(state, { mode, label, errorCode });
    state.item.classList.toggle('is-busy', mode === 'busy');
    draw(state);
    // A picture kept through a job that stopped may be in a font chosen meanwhile.
    freshen(state);
    if (mode !== 'busy') trimPictures();
  }

  /** How a result is drawn; the editor's restoration switch stays with the result. */
  const drawOptions = result => ({
    fontFamily: settings.fontFamily,
    restoration: result.restoration,
    restorationEnabled: result.restorationEnabled
  });
  /** A picture that needs an automatic redraw: either an evicted picture that is
      shown again (from kept source bytes, or local canvas pixels), or a live
      canvas drawn in another font than the chosen one (only when kept source
      bytes or local canvas pixels exist — never reads the network). */
  const canAutoRedraw = state => state.img.kind === 'canvas' || Boolean(state.sourceImage);
  const outdated = state => state.mode !== 'busy' && Boolean(state.result) && !state.stale && editing !== state
    && current(state, state.source)
    && canAutoRedraw(state)
    && ((state.evicted && state.showing && shownNow(state) && state.placeable)
      || (Boolean(state.canvas) && state.font !== settings.fontFamily));
  // Redraws run one at a time: each decodes its image and renders in the current font.
  let redraws = Promise.resolve();
  function freshen(state, { explicit = false } = {}) {
    if (!explicit && !outdated(state)) return null;
    if (explicit && (
      state.mode === 'busy' || !state.result || state.stale || !state.showing
      || editing === state || !current(state, state.source)
    )) return null;
    const wantFont = settings.fontFamily;
    if (state.pendingRedraw
      && state.pendingRedraw.result === state.result
      && state.pendingRedraw.font === wantFont
      && state.pendingRedraw.generation === state.generation
      && (!explicit || state.pendingRedraw.explicit)) {
      return state.pendingRedraw.promise;
    }
    const token = ++state.redraws;
    const entry = { result: state.result, font: wantFont, generation: state.generation, explicit, promise: null };
    state.pendingRedraw = entry;
    const run = redraws.then(() => redraw(state, token, explicit, entry));
    redraws = run.then(() => undefined, () => undefined);
    entry.promise = run;
    return run;
  }
  function markStale(state) {
    state.stale = true;
    state.editorError = '';
    state.exportError = '';
    state.pendingRedraw = null;
    if (state.canvas) state.canvas.hidden = true;
    draw(state);
  }
  /** Reads local pixels from a canvas element only (never touches the network). */
  async function readCanvas(state) {
    renderer.checkSize(state.img.naturalWidth, state.img.naturalHeight);
    const image = state.img.pixels();
    const bitmap = await renderer.decodeImage(image);
    try {
      renderer.checkSize(bitmap.width, bitmap.height);
      return { image, bitmap };
    } catch (error) {
      bitmap.close();
      throw error;
    }
  }
  /** Draws a picture again from the result it keeps (hand edits stay, nothing
      is translated again). Automatic redraws use kept source bytes for image
      and background sources (no network) and re-read local canvas pixels for
      canvas sources (marking stale on fingerprint mismatch). Explicit redraws
      re-read the image and drop the result on fingerprint mismatch. Never throws. */
  async function redraw(state, token, explicit, entry) {
    let bitmap = null, release = null;
    state.redrawing = true;
    try {
      const stillNeeded = () => explicit
        ? (
          state.mode !== 'busy' && Boolean(state.result) && !state.stale && state.showing
          && editing !== state && current(state, state.source)
        )
        : outdated(state);
      if (token !== state.redraws || !stillNeeded()) return;
      const { result, pixels, generation, source } = state;
      const unchanged = () => token === state.redraws && generation === state.generation
        && result === state.result && stillNeeded();
      if (!explicit) {
        if (state.img.kind === 'canvas') {
          let image;
          ({ bitmap, image } = await readCanvas(state));
          if (!unchanged()) return;
          if (fingerprint(image) !== pixels) {
            markStale(state);
            return;
          }
        } else {
          if (!state.sourceImage) return;
          bitmap = await renderer.decodeImage(state.sourceImage);
          if (!unchanged()) return;
        }
      } else if (state.img.kind !== 'canvas' && state.sourceImage) {
        bitmap = await renderer.decodeImage(state.sourceImage);
        if (!unchanged()) return;
      } else {
        let image;
        ({ bitmap, image } = await readImage(state, source));
        if (!unchanged()) return;
        // Other content than the result was made from: keep the result and
        // its hand edits; Dịch lại replaces it.
        if (fingerprint(image) !== pixels) {
          markStale(state);
          return;
        }
        if (state.img.kind !== 'canvas') setSourceImage(state, image);
      }
      release = await renderer.prepareResult(result);
      if (!unchanged()) return;
      const rendered = renderer.render(bitmap, result.regions, drawOptions(result));
      rendered.canvas.className = 'ml-picture';
      state.placeable = placeable(state);
      rendered.canvas.hidden = !state.showing || !state.placeable || state.stale;
      setCanvas(state, rendered.canvas);
      state.item.prepend(rendered.canvas);
      Object.assign(state, { font: settings.fontFamily, smallText: rendered.smallText || 0 });
      draw(state);
      scheduleLayout();
    } catch {
      // The picture stays as it was; the next trigger tries again.
    } finally {
      state.redrawing = false;
      if (state.pendingRedraw === entry) state.pendingRedraw = null;
      bitmap?.close();
      release?.();
      trimPictures();
    }
  }

  /** Exports a translated picture as PNG, one at a time. Uses the live canvas
      or kept source bytes when present; otherwise performs an explicit fallback
      read with fingerprint check. Checks state, generation and page before saving. */
  function exportPicture(state) {
    if (!state.result) return;
    const { result, pixels, generation, source } = state;
    const startPage = pageId;
    const stillValid = () => !pageLeft && pageId === startPage && generation === state.generation
      && result === state.result && state.img.isConnected && sourceOf(state.img) === source;
    const run = async () => {
      if (!stillValid()) return;
      if (state.exportError) {
        state.exportError = '';
        draw(state);
      }
      exporting = state;
      let bitmap = null, release = null, tempCanvas = null;
      try {
        if (state.canvas && !state.evicted && state.font === settings.fontFamily) {
          await overlay.download(state.canvas, 'manga-lens.png', stillValid);
          return;
        }
        if (state.sourceImage) {
          bitmap = await renderer.decodeImage(state.sourceImage);
          if (!stillValid()) return;
        } else {
          const read = await readImage(state, source);
          bitmap = read.bitmap;
          if (!stillValid()) return;
          if (fingerprint(read.image) !== pixels) {
            state.exportError = t('imageChangedCannotExport');
            draw(state);
            return;
          }
          setSourceImage(state, read.image);
        }
        release = await renderer.prepareResult(result);
        if (!stillValid()) return;
        const rendered = renderer.render(bitmap, result.regions, drawOptions(result));
        tempCanvas = rendered.canvas;
        await overlay.download(tempCanvas, 'manga-lens.png', stillValid);
      } catch {
        // Export failure leaves the kept result intact.
      } finally {
        if (tempCanvas) {
          tempCanvas.width = 0;
          tempCanvas.height = 0;
        }
        bitmap?.close();
        release?.();
        if (exporting === state) exporting = null;
        trimPictures();
      }
    };
    exportsQueue = exportsQueue.then(run, run);
  }

  function cancel(state, notify = true) {
    state.generation++;
    state.bitmap?.close();
    state.bitmap = null;
    if (state.timer) clearTimeout(state.timer);
    state.timer = null;
    state.wake?.();
    state.wake = null;
    if (notify && !pageLeft) {
      if (state.jobId) message('CANCEL_JOB', { id: state.jobId, page: state.jobPage }).catch(() => {});
      else if (state.submission)
        message('CANCEL_SUBMISSION', { submission: state.submission, page: state.submissionPage }).catch(() => {});
    }
    state.jobId = null;
    state.jobPage = null;
    state.submission = null;
    state.submissionPage = null;
    state.turnGen = null;
    state.stopCeiling = null;
  }
  function reset(state) {
    if (editing === state) activeEditor?.dispose();
    if (dialogState === state) {
      activeDialog?.remove();
      activeDialog = null;
      dialogState = null;
    }
    cancel(state);
    clearCanvas(state);
    clearSourceImage(state);
    Object.assign(state, {
      result: null, pixels: null, showing: false, stale: false, evicted: false,
      smallText: 0, exportError: '', editorError: '', pendingRedraw: null, source: sourceOf(state.img)
    });
    setMode(state, 'idle');
  }
  /** The image kept its source but no longer shows the content its result was
      made from (a canvas the page repainted): the result and its picture go,
      and the image says why; Thử lại translates what it shows now. */
  function changed(state) {
    reset(state);
    setMode(state, 'error', t('imageChangedTryAgain'), 'changed');
  }
  function stopAll(notify = true, stopGen = undefined) {
    if (batchRunning) {
      if (stopGen === undefined || (batchGen !== null && batchGen < stopGen)) {
        batchEpoch++;
        batchRunning = false;
        batchGen = null;
        batchStopCeiling = null;
      } else if (batchGen === null) {
        batchStopCeiling = batchStopCeiling === null ? stopGen : Math.max(batchStopCeiling, stopGen);
      }
    }
    for (const state of states.values()) {
      if (state.mode !== 'busy') continue;
      if (stopGen === undefined || (state.turnGen !== null && state.turnGen < stopGen)) {
        cancel(state, notify);
        setMode(state, state.result ? 'done' : 'idle');
      } else if (state.turnGen === null) {
        state.stopCeiling = state.stopCeiling === null ? stopGen : Math.max(state.stopCeiling, stopGen);
      }
    }
    panel.refresh();
  }
  const wait = (state, ms) => new Promise(resolve => {
    state.wake = resolve;
    state.timer = setTimeout(() => {
      state.wake = null;
      resolve();
    }, ms);
  });
  /** Drawn, opaque enough and not cut away. Masks and SVG filters count on the
      picture itself only: sites and dark modes put them on whole pages. */
  function drawn(element) {
    const own = getComputedStyle(element);
    if (own.visibility !== 'visible' || set(own.maskImage) || /url\(/.test(own.filter || '')
      || opacityOf(element) < MIN_OPACITY) return false;
    if (typeof element.checkVisibility === 'function'
      && !element.checkVisibility({ contentVisibilityAuto: true })) return false;
    for (let node = element; node; node = parentOf(node)) if (set(getComputedStyle(node).clipPath)) return false;
    return true;
  }
  const CLIPPING_DISPLAY = new Set([
    'flow-root', 'flex', 'grid', 'inline-block', 'inline-flex', 'inline-grid', '-webkit-box', '-webkit-inline-box'
  ]);
  /** Whether a box with this computed display cuts off what overflows it. Only a
      box that holds blocks does (measured in Firefox and Chromium): an inline
      element (a link around a picture), a table or table row and
      `display: contents` never do, whatever their overflow says. */
  function canClip(display) {
    const words = String(display || '').trim().split(/\s+/);
    if (words.some(word => word === 'contents' || word === 'none')) return false;
    if (words.some(word => word === 'table-cell' || word === 'table-caption')) return true;
    if (words.some(word => word === 'table' || word === 'inline-table' || word.startsWith('table-'))) return false;
    if (words.some(word => CLIPPING_DISPLAY.has(word))) return true;
    return !words.includes('inline') && !/^(ruby|math)/.test(words[0]);
  }
  /** The words of `contain` (space-separated) and the names of `will-change` (comma-separated). */
  const containWords = css => String(css.contain || '').trim().split(/\s+/);
  const willChange = css => String(css.willChange || '').split(',').map(name => name.trim());
  /** Paint containment: the box clips what it holds, whatever its overflow. */
  const paintContained = css => containWords(css).some(word => ['paint', 'strict', 'content'].includes(word))
    || css.contentVisibility === 'auto';
  /** Whether a box is the containing block of the fixed elements inside it. */
  function holdsFixed(css) {
    return [css.transform, css.translate, css.rotate, css.scale, css.perspective, css.filter, css.backdropFilter]
      .some(set)
      || containWords(css).some(word => ['paint', 'layout', 'strict', 'content'].includes(word))
      || willChange(css).some(name => ['transform', 'perspective', 'filter'].includes(name))
      || css.contentVisibility === 'auto';
  }
  const TOP_LAYER = [':modal', ':popover-open', ':fullscreen'];
  /** In the browser's top layer (a modal dialog, an open popover, a fullscreen
      reader): drawn above the page, clipped by none of its ancestors. A selector
      the browser does not know counts as not matching. */
  function inTopLayer(node) {
    if (typeof node.matches !== 'function') return false;
    return TOP_LAYER.some(selector => {
      try {
        return node.matches(selector);
      } catch {
        return false;
      }
    });
  }
  /** The inside of `node`'s border, without a scrollbar: from the browser's client
      metrics when it gives them, else the box less its border widths. */
  function innerBox(node, css) {
    const bounds = node.getBoundingClientRect();
    const scaleX = node.offsetWidth ? bounds.width / node.offsetWidth : 1,
      scaleY = node.offsetHeight ? bounds.height / node.offsetHeight : 1;
    if (node.offsetWidth > 0 && node.offsetHeight > 0
      && [node.clientLeft, node.clientTop, node.clientWidth, node.clientHeight].every(Number.isFinite)) {
      const left = bounds.left + node.clientLeft * scaleX, top = bounds.top + node.clientTop * scaleY;
      return { left, top, right: left + node.clientWidth * scaleX, bottom: top + node.clientHeight * scaleY };
    }
    return {
      left: bounds.left + (parseFloat(css.borderLeftWidth) || 0) * scaleX,
      top: bounds.top + (parseFloat(css.borderTopWidth) || 0) * scaleY,
      right: bounds.right - (parseFloat(css.borderRightWidth) || 0) * scaleX,
      bottom: bounds.bottom - (parseFloat(css.borderBottomWidth) || 0) * scaleY
    };
  }
  /** Narrows `box` to the inside of `node` on each axis it clips: the ones its overflow
      cuts, or both under paint containment. */
  function clipTo(box, node, css) {
    const paint = paintContained(css);
    const cutX = paint || /^(hidden|clip|scroll|auto)$/.test(css.overflowX),
      cutY = paint || /^(hidden|clip|scroll|auto)$/.test(css.overflowY);
    if (!cutX && !cutY) return;
    const inner = innerBox(node, css);
    if (cutX) {
      box.left = Math.max(box.left, inner.left);
      box.right = Math.min(box.right, inner.right);
    }
    if (cutY) {
      box.top = Math.max(box.top, inner.top);
      box.bottom = Math.min(box.bottom, inner.bottom);
    }
  }
  /** The part of an element's box the page shows: inside the viewport and every
      ancestor that clips it. As in CSS, only a box that can clip does (canClip),
      and a positioned element is not clipped by the ancestors below its
      containing block. The toolbar and "translate visible" both use this. */
  function visibleBox(element) {
    const r = element.getBoundingClientRect();
    const box = {
      left: Math.max(0, r.left),
      top: Math.max(0, r.top),
      right: Math.min(innerWidth, r.right),
      bottom: Math.min(innerHeight, r.bottom)
    };
    if (inTopLayer(element)) return box;
    let position = getComputedStyle(element).position;
    for (let node = parentOf(element); node && node !== document.body && node !== document.documentElement;
      node = parentOf(node)) {
      const css = getComputedStyle(node);
      // Reaches the element: has a box of its own (not display: contents) and is
      // not below the containing block of a positioned element.
      const reaches = !/\bcontents\b/.test(css.display || '')
        && !(position === 'fixed' && !holdsFixed(css))
        && !(position === 'absolute' && css.position === 'static' && !holdsFixed(css));
      if (reaches) {
        position = css.position;
        if (canClip(css.display)) clipTo(box, node, css);
      }
      if (inTopLayer(node)) break;
    }
    return box;
  }
  const areaOf = box => Math.max(0, box.right - box.left) * Math.max(0, box.bottom - box.top);
  const overlap = (a, b) => areaOf({
    left: Math.max(a.left, b.left),
    top: Math.max(a.top, b.top),
    right: Math.min(a.right, b.right),
    bottom: Math.min(a.bottom, b.bottom)
  });
  const isSubframe = (() => {
    try {
      return typeof IntersectionObserver === 'function'
        && typeof self !== 'undefined' && typeof top !== 'undefined'
        && self !== top;
    } catch { return false; }
  })();
  /** The alpha of a computed color; 0 when it cannot be read. */
  function alphaOf(color) {
    const value = String(color || '').trim().toLowerCase();
    const amount = (number, percent) => {
      const alpha = Number(number) / (percent ? 100 : 1);
      return Number.isFinite(alpha) ? Math.min(1, Math.max(0, alpha)) : 0;
    };
    const slash = /\/\s*([\d.]+)(%?)\s*\)$/.exec(value);
    if (slash) return amount(slash[1], slash[2]);
    const call = /^[a-z-]+\(([^()]*)\)$/.exec(value);
    if (!call) return 0;
    const parts = call[1].split(',');
    if (parts.length !== 4) return 1;
    const last = /^\s*([\d.]+)(%?)\s*$/.exec(parts[3]);
    return last ? amount(last[1], last[2]) : 0;
  }
  const PICTURE_TAGS = new Set(['IMG', 'PICTURE', 'VIDEO', 'CANVAS']);
  /** The node elementsFromPoint names for an element: one inside shadow DOM shows as its outermost host. */
  function pointTarget(element) {
    let node = element;
    for (let root = node.getRootNode(); root && root !== document && root.host; root = node.getRootNode())
      node = root.host;
    return node;
  }
  /** Drawn over at most of its visible box by an opaque layer of the page, such as a
      lightbox's backdrop over the thumbnails. Pictures and transparent layers (sites
      lay them over pages against saving) are not covers, nor is the overlay. Where
      the browser cannot tell, the image counts as seen. */
  function covered(element, box) {
    if (typeof document.elementsFromPoint !== 'function') return false;
    const target = pointTarget(element);
    const width = box.right - box.left, height = box.bottom - box.top;
    const opaque = node => node !== host && !PICTURE_TAGS.has(String(node.tagName).toUpperCase())
      && alphaOf(getComputedStyle(node).backgroundColor) * opacityOf(node) >= MIN_OPACITY;
    let hidden = 0;
    for (const y of [1, 3, 5]) {
      for (const x of [1, 3, 5]) {
        const stack = Array.from(document.elementsFromPoint(box.left + width * x / 6, box.top + height * y / 6) || []);
        const at = stack.indexOf(target);
        if (at > 0 && stack.slice(0, at).some(opaque)) hidden += 1;
      }
    }
    return hidden >= 5;
  }
  /** The images "translate visible" means: large enough, drawn, not under an opaque
      layer, and one per place on the screen (the later one, drawn over the
      earlier), in reading order. */
  function visibleStates(states) {
    const kept = [], upper = topBox();
    for (const state of [...states].reverse()) {
      // Under a top box the rest of the page is hidden and blocked.
      if (upper && !inside(upper, state.img.element)) continue;
      const { width, height } = state.img.element.getBoundingClientRect();
      if (width < MIN_SHOWN || height < MIN_SHOWN) continue;
      if (isSubframe && !state.onScreen) continue;
      const box = visibleBox(state.img.element);
      if (areaOf(box) === 0 || !drawn(state.img.element)) continue;
      if (kept.some(other => overlap(other.box, box) > Math.min(areaOf(other.box), areaOf(box)) / 2)) continue;
      if (covered(state.img.element, box)) continue;
      kept.push({ state, box });
    }
    return kept.reverse().map(entry => entry.state);
  }

  /** Selected (or visible) images, two at a time: the app reads two uploads at once.
      Returns the number of images queued so the background can share the page limit across frames. */
  function runBatch(visibleOnly, shownTranslator, limit = MAX_VISIBLE, stopGen = undefined) {
    if (batchRunning || !settings.enabled) return 0;
    const cap = visibleOnly ? (Number.isInteger(limit) ? Math.max(0, Math.min(MAX_VISIBLE, limit)) : 0) : Infinity;
    if (cap === 0) return 0;
    const candidates = (visibleOnly ? visibleStates(ordered()) : ordered().filter(state => state.selected))
      .filter(state => state.mode !== 'busy' && state.mode !== 'done' && state.img.isConnected && state.img.valid);
    const queue = (visibleOnly ? candidates.slice(0, cap) : candidates).map(
      state => ({ state, source: sourceOf(state.img) })
    );
    const queued = queue.length;
    if (!queued) return 0;
    const hasGen = validStopGen(stopGen);
    const turnPromise = hasGen ? null : requestTurn();
    const epoch = ++batchEpoch;
    batchGen = hasGen ? stopGen : null;
    batchStopCeiling = null;
    batchRunning = true;
    panel.refresh();
    const run = async () => {
      let turnStopGen = hasGen ? stopGen : null;
      if (turnPromise) {
        const turn = await turnPromise;
        if (epoch !== batchEpoch) return;
        if (!turn.ok) {
          const first = queue.find(({ state, source }) => current(state, source));
          queue.length = 0;
          if (first) await start(first.state, false, shownTranslator, first.source, turn);
          return;
        }
        turnStopGen = turn.stopGen;
        if (batchStopCeiling !== null && turnStopGen < batchStopCeiling) {
          queue.length = 0;
          return;
        }
        batchGen = turnStopGen;
        batchStopCeiling = null;
      }
      const worker = async () => {
        for (let entry = queue.shift(); entry && epoch === batchEpoch; entry = queue.shift()) {
          const { state, source } = entry;
          if (!current(state, source)) continue;
          const errorCode = await start(state, false, shownTranslator, source, turnStopGen);
          // Later images in this batch would meet the same admission error.
          if ([
            'no-app', 'not-paired', 'not-ready', 'many', 'client-version', 'translator-unknown',
            'translator-changed', 'api-rate-limit', 'token-cap', 'token-ledger', 'stopped'
          ].includes(errorCode)) {
            queue.length = 0;
            break;
          }
        }
      };
      await Promise.all([worker(), worker()]);
    };
    run().finally(() => {
      if (epoch === batchEpoch) {
        batchRunning = false;
        batchGen = null;
        batchStopCeiling = null;
      }
      panel.refresh();
    });
    return queued;
  }

  const imageError = text => Object.assign(new Error(text), { code: 'image' });

  /** A blob as a data URL, at most 20 MB. */
  async function dataUrl(blob) {
    if (blob.size > 20 * 1024 * 1024) throw imageError(t('imageLargerThan20Mb'));
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(reader.result);
      reader.onerror = () => reject(imageError(t('couldNotReadImage')));
      reader.readAsDataURL(blob);
    });
  }

  /** An image of a page in the user's own network, read from this tab: the
      background never reads the local network, and the browser blocks it if
      it tries (background.js GUARD). Same-origin images always work; another
      machine must allow it (CORS). */
  async function readHere(source) {
    let response;
    try {
      response = await fetch(source, { credentials: 'include', cache: 'default', signal: AbortSignal.timeout(20000) });
    }
    catch { throw imageError(t('imageAnotherMachineLocalNetwork')); }
    if (!response.ok) throw imageError(t('couldNotLoadImageHttp', { status: response.status }));
    const mime = (response.headers.get('content-type') || '').split(';')[0].trim().toLowerCase();
    if (!isRasterImage(mime)) {
      await response.body?.cancel();
      throw imageError(t('addressDoesNotReturnImage'));
    }
    return dataUrl(new Blob(await readLimited(response, () => imageError(t('imageLargerThan20Mb'))), { type: mime }));
  }

  const inOwnNetwork = source => {
    try {
      return isPrivateHost(location.hostname) && isPrivateHost(new URL(source, location.href).hostname);
    } catch { return false; }
  };

  /** A base64 payload without the ASCII whitespace browsers ignore in it. */
  const compact = payload => payload.replace(/[\t\n\f\r ]+/g, '');
  /** The format of a base64 data URL from its first bytes: 'png', 'jpeg', 'webp', or '' for any other. */
  function formatOf(image) {
    let head;
    try {
      head = atob(compact(image.slice(image.indexOf(',') + 1, image.indexOf(',') + 1 + 4096)).slice(0, 24));
    } catch {
      return '';
    }
    if (head.startsWith('\x89PNG')) return 'png';
    if (head.startsWith('\xff\xd8\xff')) return 'jpeg';
    if (head.startsWith('RIFF') && head.slice(8, 12) === 'WEBP') return 'webp';
    return '';
  }
  async function readImage(state, source) {
    renderer.checkSize(state.img.naturalWidth, state.img.naturalHeight);
    let image;
    if (state.img.kind === 'canvas') image = state.img.pixels();
    else if (source.startsWith('data:')) image = source;
    else if (source.startsWith('blob:')) {
      let response;
      try { response = await fetch(source); }
      catch { throw imageError(t('couldNotReadImage')); }
      if (!response.ok) throw imageError(t('couldNotReadImage'));
      const mime = (response.headers.get('content-type') || '').split(';')[0].trim().toLowerCase();
      if (!isRasterImage(mime)) {
        await response.body?.cancel();
        throw imageError(t('addressDoesNotReturnImage'));
      }
      image = await dataUrl(
        new Blob(await readLimited(response, () => imageError(t('imageLargerThan20Mb'))), { type: mime })
      );
    }
    else if (inOwnNetwork(source)) image = await readHere(source);
    else image = (await message('FETCH_IMAGE', { url: source })).image;
    const bitmap = await renderer.decodeImage(image);
    try {
      renderer.checkSize(bitmap.width, bitmap.height);
      // The app reads PNG, JPEG and WebP and refuses bytes that are not what
      // their label says. Servers send wrong labels (WebP as image/jpeg), so a
      // picture in one of these formats is labelled from its bytes. Anything
      // else is redrawn as PNG.
      const format = formatOf(image);
      if (format) image = `data:image/${format};base64,${compact(image.slice(image.indexOf(',') + 1))}`;
      else if (!/^data:image\/(png|jpeg|webp);base64,/i.test(image)) {
        const canvas = document.createElement('canvas');
        canvas.width = bitmap.width;
        canvas.height = bitmap.height;
        canvas.getContext('2d').drawImage(bitmap, 0, 0);
        image = canvas.toDataURL('image/png');
        canvas.width = canvas.height = 0;
      }
      return { image, bitmap };
    } catch (error) {
      bitmap.close();
      throw error;
    }
  }

  async function sendCreateJob(payload) {
    const response = await api.runtime.sendMessage({ type: 'CREATE_JOB', ...payload });
    if (!response?.ok) {
      const error = new Error(response?.error || t('extensionWasJustUpdatedReload'));
      error.code = response?.code || 'extension';
      if (response && Object.hasOwn(response, 'translator'))
        error.translator = validateTranslator(response.translator);
      if (response && validStopGen(response.stopGen)) error.stopGen = response.stopGen;
      if (response && typeof response.posted === 'boolean') error.posted = response.posted;
      throw error;
    }
    return response.data;
  }

  async function submitJob(image, bypassCache, shownTranslator, page, since, generation, state, expectedSource, stopGen) {
    const syncPage = () => {
      if (page !== pageId && revivedFrom === page) {
        page = pageId;
        since = pageSince;
      }
    };
    const active = () => {
      syncPage();
      return generation === state.generation && !pageLeft && page === pageId && current(state, expectedSource);
    };
    if (!active()) return null;
    let reg = registration;
    let regResult = await reg;
    if (!active()) return null;
    let retried = false;
    if (!regResult.ok || regResult.page !== page) {
      retried = true;
      reg = registration === reg ? announceFrame(page, since) : registration;
      regResult = await reg;
      if (!active()) return null;
      if (!regResult.ok || regResult.page !== page) {
        throw regResult.error || Object.assign(new Error(t('couldNotTranslateImage')), { code: 'unregistered' });
      }
    }
    for (;;) {
      const sentPage = page;
      const submission = newToken();
      if (!active()) return null;
      state.submission = submission;
      state.submissionPage = sentPage;
      try {
        const job = await sendCreateJob({ image, bypassCache, translator: shownTranslator, page, stopGen, submission });
        return { job, page };
      } catch (error) {
        if (generation === state.generation && state.submission === submission) {
          state.submission = null;
          state.submissionPage = null;
        }
        const recoverable = error.code === 'unregistered' || error.code === 'page-left';
        if (!recoverable) throw error;
        if (error.posted === true) {
          // The app already accepted this POST and background cancelled it: never auto-resend,
          // but recover registration for subsequent actions and end this turn cleanly.
          if (!pageLeft && pageId === sentPage) {
            if (error.code === 'page-left') recoverRevokedPage(sentPage);
            else if (registration === reg) void announceFrame(pageId, pageSince);
          }
          return null;
        }
        if (error.posted !== false || retried || !active()) throw error;
        retried = true;
        if (error.code === 'page-left') {
          if (page === sentPage) {
            if (!recoverRevokedPage(sentPage)) throw error;
            syncPage();
          }
          reg = registration;
        } else {
          reg = page === sentPage && registration === reg ? announceFrame(page, since) : registration;
        }
        regResult = await reg;
        if (!active()) return null;
        if (!regResult.ok || regResult.page !== page) throw regResult.error || error;
      }
    }
  }

  async function start(state, bypassCache, shownTranslator, expectedSource = sourceOf(state.img), turn = null) {
    revive();
    if (state.mode === 'busy' || !settings.enabled || activeEditor || !current(state, expectedSource)) return '';
    if (state.source !== expectedSource) {
      state.selected = true;
      reset(state);
    }
    const generation = ++state.generation;
    const hasGen = validStopGen(turn);
    const failedTurn = !hasGen && turn && typeof turn === 'object' && turn.ok === false ? turn : null;
    const turnPromise = !hasGen && !failedTurn ? requestTurn() : null;
    state.turnGen = hasGen ? turn : null;
    state.stopCeiling = null;
    let page = pageId, since = pageSince;
    const restore = () => setMode(state, state.result ? 'done' : 'idle');
    setMode(state, 'busy', t('gettingImage'));
    try {
      let stopGen = hasGen ? turn : null;
      if (failedTurn) {
        throw failedTurn.error || Object.assign(new Error(t('couldNotTranslateImage')), { code: 'unregistered' });
      }
      if (turnPromise) {
        const began = await turnPromise;
        if (generation !== state.generation) return '';
        if (!current(state, expectedSource)) {
          restore();
          return '';
        }
        if (!began.ok)
          throw began.error || Object.assign(new Error(t('couldNotTranslateImage')), { code: 'unregistered' });
        stopGen = began.stopGen;
        state.turnGen = stopGen;
        if (state.stopCeiling !== null && stopGen < state.stopCeiling) {
          restore();
          return 'stopped';
        }
        state.stopCeiling = null;
      }
      if (!shownTranslator) {
        const status = await refreshTranslator();
        if (generation !== state.generation) return '';
        if (!current(state, expectedSource)) {
          restore();
          return '';
        }
        if (status.message) throw Object.assign(new Error(status.message), { code: status.state });
        if (!status.ready) throw Object.assign(new Error(t('modelsNotReadyOpenManga')), { code: 'not-ready' });
        throw Object.assign(new Error(t('appsTranslationMethodUnknownCheck')), { code: 'translator-unknown' });
      }
      if (!current(state, expectedSource)) {
        restore();
        return '';
      }
      let { image, bitmap } = await readImage(state, expectedSource);
      if (generation !== state.generation) {
        bitmap.close();
        return '';
      }
      if (!current(state, expectedSource)) {
        bitmap.close();
        restore();
        return '';
      }
      state.bitmap = bitmap;
      const pixels = fingerprint(image);
      const keptImage = image;
      setMode(state, 'busy', t('sendingImage'));
      const submitted = await submitJob(
        image, bypassCache, shownTranslator, page, since, generation, state, expectedSource, stopGen
      );
      image = null;
      if (!submitted) {
        if (generation === state.generation) restore();
        return '';
      }
      const job = submitted.job;
      page = submitted.page;
      if (generation !== state.generation || !current(state, expectedSource)) {
        if (!pageLeft && page === pageId) message('CANCEL_JOB', { id: job.id, page }).catch(() => {});
        if (generation === state.generation) restore();
        return '';
      }
      state.jobId = job.id;
      state.jobPage = page;
      state.submission = null;
      state.submissionPage = null;
      for (;;) {
        const progress = await message('POLL_JOB', { id: job.id, page });
        if (generation !== state.generation) return '';
        if (!current(state, expectedSource)) {
          if (!pageLeft && page === pageId) message('CANCEL_JOB', { id: job.id, page }).catch(() => {});
          restore();
          return '';
        }
        if (progress.status === 'error') {
          const code = typeof progress.code === 'string' && /^[a-z-]{1,32}$/.test(progress.code) ? progress.code : 'job';
          throw Object.assign(new Error(progress.error || t('couldNotTranslateImage')), { code });
        }
        if (progress.status === 'cancelled') {
          restore();
          return '';
        }
        if (progress.status === 'done') {
          await show(state, progress.result, generation, pixels, expectedSource, keptImage);
          return '';
        }
        setMode(state, 'busy', progress.label || t('workingEllipsis'));
        await wait(state, 1000);
        if (generation !== state.generation) return '';
        if (!current(state, expectedSource)) {
          if (!pageLeft && page === pageId) message('CANCEL_JOB', { id: job.id, page }).catch(() => {});
          restore();
          return '';
        }
      }
    } catch (error) {
      if (generation !== state.generation) return '';
      if (state.jobId && !pageLeft && page === pageId) message('CANCEL_JOB', { id: state.jobId, page }).catch(() => {});
      if (!current(state, expectedSource)) {
        restore();
        return '';
      }
      // The user pressed Stop for this tab or this image: not a failure of this image.
      if (error.code === 'stopped') {
        restore();
        return 'stopped';
      }
      if (error.code === 'cancelled') {
        restore();
        return '';
      }
      const lostConnection = ['no-app', 'not-paired', 'many', 'client-version', 'unverified'].includes(error.code);
      if (Object.hasOwn(error, 'translator') || lostConnection) {
        healthRequest++;
        showTranslator(error.translator ?? null);
      }
      if (lostConnection || error.code === 'translator-changed' || error.code === 'translator-unknown')
        translatorRejections++;
      const code = error.code || '';
      setMode(state, 'error', error.message || t('couldNotTranslateImage'), code);
      return code;
    } finally {
      if (generation === state.generation) {
        state.jobId = null;
        state.jobPage = null;
        state.submission = null;
        state.submissionPage = null;
        state.turnGen = null;
        state.stopCeiling = null;
        state.bitmap?.close();
        state.bitmap = null;
        trimPictures();
      }
    }
  }

  /** Draws a job's result; `pixels` is the fingerprint of the image sent. */
  async function show(state, result, generation, pixels, expectedSource, sourceImage = null) {
    if (!Array.isArray(result?.regions))
      throw Object.assign(new Error(t('appReturnedInvalidResult')), { code: 'job' });
    if (!result.regions.length) {
      clearCanvas(state);
      clearSourceImage(state);
      Object.assign(state, {
        result: null, pixels: null, showing: false, stale: false, evicted: false,
        smallText: 0, exportError: '', editorError: ''
      });
      setMode(state, 'error', result.warnings?.[0] || t('noTextFoundImage'), 'no-text');
      return;
    }
    const release = await renderer.prepareResult(result);
    let rendered;
    try {
      if (generation !== state.generation) return;
      if (!current(state, expectedSource)) {
        setMode(state, state.result ? 'done' : 'idle');
        return;
      }
      rendered = renderer.render(state.bitmap, result.regions, drawOptions(result));
    } finally {
      release();
    }
    rendered.canvas.className = 'ml-picture';
    state.placeable = placeable(state);
    rendered.canvas.hidden = !state.placeable;
    setCanvas(state, rendered.canvas);
    setSourceImage(state, sourceImage);
    state.item.prepend(rendered.canvas);
    if (shownNow(state)) state.lastShown = nowMono();
    Object.assign(state, {
      result, pixels, showing: true, stale: false, font: settings.fontFamily,
      smallText: rendered.smallText || 0, exportError: '', editorError: ''
    });
    setMode(state, 'done');
    trimPictures();
    scheduleLayout();
  }

  /** Opens the editor on the image as it is now. The editor owns the bitmap
      and holds the result's restoration patches until it closes; if it does
      not open, both are let go here. */
  async function openEditor(state) {
    if (activeEditor || state.mode === 'busy') return;
    if (state.stale && !state.sourceImage) {
      state.editorError = t('imageChangedCannotOpenEditor');
      draw(state);
      return;
    }
    const generation = state.generation, source = sourceOf(state.img), { result } = state, request = ++editorRequest;
    const startPage = pageId;
    const stillMine = () => request === editorRequest && generation === state.generation && source === sourceOf(state.img)
      && result === state.result && state.img.isConnected && state.mode !== 'busy' && !activeEditor;
    let bitmap = null, release = null, inputImage = null;
    try {
      if (state.stale) {
        inputImage = state.sourceImage;
        bitmap = await renderer.decodeImage(inputImage);
        if (!stillMine()) return;
      } else if (state.img.kind !== 'canvas' && result && state.sourceImage) {
        inputImage = state.sourceImage;
        bitmap = await renderer.decodeImage(inputImage);
        if (!stillMine()) return;
      } else {
        const read = await readImage(state, source);
        bitmap = read.bitmap;
        inputImage = read.image;
        if (!stillMine()) return;
        const readPixels = fingerprint(read.image);
        // The image shows other content than the result was made from: the
        // result and its hand edits are kept (never `changed()` here); the
        // editor opens on the bytes that were translated, if they are kept.
        if (result && readPixels !== state.pixels) {
          if (!state.stale) markStale(state);
          bitmap.close();
          bitmap = null;
          if (!state.sourceImage) {
            state.editorError = t('imageChangedCannotOpenEditor');
            draw(state);
            return;
          }
          inputImage = state.sourceImage;
          bitmap = await renderer.decodeImage(inputImage);
          if (!stillMine()) return;
        }
      }
      const pixels = state.stale && state.pixels ? state.pixels : fingerprint(inputImage);
      if (result) release = await renderer.prepareResult(result);
      if (!stillMine()) return;
      const held = release;
      if (state.editorError) {
        state.editorError = '';
        draw(state);
      }
      activeEditor = overlay.editor(root, {
        bitmap, result, font: () => settings.fontFamily,
        canDownload: () => !pageLeft && pageId === startPage && generation === state.generation,
        onApply: (nextResult, canvas, smallText) => {
          if (generation !== state.generation || source !== sourceOf(state.img)) return;
          const translated = nextResult.regions.some(region => region.translated?.trim());
          if (translated) {
            canvas.className = 'ml-picture';
            state.placeable = placeable(state);
            canvas.hidden = !state.placeable || state.stale;
            setCanvas(state, canvas);
            setSourceImage(state, inputImage);
            state.item.prepend(canvas);
            Object.assign(state, {
              result: nextResult, pixels, showing: true, font: settings.fontFamily,
              smallText: smallText || 0, exportError: '', editorError: ''
            });
          } else {
            clearCanvas(state);
            clearSourceImage(state);
            Object.assign(state, {
              result: null, pixels: null, showing: false, stale: false, evicted: false,
              font: settings.fontFamily, smallText: 0, exportError: '', editorError: ''
            });
          }
          setMode(state, translated ? 'done' : 'idle');
          trimPictures();
          scheduleLayout();
        },
        onClose: () => {
          activeEditor = null;
          editing = null;
          held?.();
          trimPictures();
          state.toolbar.querySelector('button')?.focus?.({ preventScroll: true });
        }
      });
      positionViewportBox(activeEditor);
      editing = state;
      bitmap = null;
      release = null;
    } catch (error) {
      // A newer request, a job started or a reset meanwhile owns the image now: its state stays.
      if (stillMine()) {
        if (state.stale) {
          state.editorError = t('imageChangedCannotOpenEditor');
          draw(state);
        } else {
          setMode(state, 'error', error.message || t('couldNotOpenEditor'), error.code || '');
        }
      }
    } finally {
      bitmap?.close();
      release?.();
    }
  }

  function attach(element, force = false) {
    const img = imageSources.of(element);
    if (states.has(img.element)) return states.get(img.element);
    if (!img.valid || !img.complete || !img.naturalWidth
      || (!force && (img.naturalWidth < settings.minWidth || img.naturalHeight < settings.minHeight))) return null;
    const item = overlay.el('div', 'ml-item'), toolbar = overlay.el('div', 'ml-toolbar');
    item.append(toolbar);
    root.append(item);
    const initialSource = sourceOf(img);
    const state = {
      img, item, toolbar, source: initialSource, shownSource: initialSource,
      generation: 0, mode: 'idle', label: '', errorCode: '',
      result: null, pixels: null, canvas: null, sourceImage: null,
      showing: false, selected: true, stale: false, evicted: false,
      placeable: true, smallText: 0, exportError: '', editorError: '',
      jobId: null, jobPage: null, submission: null, submissionPage: null,
      turnGen: null, stopCeiling: null, font: null, redraws: 0,
      pendingRedraw: null, redrawing: false, lastShown: 0, onScreen: false
    };
    states.set(img.element, state);
    resize.observe(img.element);
    visibility?.observe(img.element);
    draw(state);
    return state;
  }

  function layout() {
    framePending = false;
    mountHost();
    styleHost();
    // While the overlay is in a top box, pictures outside it are hidden and blocked by the browser.
    const box = host.parentElement !== document.documentElement ? host.parentElement : null;
    const origin = hostOrigin();
    positionPanel(origin);
    positionViewportBox(activeEditor, origin);
    positionViewportBox(activeDialog, origin);
    for (const [element, state] of states) {
      const img = state.img;
      if (!img.isConnected || !img.valid) {
        reset(state);
        resize.unobserve(element);
        visibility?.unobserve(element);
        state.item.remove();
        states.delete(element);
        continue;
      }
      const currentSource = sourceOf(img);
      if (state.source !== currentSource) {
        state.selected = true;
        reset(state);
      }
      state.shownSource = currentSource;
      const rect = element.getBoundingClientRect(), css = getComputedStyle(element);
      const shown = settings.enabled && (!box || inside(box, element)) && rect.width > 20 && rect.height > 20 && rect.bottom > 0 && rect.right > 0
        && rect.top < innerHeight && rect.left < innerWidth
        && css.visibility !== 'hidden' && css.display !== 'none' && opacityOf(element) >= MIN_OPACITY;
      state.item.hidden = !shown;
      if (!shown) continue;
      const scaleX = img.offsetWidth ? rect.width / img.offsetWidth : 1,
        scaleY = img.offsetHeight ? rect.height / img.offsetHeight : 1;
      const padLeft = parseFloat(css.borderLeftWidth) + parseFloat(css.paddingLeft),
        padTop = parseFloat(css.borderTopWidth) + parseFloat(css.paddingTop);
      const left = rect.left + padLeft * scaleX, top = rect.top + padTop * scaleY;
      const width = Math.max(
        0, rect.width - (padLeft + parseFloat(css.borderRightWidth) + parseFloat(css.paddingRight)) * scaleX
      );
      const height = Math.max(
        0, rect.height - (padTop + parseFloat(css.borderBottomWidth) + parseFloat(css.paddingBottom)) * scaleY
      );
      Object.assign(state.item.style, {
        left: `${left - origin.left}px`, top: `${top - origin.top}px`,
        width: `${width}px`, height: `${height}px`, borderRadius: css.borderRadius
      });
      // Clip to the part of the image the page shows, as the image itself is clipped.
      const {
        left: clipLeft, top: clipTop, right: clipRight, bottom: clipBottom
      } = visibleBox(element);
      const insetTop = Math.max(0, clipTop - top), insetRight = Math.max(0, left + width - clipRight);
      const insetBottom = Math.max(0, top + height - clipBottom), insetLeft = Math.max(0, clipLeft - left);
      state.item.style.clipPath = `inset(${insetTop}px ${insetRight}px ${insetBottom}px ${insetLeft}px)`;
      state.toolbar.style.top = `${8 + insetTop}px`;
      state.toolbar.style.right = `${8 + insetRight}px`;
      const canPlace = placeable(state);
      if (state.placeable !== canPlace) {
        state.placeable = canPlace;
        if (state.mode === 'done') draw(state);
      }
      if (shownNow(state)) state.lastShown = nowMono();
      if (state.canvas) {
        // The picture fades with its image; the buttons over it never do.
        state.canvas.hidden = !state.showing || !canPlace || state.stale;
        state.canvas.style.opacity = css.opacity;
        state.canvas.style.objectFit = img.kind === 'background' ? img.backgroundFit : css.objectFit;
        state.canvas.style.objectPosition = img.kind === 'background' ? img.backgroundPosition : css.objectPosition;
      }
      if (outdated(state)) freshen(state);
    }
    markPointed();
    trimPictures();
  }
  function scheduleLayout() {
    if (!framePending) {
      framePending = true;
      requestAnimationFrame(layout);
    }
  }

  // The pointer's last place in the viewport, or null once it left the page. Checked
  // on every move (not on the next frame), so the toolbar is there before a quick
  // move to the corner presses it; and after each layout, as a scroll moves images
  // under a still pointer.
  let pointer = null;
  function markPointed() {
    for (const state of states.values()) {
      const r = state.item.getBoundingClientRect();
      const inside = pointer !== null && !state.item.hidden && pointer.x >= r.left && pointer.x < r.right
        && pointer.y >= r.top && pointer.y < r.bottom;
      state.item.classList.toggle('is-pointed', inside);
    }
  }
  function pointAt(event) {
    if (!event.isTrusted) return;
    pointer = { x: event.clientX, y: event.clientY };
    markPointed();
  }

  const observedRoots = new WeakSet();
  let observer;
  function scan() {
    scanPending = false;
    if (!settings.enabled) return;
    const found = imageSources.scan(document, settings.minWidth, settings.minHeight);
    found.sources.forEach(source => attach(source.element));
    for (const scope of found.roots) {
      if (scope === document || observedRoots.has(scope)) continue;
      observedRoots.add(scope);
      scope.addEventListener('load', scheduleScan, true);
      observer.observe(scope, {
        childList: true,
        subtree: true,
        attributes: true,
        attributeFilter: ['src', 'srcset', 'sizes', 'style', 'class', 'width', 'height', 'open']
      });
    }
    scheduleLayout();
    panel.refresh();
  }
  function scheduleScan() {
    if (!scanPending) {
      scanPending = true;
      setTimeout(scan, 150);
    }
  }
  const resize = new ResizeObserver(scheduleLayout);
  // Root-viewport visibility via IntersectionObserver in every frame: used by
  // subframe visibleStates and by shownNow() for canvas eviction/redisplay.
  const visibility = hasIO ? new IntersectionObserver(entries => {
    let anyChanged = false;
    for (const entry of entries) {
      const state = states.get(entry.target);
      if (!state) continue;
      const next = Boolean(entry.isIntersecting && entry.intersectionRatio >= VISIBLE_RATIO);
      if (state.onScreen !== next) {
        state.onScreen = next;
        anyChanged = true;
      }
    }
    if (anyChanged) {
      for (const state of states.values()) {
        if (shownNow(state)) {
          state.lastShown = nowMono();
          if (outdated(state)) freshen(state);
        }
      }
      trimPictures();
    }
  }, { root: null, threshold: [VISIBLE_RATIO] }) : null;

  function contextTarget(path) {
    for (const node of path) {
      if (!node || typeof node !== 'object' || !('tagName' in node) || node === host) continue;
      if (node instanceof HTMLImageElement
        || (typeof HTMLCanvasElement === 'function' && node instanceof HTMLCanvasElement)) return node;
      if (['SCRIPT', 'STYLE', 'LINK', 'META', 'SVG', 'VIDEO', 'HTML', 'BODY'].includes(node.tagName)) continue;
      const img = imageSources.of(node);
      if (img && img.kind === 'background' && img.valid) return node;
    }
    return null;
  }
  function recordContextMenu(event) {
    if (!event?.isTrusted) return;
    lastContext = null;
    const path = typeof event.composedPath === 'function' ? event.composedPath() : [event.target];
    const target = contextTarget(path);
    if (!target) return;
    const img = imageSources.of(target);
    const source = img ? sourceOf(img) : '';
    if (source) lastContext = { element: target, source, at: nowMono() };
  }

  function summary() {
    const all = [...states.values()];
    return {
      count: all.length,
      visible: visibleStates(ordered()).length,
      busy: all.filter(state => state.mode === 'busy').length,
      done: all.filter(state => state.mode === 'done').length,
      enabled: settings.enabled,
      translatorRejections
    };
  }

  async function init() {
    settings = await loadSettings();
    applyLook(settings, root);
    observer = new MutationObserver(records => {
      if (records.some(record => record.target !== host && !host.contains(record.target))) {
        scheduleScan();
        scheduleLayout();
      }
    });
    observer.observe(document.documentElement, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ['src', 'srcset', 'sizes', 'style', 'class', 'width', 'height', 'open']
    });
    hostObserver = new MutationObserver(() => scheduleLayout());
    // A dialog opening or closing changes `open`; fullscreen has its own event.
    document.addEventListener('fullscreenchange', scheduleLayout, true);
    hostObserver.observe(host, { attributes: true, attributeFilter: ['style', 'class'] });
    document.addEventListener('load', event => { if (event.target instanceof HTMLImageElement) scheduleScan(); }, true);
    document.addEventListener('contextmenu', recordContextMenu, true);
    addEventListener('scroll', () => {
      scheduleLayout();
      scheduleScan();
    }, { passive: true, capture: true });
    addEventListener('resize', () => {
      scheduleLayout();
      scheduleScan();
    }, { passive: true });
    // A touch has no hover: a tap on an image shows its toolbar until a tap elsewhere.
    addEventListener('pointermove', pointAt, { passive: true, capture: true });
    addEventListener('pointerdown', pointAt, { passive: true, capture: true });
    document.addEventListener('pointerout', event => {
      if (event.isTrusted && !event.relatedTarget) {
        pointer = null;
        markPointed();
      }
    }, { passive: true, capture: true });
    // An image that fades in gets its toolbar once it is there.
    for (const name of ['transitionend', 'animationend'])
      addEventListener(name, scheduleLayout, { passive: true, capture: true });
    addEventListener('pagehide', event => {
      if (!event?.isTrusted || pageLeft) return;
      const leaving = pageId;
      pageLeft = true;
      revivedFrom = null;
      lastContext = null;
      cancelPanelCheck?.(true);
      stopAll(false);
      activeEditor?.dispose();
      message('LEAVE', { page: leaving }).catch(() => {});
    });
    addEventListener('pageshow', event => {
      if (!event?.isTrusted || !event.persisted) return;
      revive(true);
    });
    // Back on the page: the translator, language or look may have changed.
    document.addEventListener('visibilitychange', event => {
      if (event?.isTrusted && !document.hidden) void refreshTranslator();
    });
    api.storage.onChanged.addListener(async (changes, area) => {
      if (area !== 'local' || !changes.settings) return;
      const next = await loadSettings();
      // A result in another language is stale. A new font only redraws each
      // picture from the result it keeps, with its hand edits; a running job
      // goes on. The size threshold only changes which images get a toolbar.
      const stale = next.sourceLanguage !== settings.sourceLanguage || next.targetLanguage !== settings.targetLanguage;
      const refont = next.fontFamily !== settings.fontFamily;
      const relabel = next.interface !== settings.interface;
      settings = next;
      applyLook(settings, root);
      for (const state of states.values()) {
        if (stale || !settings.enabled) reset(state);
        else freshen(state);
      }
      if (refont) activeEditor?.refresh();
      // A new interface language redraws every toolbar and the panel; a
      // translation itself stays, it is in the target language.
      if (relabel) {
        for (const state of states.values()) overlay.drawToolbar(state, hooks, translator);
        panel.relabel();
        activeEditor?.relabel();
      }
      if (!settings.enabled) {
        stopAll();
        closePanel();
      }
      scan();
      scheduleLayout();
    });
    api.runtime.onMessage.addListener((request, sender, sendResponse) => {
      if (sender.id !== api.runtime.id) return false;
      revive();
      if (request.type === 'PAGE') {
        if (request.action === 'WHO') {
          sendResponse({ page: pageId });
          return false;
        }
        if (request.action === 'ANNOUNCE') {
          const alreadyPending = registrationState.status === 'pending' && registrationState.page === pageId;
          if (!pageLeft && !alreadyPending) {
            void announceFrame();
          }
          sendResponse({});
          return false;
        }
        if (request.action === 'OPEN_PANEL') {
          if (!settings.enabled || !usable()) {
            sendResponse({ ...summary(), opened: false });
            return false;
          }
          panelCheckToken += 1;
          const token = panelCheckToken;
          cancelPanelCheck?.();
          panel.open(true, { focus: false });
          if (!panel.isOpen) {
            sendResponse({ ...summary(), opened: false });
            return false;
          }
          positionPanel();
          if (!isSubframe) {
            panel.focus();
            sendResponse({ ...summary(), opened: true });
            return false;
          }
          const target = panel.element;
          let done = false, timer = null, io = null;
          const finish = (opened, closeIfFailed = true) => {
            if (done) return;
            done = true;
            if (timer !== null) {
              clearTimeout(timer);
              timer = null;
            }
            if (cancelPanelCheck === abort) cancelPanelCheck = null;
            try { io?.disconnect?.(); } catch { /* ignore */ }
            const stillMine = token === panelCheckToken && !pageLeft && settings.enabled && usable() && panel.isOpen;
            const ok = Boolean(opened && stillMine);
            if (ok) panel.focus();
            else if (closeIfFailed && token === panelCheckToken) panel.open(false);
            sendResponse({ ...summary(), opened: ok });
          };
          const abort = (close = false) => finish(false, close);
          cancelPanelCheck = abort;
          try {
            io = new IntersectionObserver(entries => {
              const entry = entries.find(item => item.target === target) || entries[0];
              if (!entry) return;
              finish(Boolean(entry.isIntersecting && entry.intersectionRatio >= 0.5));
            }, { root: null, threshold: [0, 0.5] });
            io.observe(target);
          } catch {
            finish(false);
            return false;
          }
          if (!done) {
            timer = setTimeout(() => finish(false), PANEL_IO_MS);
            return true;
          }
          return false;
        }
        if (request.action === 'CLOSE_PANEL') closePanel();
        if (request.action === 'TRANSLATE_VISIBLE') {
          if (request.stopGen !== undefined && !validStopGen(request.stopGen)) {
            sendResponse({ ...summary(), queued: 0 });
            return false;
          }
          const limit = request.limit === undefined ? MAX_VISIBLE : request.limit;
          const queued = runBatch(true, validateTranslator(request.translator), limit, request.stopGen);
          sendResponse({ ...summary(), queued });
          return false;
        }
        if (request.action === 'STOP_ALL') {
          const stopGen = validStopGen(request.stopGen) ? request.stopGen : undefined;
          stopAll(true, stopGen);
        }
        sendResponse(request.action === 'SUMMARY' ? { ...summary(), page: pageId } : summary());
        return false;
      }
      if (request.type !== 'TRANSLATE_IMAGE') return false;
      if ((request.stopGen !== undefined && !validStopGen(request.stopGen))
        || (request.page !== undefined && request.page !== pageId)) {
        sendResponse({ ok: false });
        return false;
      }
      const record = lastContext;
      lastContext = null;
      let target = null;
      if (record && typeof request.url === 'string' && request.url) {
        const age = nowMono() - record.at;
        if (age >= 0 && age < CONTEXT_TTL_MS && record.element?.isConnected) {
          const img = imageSources.of(record.element);
          const liveSource = img ? sourceOf(img) : '';
          if (liveSource && liveSource === record.source && request.url === record.source) {
            target = record.element;
          }
        }
      }
      const state = target && settings.enabled ? attach(target, true) : null;
      if (state) {
        scheduleLayout();
        void start(state, false, translator, sourceOf(state.img), request.stopGen);
      }
      else if (target && !settings.enabled) message('OPEN_OPTIONS').catch(() => {});
      sendResponse({ ok: Boolean(state) });
      return false;
    });
    announceFrame();
    scan();
    if (!document.hidden) void refreshTranslator();
  }
  init().catch(() => host.remove());
})();
