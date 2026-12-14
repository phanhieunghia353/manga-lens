// The BYO API path on a fresh QA extraction, with the real image workers and
// GGUF, and a loopback provider that never needs a key.
import { execFileSync } from 'node:child_process';
import { lstat, readFile } from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import { harness } from './harness.mjs';

const route = '/v1/chat/completions';
const apiLabel = 'Dịch qua API: 127.0.0.1';
const localLabel = 'Dịch trên máy';
const consentTitle = 'Gửi chữ tới 127.0.0.1?';
const format = body => body?.response_format?.type;
function userPrompt(body) {
  const prompt = JSON.parse(body.messages.find(message => message.role === 'user').content);
  if (!Array.isArray(prompt?.regions) || !prompt.regions.length ||
      !prompt.regions.every(region => typeof region?.id === 'string' && typeof region.original === 'string')) {
    throw new Error('The user prompt has no valid translation regions');
  }
  return prompt;
}
const fakeText = (target, number) => target === 'en'
  ? `This is Manga Lens test translation number ${number}.`
  : `Đây là bản dịch thử số ${number} của Manga Lens.`;
const noAuth = ({ headers }) => !Object.hasOwn(headers, 'authorization');

function powershell(script) {
  const encoded = Buffer.from("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8\n$ErrorActionPreference = 'Stop'\n" + script, 'utf16le').toString('base64');
  return execFileSync('powershell', ['-NoProfile', '-EncodedCommand', encoded], { encoding: 'utf8', timeout: 20000, windowsHide: true }).trim();
}

function workersUnder(local) {
  const processes = JSON.parse(powershell(`
    $processes = @(Get-Process -Name llama-server,python -ErrorAction SilentlyContinue | Select-Object ProcessName, Path)
    ConvertTo-Json -InputObject $processes -Compress
  `));
  const owned = processes.filter(process => {
    if (!process.Path) return false;
    const relative = path.relative(local.toLowerCase(), process.Path.toLowerCase());
    return relative !== '' && relative !== '..' && !relative.startsWith('..' + path.sep) && !path.isAbsolute(relative);
  });
  return {
    llama: owned.filter(process => process.ProcessName.toLowerCase() === 'llama-server').length,
    python: owned.filter(process => process.ProcessName.toLowerCase() === 'python').length
  };
}

// NumberField has a readable value but no accessible SetValue handler.
// Focus it through UIA and post editing keys to the QA window only.
function apiField(exe, pattern, cap) {
  const quoted = value => "'" + value.replaceAll("'", "''") + "'";
  return powershell(`
    Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
    $a = [System.Windows.Automation.AutomationElement]
    $tree = [System.Windows.Automation.TreeScope]
    $any = [System.Windows.Automation.Condition]::TrueCondition
    $window = $a::RootElement.FindAll($tree::Children, $any) | Where-Object {
        $_.Current.Name -eq 'Manga Lens' -and $_.Current.ClassName -eq 'Window Class' -and
            (Get-Process -Id $_.Current.ProcessId -ErrorAction SilentlyContinue).Path -eq ${quoted(exe)}
    } | Select-Object -First 1
    if (-not $window) { throw 'QA app window not found' }
    $edit = $window.FindAll($tree::Descendants, $any) | Where-Object {
        $_.Current.Name -like ${quoted(pattern)} -and $_.Current.ControlType -eq [System.Windows.Automation.ControlType]::Edit
    } | Select-Object -First 1
    if (-not $edit) { throw 'API edit control not found' }
    ${cap === undefined ? '$edit.Current.IsEnabled' : `
    $wanted = ${quoted(cap)}
    $value = $edit.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern)
    $before = $value.Current.Value
    if ($before -eq $wanted) { return }
    if ($before -notin @('', '1')) { throw 'Unexpected starting value for the QA token cap' }
    $keys = Add-Type -Name QaApiKeys -PassThru -MemberDefinition @'
[DllImport("user32.dll")] public static extern uint MapVirtualKey(uint code, uint mapType);
[DllImport("user32.dll", SetLastError=true)] public static extern bool PostMessage(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam);
'@
    $edit.SetFocus()
    for ($i = 0; $i -lt 20 -and -not $edit.Current.HasKeyboardFocus; $i++) { Start-Sleep -Milliseconds 100 }
    if (-not $edit.Current.HasKeyboardFocus) { throw 'Token cap did not take focus' }
    $hwnd = [IntPtr]$window.Current.NativeWindowHandle
    $sequence = if ($wanted -eq '1') { 0x31 } else { 0x23, 0x08 }
    foreach ($key in $sequence) {
        $info = 1 -bor ($keys::MapVirtualKey($key, 0) -shl 16)
        if ($key -eq 0x23) { $info = $info -bor 0x01000000 }
        if (-not $keys::PostMessage($hwnd, 0x0100, [IntPtr]$key, [IntPtr]$info)) { throw 'Could not post key-down to the QA app' }
        # Let the window process the edit, including WM_CHAR, before key-up.
        if ($key -ne 0x23) {
            for ($i = 0; $i -lt 20 -and $value.Current.Value -ne $wanted; $i++) { Start-Sleep -Milliseconds 100 }
        }
        if (-not $keys::PostMessage($hwnd, 0x0101, [IntPtr]$key, [IntPtr]($info -bor 0xC0000000))) { throw 'Could not post key-up to the QA app' }
    }
    if ($value.Current.Value -ne $wanted) { throw 'Token cap edit did not take effect' }
    `}
  `);
}

await harness('api', async h => {
  await h.ready();
  const { check, all, attribute, text } = h;
  if (!h.opts.images) throw new Error('--images is required (full.png, left.png, right.png)');
  const runtime = path.join(h.opts.appData, '.runtime');
  const apiState = async () => {
    try { return JSON.parse(await readFile(path.join(runtime, 'api.json'), 'utf8')); }
    catch { throw new Error('Cannot read the QA app state in api.json'); }
  };
  const app = (...args) => {
    const result = h.app(...args);
    if (result.startsWith('app.ps1 failed:')) throw new Error(result);
    console.log(result);
  };
  const appHas = label => h.appTexts().split(' | ').includes(label);
  // The lower part of the Model page is outside the window: the app only lists what it draws.
  const scrolled = read => { app('scroll', 'down', '20'); try { return read(); } finally { app('scroll', 'up', '20'); } };
  // Save stays locked while a job is still in the queue: wait for it, then press.
  const pressSave = async pattern => {
    for (let second = 0; second < 60; second++) {
      const result = h.app('press', pattern);
      if (!result.startsWith('app.ps1 failed:')) return console.log(result);
      if (!result.includes('ElementNotEnabled')) throw new Error(result);
      await h.sleep(1000);
    }
    throw new Error(`${pattern} stayed locked for 60 s`);
  };
  const localChip = 'Dịch: Đang chạy';
  const apiChip = 'API: 127.0.0.1: Đang chạy';
  const ready = 'Sẵn sàng dịch';
  const waitApp = (test, seconds) => h.waitFor(() => {
    const labels = h.appTexts().split(' | ');
    return test(labels) && labels;
  }, seconds);
  if (!appHas(localChip) || !workersUnder(h.opts.local).llama) throw new Error('The QA app must start with a local GGUF running');

  let mode = 'schema-unsupported';
  let release = () => {};
  const steps = new Map();
  let requests;
  function step(name) {
    requests = [];
    steps.set(name, requests);
    return requests;
  }
  const configured = step('configure');
  const fake = http.createServer(async (request, response) => {
    const entry = { time: new Date().toISOString(), headers: { ...request.headers }, body: null };
    requests.push(entry);
    const replyMode = mode;
    const send = (status, data) => {
      response.writeHead(status, { 'Content-Type': 'application/json' });
      response.end(JSON.stringify(data));
    };
    try {
      const chunks = [];
      for await (const chunk of request) chunks.push(chunk);
      try { entry.body = JSON.parse(Buffer.concat(chunks).toString('utf8')); } catch { /* no parsed body */ }
      if (request.method !== 'POST' || request.url !== route) return send(404, {});
      if (replyMode === 'schema-unsupported' && format(entry.body) === 'json_schema') {
        return send(400, { error: { param: 'response_format', message: 'json_schema is not supported' } });
      }
      if (replyMode === 'hold') await new Promise(resolve => { release = resolve; });
      if (replyMode === 'refuse') {
        return send(200, { choices: [{ finish_reason: 'content_filter', message: { content: '' } }], usage: { total_tokens: 50 } });
      }
      const prompt = userPrompt(entry.body);
      const translations = prompt.regions.map(({ id }, index) => ({ id, translated: fakeText(prompt.targetLanguageCode, index + 1) }));
      return send(200, { choices: [{ message: { content: JSON.stringify({ translations }) } }], usage: { total_tokens: 50 } });
    } catch {
      if (!response.destroyed && !response.headersSent) send(400, { error: { message: 'Invalid QA request' } });
    }
  });

  try {
    await new Promise((resolve, reject) => {
      fake.once('error', reject);
      fake.listen(0, '127.0.0.1', resolve);
    });
    const url = `http://127.0.0.1:${fake.address().port}${route}`;

    // 1. Configure the loopback endpoint through the Model page.
    app('press', 'API c*a b*n');
    app('choose', 'Nh* cung c*p', 'T* nh*p');
    app('set', '*a ch*', url, '-EditControl');
    app('set', 'T*n model', 'qa-model', '-EditControl');
    // A local address shows only the caption: no key box, no Thay key / Xóa key.
    const keyBox = (() => { try { return apiField(h.opts.exe, 'API key'); } catch { return 'absent'; } })();
    check('a loopback address shows no key controls, only that it needs no key',
      keyBox === 'absent' && !appHas('Thay key') && !appHas('Xóa key') && appHas('Địa chỉ trên máy không dùng key.'), keyBox);
    check('the destination line names 127.0.0.1', scrolled(() => appHas('Chữ trong ảnh được gửi tới 127.0.0.1. Ảnh không rời khỏi máy.')));

    // 2–3. Consent before any traffic, then Cancel and Save again.
    const beforeConsent = step('ask consent');
    await pressSave('L*u');
    const consent = await waitApp(labels => labels.includes(consentTitle), 30);
    check('Save asks for consent for 127.0.0.1', Boolean(consent));
    check('consent warns another local program could take the port', Boolean(consent?.some(label => label.includes('một chương trình khác có thể chiếm cổng đó'))));
    // The QA folder keeps the throwaway browsers paired by earlier flows: any count from 1 up.
    const paired = Number(consent?.map(label => label.match(/^(\d+) trình duyệt đã ghép đôi sẽ dịch qua API này/)?.[1]).find(Boolean));
    check('consent states how many browsers are paired', paired >= 1, `${paired}`);
    h.appShot('api-01-consent');
    await h.sleep(500);
    check('no API request before consent', configured.length + beforeConsent.length === 0);
    if (!consent) throw new Error('Cannot continue without the loopback consent dialog');

    const cancelled = step('cancel consent');
    app('press', 'H*y');
    const closed = await waitApp(labels => !labels.includes(consentTitle), 15);
    await h.sleep(500);
    const preConsentCount = () => configured.length + beforeConsent.length + cancelled.length;
    check('Cancel closes consent without API traffic', Boolean(closed) && preConsentCount() === 0, `closed ${Boolean(closed)}, requests ${preConsentCount()}, labels ${h.appTexts().slice(0, 600)}`);
    check('Cancel leaves the local translator running', appHas(localChip));
    await pressSave('L*u');
    const askedAgain = await waitApp(labels => labels.includes(consentTitle), 30);
    await h.sleep(500);
    check('Save asks again without API traffic', Boolean(askedAgain) && preConsentCount() === 0);
    if (!askedAgain) throw new Error('Cannot accept consent because it did not reopen');

    const probe = step('accept and save');
    app('press', '*ng * v* l*u');
    // app.ps1's synchronous wait would block the fake server in this process.
    const apiReady = await waitApp(labels => labels.includes(ready) && labels.includes(apiChip) && !labels.includes('Lưu'), 600);
    check('the app is ready in API mode after Save', Boolean(apiReady));
    check('Save probes json_schema then json_object without Authorization',
      probe.length === 2 && format(probe[0].body) === 'json_schema' && format(probe[1].body) === 'json_object' && probe.every(noAuth));
    const saved = await apiState();
    const { connection } = saved;
    const stateFields = ['schemaVersion', 'enabled', 'consentedConfigId', 'connection'];
    const connectionFields = ['url', 'model', 'format', 'maxTokens', 'temperature', 'dailyCap', 'configId'];
    check('api.json enables the negotiated json-object format', saved.enabled === true && connection?.format === 'json-object');
    check('api.json contains only non-secret configuration fields',
      Object.keys(saved).every(key => stateFields.includes(key)) && Boolean(connection) && Object.keys(connection).every(key => connectionFields.includes(key)));
    const keyAbsent = await lstat(path.join(runtime, 'api-key.bin')).then(() => false, error => {
      if (error.code === 'ENOENT') return true;
      throw error;
    });
    check('there is no api-key.bin', keyAbsent);
    if (!apiReady || saved.enabled !== true) throw new Error('Cannot exercise API translations until API mode is ready');

    // 4. Scope process checks to the QA installation.
    const workers = workersUnder(h.opts.local);
    check('API mode runs the Python workers without llama-server', workers.llama === 0 && workers.python === 3,
      `${workers.llama} llama-server, ${workers.python} Python`);

    // 5. Check the popup and set a known source and target before opening the comic.
    const openPopup = async wanted => {
      const popup = await h.openTab(`chrome-extension://${h.ID}/popup.html`, 392, 520);
      const waited = await h.waitTree(popup, root => all(root).find(node => attribute(node, 'id') === 'translator' &&
        attribute(node, 'hidden') === undefined && text(node) === wanted), 20);
      return { popup, shown: Boolean(waited.found) };
    };
    const apiPopup = await openPopup(apiLabel);
    check('the popup names the API host', apiPopup.shown);
    for (const [id, key, value] of [['sourceLanguage', 'source', 'ja'], ['targetLanguage', 'target', 'vi']]) {
      if (await h.evaluate(apiPopup.popup, `document.getElementById(${JSON.stringify(id)}).value`) !== value) {
        const select = all(await h.tree(apiPopup.popup)).find(node => attribute(node, 'id') === id);
        await h.setValue(apiPopup.popup, select, value, 'change');
      }
      if (!await h.waitFor(async () => (await h.prefs())?.[key] === value, 15)) {
        throw new Error(`The QA popup did not sync ${id} to ${value}`);
      }
    }
    const page = await h.openTab(h.siteUrl, 1100, 1700);
    const height = await h.waitFor(() => h.evaluate(page, `document.images.length === 3 &&
      [...document.images].every(image => image.complete && image.naturalWidth) && document.documentElement.scrollHeight`), 15);
    if (!height) throw new Error('The three QA images did not load');
    // Keep the overlays in layout so menu indices are stable for tall pages.
    await h.cdp.send('Emulation.setDeviceMetricsOverride', { width: 1100, height: Math.max(1700, height + 24), deviceScaleFactor: 1, mobile: false }, page);
    const hasClass = (node, name) => (attribute(node, 'class') || '').split(' ').includes(name);
    const overlays = root => all(root).filter(node => hasClass(node, 'ml-item') && attribute(node, 'hidden') === undefined);
    const attached = await h.waitTree(page, root => overlays(root).length === 3 && overlays(root), 20);
    if (!attached.found) throw new Error('The extension did not attach a toolbar to each QA image');
    const items = await h.sortedByTop(page, attached.found);
    const item = (root, index) => all(root).find(node => node.backendNodeId === items[index].backendNodeId);
    const button = (root, index) => {
      const image = item(root, index);
      return image && all(image).find(node => node.nodeName === 'BUTTON' && ['Dịch', 'Thử lại'].includes(text(node)));
    };
    const labeled = (node, label) => node && ['aria-label', 'title'].some(name => attribute(node, name) === label);
    const labeledButton = (root, index, label) => {
      const node = button(root, index);
      return labeled(node, label) && node;
    };
    const toolbar = await h.waitTree(page, root => labeledButton(root, 0, apiLabel), 20);
    check('the full image Dịch button names the API host', Boolean(toolbar.found) && text(toolbar.found) === 'Dịch');

    async function translate(index, backend) {
      const current = await h.tree(page);
      const target = item(current, index);
      if (!target) throw new Error(`Missing QA image overlay ${index + 1}`);
      if (h.translated(target)) {
        const menuIndex = items.slice(0, index).filter((_, i) => {
          const preceding = item(current, i);
          return preceding && h.translated(preceding);
        }).length;
        await h.menu(page, menuIndex, 'Dịch lại từ ảnh gốc');
      } else {
        const waited = await h.waitTree(page, root => labeledButton(root, index, backend), 20);
        if (!waited.found) throw new Error(`Image ${index + 1} has no Dịch or Thử lại button labeled "${backend}"`);
        await h.click(page, waited.found);
      }
      const waited = await h.waitTree(page, root => {
        const image = item(root, index);
        return image && (h.translated(image) || h.alerts(image).length);
      }, 600);
      const image = item(waited.root, index);
      const errorBar = image && all(image).find(node => hasClass(node, 'is-error') && hasClass(node, 'ml-toolbar'));
      return { done: Boolean(image && h.translated(image)), error: errorBar ? attribute(errorBar, 'title') || '' : '' };
    }

    // 6. Complete Dịch → PNG and inspect only request properties.
    const fullRequests = step('translate full page');
    mode = 'ok';
    const full = await translate(0, apiLabel);
    check('the full page translates through the API', full.done && fullRequests.length > 0);
    const rows = full.done ? await h.readTexts(page, 0, 'api-02-full-texts') : [];
    const prompts = fullRequests.map(({ body }) => {
      try { return userPrompt(body); } catch { return null; }
    });
    const expected = new Map();
    for (const prompt of prompts) {
      prompt?.regions.forEach(({ id }, index) => expected.set(id, fakeText('vi', index + 1)));
    }
    check('every full-page region shows the fake Vietnamese text', rows.length > 0 &&
      JSON.stringify(rows.map(row => row.translated).sort()) === JSON.stringify([...expected.values()].sort()), `${rows.length} regions`);
    check('the API receives Japanese OCR for the Vietnamese target', prompts.length > 0 && prompts.every(prompt =>
      prompt?.targetLanguageCode === 'vi' && prompt.regions.some(region => /[\u3041-\u3096\u30a1-\u30fa]/.test(region.original))));
    check('translation requests contain no image, long base64, page URL, page title or Authorization', fullRequests.length > 0 &&
      fullRequests.every(entry => {
        const wire = JSON.stringify([entry.headers, entry.body]);
        return noAuth(entry) && !/data:image/i.test(wire) && !/[A-Za-z0-9+/_-]{201}/.test(wire) &&
          !wire.includes(new URL(h.siteUrl).origin) && !wire.includes('Manga Lens QA');
      }));
    check('Tải ảnh PNG downloads the API translation', full.done && await h.download(page, 0, 'api-full.png') > 0);
    const usage = await h.waitFor(() => {
      const labels = scrolled(() => h.appTexts()).split(' | ');
      return labels.some(label => Number(label.match(/^Hôm nay đã dùng (?:khoảng )?(\d+) token$/)?.[1]) > 0) && labels;
    }, 20);
    check('the app reports positive token usage today', Boolean(usage), usage?.find(label => label.startsWith('Hôm nay đã dùng')));

    // 7. Cap-only saves persist their value without probing.
    const saveWithoutConsent = async (saveName, expectedChip) => {
      await pressSave(saveName);
      const settled = await waitApp(labels => labels.includes(consentTitle) ||
        (labels.includes(ready) && labels.includes(expectedChip) && !labels.includes('Lưu') && !labels.includes('Lưu và nạp lại')), 600);
      return Boolean(settled && !settled.includes(consentTitle));
    };
    const saveCap = async (value, name) => {
      const traffic = step(name);
      // Set like an assistive tool would (NumberField takes accessible set-value).
      scrolled(() => app('set', 'Tr*n token m*i ng*y', value === null ? '' : String(value), '-EditControl'));
      const settled = await saveWithoutConsent('L*u', apiChip);
      check(`${name} finishes without consent or API traffic`, settled && traffic.length === 0);
      const persisted = settled && (await apiState()).connection?.dailyCap === value;
      check(`${name} persists the daily cap`, persisted);
      if (!persisted) throw new Error('The cap-only Save did not persist');
    };
    await saveCap(1, 'save cap of 1');
    const cappedTraffic = step('translate left at the cap');
    const capped = await translate(1, apiLabel);
    check('the left half shows the daily cap error without making an API request', !capped.done && /Đã chạm trần/.test(capped.error) && cappedTraffic.length === 0);
    await saveCap(null, 'clear cap');

    // 8. The connection check: an edit while it runs drops its answer, one
    // check at a time, and the next check tests the form as it is now.
    const checkTraffic = step('connection check');
    const waitLabels = (test, seconds) => waitApp(labels => labels.some(test), seconds);
    const pressCheck = () => app('press', 'Ki*m tra k*t n*i');
    const setModel = name => { app('scroll', 'up', '20'); app('set', 'T*n model', name, '-EditControl'); app('scroll', 'down', '20'); };
    const connected = label => label.startsWith('Kết nối được');
    app('scroll', 'down', '20');
    mode = 'hold';
    pressCheck();
    check('the check asks the provider', Boolean(await h.waitFor(() => checkTraffic.length === 1, 10)));
    check('the app shows the check is running', appHas('Đang kiểm tra…'));
    setModel('qa-model-2');
    check('editing the form drops the running check', !appHas('Đang kiểm tra…'));
    pressCheck();
    check('a second check waits for the first request', Boolean(await waitLabels(label => label.startsWith('Lần kiểm trước vẫn đang chờ'), 10)) && checkTraffic.length === 1);
    mode = 'ok';
    release();
    await h.sleep(3000);
    check('the answer to the old form never shows', !h.appTexts().split(' | ').some(connected));
    pressCheck();
    const answered = await waitLabels(connected, 20);
    check('the next check tests the edited model', Boolean(answered?.some(label => label.startsWith('Kết nối được: qa-model-2 '))) && checkTraffic.at(-1)?.body?.model === 'qa-model-2');
    setModel('qa-model');
    check('an edit clears a finished result', !h.appTexts().split(' | ').some(connected));
    check('the check sent only the fixed sample', checkTraffic.every(entry => !JSON.stringify(entry.body).includes('Manga Lens QA')));
    check('the checks changed nothing saved', (await apiState()).connection?.model === 'qa-model');
    app('scroll', 'up', '20');

    // 9. Refusal stays visible on the failed picture without local fallback.
    const refusedTraffic = step('refuse right half');
    mode = 'refuse';
    const refused = await translate(2, apiLabel);
    check('the right half shows the provider refusal', !refused.done && /từ chối/i.test(refused.error) && refusedTraffic.length > 0);
    check('the refusal leaves the API translator active without llama-server', appHas(apiChip) && workersUnder(h.opts.local).llama === 0);
    mode = 'ok';

    // 10. Return to the GGUF and retry the left half.
    const localSave = step('save local mode');
    app('press', 'Model tr*n m*y');
    const localReady = await saveWithoutConsent('L*u v* n*p l*i', localChip);
    check('saving local mode completes without consent or API traffic', localReady && localSave.length === 0);
    check('llama-server is running from the QA app folder again', localReady && workersUnder(h.opts.local).llama > 0);
    const localPopup = await openPopup(localLabel);
    check('the reopened popup says Dịch trên máy', localPopup.shown);
    const finalState = await apiState();
    check('api.json disables API mode and clears consent', finalState.enabled === false && finalState.consentedConfigId === null);
    if (!localReady) throw new Error('Cannot verify local translations until the GGUF is ready');
    const { targetInfo } = await h.cdp.send('Target.getTargetInfo', {}, page);
    await h.front(targetInfo.targetId);
    const left = item(await h.tree(page), 1);
    if (left && h.translated(left)) {
      const refreshed = await h.waitTree(page, root => labeledButton(root, 2, localLabel), 20);
      if (!refreshed.found) throw new Error('The image toolbars did not refresh to the local translator');
    }
    const localTraffic = step('translate left locally');
    const local = await translate(1, localLabel);
    const localRows = local.done ? await h.readTexts(page, full.done ? 1 : 0, 'api-03-local-texts') : [];
    check('the left half translates into Vietnamese locally without API traffic',
      localRows.length > 0 && localRows.every(row => row.translated && !h.KANA.test(row.translated)) &&
      localRows.filter(row => h.VIET.test(row.translated)).length >= Math.ceil(localRows.length / 2) && localTraffic.length === 0,
      `${localRows.length} regions`);
  } finally {
    if (fake.listening) {
      await new Promise(resolve => {
        fake.close(resolve);
        fake.closeAllConnections();
      });
    }
    console.log('Fake API requests by step');
    for (const [name, traffic] of steps) {
      const formats = traffic.map(({ body }) => {
        const type = format(body);
        if (type === undefined) return body === null ? 'invalid body' : 'text';
        return ['json_schema', 'json_object'].includes(type) ? type : 'other format';
      });
      console.log(`  ${name}: ${traffic.length}${formats.length ? ` (${formats.join(', ')})` : ''}`);
    }
  }
});
