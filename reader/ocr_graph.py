"""Bounded CharSpot tensor results and masked input geometry. No framework imports at startup."""
import math

NATIVE_LADDER = (1, 2, 3, 4, 6, 8, 11, 14, 20, 28, 40, 56, 80, 112, 160, 196, 256)


class CapacityExceeded(ValueError):
    """Retry a larger supported GPU graph; never apply/cache truncated OCR."""


def decode_charspot_values(values, factors, vocab, core, *, candidates, characters):
    import numpy as np
    ids, order, boxes, scores, count, overflow, candidate_count = values
    count = int(np.asarray(count).item())
    candidate_count = int(np.asarray(candidate_count).item())
    if bool(np.asarray(overflow).item()) or count > characters or candidate_count > candidates:
        raise CapacityExceeded(f'CharSpot capacity exceeded: {candidate_count} candidates, {count} characters')
    if count < 0 or candidate_count < 0 or count > candidate_count:
        raise ValueError('Invalid character counts')
    ids, order, boxes, scores = map(np.asarray, (ids, order, boxes, scores))
    if (
        ids.shape != (characters,)
        or order.shape != (characters,)
        or boxes.shape != (characters, 4)
        or scores.shape != (characters,)
    ):
        raise ValueError('Unexpected GPU OCR output shape')
    selected = order[:count]
    if len(set(selected.tolist())) != count or np.any(selected < 0) or np.any(selected >= count):
        raise ValueError('Invalid GPU reading order')
    if (
        not np.isfinite(boxes).all()
        or not np.isfinite(scores).all()
        or np.any(ids < 0)
        or np.any(ids >= len(vocab))
    ):
        raise ValueError('Invalid GPU OCR values')
    return core.result(selected.tolist(), ids, boxes, scores, factors, vocab) if count else {'text': '', 'chars': []}


def bucket_shape(height, width, policy='area512'):
    if height < 16 or width < 16 or height % 16 or width % 16 or height * width > 256 * 16 * 16:
        raise ValueError('Expected original CharSpot canvas: multiples of16, at most256cells')
    if policy == 'native-ladder':
        return tuple(16 * next(v for v in NATIVE_LADDER if v >= n // 16) for n in (height, width))
    if policy != 'area512':
        raise ValueError('Unknown CharSpot canvas policy')
    choices = []
    for power in range(10):
        h = (1 << power) * 16
        w = (512 // (1 << power)) * 16
        if h >= height and w >= width:
            choices.append((abs(math.log((h / w) / (height / width))), h, w))
    if not choices:
        raise ValueError('No GPU canvas bucket covers input')
    _, h, w = min(choices)
    return h, w


def reusable_canvas(height, width, existing):
    """Reuse the smallest resident covering canvas within the original GPU canvas budget.

    Geometry only, independent of image content/prediction. Returning None requests a new bucket.
    """
    choices = [
        (h * w, h, w)
        for h, w in existing
        if h >= height and w >= width and h % 16 == 0 and w % 16 == 0 and h * w <= 512 * 16 * 16
    ]
    return min(choices)[1:] if choices else None


def masked_input(value, policy='area512', *, canvas=None):
    """value [3,H,W] from original preprocessing -> padded [1,4,Hb,Wb], alpha describes valid canvas."""
    import numpy as np
    if value.ndim != 3 or value.shape[0] != 3:
        raise ValueError('Expected RGB CHW input')
    height, width = value.shape[-2:]
    h, w = bucket_shape(height, width, policy)
    if canvas is not None:
        if reusable_canvas(height, width, [canvas]) is None:
            raise ValueError('Canvas cannot safely cover input')
        h, w = canvas
    padded = np.zeros((1, 4, h, w), dtype=np.float32)
    padded[0, :3, :height, :width] = value
    padded[0, 3, :height, :width] = 1
    return padded
