// Languages and light/dark across the app and the extension: the
// target chosen in the popup reaches the app and the other way round, also
// while the app is closed; the interface language and the theme follow.
// Runs on a QA folder in any state: the setup closes the guide, loads the model
// (--gguf) and pairs this throwaway browser.
import { harness } from './harness.mjs';

await harness('languages', async h => {
  const { check, sleep, all, attribute } = h;
  await h.ready();
  const popup = await h.openTab(`chrome-extension://${h.ID}/popup.html`, 392, 520);
  await sleep(2500);
  const kept = () => h.evaluate(popup, "chrome.storage.local.get('settings').then(v => v.settings)");
  const look = () => h.evaluate(popup, `({ lang: document.documentElement.lang, theme: document.documentElement.dataset.theme || 'auto', status: document.getElementById('status').textContent,
    heading: document.querySelector('#page h3').textContent, background: getComputedStyle(document.body).backgroundColor, pending: !document.getElementById('languages-pending').hidden,
    target: document.getElementById('targetLanguage').value, enabledSources: [...document.getElementById('sourceLanguage').options].filter(o => !o.disabled).map(o => o.value),
    targets: [...document.getElementById('targetLanguage').options].map(o => o.value) })`);
  const sync = async () => { await h.evaluate(popup, "MangaLens.message('STATUS')"); await sleep(1200); return look(); };
  // A change made in the app reaches the extension once the app has written its
  // preferences, which a slow disk delays: look again until `ok` holds or
  // `seconds` of clock time have passed (a look in flight finishes; the harness
  // bounds each one). Returns the last look, which the check then judges.
  const until = async (probe, ok, seconds = 15) => {
    const deadline = Date.now() + seconds * 1000;
    let seen = await probe();
    while (!(await ok(seen)) && Date.now() < deadline) { await sleep(300); seen = await probe(); }
    return seen;
  };
  const syncUntil = ok => until(sync, ok);
  const darkness = color => { const [r, g, b] = color.match(/\d+/g).map(Number); return (r + g + b) / 3; };
  const overlay = root => { const node = all(root).find(item => item.nodeName === 'DIV' && (attribute(item, 'class') || '') === 'ml ml-overlay'); return node ? `${attribute(node, 'data-theme') || 'auto'}/${attribute(node, 'lang')}` : 'none'; };
  const setTarget = async code => h.setValue(popup, all(await h.tree(popup)).find(node => attribute(node, 'id') === 'targetLanguage'), code, 'change');

  // 1. The popup in Vietnamese; Japanese is the only comic language. Another
  // flow may have left English as the target: start from Vietnamese.
  let seen = await sync();
  if (seen.target !== 'vi') {
    await setTarget('vi');
    await sleep(1500);
    seen = await look();
  }
  check('the popup follows the app: Vietnamese', seen.lang === 'vi' && seen.status === 'Đã kết nối', JSON.stringify(seen));
  check('Dịch từ: only Japanese; Dịch sang never the comic\'s own language', JSON.stringify(seen.enabledSources) === '["ja"]' && !seen.targets.includes('ja') && seen.targets.length === 9, seen.targets.join(','));

  // 2. Into Vietnamese, then the popup changes the target to English.
  const page = await h.openTab(h.siteUrl, 1100, 1700);
  await sleep(3000);
  const translateFirst = async label => {
    const buttons = await h.sortedByTop(page, h.byLabel(await h.tree(page), 'BUTTON', 'Dịch ảnh này'));
    const started = Date.now();
    await h.click(page, buttons[0]);
    const waited = await h.waitTree(page, root => (h.translated(root) >= 1 && !h.busy(root)) || h.alerts(root).length, 600);
    check(`the page translates (${label})`, h.translated(waited.root) >= 1, `${Math.round((Date.now() - started) / 1000)} s ${h.alerts(waited.root).join(' / ')}`);
    return h.readTexts(page, 0, `languages-texts-${label}`);
  };
  const vi = await translateFirst('vi');
  check('every translation is Vietnamese', vi.length >= 1 && vi.every(row => row.translated && !h.KANA.test(row.translated)) && vi.filter(row => h.VIET.test(row.translated)).length >= Math.ceil(vi.length / 2), `${vi.length} regions`);
  await setTarget('en');
  await sleep(1500);
  let stored = await h.prefs();
  check('a popup change reaches the app at once', (await kept()).targetLanguage === 'en' && stored?.target === 'en', JSON.stringify(stored));
  await sleep(1000);
  const en = await translateFirst('en');
  check('every translation is English', en.length >= 1 && en.every(row => row.translated && !h.KANA.test(row.translated) && !h.VIET.test(row.translated) && /[A-Za-z]{2}/.test(row.translated)), `${en.length} regions`);

  // 3. The app turns to English and Dark: the extension follows.
  console.log(h.app('press', 'Ng*n ng* & giao di*'));
  console.log(h.app('press', 'English'));
  await sleep(800);
  console.log(h.app('press', 'Dark'));
  await sleep(800);
  const englishDarkKept = app => app.prefs?.interface === 'en' && app.prefs?.theme === 'dark' && /Interface language/.test(app.texts);
  const app = await until(async () => ({ prefs: await h.prefs(), texts: h.appTexts() }), englishDarkKept);
  stored = app.prefs;
  check('the app keeps English and Dark, and its window reads English', englishDarkKept(app), JSON.stringify(stored));
  h.appShot('languages-01-app-en-dark');
  const englishDark = s => s.lang === 'en' && s.theme === 'dark' && s.status === 'Connected' && darkness(s.background) < 80;
  seen = await syncUntil(englishDark);
  check('the popup follows: English, dark', englishDark(seen), JSON.stringify(seen));
  await h.shot(popup, 'languages-02-popup-en-dark');
  const pageEnglishDark = tree => overlay(tree) === 'dark/en' && h.byLabel(tree, 'BUTTON', 'Translate this image').length >= 1;
  const root = await until(() => h.tree(page), pageEnglishDark);
  check('the page overlay follows: English, dark', pageEnglishDark(root), overlay(root));
  const options = await h.openTab(`chrome-extension://${h.ID}/options.html`, 800, 1000);
  await sleep(1500);
  const optionsLook = await h.evaluate(options, "({ title: document.querySelector('h1').textContent, theme: document.documentElement.dataset.theme })");
  check('options are in English, dark', optionsLook.title === 'Manga Lens options' && optionsLook.theme === 'dark', JSON.stringify(optionsLook));
  console.log(h.app('press', 'Light'));
  await sleep(800);
  const light = async s => s.theme === 'light' && darkness(s.background) > 180 && overlay(await h.tree(page)) === 'light/en';
  seen = await syncUntil(light);
  check('Light reaches the popup and the page', await light(seen), JSON.stringify(seen));
  console.log(h.app('press', 'Automatic'));
  await sleep(800);
  const automatic = async s => (await h.prefs())?.theme === 'auto' && s.theme === 'auto';
  seen = await syncUntil(automatic);
  check('Automatic: the popup follows the system again', await automatic(seen), JSON.stringify(seen));

  // 4. A target chosen in the app window shows in the popup.
  console.log(h.app('choose', 'Language of the translation', 'Korean*'));
  await sleep(1000);
  const korean = async s => (await h.prefs())?.target === 'ko' && s.target === 'ko';
  seen = await syncUntil(korean);
  stored = await h.prefs();
  check('a target chosen in the app shows in the popup', await korean(seen), `app ${stored?.target} popup ${seen.target}`);

  // 5. The app closed: the popup keeps a change and sends it when the app is back.
  console.log(h.app('close'));
  await sleep(1500);
  await setTarget('vi');
  await sleep(2500);
  await h.cdp.send('Page.reload', {}, popup);
  await sleep(4000);
  seen = await look();
  check('with the app closed, the popup keeps the change as pending', (await kept()).languagesPending === true && seen.pending && seen.status === 'App not found', JSON.stringify(seen));
  await h.shot(popup, 'languages-03-popup-pending');
  console.log(h.app('start', h.opts.exe));
  await sleep(6000);
  seen = await sync();
  stored = await h.prefs();
  check('when the app is back, the kept change is sent', (await kept()).languagesPending === false && stored?.target === 'vi' && !seen.pending, JSON.stringify(stored));

  // 6. Back to Vietnamese.
  console.log(h.app('press', 'Language & theme'));
  console.log(h.app('press', 'Ti*ng Vi*t'));
  await sleep(800);
  const vietnamese = async s => s.lang === 'vi' && h.byLabel(await h.tree(page), 'BUTTON', 'Dịch ảnh này').length >= 1;
  seen = await syncUntil(vietnamese);
  check('Tiếng Việt reaches the popup and the page', await vietnamese(seen), JSON.stringify(seen));
});
