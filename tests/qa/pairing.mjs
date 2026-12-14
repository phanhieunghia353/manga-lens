// Pairing (API v5) with a new throwaway profile: the code only
// in the app window, a wrong code typed on the welcome page, the new code
// typed on the welcome page itself while its 2 s check runs (ensuring the
// app does not show a new code for the browser it had just paired), then, with
// the browser's secret dropped, a code typed in the popup. After each pairing
// the app bar must stay gone over several checks. Needs an app with its models
// (any QA folder after guide.mjs).
import { harness } from './harness.mjs';

await harness('pairing', async h => {
  const { check, sleep } = h;
  /** The app shows no code and no bar for `seconds` (the welcome page checks every 2 s). */
  const barGoneFor = async seconds => {
    const seen = [];
    for (let i = 0; i < seconds; i += 1) {
      const texts = h.appTexts();
      if (h.appCode() || /Một trình duyệt muốn kết nối|A browser wants to connect/.test(texts)) seen.push(i);
      await sleep(1000);
    }
    return seen;
  };
  // The app shows no pairing bar while it loads its models.
  if (!/Sẵn sàng dịch|Ready to translate/.test(h.appTexts())) console.log(h.app('wait', 'S*n s*ng d*ch', '300'));
  const welcome = await h.welcome();
  await h.front(welcome.target.targetId);
  const formShown = () => h.evaluate(welcome.session, "!document.getElementById('pair-form').hidden");
  const first = await h.waitFor(async () => (await formShown()) && h.appCode(), 20) || '';
  const page = await h.evaluate(welcome.session, 'document.body.innerText');
  check('the app shows a 12-character code; the welcome page shows a box, not the code', /^[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}$/.test(first) && !page.includes(first), first);
  h.appShot('p-01-app-code');
  await h.shot(welcome.session, 'p-01-welcome-box');

  const wrong = h.wrongCode(first);
  await h.typeCode(welcome.session, wrong);
  const said = await h.waitFor(async () => { const text = await h.evaluate(welcome.session, "document.getElementById('pair-text').textContent"); return /Mã chưa đúng|code is wrong/.test(text) && text; }, 8) || '';
  const after = h.appCode();
  check('a wrong code is refused on the page within one check', Boolean(said), said);
  const pageLang = await h.evaluate(welcome.session, 'document.documentElement.lang');
  check('the refusal is in the page language', pageLang === 'en' ? /^The code is wrong/.test(said) : /^Mã chưa đúng/.test(said), `${pageLang}: ${said.slice(0, 60)}`);
  check('the app ended that request: its code is gone', after !== first, `${first} -> ${after}`);
  await h.shot(welcome.session, 'p-02-welcome-wrong');

  const second = await h.waitFor(async () => { const code = h.appCode(); return code && code !== first && code; }, 20) || '';
  check('a new code comes for the next try', /^[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}$/.test(second), second);

  // The right code on the welcome page, with its check running every 2 s. A
  // The race happens only when a check lands while the code is on
  // its way, so the page also asks for pairing, as its check does, at several
  // moments around the send: one of them lands while the code is confirmed.
  await h.evaluate(welcome.session, `(() => {
    for (const ms of [0, 20, 40, 70, 100, 150, 220, 300, 450, 700]) setTimeout(() => MangaLens.message('PAIR_START').catch(() => null), ms);
    const input = document.getElementById('pair-input');
    input.value = ${JSON.stringify(second)};
    document.getElementById('pair-form').requestSubmit();
    return true;
  })()`);
  await sleep(1500);
  const welcomeSteps = await h.waitSteps(welcome.session, 'done,done,done,current', 12);
  check('the code typed on the welcome page pairs this browser', welcomeSteps.startsWith('done,done'), welcomeSteps);
  const afterWelcome = await barGoneFor(8);
  check('after pairing on the welcome page the app bar stays gone', afterWelcome.length === 0, `seen at ${afterWelcome.join(',')} s`);
  h.appShot('p-03-app-paired-welcome');

  // The same browser starts over: it drops its secret (as a new profile has
  // none). The app keeps the old key, which no browser holds any more.
  await h.evaluate(welcome.session, "chrome.storage.local.remove(['secret', 'pairing']).then(() => true)");
  const third = await h.waitFor(async () => { const code = h.appCode(); return code && code !== second && code; }, 20) || '';
  check('a browser without its secret is asked for a new code', /^[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}-[2-9A-HJ-NP-Z]{4}$/.test(third), third);

  // The popup (opened as a page) asks for the same code and pairs with it.
  const popup = await h.openTab(`chrome-extension://${h.ID}/popup.html`, 392, 560);
  await sleep(2500);
  const popupForm = await h.evaluate(popup, "!document.getElementById('pair-form').hidden && document.getElementById('notice-text').textContent");
  check('the popup asks for the code shown in the app', /mã 12 ký tự|12-character code/.test(popupForm || ''), popupForm);
  check('both pages ask about one request: the app still shows the same code', h.appCode() === third, h.appCode());
  await h.shot(popup, 'p-04-popup-box');
  await h.typeCode(popup, third);
  await sleep(1500);
  const status = await h.evaluate(popup, "document.getElementById('status').textContent");
  check('the code typed in the popup pairs this browser', /Đã kết nối|Đang nạp model/.test(status), status);
  await h.shot(popup, 'p-05-popup-paired');
  const stored = await h.evaluate(popup, "chrome.storage.local.get(['secret', 'pairing'])");
  check('the browser keeps the new secret and no pending one', /^[a-f0-9]{64}$/.test(stored?.secret || '') && stored?.pairing === undefined, JSON.stringify(Object.keys(stored || {})));
  await h.front(welcome.target.targetId);
  const afterPopup = await barGoneFor(8);
  check('after pairing in the popup the app bar stays gone, with the welcome page checking', afterPopup.length === 0, `seen at ${afterPopup.join(',')} s`);
  const steps = await h.waitSteps(welcome.session, 'done,done,done,current', 12);
  check('the welcome page sees the pairing', steps.startsWith('done,done'), steps);
  h.appShot('p-06-app-paired');
});
