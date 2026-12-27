// A GPU that breaks while the app is open (see README.md here). No GPU is harmed: the worker
// code of the QA copy is edited to break on the GPU once a flag file exists.
//   --fault error    the detector, the reader and the restorer raise a device error
//   --fault silent   they run without an error and answer nothing (black, for the restorer)
import path from 'node:path';
import { readFile, readdir, rm, writeFile } from 'node:fs/promises';
import { harness, options } from './harness.mjs';

const { local, appData, fault } = options();
if (!['error', 'silent'].includes(fault)) throw new Error('--fault error or --fault silent is required');
if (!/[\\/]qa-[^\\/]*[\\/]/.test(local)) throw new Error('this flow edits the app: --app must be a copy inside a folder named qa-…');

const flags = { error: path.join(local, 'gpu-error.flag'), silent: path.join(local, 'gpu-silent.flag') };
const when = kind => `os.path.exists(r'${flags[kind]}')`;
const hooks = [
  ['ocr_device_selection.py', '        try:\n            return work(self.state.backend), self.state\n',
    `        try:\n            import os\n            if self.state.backend.candidate.backend != 'cpu' and ${when('error')}:\n                raise BackendUnavailable('test: device removed')\n            return work(self.state.backend), self.state\n`],
  ['detector_catalog.py', "                    prediction = self.session.run(None, {'pixel_values': batch['pixel_values'].numpy()})[0]\n",
    `$&                    import os\n                    if ${when('silent')}:\n                        prediction = prediction * 0\n`],
  // NAR, the default reader: 6817 ends a line.
  ['ocr_backend.py', '            prediction = session.run(None, inputs)\n',
    `$&            import os\n            if self.candidate.backend != 'cpu' and ${when('silent')}:\n                prediction = [np.full((1, 161), 6817, np.int64)]\n`],
  ['restorer_backend.py', "            prediction = self.session.run(None, {'image': image, 'mask': mask})[0]\n",
    `$&            import os\n            if self.candidate.backend != 'cpu' and ${when('silent')}:\n                prediction = prediction * 0\n`]
];
for (const [name, line, hooked] of hooks) {
  const file = path.join(appData, 'reader', name), code = (await readFile(file, 'utf8')).replaceAll('\r\n', '\n');
  if (code.includes('gpu-error.flag') || code.includes('gpu-silent.flag')) continue;
  if (code.split(line).length !== 2) throw new Error(`${name} changed: the place to break it is gone`);
  await writeFile(file, code.replace(line, () => hooked.replace('$&', () => line)));
}
for (const flag of Object.values(flags)) await rm(flag, { force: true });

const steps = { detector: 'did not find the test text', ocr: 'wrong reading of the test picture', restorer: '' };
await harness(`gpu-${fault}`, async h => {
  const { check, sleep } = h;
  await h.ready();
  const popup = await h.openTab(`chrome-extension://${h.ID}/popup.html`, 392, 520);
  await sleep(2500);
  await h.setValue(popup, h.all(await h.tree(popup)).find(node => h.attribute(node, 'id') === 'targetLanguage'), 'vi', 'change');
  await sleep(2000);
  const page = await h.openTab(h.siteUrl, 1100, 1700);
  await sleep(3000);
  /** Translates the first image left, or the first one `again`; the Japanese text it read there. */
  const translate = async (label, again) => {
    const wanted = again ? 1 : h.translated(await h.tree(page)) + 1;
    if (again) await h.menu(page, 0, 'Dịch lại từ ảnh gốc');
    else await h.click(page, (await h.sortedByTop(page, h.byLabel(await h.tree(page), 'BUTTON', 'Dịch ảnh này')))[0]);
    await sleep(1500);
    const waited = await h.waitTree(page, root => (h.translated(root) >= wanted && !h.busy(root)) || h.alerts(root).length, 300);
    check(`${label}: the page translates`, h.translated(waited.root) >= wanted && !h.alerts(waited.root).length, h.alerts(waited.root).join(' / '));
    await h.shot(page, `gpu-${fault}-${label}`);
    const rows = await h.readTexts(page, wanted - 1, `gpu-${fault}-${label}-texts`);
    return rows.map(row => row.original).join('\n');
  };
  const captions = name => { h.appShot(name); return h.app('captions').split(/\r?\n/); };
  const count = (rows, part) => rows.filter(row => row.includes(part)).length;

  console.log(h.app('scroll', 'down', '20'));
  const before = captions(`gpu-${fault}-app-before`);
  check('before: the three steps run on the GPU', count(before, 'GPU (DirectML)') + count(before, 'GPU (CUDA)') === 3, before.join(' | '));
  const healthy = await translate('healthy', false);
  await writeFile(flags[fault], '1');
  const broken = await translate('broken', true);
  check('broken: the CPU reads the same text as the healthy GPU', healthy && broken === healthy, `${healthy}\n---\n${broken}`);
  await sleep(2500);
  const after = captions(`gpu-${fault}-app-after`);
  check('after: the three captions say the GPU stopped, without a click in the app', count(after, 'GPU ngừng hoạt động; mở lại app để thử lại') === 3, after.join(' | '));
  const next = await translate('another-page', false);
  check('another page: it has its own text', next && next !== healthy, next);
  await rm(flags[fault]);

  const logs = path.join(appData, '.runtime', 'logs');
  for (const step of Object.keys(steps)) {
    const names = (await readdir(logs)).filter(name => name.startsWith(step) && name.endsWith('.stderr.log'));
    const text = (await Promise.all(names.map(name => readFile(path.join(logs, name), 'utf8')))).join('\n');
    const start = text.slice(Math.max(0, text.lastIndexOf('(directml).'), text.lastIndexOf('(cuda-native).')));
    const reason = fault === 'error' ? 'test: device removed' : steps[step];
    check(`${step}: the log says why`, / failed: /.test(start) && start.includes(reason) && start.includes('runs on the CPU until the next start'),
      start.split('\n').filter(line => /runs on|failed/.test(line)).join(' | '));
  }
});
