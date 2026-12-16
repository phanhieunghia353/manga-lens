"""Catalog detector (PP-OCRv6 small or CTD) and optional restoration API; OCR is a separate service."""
import argparse
import json
import time
import base64
import io
from pathlib import Path
import numpy as np
from PIL import Image
from service import Handler, WorkerServer, decode_image, require_secret
from asset_paths import restorer_path
import mask_limits


class CTDHandler(Handler):
    restorer = None

    def do_GET(self):
        if not self.local():
            return self.send_json(403, {'error': 'Local module requests only.'})
        if self.path != '/health':
            return self.send_json(404, {'error': 'Not found.'})
        self.send_json(
            200,
            {
                **(
                    self.reader.health()
                    if self.reader
                    else {
                        'contractVersion': '1',
                        'ready': True,
                        'service': 'manga-lens-restorer',
                        'execution': {'backend': 'pytorch', 'device': 'cpu'},
                    }
                ),
                'restoration': {
                    'ready': self.restorer is not None,
                    'revision': self.restorer.revision if self.restorer else None,
                },
            },
            self.proof(),
        )

    def do_POST(self):
        if not self.allowed():
            return self.send_json(403, {'error': 'Local module requests only.'})
        if self.path not in ('/detect', '/restore'):
            return self.send_json(404, {'error': 'Not found.'})
        if not self.headers.get('Content-Type', '').startswith('application/json'):
            return self.send_json(415, {'error': 'JSON required.'})
        try:
            length = int(self.headers.get('Content-Length', '0'))
            if not 0 < length <= 48_000_000:
                raise ValueError('Invalid payload size.')
            data = json.loads(self.rfile.read(length))
            if str(data.get('contractVersion')) != '1':
                raise ValueError('CTD requires contract v1.')
            if self.path == '/restore':
                if self.restorer is None:
                    raise ValueError('Run setup-restorer.ps1 and restart CTD.')
                from restorer import restoration_regions
                regions, keep = restoration_regions(data)
                raw = base64.b64decode(data.get('mask', ''), validate=True)
                if len(raw) > mask_limits.MAX_MASK_PNG_BYTES:
                    raise ValueError('Mask too large.')
                image = decode_image(data.get('image'))
                with Image.open(io.BytesIO(raw), formats=('PNG',)) as mask_image:
                    if mask_image.size != image.size:
                        raise ValueError('Mask size mismatch.')
                    probability = np.asarray(mask_image.convert('L'))
                result = self.restorer.restore(image, probability, regions, keep)
                result['execution'] = {'backend': 'pytorch', 'device': 'cpu'}
                return self.send_json(200, result)
            if data.get('sourceLanguage') not in ('ja', 'auto'):
                raise ValueError('Japanese input required.')
            image = decode_image(data.get('image'))
            start = time.monotonic()
            result = self.reader.detect(image, include_mask=data.get('includeMask') is True)
            result['elapsedMs'] = round((time.monotonic() - start) * 1000)
            self.send_json(200, result)
        except (ValueError, KeyError, TypeError) as error:
            self.send_json(400, {'error': str(error)})
        except Exception:
            self.send_json(500, {'error': 'Detector inference failed. Check its local runtime.'})


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--port', type=int, default=8772)
    parser.add_argument('--component', choices=['all', 'detector', 'restorer'], default='all')
    args = parser.parse_args()
    require_secret()
    if args.component in ('all', 'detector'):
        from detector_catalog import load_detector
        CTDHandler.reader = load_detector()
    if args.component in ('all', 'restorer') and restorer_path().is_file():
        from restorer import Restorer
        CTDHandler.restorer = Restorer()
    print(f'Detector/restorer service ready at http://127.0.0.1:{args.port}', flush=True)
    WorkerServer(('127.0.0.1', args.port), CTDHandler).serve_forever()
