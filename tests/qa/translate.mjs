// The default path end to end with real models: the toolbar on hover, Dịch to
// a PNG, Gốc/Bản dịch, the editor, a font change that keeps the hand edit, a
// batch from the image panel, a second target (English) and Dịch lại from the
// original, with Save held meanwhile.
// Needs --images (full.png, left.png, right.png: one page and its halves).
// Runs on a QA folder in any state: the setup closes the guide, loads the model
// (--gguf) and pairs this throwaway browser.
import { readFile } from 'node:fs/promises';
import path from 'node:path';
import { harness } from './harness.mjs';

await harness('translate', async h => {
  const { check, sleep, all, attribute, text } = h;
  if (!h.opts.images) throw new Error('--images is required (full.png, left.png, right.png)');
  await h.ready();
  const popup = await h.openTab(`chrome-extension://${h.ID}/popup.html`, 392, 520);
  await sleep(2500);
  // An earlier flow may have left another target in the app.
  await h.setValue(popup, all(await h.tree(popup)).find(node => attribute(node, 'id') === 'targetLanguage'), 'vi', 'change');
  await sleep(2300);
  check('setup: the target is Vietnamese', (await h.prefs())?.target === 'vi', JSON.stringify(await h.prefs()));
  const page = await h.openTab(h.siteUrl, 1100, 1700);
  await sleep(3000);
  let root = await h.tree(page);
  const buttons = await h.sortedByTop(page, h.byLabel(root, 'BUTTON', 'Dịch ảnh này'));
  check('a Dịch button on each of the three images', buttons.length === 3, `${buttons.length}`);
  const closedPanel = h.byLabel(root, 'ASIDE', 'Ảnh trên trang')[0];
  const panelBox = closedPanel ? await h.cdp.send('DOM.getBoxModel', { backendNodeId: closedPanel.backendNodeId }, page).catch(() => null) : null;
  check('the image panel is not shown until opened', Boolean(closedPanel) && !panelBox);

  // The toolbar shows only while the pointer is over its image.
  const within = (node, id) => node.backendNodeId === id || (node.children || []).some(child => within(child, id));
  const box = (await h.cdp.send('DOM.getBoxModel', { backendNodeId: buttons[0].backendNodeId }, page)).model.content;
  const at = { x: Math.round((box[0] + box[4]) / 2), y: Math.round((box[1] + box[5]) / 2) };
  const hit = async () => (await h.cdp.send('DOM.getNodeForLocation', { x: at.x, y: at.y }, page)).backendNodeId;
  await h.cdp.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: 4, y: 4 }, page);
  await sleep(400);
  check('away from the image, its corner belongs to the page', !within(buttons[0], await hit()));
  await h.cdp.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: at.x - 120, y: at.y + 60 }, page);
  await sleep(400);
  check('with the pointer over the image, the Dịch button takes the click', within(buttons[0], await hit()));

  // 1. The full page into Vietnamese, then the PNG.
  let started = Date.now();
  await h.click(page, buttons[0]);
  let waited = await h.waitTree(page, root => (h.translated(root) >= 1 && !h.busy(root)) || h.alerts(root).length, 600);
  check('the full page translates', h.translated(waited.root) >= 1, `${Math.round((Date.now() - started) / 1000)} s ${h.alerts(waited.root).join(' / ')}`);
  await h.shot(page, 'translate-01-vi');
  const vi = await h.readTexts(page, 0, 'translate-02-texts-vi');
  check('regions were read, Japanese in', vi.length >= 3 && vi.filter(row => h.KANA.test(row.original)).length >= Math.ceil(vi.length / 2), `${vi.length} regions`);
  check('every translation is Vietnamese', vi.every(row => row.translated && !h.KANA.test(row.translated)) && vi.filter(row => h.VIET.test(row.translated)).length >= Math.ceil(vi.length / 2));
  check('Tải ảnh PNG saves the translated page', await h.download(page, 0, 'translate-vi.png') > 0);

  // 2. Gốc / Bản dịch.
  const radio = (root, label) => all(root).find(node => node.nodeName === 'BUTTON' && attribute(node, 'role') === 'radio' && text(node) === label);
  await h.click(page, radio(await h.tree(page), 'Gốc'));
  await sleep(600);
  check('Gốc shows the original', attribute(radio(await h.tree(page), 'Gốc'), 'aria-checked') === 'true');
  await h.click(page, radio(await h.tree(page), 'Bản dịch'));
  await sleep(600);

  // 3. The editor: retype region 1, then Xong.
  await h.menu(page, 0, 'Sửa vùng chữ');
  waited = await h.waitTree(page, root => h.byLabel(root, 'SECTION', 'Sửa vùng chữ')[0], 10);
  check('the editor opens', Boolean(waited.found));
  if (waited.found) {
    const areas = all(waited.found).filter(node => node.nodeName === 'TEXTAREA');
    await h.setValue(page, areas[1], 'QA sửa tay', 'input');
    await sleep(800);
    await h.shot(page, 'translate-03-editor');
    await h.click(page, all(await h.tree(page)).find(node => node.nodeName === 'BUTTON' && text(node) === 'Xong'));
    await sleep(1200);
    const edited = await h.readTexts(page, 0, 'translate-04-texts-edited');
    check('the edit is applied to the page', edited[0]?.translated === 'QA sửa tay', edited[0]?.translated);

    // 3b. Another font: the picture is drawn again in it from the
    // result it keeps, so the hand edit stays and nothing is translated again.
    const png = async file => (await h.download(page, 0, file)) ? readFile(path.join(h.opts.out, file)) : null;
    const before = await png('translate-04a-before-font.png');
    await h.evaluate(popup, "MangaLens.saveSettings({ fontFamily: 'serif' }).then(() => true)");
    await sleep(3000);
    const after = await png('translate-04b-serif.png');
    check('a new font redraws the translated page', Boolean(before && after) && !before.equals(after), `${before?.length} -> ${after?.length} bytes`);
    const refonted = await h.readTexts(page, 0, 'translate-04c-texts-serif');
    check('a new font keeps the hand edit', refonted[0]?.translated === 'QA sửa tay', refonted[0]?.translated);
    await h.evaluate(popup, "MangaLens.saveSettings({ fontFamily: 'sans' }).then(() => true)");
    await sleep(2000);
  }

  // 4. Batch: the two halves from the image panel.
  await h.evaluate(popup, `(async () => { const [tab] = (await chrome.tabs.query({})).filter(tab => tab.url?.startsWith('${h.siteUrl}')); return chrome.tabs.sendMessage(tab.id, { type: 'PAGE', action: 'OPEN_PANEL' }, { frameId: 0 }); })()`);
  await sleep(800);
  await h.click(page, all(await h.tree(page)).find(node => node.nodeName === 'BUTTON' && text(node) === 'Chọn tất cả'));
  await sleep(500);
  const run = all(await h.tree(page)).find(node => node.nodeName === 'BUTTON' && /^Dịch (\d+ )?ảnh đã chọn$/.test(text(node)));
  check('the panel offers the two untranslated images', run && text(run) === 'Dịch 2 ảnh đã chọn', run ? text(run) : 'none');
  started = Date.now();
  if (run) await h.click(page, run);
  waited = await h.waitTree(page, root => h.translated(root) >= 3 || h.alerts(root).length, 900);
  check('batch translates both images', h.translated(waited.root) >= 3, `${Math.round((Date.now() - started) / 1000)} s ${h.alerts(waited.root).join(' / ')}`);
  await h.shot(page, 'translate-05-batch');
  const closePanel = h.byLabel(await h.tree(page), 'BUTTON', 'Đóng bảng ảnh')[0];
  if (closePanel) await h.click(page, closePanel);
  await sleep(500);

  // 5. Another target from the popup: English, from Dịch again.
  await h.setValue(popup, all(await h.tree(popup)).find(node => attribute(node, 'id') === 'targetLanguage'), 'en', 'change');
  await sleep(2300);
  const reset = await h.sortedByTop(page, h.byLabel(await h.tree(page), 'BUTTON', 'Dịch ảnh này'));
  check('a new target drops the Vietnamese results', reset.length === 3, `${reset.length}`);
  started = Date.now();
  await h.click(page, reset[0]);
  waited = await h.waitTree(page, root => (h.translated(root) >= 1 && !h.busy(root)) || h.alerts(root).length, 600);
  check('the full page translates into English', h.translated(waited.root) >= 1, `${Math.round((Date.now() - started) / 1000)} s`);
  const en = await h.readTexts(page, 0, 'translate-06-texts-en');
  check('the manual edit is gone and every translation is English', en.length > 0 && en.every(row => row.translated && row.translated !== 'QA sửa tay' && !h.KANA.test(row.translated) && !h.VIET.test(row.translated) && /[A-Za-z]{2}/.test(row.translated)));

  // 6. Dịch lại từ ảnh gốc, with a pending change in the app: Save waits.
  // Local mode: the translator's device. API mode has no such row: the
  // detector's, further down the Model page. Either one may be on CPU already.
  const pending = () => h.appTexts().split(' | ').includes('Bỏ thay đổi');
  for (const device of ['CPU', 'GPU']) {
    if (h.app('press', device).startsWith('app.ps1 failed:')) {
      console.log(h.app('scroll', 'down', '20'));
      console.log(h.app('press', device));
    }
    await sleep(800);
    if (pending()) break;
  }
  check('setup: the app has a pending device change', pending());
  await h.menu(page, 0, 'Dịch lại từ ảnh gốc');
  await sleep(1500);
  const during = h.appTexts();
  h.appShot('translate-07-save-held');
  check('the app holds Save while an image is translating', /Lưu được sau khi xong/.test(during), during.split(' | ').filter(part => /Lưu|dịch/.test(part)).join(' / ').slice(0, 200));
  started = Date.now();
  waited = await h.waitTree(page, root => (h.translated(root) >= 1 && !h.busy(root)) || h.alerts(root).length, 600);
  check('Dịch lại finishes', h.translated(waited.root) >= 1, `${Math.round((Date.now() - started) / 1000)} s`);
  const redone = await h.readTexts(page, 0, 'translate-08-texts-again');
  check('Dịch lại still gives English', redone.length > 0 && redone.every(row => row.translated && !h.KANA.test(row.translated) && !h.VIET.test(row.translated)));
  console.log(h.app('press', 'B* thay *i'));
});
