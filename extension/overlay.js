/* In-page controls, drawn inside the closed Shadow DOM of content.js:
   toolbar on each image, its menu, the image panel, the text dialog and the
   editor. Text from pages or models only ever goes in through textContent,
   value or the canvas. */
(() => {
  'use strict';
  const SVG = 'http://www.w3.org/2000/svg';
  const { t, translatorLabel } = MangaLens;

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text != null) node.textContent = text;
    return node;
  }

  /** Inline SVG from the icon shapes the build extracts from ui-kit/icons. */
  function icon(name) {
    const svg = document.createElementNS(SVG, 'svg');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('aria-hidden', 'true');
    svg.setAttribute('focusable', 'false');
    svg.setAttribute('class', `ml-svg is-${name}`);
    for (const [tag, attributes] of MangaLens.icons[name] || []) {
      const shape = document.createElementNS(SVG, tag);
      for (const [key, value] of Object.entries(attributes)) shape.setAttribute(key, value);
      svg.append(shape);
    }
    return svg;
  }

  function button(
    text,
    onClick,
    { primary = false, iconName = '', label = '', title = '', className = '', key = '' } = {}
  ) {
    const node = el('button', `ml-button${primary ? ' primary' : ''}${className ? ` ${className}` : ''}`);
    node.type = 'button';
    if (key) node.dataset.key = key;
    if (iconName) node.append(icon(iconName));
    if (text) node.append(text);
    if (label) node.setAttribute('aria-label', label);
    if (title) node.title = title;
    node.addEventListener('click', event => {
      event.preventDefault();
      event.stopPropagation();
      if (event.isTrusted !== false) onClick(event);
    });
    return node;
  }

  /** Saves the picture. The link is never put in the page: a page that saw it
      (a MutationObserver, a click listener) could read the blob, which holds
      the translation and an image the page itself may not be allowed to read. */
  function download(canvas, name, canDownload = () => true) {
    return new Promise(resolve => {
      canvas.toBlob(blob => {
        try {
          if (!blob || !canDownload()) return;
          const url = URL.createObjectURL(blob), link = document.createElement('a');
          link.href = url;
          link.download = name;
          link.click();
          setTimeout(() => URL.revokeObjectURL(url), 10000);
        } finally {
          resolve();
        }
      }, 'image/png');
    });
  }

  // Short words for the toolbar; the full message is its tooltip and is listed in the panel.
  const SHORT = {
    'no-app': 'appNotFound',
    'not-paired': 'notPaired',
    'not-ready': 'modelsNotReady',
    many: 'severalAppsOpen',
    'client-version': 'wrongVersion',
    'queue-full': 'queueFull',
    restarted: 'appRestarted',
    image: 'cannotReadImage',
    truncated: 'outTokens',
    'token-cap': 'tokenCapReached',
    'token-ledger': 'tokenLedgerError',
    changed: 'imageChanged'
  };
  // Only the table's own keys: a code such as 'constructor' must not reach Object.prototype.
  const shortError = code => t(Object.hasOwn(SHORT, code) ? SHORT[code] : 'translationFailed');

  /** The toolbar of one image: idle, busy, done (with menu), or error. */
  function drawToolbar(state, hooks, translator) {
    const bar = state.toolbar;
    const rootNode = typeof bar.getRootNode === 'function' ? bar.getRootNode() : null;
    const active = rootNode?.activeElement || null;
    const hadFocus = Boolean(active && typeof bar.contains === 'function' && bar.contains(active));
    const focusKey = hadFocus ? (active.dataset?.key || '') : '';
    const notice = state.mode === 'done' && state.result
      ? (MangaLens.renderer?.translationNotice?.(state.result, state.smallText || 0) || '')
      : '';
    bar.replaceChildren();
    bar.className = `ml-toolbar${
      state.mode === 'busy'
        ? ' is-busy'
        : (state.mode === 'error' || (state.mode === 'done' && state.stale))
          ? ' is-error'
          : ''
    }${notice ? ' has-notice' : ''}`;
    bar.removeAttribute('title');
    if (state.mode === 'busy') {
      const status = el('span', 'ml-toolbar-status');
      status.setAttribute('role', 'status');
      status.append(icon('loader'), state.label || t('workingEllipsis'));
      bar.append(
        status,
        button(t('stopButton'), () => hooks.stop(state), { label: t('stopTranslatingImage'), key: 'stop' })
      );
    } else if (state.mode === 'done') {
      if (state.stale) {
        const status = el('span', 'ml-toolbar-status is-alarm');
        status.setAttribute('role', 'alert');
        const problem = state.editorError || state.exportError;
        status.append(icon('circle-alert'), problem || t('imageChanged'));
        bar.title = problem || t('imageChangedTranslateAgain');
        const title = translatorLabel(translator);
        bar.append(
          status,
          button(
            t('translateAgain'),
            () => (hooks.retranslate || hooks.translate)(state, translator),
            { label: t('translateImageAgain'), title, key: 'retry' }
          )
        );
      } else if (state.placeable === false) {
        if (state.exportError) {
          const alarm = el('span', 'ml-toolbar-status is-alarm');
          alarm.setAttribute('role', 'alert');
          alarm.append(icon('circle-alert'), state.exportError);
          bar.append(alarm);
        }
        const status = el('span', 'ml-toolbar-status');
        status.setAttribute('role', 'status');
        status.append(t('cannotPlaceOverRotatedSkewed'));
        bar.title = t('pageRotatedSkewedImageView');
        bar.append(status);
      } else {
        if (state.exportError) {
          const status = el('span', 'ml-toolbar-status is-alarm');
          status.setAttribute('role', 'alert');
          status.append(icon('circle-alert'), state.exportError);
          bar.append(status);
        }
        const showingTranslated = state.showing
          && !(state.evicted && !state.sourceImage && state.img?.kind !== 'canvas');
        const choice = el('div', 'ml-segmented');
        choice.setAttribute('role', 'radiogroup');
        choice.setAttribute('aria-label', t('showImage'));
        for (
          const [text, showing, key] of [
            ['viewOriginal', false, 'original'],
            ['viewTranslation', true, 'translated']
          ]
        ) {
          const option = el('button', '', t(text));
          option.type = 'button';
          option.dataset.key = key;
          option.setAttribute('role', 'radio');
          option.setAttribute('aria-checked', String(showingTranslated === showing));
          option.addEventListener('click', event => {
            event.preventDefault();
            event.stopPropagation();
            hooks.show(state, showing);
          });
          choice.append(option);
        }
        bar.append(choice);
      }
      if (notice) {
        bar.append(button('', () => hooks.openText?.(state), {
          iconName: 'circle-alert', label: t('imageHasWarnings'), title: notice,
          className: 'ml-icon-button ml-notice-badge', key: 'notice'
        }));
      }
      const more = button(
        '',
        event => hooks.menu(state, event.currentTarget, translator),
        { iconName: 'ellipsis', label: t('moreActions'), className: 'ml-icon-button', key: 'more' }
      );
      more.setAttribute('aria-haspopup', 'menu');
      bar.append(more);
    } else if (state.mode === 'error') {
      const status = el('span', 'ml-toolbar-status is-alarm');
      status.setAttribute('role', 'alert');
      const admissionError = ['translator-changed', 'translator-unknown', 'api-rate-limit'].includes(state.errorCode);
      status.append(icon('circle-alert'), admissionError ? state.label : shortError(state.errorCode));
      bar.title = state.label;
      const title = translatorLabel(translator);
      // The accessible name says what the button does; the tooltip says where the text goes.
      bar.append(
        status,
        button(
          t('tryAgain'),
          () => hooks.translate(state, translator),
          { label: t('translateImageAgain'), title, key: 'retry' }
        )
      );
    } else {
      const title = translatorLabel(translator);
      bar.append(
        button(
          t('translateButton'),
          () => hooks.translate(state, translator),
          { primary: true, iconName: 'languages', label: t('translateImage'), title, key: 'translate' }
        )
      );
    }
    if (hadFocus) {
      const byKey = /^[a-z-]+$/.test(focusKey) && typeof bar.querySelector === 'function'
        ? bar.querySelector(`[data-key="${focusKey}"]`)
        : null;
      const fallback = typeof bar.querySelectorAll === 'function'
        ? [...bar.querySelectorAll('button')].find(item => !item.disabled && !item.hidden) || null
        : (typeof bar.querySelector === 'function' ? bar.querySelector('button') : null);
      const target = byKey && !byKey.disabled && !byKey.hidden ? byKey : fallback;
      target?.focus?.({ preventScroll: true });
    }
  }

  /** A menu under `anchor`; closes on choice, Escape or a click elsewhere. */
  function openMenu(root, anchor, items, origin = { left: 0, top: 0, right: innerWidth }, toolbar = null) {
    root.querySelector('.ml-menu')?.remove();
    const triggerKey = anchor?.dataset?.key || '';
    const triggerBar = toolbar || (typeof anchor?.closest === 'function' ? anchor.closest('.ml-toolbar') : null);
    const isVisible = node => {
      if (!node || !node.isConnected || node.disabled) return false;
      for (let cur = node; cur; cur = cur.parentElement) {
        if (cur.hidden) return false;
      }
      return true;
    };
    const menu = el('div', 'ml-menu');
    menu.setAttribute('role', 'menu');
    const rect = anchor.getBoundingClientRect();
    menu.style.position = 'fixed';
    menu.style.top = `${Math.min(rect.bottom + 6, innerHeight - 200) - (origin?.top ?? 0)}px`;
    menu.style.right = `${Math.max(8, innerWidth - rect.right) + (origin?.right ?? innerWidth) - innerWidth}px`;
    // The overlay is a closed shadow tree: from the page (window) an event's
    // path stops at the shadow host and never shows the menu, so a window
    // listener alone would close the menu before any item gets its click.
    // Presses inside the overlay are judged from its shadow root, presses on
    // the page from the window.
    const shadow = root.getRootNode();
    const close = () => {
      menu.remove();
      shadow.removeEventListener('pointerdown', inOverlay, true);
      removeEventListener('pointerdown', onPage, true);
      const live = /^[a-z-]+$/.test(triggerKey) && triggerBar && typeof triggerBar.querySelector === 'function'
        ? triggerBar.querySelector(`[data-key="${triggerKey}"]`)
        : anchor;
      if (isVisible(live)) live.focus?.({ preventScroll: true });
    };
    const inOverlay = event => { if (!event.composedPath().includes(menu)) close(); };
    const onPage = event => { if (!event.composedPath().includes(shadow.host)) close(); };
    for (const item of items) {
      if (item === '-') {
        menu.append(el('hr'));
        continue;
      }
      const entry = el('button');
      entry.type = 'button';
      entry.setAttribute('role', 'menuitem');
      if (item.title) entry.title = item.title;
      entry.append(icon(item.icon), t(item.text));
      entry.addEventListener('click', event => {
        event.preventDefault();
        event.stopPropagation();
        close();
        item.run();
      });
      menu.append(entry);
    }
    menu.addEventListener('keydown', event => {
      const entries = [...menu.querySelectorAll('button')], index = entries.indexOf(event.target);
      if (event.key === 'Escape') {
        event.preventDefault();
        close();
      }
      if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
        event.preventDefault();
        entries[(index + (event.key === 'ArrowDown' ? 1 : -1) + entries.length) % entries.length]?.focus();
      }
    });
    root.append(menu);
    shadow.addEventListener('pointerdown', inOverlay, true);
    addEventListener('pointerdown', onPage, true);
    menu.querySelector('button')?.focus({ preventScroll: true });
  }

  /** The image panel (Mở bảng ảnh). */
  function createPanel(root, hooks) {
    const panel = el('aside', 'ml-panel');
    const thumbs = new WeakMap();
    panel.hidden = true;
    const head = el('div', 'ml-panel-head'), title = el('h2', 'ml-heading');
    const close = button('', () => open(false), { iconName: 'x', className: 'ml-icon-button' });
    close.style.cssText = 'width:32px;padding:0;border:0;background:none';
    head.append(title, close);
    const actions = el('div', 'ml-panel-actions'), list = el('div', 'ml-panel-list');
    const run = button('', () => hooks.batch(false, hooks.translator()), { primary: true });
    const all = button('', () => {
      hooks.states().forEach(state => { state.selected = true; });
      refresh();
    });
    actions.append(run, all);
    const foot = el('div', 'ml-panel-foot'), note = el('p', 'ml-caption');
    foot.append(note);
    panel.append(head, actions, list, foot);
    root.append(panel);
    function labels() {
      panel.setAttribute('aria-label', t('imagesOnPage'));
      close.setAttribute('aria-label', t('closeImagePanel'));
      all.textContent = t('selectAll');
      note.textContent = t('manualEditsLastUntilPage');
    }
    labels();

    function focus() {
      if (!panel.hidden) close.focus({ preventScroll: true });
    }
    function open(show, { focus: shouldFocus = true } = {}) {
      panel.hidden = !show;
      if (show) {
        refresh();
        if (shouldFocus) focus();
      }
    }
    function caption(state) {
      if (state.mode === 'busy') return [t('translatingLabel', { label: state.label || t('workingStatus') }), ''];
      if (state.mode === 'error') return [t('errorLabel', { label: state.label }), 'is-alarm'];
      if (state.mode === 'done') return [t('translatedRegionCount', { n: state.result.regions.length }), 'is-sound'];
      return [t('notTranslated'), ''];
    }
    function refresh() {
      const states = hooks.states(),
        chosen = states.filter(state => state.selected && state.mode !== 'busy' && state.mode !== 'done').length;
      const translator = hooks.translator(), titleText = translatorLabel(translator);
      title.textContent = t('imagesOnPageCount', { n: states.length });
      run.textContent = chosen ? t('translateSelectedCount', { n: chosen }) : t('translateSelected');
      run.title = titleText;
      run.disabled = !chosen || hooks.running();
      if (panel.hidden) return;
      const focused = root.getRootNode().activeElement?.dataset?.focus;
      list.replaceChildren();
      if (!states.length) {
        list.append(el('p', 'ml-caption', t('noImageLargeEnoughYet')));
        return;
      }
      states.forEach((state, index) => {
        const row = el('div', 'ml-image-row'), select = el('input');
        select.type = 'checkbox';
        select.checked = state.selected;
        select.dataset.focus = `${index}-select`;
        select.setAttribute('aria-label', t('selectImage', { n: index + 1 }));
        select.addEventListener('change', () => {
          state.selected = select.checked;
          refresh();
        });
        // One thumbnail per image and address, reused at every refresh: a
        // redraw never asks the browser to load the page's image again.
        let thumb = thumbs.get(state);
        if (!thumb || (state.img.kind === 'image' && thumb.dataset.src !== state.img.currentSrc)) {
          thumb = state.img.kind === 'image' ? el('img', 'ml-thumb') : el('div', 'ml-thumb');
          if (state.img.kind === 'image') {
            thumb.alt = '';
            thumb.dataset.src = state.img.currentSrc;
            thumb.src = state.img.currentSrc;
          }
          thumbs.set(state, thumb);
        }
        const body = el('div'), [text, tone] = caption(state);
        body.append(
          el(
            'div',
            'ml-image-name',
            t('imageNumberSize', { n: index + 1, size: `${state.img.naturalWidth}×${state.img.naturalHeight}` })
          ),
          el('p', `ml-caption ${tone}`, text)
        );
        const tools = el('div', 'ml-row-actions');
        tools.append(button(t('goImage'), () => state.img.scrollIntoView({ behavior: 'smooth', block: 'center' })));
        if (state.mode === 'busy') tools.append(button(t('stopButton'), () => hooks.stop(state)));
        else if (state.mode === 'done') tools.append(button(t('edit'), () => {
          open(false);
          hooks.edit(state);
        }));
        else tools.append(
          button(
            t(state.mode === 'error' ? 'tryAgain' : 'translateButton'),
            () => hooks.translate(state, translator),
            { title: titleText }
          )
        );
        body.append(tools);
        row.append(select, thumb, body);
        list.append(row);
      });
      if (focused) list.querySelector(`[data-focus="${focused}"]`)?.focus({ preventScroll: true });
    }
    return {
      open,
      focus,
      refresh,
      relabel() {
        labels();
        refresh();
      },
      get isOpen() { return !panel.hidden; },
      get element() { return panel; }
    };
  }

  /** Modal with focus kept inside; Escape and the backdrop close it. */
  function modal(root, node, onClose) {
    const backdrop = el('div', 'ml-backdrop');
    backdrop.append(node);
    const close = () => {
      backdrop.remove();
      onClose?.();
    };
    backdrop.addEventListener('click', event => { if (event.target === backdrop) close(); });
    backdrop.addEventListener('keydown', event => {
      if (event.key === 'Escape') {
        event.preventDefault();
        close();
      }
      if (event.key === 'Tab') {
        const focusable = [...node.querySelectorAll('button,input,textarea,select')].filter(item => !item.disabled);
        const index = focusable.indexOf(root.getRootNode().activeElement);
        if (event.shiftKey && index <= 0) {
          event.preventDefault();
          focusable.at(-1)?.focus();
        }
        else if (!event.shiftKey && index === focusable.length - 1) {
          event.preventDefault();
          focusable[0]?.focus();
        }
      }
    });
    root.append(backdrop);
    return { close, element: backdrop };
  }

  /** Xem chữ gốc và bản dịch. */
  function textDialog(root, result, notice, onClose) {
    const dialog = el('div', 'ml-dialog');
    dialog.setAttribute('role', 'dialog');
    dialog.setAttribute('aria-modal', 'true');
    dialog.setAttribute('aria-label', t('originalAndTranslation'));
    dialog.append(el('h2', 'ml-title', t('originalAndTranslation')));
    if (notice) dialog.append(el('p', 'ml-caption is-caution', notice));
    result.regions.forEach((region, index) => {
      const row = el('div', 'ml-dialog-row');
      row.append(
        el('span', 'ml-label', t('region', { n: index + 1 })),
        el('p', 'ml-caption', region.original || t('textNotRead')),
        el('p', '', region.translated || '')
      );
      dialog.append(row);
    });
    const actions = el('div', 'ml-dialog-actions');
    let close = () => {};
    actions.append(button(t('close'), () => close()));
    dialog.append(actions);
    const dialogModal = modal(root, dialog, onClose);
    close = dialogModal.close;
    actions.querySelector('button').focus({ preventScroll: true });
    return dialogModal.element;
  }

  /** Sửa vùng chữ: move, resize, retype and recolor regions; undo and redo.
      `font()` names the font of the moment: it can change while the editor is open.
      Once it returns, the editor owns `bitmap` and calls `onClose` when it closes;
      if it throws, it leaves nothing on the page and the caller keeps `bitmap`. */
  function editor(root, { bitmap, result, font, onApply, onClose, canDownload }) {
    const { renderer } = MangaLens;
    let draft = structuredClone(result || { regions: [], warnings: [] });
    let selected = draft.regions[0]?.id || null, adding = false, gesture = null, undo = [], redo = [], preview;
    // Every fixed text registers how to draw itself, so relabel() can draw it
    // again in a new interface language without touching the draft.
    const labels = [];
    const label = draw => {
      labels.push(draw);
      draw();
    };
    const retext = (node, text, iconName = '') => node.replaceChildren(...(iconName ? [icon(iconName)] : []), text);
    const box = el('section', 'ml-editor');
    box.setAttribute('role', 'dialog');
    box.setAttribute('aria-modal', 'true');
    label(() => box.setAttribute('aria-label', t('editTextRegions')));
    const head = el('header', 'ml-editor-head'), actions = el('div', 'ml-editor-actions');
    const body = el('div', 'ml-editor-body'), stage = el('div', 'ml-editor-stage'), sheet = el('div', 'ml-sheet');
    const image = el('div'), layer = el('div', 'ml-regions'), side = el('div', 'ml-editor-side');
    sheet.style.width = `${bitmap.width}px`;
    sheet.append(image, layer);
    stage.append(sheet);
    body.append(stage, side);
    const options = () => ({
      fontFamily: font(),
      restoration: draft.restoration,
      restorationEnabled: draft.restorationEnabled
    });
    const addText = () => t(adding ? 'dragImageMarkRegion' : 'addTextRegion');
    const add = button(addText(), () => {
      adding = !adding;
      layer.classList.toggle('is-adding', adding);
      add.textContent = addText();
    });
    label(() => { add.textContent = addText(); });
    const undoButton = button(t('undo'), () => {
      if (!undo.length) return;
      redo.push(structuredClone(draft));
      draft = undo.pop();
      selected = draft.regions[0]?.id || null;
      draw(true);
    });
    label(() => retext(undoButton, t('undo')));
    const redoButton = button(t('redo'), () => {
      if (!redo.length) return;
      undo.push(structuredClone(draft));
      draft = redo.pop();
      selected = draft.regions[0]?.id || null;
      draw(true);
    });
    label(() => retext(redoButton, t('redo')));
    function apply() {
      const rendered = renderer.render(bitmap, draft.regions, options());
      onApply(structuredClone(draft), rendered.canvas, rendered.smallText || 0);
    }
    function finish() {
      apply();
      box.remove();
      bitmap.close();
      onClose();
    }
    const downloadButton = button(
      t('downloadPng'),
      () => void download(preview, 'manga-lens.png', canDownload),
      { iconName: 'download' }
    );
    label(() => retext(downloadButton, t('downloadPng'), 'download'));
    const doneButton = button(t('doneButton'), finish, { primary: true });
    label(() => retext(doneButton, t('doneButton')));
    actions.append(add, undoButton, redoButton, downloadButton, doneButton);
    const heading = el('h2', 'ml-heading');
    label(() => { heading.textContent = t('editTextRegions'); });
    head.append(heading, actions);
    box.append(head, body);
    root.append(box);

    const list = el('div', 'ml-region-list'), empty = el('p', 'ml-caption');
    label(() => { empty.textContent = t('noTextRegionsYetClick'); });
    const fields = el('div');
    fields.style.cssText = 'display:grid;gap:var(--space-sm)';
    const field = (key, input, suffix = '') => {
      const row = el('label', 'ml-row'), name = el('span', 'ml-label');
      label(() => { name.textContent = t(key) + suffix; });
      row.append(name, input);
      return row;
    };
    const original = el('textarea', 'ml-field'), translated = el('textarea', 'ml-field');
    original.maxLength = translated.maxLength = 4000;
    const geometry = el('div', 'ml-fields'),
      sides = ['axisX', 'axisY', 'fieldWidth', 'fieldHeight'].map((name, index) => {
        const input = el('input', 'ml-field');
        input.type = 'number';
        input.min = index < 2 ? '0' : '1';
        input.max = '1000';
        geometry.append(field(name, input, ' (0–1000)'));
        return input;
      });
    const color = (key, input) => {
      const row = el('label', 'ml-color'), name = el('span');
      label(() => { name.textContent = t(key); });
      row.append(input, name);
      return row;
    };
    const background = el('input'), ink = el('input'), paint = el('input'), restored = el('input');
    background.type = ink.type = 'color';
    paint.type = restored.type = 'checkbox';
    const remove = button(t('deleteRegion'), () => {
      snapshot();
      draft.regions = draft.regions.filter(region => region.id !== selected);
      selected = draft.regions[0]?.id || null;
      draw(true);
    });
    label(() => retext(remove, t('deleteRegion')));
    fields.append(
      field('originalText', original),
      field('viewTranslation', translated),
      geometry,
      color('backgroundColor', background),
      color('translationColor', ink),
      color('paintBackgroundOverOriginalText', paint),
      remove
    );
    const restoreRow = color('backgroundRestoration', restored);
    restoreRow.hidden = !draft.restoration;
    const toast = el('p', 'ml-caption');
    toast.setAttribute('role', 'status');
    const listTitle = el('span', 'ml-label');
    label(() => { listTitle.textContent = t('textRegions'); });
    side.append(listTitle, list, empty, fields, restoreRow, toast);

    const current = () => draft.regions.find(region => region.id === selected);
    function snapshot() {
      undo.push(structuredClone(draft));
      if (undo.length > 30) undo.shift();
      redo = [];
    }
    function populate() {
      const region = current();
      fields.hidden = !region;
      empty.hidden = Boolean(region);
      if (!region) return;
      original.value = region.original || '';
      translated.value = region.translated || '';
      sides.forEach((input, index) => { input.value = Math.round(region.box[index]); });
      background.value = /^#[0-9a-f]{6}$/i.test(region.background) ? region.background : '#ffffff';
      ink.value = /^#[0-9a-f]{6}$/i.test(region.color) ? region.color : '#171717';
      paint.checked = region.paintBackground === true;
    }
    function outlines() {
      layer.replaceChildren();
      list.replaceChildren();
      draft.regions.forEach((region, index) => {
        const outline = el('div', `ml-region${region.id === selected ? ' is-selected' : ''}`);
        outline.dataset.id = region.id;
        const [x, y, w, h] = region.box;
        outline.style.cssText = `left:${x / 10}%;top:${y / 10}%;width:${w / 10}%;height:${h / 10}%`;
        outline.append(el('span', 'ml-region-number', String(index + 1)));
        if (region.id === selected) outline.append(el('span', 'ml-region-handle'));
        layer.append(outline);
        const pick = button(
          String(index + 1),
          () => {
            selected = region.id;
            outlines();
            populate();
          },
          { label: t('selectRegion', { n: index + 1 }) }
        );
        pick.setAttribute('aria-pressed', String(region.id === selected));
        list.append(pick);
      });
    }
    // The status line: a notice shown on purpose (the 300-region limit) until
    // the next draw, else the result's notice or the region count, both as of
    // the last draw (a region being dragged in is counted when it is drawn).
    let notice = '', smallText = 0, shownCount = 0;
    const statusText = (small, count) => renderer.translationNotice(draft, small) || t('textRegionCount', { n: count });
    function draw(refill = false) {
      const rendered = renderer.render(bitmap, draft.regions, options());
      smallText = rendered.smallText;
      preview = rendered.canvas;
      image.replaceChildren(preview);
      outlines();
      if (refill) populate();
      restored.checked = draft.restorationEnabled !== false;
      undoButton.disabled = !undo.length;
      redoButton.disabled = !redo.length;
      notice = '';
      shownCount = draft.regions.length;
      toast.textContent = statusText(rendered.smallText, shownCount);
    }
    for (
      const [input, key] of [
        [original, 'original'],
        [translated, 'translated'],
        [background, 'background'],
        [ink, 'color'],
        [paint, 'paintBackground']
      ]
    ) {
      input.addEventListener('input', () => {
        const region = current();
        if (!region) return;
        snapshot();
        region[key] = input === paint ? paint.checked : input.value;
        draw();
      });
    }
    restored.addEventListener('change', () => {
      snapshot();
      draft.restorationEnabled = restored.checked;
      draw();
    });
    sides.forEach((input, index) => input.addEventListener('change', () => {
      const region = current(), value = Number(input.value);
      if (!region || !Number.isFinite(value)) return;
      snapshot();
      const next = [...region.box];
      next[index] = Math.max(index < 2 ? 0 : 1, Math.min(1000, value));
      next[0] = Math.min(next[0], 999);
      next[1] = Math.min(next[1], 999);
      next[2] = Math.min(next[2], 1000 - next[0]);
      next[3] = Math.min(next[3], 1000 - next[1]);
      region.box = next;
      delete region.textLines;
      draw(true);
    }));
    function point(event) {
      const rect = layer.getBoundingClientRect();
      return [
        Math.max(0, Math.min(1000, (event.clientX - rect.left) / rect.width * 1000)),
        Math.max(0, Math.min(1000, (event.clientY - rect.top) / rect.height * 1000))
      ];
    }
    layer.addEventListener('pointerdown', event => {
      if (event.button !== 0) return;
      const at = point(event), outline = event.target.closest('.ml-region');
      if (adding) {
        if (draft.regions.length >= 300) {
          notice = 'most300TextRegions';
          toast.textContent = t(notice);
          return;
        }
        snapshot();
        const region = {
          id: `m${Date.now()}${Math.random().toString(36).slice(2, 7)}`,
          box: [Math.min(at[0], 999), Math.min(at[1], 999), 1, 1],
          original: '',
          translated: '',
          kind: 'dialogue',
          direction: 'horizontal',
          background: '#ffffff',
          color: '#171717',
          automatic: false,
          paintBackground: true
        };
        draft.regions.push(region);
        selected = region.id;
        gesture = { type: 'add', at, box: [...region.box] };
        adding = false;
        layer.classList.remove('is-adding');
        add.textContent = t('addTextRegion');
      } else if (outline) {
        selected = outline.dataset.id;
        snapshot();
        gesture = {
          type: event.target.classList.contains('ml-region-handle') ? 'resize' : 'move',
          at,
          box: [...current().box]
        };
      } else return;
      layer.setPointerCapture(event.pointerId);
      event.preventDefault();
      outlines();
      populate();
    });
    layer.addEventListener('pointermove', event => {
      const region = current();
      if (!gesture || !region) return;
      const at = point(event), start = gesture.box, dx = at[0] - gesture.at[0], dy = at[1] - gesture.at[1];
      if (gesture.type === 'add') {
        const x = Math.min(gesture.at[0], at[0], 999), y = Math.min(gesture.at[1], at[1], 999);
        region.box = [
          x,
          y,
          Math.max(1, Math.min(1000 - x, Math.abs(dx))),
          Math.max(1, Math.min(1000 - y, Math.abs(dy)))
        ];
      } else if (gesture.type === 'move') {
        region.box = [
          Math.max(0, Math.min(1000 - start[2], start[0] + dx)),
          Math.max(0, Math.min(1000 - start[3], start[1] + dy)),
          start[2],
          start[3]
        ];
      } else {
        region.box = [
          start[0],
          start[1],
          Math.max(1, Math.min(1000 - start[0], start[2] + dx)),
          Math.max(1, Math.min(1000 - start[1], start[3] + dy))
        ];
      }
      delete region.textLines;
      outlines();
      populate();
    });
    const endGesture = () => {
      if (gesture) {
        gesture = null;
        draw(true);
      }
    };
    layer.addEventListener('pointerup', endGesture);
    layer.addEventListener('pointercancel', endGesture);
    box.addEventListener('keydown', event => {
      if (event.key === 'Escape') {
        event.preventDefault();
        finish();
      }
      if (event.key === 'Tab') {
        const focusable = [...box.querySelectorAll('button,input,textarea,select')]
          .filter(item => !item.disabled && item.getClientRects().length);
        const index = focusable.indexOf(root.getRootNode().activeElement);
        if (event.shiftKey && index === 0) {
          event.preventDefault();
          focusable.at(-1)?.focus();
        }
        else if (!event.shiftKey && index === focusable.length - 1) {
          event.preventDefault();
          focusable[0]?.focus();
        }
      }
    });
    box.dispose = () => {
      box.remove();
      bitmap.close();
      onClose();
    };
    // The preview follows a font chosen while the editor is open.
    box.refresh = () => draw();
    // A new interface language: every fixed text, the region list's labels and
    // the status line again, in place (a focused region button stays); the
    // draft, the selection and undo/redo stay.
    box.relabel = () => {
      for (const draw of labels) draw();
      [...list.children].forEach((pick, index) => pick.setAttribute('aria-label', t('selectRegion', { n: index + 1 })));
      toast.textContent = notice ? t(notice) : statusText(smallText, shownCount);
    };
    try {
      draw(true);
    } catch (error) {
      box.remove();
      throw error;
    }
    add.focus({ preventScroll: true });
    return box;
  }

  MangaLens.overlay = {
    el,
    icon,
    button,
    download,
    drawToolbar,
    openMenu,
    createPanel,
    textDialog,
    editor,
    shortError
  };
})();
