"""The pinned LaMa graph on ONNX Runtime: any size on the CPU, one fixed window on DirectML."""
from pathlib import Path
import numpy as np
from ocr_device_selection import BackendUnavailable, log

# DirectML compiles the graph for one size: every other size would cost seconds
# to open and up to 1.5 GB of GPU memory, so larger crops use two windows a side.
WINDOW = 512
MAX_SIDE = 768
# Width of the change from one window to the next, in the middle of their overlap.
SEAM = 64


def windows(length):
    """The windows that cover one side of a crop, as (start, stop)."""
    if not 1 <= length <= MAX_SIDE:
        raise ValueError('Invalid restoration crop size.')
    if length <= WINDOW:
        return [(0, length)]
    return [(0, WINDOW), (length - WINDOW, length)]


def weights(length):
    """How much each window of `windows(length)` counts at each of its pixels. They add up to 1."""
    spans = windows(length)
    if len(spans) == 1:
        return [np.ones(length, np.float32)]
    second = np.clip((np.arange(length, dtype=np.float32) + .5 - length / 2) / SEAM + .5, 0, 1)
    return [weight[start:stop] for weight, (start, stop) in zip((1 - second, second), spans)]


def padded(pixels, mask, height, width):
    """The model's two inputs, mirrored on the right and bottom to height x width. The
    mask is mirrored too: a copy of the text to erase must not pass for background."""
    rows, cols = (0, height - mask.shape[0]), (0, width - mask.shape[1])
    pixels = np.pad(pixels, (rows, cols, (0, 0)), mode='reflect')
    mask = np.pad(mask, (rows, cols), mode='reflect')
    return pixels.transpose(2, 0, 1)[None].astype(np.float32) / 255, (mask > 0)[None, None].astype(np.float32)


class LamaBackend:
    def __init__(self, model, candidate, ort, output):
        if candidate.backend not in ('cpu', 'directml'):
            raise ValueError('Unsupported restoration backend')
        self.model, self.candidate, self.ort, self.output = model, candidate, ort, Path(output)
        self.session = None
        self.black = False  # Some answer since the last `confirm` painted only black.

    def run(self, image, mask):
        try:
            prediction = self.session.run(None, {'image': image, 'mask': mask})[0]
        except Exception as error:  # ONNX Runtime's own errors share no base class.
            raise BackendUnavailable(f'{self.candidate.backend}: {type(error).__name__}: {error}') from error
        if prediction.shape != image.shape or not np.isfinite(prediction).all():
            raise BackendUnavailable(f'{self.candidate.backend}: unusable restoration output.')
        # The graph hands back what is outside the mask as it got it. (1.5: one level, and rounding.)
        if (np.abs(prediction - image) * (mask == 0)).max() > 1.5 / 255:
            raise BackendUnavailable(f'{self.candidate.backend}: the restoration changed the picture outside the text.')
        erased = prediction[np.broadcast_to(mask > 0, prediction.shape)]
        self.black = self.black or (erased.size > 0 and erased.max() < .5 / 255)
        return prediction

    def predict(self, pixels, mask):
        """`pixels` (H, W, 3) with the places where `mask` is set redrawn from what surrounds them."""
        height, width = mask.shape
        rows, columns = windows(height), windows(width)
        if self.candidate.backend == 'cpu':
            image, selected = padded(pixels, mask, height + -height % 8, width + -width % 8)
            result = self.run(image, selected)[0, :, :height, :width].transpose(1, 2, 0)
        else:
            result = np.zeros((height, width, 3), np.float32)
            for (top, bottom), down in zip(rows, weights(height)):
                for (left, right), across in zip(columns, weights(width)):
                    part, selected = pixels[top:bottom, left:right], mask[top:bottom, left:right]
                    if selected.any():
                        part = self.run(*padded(part, selected, WINDOW, WINDOW))
                        part = part[0, :, :bottom - top, :right - left].transpose(1, 2, 0)
                    else:
                        part = part.astype(np.float32) / 255  # Nothing to erase here.
                    result[top:bottom, left:right] += part * down[:, None, None] * across[None, :, None]
        return np.rint(np.clip(result * 255, 0, 255)).astype(np.uint8)

    def check(self):
        """The device must turn a black square inside a grey picture into grey."""
        side = 64 if self.candidate.backend == 'cpu' else WINDOW
        grey, square = np.full((side, side, 3), 128, np.uint8), np.zeros((side, side), np.uint8)
        square[side // 4:side // 2, side // 4:side // 2] = 1
        grey[square > 0] = 0
        if np.abs(self.predict(grey, square).astype(int) - 128).max() > 16:
            raise BackendUnavailable(f'{self.candidate.backend}: wrong restoration of the test picture.')

    def confirm(self):
        """Ends a page. A GPU that broke may paint black without an error, so black
        counts only while the device still redraws the known picture."""
        black, self.black = self.black, False
        if black and self.candidate.backend != 'cpu':
            self.check()

    def preflight(self):
        """Opens the session and tries it on the known picture. On a GPU every node
        must have run there."""
        try:
            self._open_and_try()
        except BackendUnavailable:
            raise
        except Exception as error:  # As in run: this device cannot be used, another one may.
            raise BackendUnavailable(f'{self.candidate.backend}: {type(error).__name__}: {error}') from error

    def _open_and_try(self):
        from ocr_gpu_helpers import create_session, finish_profile
        gpu = self.candidate.backend == 'directml'
        prefix = None
        if gpu:
            self.output.mkdir(parents=True, exist_ok=True)
            for left in self.output.glob('preflight*'):  # From a start that failed half-way.
                left.unlink(missing_ok=True)
            prefix = self.output / 'preflight'
        self.session = create_session(
            self.ort, self.model, self.candidate.backend, prefix,
            device_id=self.candidate.device_index, threads=4, allow_cpu_nodes=False,
            shape_overrides={'height': WINDOW, 'width': WINDOW} if gpu else None,
            plan_memory_reuse=gpu,  # Sizes unknown in advance: planning takes 5 s and saves nothing.
        )
        self.model = None  # The session holds its own copy of the weights.
        self.check()
        if gpu:
            path, evidence = finish_profile(self.session, 'directml')
            path.unlink(missing_ok=True)
            if evidence['execution'] != 'gpu-provider-observed':
                raise BackendUnavailable('DirectML did not run the whole LaMa graph (' + evidence['execution'] + ').')

    def close(self):
        self.session = self.model = None


def open_backend(read_model, device, output):
    """The first device that passes its preflight: for `auto` the GPUs, largest memory first, then the CPU."""
    import onnxruntime as ort
    from ocr_device_selection import select_backend
    from ocr_gpu_helpers import dxgi_adapters
    adapters = []
    if device != 'cpu':
        try:
            adapters = dxgi_adapters()
        except OSError as error:
            log(f'Restoration: cannot list the GPUs ({error}).')
    model = read_model()
    return select_backend(
        'lama', device, adapters, [], ort.get_available_providers(),
        lambda candidate: LamaBackend(model, candidate, ort, Path(output) / f'{candidate.backend}-{candidate.device_index}'),
    )
