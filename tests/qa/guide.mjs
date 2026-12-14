// First start, as a new user meets it: the guide over the app (language,
// model, extension and pairing, first page) and the extension's welcome page.
// Needs a freshly unzipped Manga-Lens-Local (no app\.runtime\preferences-v2.json).
// The checks assume an English Windows display language; see README.md.
import { harness } from './harness.mjs';

await harness('guide', async h => {
  const { check, sleep } = h;
  if (!h.opts.gguf) throw new Error('--gguf is required');

  // 1. A first start: the guide covers the app, in the language of Windows.
  let texts = h.appTexts();
  let stored = await h.prefs();
  check('a first start opens the guide over the app, language first', /Choose your language/.test(texts) && /Step 1 of 4/.test(texts) && /Skip the guide/.test(texts), texts.slice(0, 160));
  check('the language follows Windows (English here)', stored?.interface === 'en' && stored?.guideClosed === false, JSON.stringify(stored));
  h.appShot('guide-01-language-en');

  // 2. The welcome page: opened once on install, language first (the browser's).
  const welcome = await h.welcome();
  check('installing the extension opens the welcome page once', welcome.count === 1, String(welcome.count));
  await sleep(1500);
  const look = () => h.evaluate(welcome.session, "({ lang: document.documentElement.lang, title: document.querySelector('h1').textContent, checked: document.querySelector('[data-interface][aria-checked=\"true\"]')?.dataset.interface })");
  let seen = await look();
  check('the welcome page starts in the browser language, with the choice at the top', seen.lang === 'en' && seen.checked === 'en', JSON.stringify(seen));
  const vietnamese = h.all(await h.tree(welcome.session)).find(node => node.nodeName === 'BUTTON' && h.attribute(node, 'data-interface') === 'vi');
  if (vietnamese) await h.click(welcome.session, vietnamese);
  await sleep(1500);
  seen = await look();
  const kept = () => h.evaluate(welcome.session, "chrome.storage.local.get('settings').then(v => v.settings)");
  check('choosing Tiếng Việt turns the welcome page at once and keeps it to send', seen.lang === 'vi' && seen.title === 'Bắt đầu với Manga Lens' && (await kept()).interfacePending === true, JSON.stringify(seen));
  await h.shot(welcome.session, 'guide-02-welcome-vi');

  // 3. Pairing over the guide; the language reaches the app.
  const code = await h.waitFor(async () => (await h.evaluate(welcome.session, "!document.getElementById('pair-form').hidden")) && h.appCode(), 20) || '';
  const pageText = await h.evaluate(welcome.session, 'document.body.innerText');
  check('the app shows a 12-character code over the guide, and only the app: the welcome page asks for it', /^[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}$/.test(code) && !pageText.includes(code), code);
  h.appShot('guide-03-pairing-code');
  await h.shot(welcome.session, 'guide-03-welcome-code');
  const wrong = h.wrongCode(code);
  await h.typeCode(welcome.session, wrong);
  // The page shows the app's answer at its next check (every 2 s); the app,
  // still in English here, ends the request and shows the next one's code.
  const refusedText = await h.waitFor(async () => { const text = await h.evaluate(welcome.session, "document.getElementById('pair-text').textContent"); return /Mã chưa đúng|code is wrong/.test(text) && text; }, 8) || '';
  const appText = h.appTexts();
  check('a wrong code is refused on the page, and the app ended that request', Boolean(refusedText) && !appText.includes(code), `${refusedText} | ${(appText.match(/(?:gõ mã|type the code) [2-9A-Z-]{14}[^|]*/) || [''])[0]}`);
  const second = await h.waitFor(async () => { const value = h.appCode(); return value && value; }, 20) || '';
  check('the page asks again and the app shows a new code', /^[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}$/.test(second), second);
  await h.typeCode(welcome.session, second);
  stored = await h.waitFor(async () => { const value = await h.prefs(); return value?.interface === 'vi' && value; }, 20);
  texts = h.appTexts();
  check('the language chosen on the welcome page reaches the app window', stored?.interface === 'vi' && /Chọn ngôn ngữ/.test(texts) && /Bước 1 \/ 4/.test(texts) && (await kept()).interfacePending === false, JSON.stringify(stored));
  h.appShot('guide-03-language-vi');

  // 4. Step 2: the model, loaded from the guide.
  console.log(h.app('press', 'Ti*p'));
  texts = await h.waitFor(() => {
    const t = h.appTexts();
    return /Bước 2 \/ 4/.test(t) && /cần 5,6 GB · ổ [A-Z]: còn [\d,]+ GB trống/.test(t) && /Máy này: RAM \d+ GB/.test(t) ? t : null;
  }, 10);
  if (!texts) throw new Error(`step 2 did not appear in 10 s: ${h.appTexts().slice(0, 300)}`);
  check('step 2 shows the measured facts', /Bước 2 \/ 4/.test(texts) && /cần 5,6 GB · ổ [A-Z]: còn [\d,]+ GB trống/.test(texts) && /Máy này: RAM \d+ GB/.test(texts), (texts.match(/Máy này:[^|]*/) || [''])[0]);
  console.log(h.app('pick', h.opts.gguf).slice(0, 80));
  texts = h.appTexts();
  check('after picking, the guide offers Nạp model', /Bấm Nạp model để nạp và thử\./.test(texts) && /\| Nạp model \|/.test(texts));
  console.log(h.app('press', 'N*p model'));
  // The status strip lies behind the guide and is hidden while it is open: wait for
  // the guide's own line, "<model>.gguf đang chạy.".
  const loaded = h.app('wait', '*.gguf *ang ch*y.', 600);
  console.log(loaded);
  // Nothing after this step means anything without the model: stop here.
  if (!loaded.startsWith('found')) throw new Error(`the model did not load from the guide: ${loaded.slice(0, 300)}`);
  check('the models run: step 2 ticked', /\.gguf đang chạy\./.test(h.appTexts()));
  h.appShot('guide-04-model-ready');
  check('welcome: app, pairing and models done; translating next', (seen = await h.waitSteps(welcome.session, 'done,done,done,current', 20)) === 'done,done,done,current', seen);

  // 5. Steps 3 and 4.
  console.log(h.app('press', 'Ti*p'));
  texts = await h.waitFor(() => {
    const t = h.appTexts();
    return /Bước 3 \/ 4/.test(t) && /Đã ghép đôi với trình duyệt\./.test(t) ? t : null;
  }, 10);
  if (!texts) throw new Error(`step 3 did not appear in 10 s: ${h.appTexts().slice(0, 300)}`);
  check('step 3 shows the browser as paired', /Bước 3 \/ 4/.test(texts) && /Đã ghép đôi với trình duyệt\./.test(texts));
  console.log(h.app('press', 'Ti*p'));
  const page = await h.openTab(h.siteUrl, 1100, 1700);
  await sleep(3000);
  const button = h.byLabel(await h.tree(page), 'BUTTON', 'Dịch ảnh này')[0];
  const started = Date.now();
  if (button) await h.click(page, button);
  const waited = await h.waitTree(page, root => (h.translated(root) >= 1 && !h.busy(root)) || h.alerts(root).length, 600);
  check('a page translates', h.translated(waited.root) >= 1, `${Math.round((Date.now() - started) / 1000)} s ${h.alerts(waited.root).join(' / ')}`);
  // Back on the welcome tab, as a person would: a hidden page does not check.
  await h.front(welcome.target.targetId);
  check('welcome: all four steps done', (seen = await h.waitSteps(welcome.session, 'done,done,done,done', 20)) === 'done,done,done,done', seen);
  await h.shot(welcome.session, 'guide-05-welcome-done');
  await h.waitFor(async () => (await h.prefs())?.translatedOnce === true, 10);
  check('the guide ticks its last step', /Đã dịch xong một ảnh\. Manga Lens đã sẵn sàng\./.test(h.appTexts()));
  h.appShot('guide-06-done');
  console.log(h.app('press', 'B*t *u d*ng Manga Lens'));
  await sleep(800);
  stored = await h.prefs();
  check('Bắt đầu dùng Manga Lens closes the guide and keeps it closed', stored?.guideClosed === true && !/Bước \d \/ 4/.test(h.appTexts()), JSON.stringify(stored));

  // 6. Open it again from Hệ thống, then skip it.
  console.log(h.app('press', 'H* th*ng'));
  console.log(h.app('press', 'Xem l*i h*ng d*n'));
  await sleep(800);
  check('Xem lại hướng dẫn opens it again at step 1', (await h.prefs())?.guideClosed === false && /Bước 1 \/ 4/.test(h.appTexts()));
  console.log(h.app('press', 'B* qua h*ng d*n'));
  await sleep(800);
  check('Bỏ qua hướng dẫn closes it', (await h.prefs())?.guideClosed === true && !/Bước \d \/ 4/.test(h.appTexts()));

  // 7. The app opens again without the guide, in the chosen language.
  console.log(h.app('close'));
  await sleep(1500);
  console.log(h.app('start', h.opts.exe));
  await sleep(4000);
  texts = h.appTexts();
  check('the app opens again without the guide, in Vietnamese', !/Bước \d \/ 4/.test(texts) && /Trình duyệt/.test(texts), texts.slice(0, 120));
});
