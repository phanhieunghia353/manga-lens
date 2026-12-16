"""Image-derived ink style and conservative contiguous color boundaries."""
import cv2
import numpy as np


def ink_for_line(rgb, probability, points):
    # Only the line's own box: a page of many lines must not convert the whole
    # image once per line.
    points = np.asarray(points, np.int32)
    height, width = probability.shape
    x0, y0 = max(0, int(points[:, 0].min()) - 1), max(0, int(points[:, 1].min()) - 1)
    x1, y1 = min(width, int(points[:, 0].max()) + 2), min(height, int(points[:, 1].max()) + 2)
    if x1 <= x0 or y1 <= y0:
        return None
    rgb, probability = rgb[y0:y1, x0:x1], probability[y0:y1, x0:x1]
    inside = np.zeros(probability.shape, np.uint8)
    cv2.fillPoly(inside, [points - [x0, y0]], 255)
    hsv = cv2.cvtColor(rgb, cv2.COLOR_RGB2HSV)
    eligible = (inside > 0) & (probability >= 128)
    colored = eligible & (hsv[:, :, 1] > 140) & (hsv[:, :, 2] > 80)
    dark = eligible & (hsv[:, :, 2] < 75) & (hsv[:, :, 1] < 120)
    if (
        colored.sum() < 30
        or colored.sum() / max(1, int(eligible.sum())) < .12
        or colored.sum() / max(1, int(colored.sum() + dark.sum())) < .85
    ):
        return None
    hues = hsv[:, :, 0][colored]
    bins = np.bincount((hues // 8).astype(int), minlength=23)
    hue = float(np.median(hues[(hues // 8) == bins.argmax()]))
    distance = np.minimum(abs(hsv[:, :, 0].astype(float) - hue), 180 - abs(hsv[:, :, 0].astype(float) - hue))
    pixels = rgb[colored & (distance < 12)]
    color = np.median(pixels, axis=0).astype(int)
    return {'hue': hue, 'color': '#' + ''.join(f'{v:02x}' for v in color)}


def style_blocks(blocks, rgb, probability):
    result = []
    for block in blocks:
        runs = []
        for line in block['lines']:
            ink = ink_for_line(rgb, probability, line)
            if not runs:
                runs.append({'lines': [line], 'ink': ink})
            else:
                previous = runs[-1]['ink']
                distance = abs(previous['hue'] - ink['hue']) if previous and ink else 0
                if previous and ink and min(distance, 180 - distance) > 16:
                    runs.append({'lines': [line], 'ink': ink})
                else:
                    runs[-1]['lines'].append(line)
        # A single colored emphasis line does not split an otherwise coherent block.
        split = len(runs) > 1 and all(len(run['lines']) >= 2 and run['ink'] for run in runs)
        for run in runs if split else [{'lines': block['lines'], 'ink': runs[0]['ink'] if len(runs) == 1 else None}]:
            entry = {**block, 'lines': run['lines']}
            if run['ink']:
                entry['inkColor'] = run['ink']['color']
            result.append(entry)
    return result


class InkNotFound(ValueError):
    """The crop holds too few pixels of the region's ink color to read."""


def normalize_ink(crop, color):
    from PIL import Image
    rgb = np.asarray(crop.convert('RGB'))
    reference = np.uint8([[list(bytes.fromhex(color[1:]))]])
    hue = float(cv2.cvtColor(reference, cv2.COLOR_RGB2HSV)[0, 0, 0])
    hsv = cv2.cvtColor(rgb, cv2.COLOR_RGB2HSV)
    distance = abs(hsv[:, :, 0].astype(float) - hue)
    selected = (np.minimum(distance, 180 - distance) < 14) & (hsv[:, :, 1] > 80) & (hsv[:, :, 2] > 45)
    if selected.sum() < 10:
        raise InkNotFound('Cannot normalize the detected ink color; inspect the crop.')
    output = np.full(rgb.shape, 255, np.uint8)
    output[selected] = 0
    return Image.fromarray(output)
