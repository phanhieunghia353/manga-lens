/* Options: one page, every change saved at once. Language and light or dark
   follow the app (common.js applyLook). */
(() => {
  'use strict';
  const { api, FONTS, MIN_SIDE, MAX_SIDE, t, applyLook, translatePage, loadSettings, message, renderer } = MangaLens;
  const $ = id => document.getElementById(id);
  const HELP = 'smallerImagesIconsAdsGet';
  let shown = null;

  function fonts() {
    $('fontFamily').replaceChildren(...Object.entries(FONTS).map(([code, font]) => {
      const option = document.createElement('option');
      option.value = code;
      option.textContent = t(font.label);
      return option;
    }));
  }

  let latestPreview = 0;
  let latestFont = 0;

  /** A speech bubble drawn by the same renderer as the translations. */
  async function preview(fontFamily, fontSeq = latestFont) {
    const previewSeq = ++latestPreview;
    const canvas = $('preview'), { width, height } = canvas;
    const art = new OffscreenCanvas(width, height), ctx = art.getContext('2d');
    ctx.fillStyle = '#ffffff';
    ctx.strokeStyle = '#111111';
    ctx.lineWidth = 4;
    ctx.beginPath();
    ctx.ellipse(width / 2, height / 2, width / 2 - 4, height / 2 - 4, 0, 0, Math.PI * 2);
    ctx.fill();
    ctx.stroke();
    const bitmap = await createImageBitmap(art);
    if (fontSeq !== latestFont || previewSeq !== latestPreview) {
      bitmap.close();
      return;
    }
    const region = {
      box: [140, 170, 720, 660],
      translated: t('previewSample'),
      color: '#111111',
      automatic: false,
      paintBackground: false
    };
    const { canvas: drawn } = renderer.render(bitmap, [region], { fontFamily });
    bitmap.close();
    const target = canvas.getContext('2d');
    target.clearRect(0, 0, width, height);
    target.drawImage(drawn, 0, 0);
  }

  let latestHelp = 0;
  // What the size help line says, kept so a new interface language draws the
  // same line again (translatePage would put the general help back).
  let sizesHelp = { key: HELP, values: {}, alarm: false };
  function showSizesHelp(key, values = {}, alarm = false) {
    sizesHelp = { key, values, alarm };
    drawSizesHelp();
  }
  function drawSizesHelp() {
    $('sizes-help').textContent = t(sizesHelp.key, sizesHelp.values);
    $('sizes-help').className = `ml-caption${sizesHelp.alarm ? ' is-alarm' : ''}`;
  }

  function sizeInput(id) {
    let latest = 0;
    $(id).addEventListener('input', async () => {
      const seq = ++latest;
      const helpSeq = ++latestHelp;
      const value = Number($(id).value.trim());
      const valid = Number.isInteger(value) && value >= MIN_SIDE && value <= MAX_SIDE;
      $(id).setAttribute('aria-invalid', String(!valid));
      if (helpSeq === latestHelp) {
        showSizesHelp(valid ? HELP : 'enterWholeNumberFrom', { min: MIN_SIDE, max: MAX_SIDE }, !valid);
      }
      if (valid) {
        try {
          await message('SET_SETTINGS', { change: { [id]: value } });
          if (seq !== latest) return;
          let kept = null;
          try { kept = await loadSettings(); } catch { /* keep the current display */ }
          if (seq !== latest) return;
          if (kept) {
            await render(kept);
            if (seq === latest && Number($(id).value.trim()) === value) $(id).value = String(kept[id]);
          }
        } catch {
          if (helpSeq === latestHelp) {
            showSizesHelp('notSavedTryAgainReload', {}, true);
          }
          if (seq !== latest) return;
          try {
            const kept = await loadSettings();
            if (seq === latest && Number($(id).value.trim()) === value) $(id).value = String(kept[id]);
          } catch { /* keep the error message shown */ }
        }
      }
    });
  }
  sizeInput('minWidth');
  sizeInput('minHeight');
  $('fontFamily').addEventListener('change', async () => {
    const seq = ++latestFont;
    try {
      const next = await message('SET_SETTINGS', { change: { fontFamily: $('fontFamily').value } });
      if (seq !== latestFont) return;
      let latest = null;
      try { latest = await loadSettings(); } catch { /* keep the current display */ }
      if (seq !== latestFont) return;
      const relabel = latest ? shown?.interface !== latest.interface : false;
      if (latest) await render(latest);
      if (seq !== latestFont) return;
      const font = latest ? latest.fontFamily : next.fontFamily;
      $('fontFamily').value = font;
      if (!relabel) await preview(font, seq);
    } catch {
      if (seq !== latestFont) return;
      try {
        const kept = await loadSettings();
        if (seq !== latestFont) return;
        $('fontFamily').value = kept.fontFamily;
        await preview(kept.fontFamily, seq);
      } catch { /* keep the current display */ }
    }
  });

  /** The page in the kept language and look; the fields only on first draw,
      so a value being typed is not replaced. */
  async function render(settings) {
    const first = !shown, relabel = shown?.interface !== settings.interface;
    applyLook(settings, document.documentElement);
    shown = settings;
    if (!relabel) return;
    translatePage(document);
    drawSizesHelp();
    fonts();
    $('fontFamily').value = settings.fontFamily;
    if (first) {
      $('minWidth').value = String(settings.minWidth);
      $('minHeight').value = String(settings.minHeight);
    }
    await preview(settings.fontFamily);
  }

  api.storage.onChanged.addListener((changes, area) => {
    if (area === 'local' && changes.settings) void loadSettings().then(render);
  });
  loadSettings().then(render).then(() => message('SYNC')).catch(() => { /* the kept copy stands */ });
  document.addEventListener('visibilitychange', () => { if (!document.hidden) void message('SYNC').catch(() => {}); });
})();
