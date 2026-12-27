"""The image models of an unpacked Manga-Lens-Local on this machine's GPU: healthy, then broken.

    <Manga-Lens-Local>\\runtimes\\python\\python.exe -B -X utf8 tests\\qa\\models.py --app <Manga-Lens-Local>

Real weights, real sessions. "Broken" means a session whose answers are replaced by the
empty ones a dead GPU may give without an error. Opens no port and starts no app.
Exit code: 0 all checks passed, 1 a check failed, 3 skipped (no GPU for these models)."""
import argparse
import json
from pathlib import Path
import sys
import threading
import time
from types import SimpleNamespace

parser = argparse.ArgumentParser()
parser.add_argument('--app', required=True)
parser.add_argument('--out')
options = parser.parse_args()
APP = Path(options.app).resolve() / 'app'
sys.path[:0] = [str(APP / 'reader'), str(APP / '.runtime/reader-venv/Lib/site-packages')]

import numpy as np
import onnxruntime as ort
from PIL import Image, ImageDraw
import detector_catalog
import ocr_backend
import ocr_catalog
import ocr_runtime
import restorer
from ocr_device_selection import DeviceEngine, GpuLost
from ocr_graph import bucket_shape

CANVASES = ((256, 512), (512, 256), (128, 1024), (1024, 128), (64, 2048), (2048, 64), (32, 4096), (4096, 32))
results = []


def check(name, passed, detail=''):
    results.append({'name': name, 'ok': bool(passed), 'detail': str(detail)})
    print(f"{time.strftime('%H:%M:%S')} {'ok  ' if passed else 'FAIL'} {name}{f' — {detail}' if detail != '' else ''}", flush=True)


def finish(code):
    print(f"models: {sum(r['ok'] for r in results)}/{len(results)}")
    if options.out:
        Path(options.out).mkdir(parents=True, exist_ok=True)
        (Path(options.out) / 'results.json').write_text(json.dumps(results, ensure_ascii=False, indent=1), encoding='utf-8')
    sys.exit(code)


class Muted:
    """A session that runs without an error and answers nothing."""
    def __init__(self, session, answer):
        self.session, self.answer = session, answer

    def run(self, names, inputs):
        return self.answer(self.session.run(names, inputs))


def reader(model, device):
    worker = ocr_runtime.CatalogOCR.__new__(ocr_runtime.CatalogOCR)
    worker.settings, worker.lock, worker.failure = {'device': device}, threading.RLock(), None
    worker.assets = ocr_catalog.OcrAssets(model, APP)
    worker.engine = DeviceEngine('OCR', device, lambda wanted: ocr_backend.open_ocr(
        worker.assets, wanted, ort, APP / '.runtime/ocr/diagnostics'))
    return worker


def texts(worker, pictures):
    read, info = worker.read_many_with_info(pictures)
    return [result['text'] for result in read], info['execution']


def nothing_nar(values):
    return [np.full_like(values[0], 6817)]


def nothing_charspot(values):
    values = list(values)
    values[4], values[6] = np.zeros_like(values[4]), np.zeros_like(values[6])
    return values


def refused(work):
    try:
        work()
    except (GpuLost, ValueError) as error:
        return str(error)
    return ''


hardware = ocr_backend.discover_hardware(ort)
if 'DmlExecutionProvider' not in hardware['providers'] or not any(not a['software'] for a in hardware['adapters']):
    print('SKIP: no DirectML GPU here, nothing was checked.')
    finish(3)

page, blank = detector_catalog.test_page(), Image.new('RGB', (900, 1300), 'white')
known, white, tiny = ocr_backend.test_picture(), Image.new('RGB', (64, 64), 'white'), Image.new('RGB', (3, 40), 'white')


def crowd(columns, rows):
    """The test picture, repeated."""
    picture = Image.new('RGB', (32 * columns, 32 * rows), 'white')
    for index in range(columns * rows):
        picture.paste(known.resize((32, 32)), (index % columns * 32, index // columns * 32))
    return picture


# Text detection.
for device in ('auto', 'gpu'):
    detector = detector_catalog.PPDetector({'device': device}, APP)
    pages = [detector.detect(picture) for picture in (page, blank, page)]
    check(f'detector ({device}): text, a blank page and text again, all on the GPU',
          [len(found['regions']) for found in pages] == [1, 0, 1] and all(found['execution']['device'] == 'gpu' for found in pages),
          pages[0]['execution']['adapter']['name'])
    backend = detector.engine.state.backend
    backend.session = Muted(backend.session, lambda values: [values[0] * 0])
    if device == 'auto':
        found = detector.detect(page)
        check('detector: a silent GPU hands the page to the CPU, which finds the text',
              len(found['regions']) == 1 and found['execution']['device'] == 'cpu' and found['execution']['gpuLost'], found['execution'])
    else:
        check('detector: a silent GPU chosen by hand is an error', refused(lambda: detector.detect(page)))

# Text reading.
for model, nothing in (('nar-r16', nothing_nar), ('charspot-small', nothing_charspot)):
    worker = reader(model, 'auto')
    backend = worker.engine.state.backend
    read, execution = texts(worker, [known])
    check(f'{model}: reads the test picture on the GPU', read == ['王'] and execution['device'] == 'gpu', execution['adapter']['name'])
    if model == 'charspot-small':
        for canvas in CANVASES:
            picture = ocr_backend.test_picture(canvas)
            crop = Image.new('RGB', picture.size, 'white')
            shape = bucket_shape(*worker.assets.core.preprocess(crop)[0].shape[-2:])
            read, execution = texts(worker, [crop])  # Alone: nothing else speaks for its session.
            check(f'{model}: a white crop on canvas {shape} does not cost the GPU', shape == canvas and execution['device'] == 'gpu', read)
            text = backend._read_one(picture, canvas)[0]['text']
            check(f'{model}: reads the test picture on canvas {canvas}', text == '王', text)
        read, execution = texts(worker, [known, white, tiny, crowd(2, 1)])
        check(f'{model}: white and tiny crops cost their neighbours nothing',
              read[0] == '王' and read[1] == '' and read[3] == '王王' and execution['device'] == 'gpu', read)
        read, execution = texts(worker, [known, crowd(8, 8), crowd(2, 1)])
        check(f'{model}: too many letters for the GPU: the whole batch on the CPU, no letter lost',
              read == ['王', '王' * 64, '王王'] and execution['device'] == 'cpu' and not execution['gpuLost'], [len(text) for text in read])
        read, execution = texts(worker, [known])
        check(f'{model}: the next batch is on the GPU again', read == ['王'] and execution['device'] == 'gpu')
        tall = ocr_backend.test_picture((1024, 128))
        texts(worker, [tall])
        key = next(reversed(backend.sessions))
        backend.sessions[key] = Muted(backend.sessions[key], nothing)
        read, execution = texts(worker, [known, tall])
        check(f'{model}: one silent canvas beside a healthy one hands the whole batch to the CPU',
              read == ['王', '王'] and execution['device'] == 'cpu' and execution['gpuLost'], read)
    else:
        read, execution = texts(worker, [white])
        check(f'{model}: a white crop does not cost the GPU', execution['device'] == 'gpu', read)
        backend.sessions[None] = Muted(backend.sessions[None], nothing)
        read, execution = texts(worker, [known, known])
        check(f'{model}: a silent GPU hands the batch to the CPU, which reads it',
              read == ['王', '王'] and execution['device'] == 'cpu' and execution['gpuLost'], read)
    worker = reader(model, 'gpu')
    backend = worker.engine.state.backend
    texts(worker, [known])
    if model == 'charspot-small':
        reason = refused(lambda: worker.read_many([crowd(8, 8)]))
        check(f'{model}: too many letters is an error on a GPU chosen by hand, which then goes on',
              reason and texts(worker, [known])[0] == ['王'] and worker.engine.state.backend is backend, reason)
    for key, session in list(backend.sessions.items()):
        backend.sessions[key] = Muted(session, nothing)
    check(f'{model}: a silent GPU chosen by hand is an error', refused(lambda: worker.read_many([known])))

# Background restoration: a black square on a soft gradient.
rows, columns = np.mgrid[0:600, 0:600]
scene = Image.fromarray(np.stack([120 + rows // 8, 140 + columns // 8, 160 + (rows + columns) // 16], -1).astype(np.uint8))
ImageDraw.Draw(scene).rectangle([250, 250, 330, 330], fill='black')
ink = np.zeros((600, 600), np.uint8)
ink[250:331, 250:331] = 255
box = [[410, 410], [560, 410], [560, 560], [410, 560]]
regions = [{'id': 'r1', 'box': [410, 410, 150, 150], 'textLines': [{'id': 'l1', 'polygon': box}]}]


def painted(worker):
    import base64
    import io
    answer = worker.restore(scene, ink, regions)
    pixels = [np.asarray(Image.open(io.BytesIO(base64.b64decode(p['image'].split(',')[1]))).convert('RGBA')) for p in answer['patches']]
    colors = np.concatenate([p[p[..., 3] > 0][:, :3] for p in pixels]) if pixels else np.zeros((0, 3))
    return colors.astype(int), answer['execution']


reference, _ = painted(restorer.Restorer('cpu'))
check('restoration: the CPU removes the black square', len(reference) > 6000 and reference.min() > 90, (len(reference), int(reference.min())))
for device in ('auto', 'gpu'):
    worker = restorer.Restorer(device)
    if device == 'auto':
        colors, execution = painted(worker)
        check('restoration: the GPU paints what the CPU paints',
              execution['device'] == 'gpu' and colors.shape == reference.shape and np.abs(colors - reference).max() <= 24, int(np.abs(colors - reference).max()))
    backend = worker.engine.state.backend
    backend.session = Muted(backend.session, lambda values: [values[0] * 0])
    if device == 'auto':
        colors, execution = painted(worker)
        check('restoration: a GPU that paints black hands the page to the CPU',
              execution['device'] == 'cpu' and execution['gpuLost'] and np.abs(colors - reference).max() == 0, (execution['device'], int(colors.min())))
    else:
        check('restoration: a GPU chosen by hand that paints black is an error', refused(lambda: painted(worker)))

finish(0 if all(r['ok'] for r in results) else 1)
