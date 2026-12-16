"""Geometry-only duplicate removal, shared by full-page and tiled detections.

Containment preserves a complete text block even when its column fragment has a
higher confidence. Nearby boxes are not joined; no bubble/reading-order claim is
made from proximity alone.
"""

POSTPROCESS_REVISION = 'column-groups-v4'


def area(box):
    return max(0, box[2] - box[0]) * max(0, box[3] - box[1])


def intersection(a, b):
    return max(0, min(a[2], b[2]) - max(a[0], b[0])) * max(0, min(a[3], b[3]) - max(a[1], b[1]))


def iou(a, b):
    shared = intersection(a, b)
    return shared / max(1, area(a) + area(b) - shared)


def is_fragment(inner, outer):
    """Conservative near-containment of one text block, not arbitrary nesting.

    Requiring a shared span and comparable confidence protects small annotations
    and unrelated text inside an oversized, weak detection. These are geometric
    heuristics; they do not prove that two blocks belong to one speech bubble.
    """
    a, b = inner['pixels'], outer['pixels']
    small, large = area(a), area(b)
    if not small or small > large or inner['kind'] != outer['kind']:
        return False
    if intersection(a, b) / small < 0.98 or small / large < 0.15:
        return False
    shared_span = max((a[2] - a[0]) / max(1, b[2] - b[0]), (a[3] - a[1]) / max(1, b[3] - b[1]))
    return shared_span >= 0.80 and outer['score'] >= inner['score'] - 0.15


def deduplicate(candidates):
    """Return copies; process containing boxes before score-based NMS.

    Do not union boxes: a new rectangle can bridge separate text and include
    artwork. Equal-area ties and score ordering are deterministic.
    """
    ordered = sorted(candidates, key=lambda r: (-area(r['pixels']), -r['score'], tuple(r['pixels']), r['kind']))
    complete = []
    for region in ordered:
        if any(is_fragment(region, outer) for outer in complete):
            continue
        complete.append(region)
    kept = []
    for region in sorted(complete, key=lambda r: (-r['score'], -area(r['pixels']), tuple(r['pixels']), r['kind'])):
        if all(iou(region['pixels'], other['pixels']) < 0.5 for other in kept):
            kept.append({**region, 'pixels': list(region['pixels'])})
    return kept


def group_vertical_columns(candidates, bubbles=()):
    """Consolidate a containing text block with two aligned column fragments.

    Preserve every pixel in the containing rectangle by partitioning its full
    width into OCR strips. Shorter columns are NOT simply discarded: each strip
    is read again. Distinct confidently detected bubbles veto consolidation.
    """
    ordered = sorted(candidates, key=lambda r: (-area(r['pixels']), tuple(r['pixels'])))
    consumed = set()
    result = []

    def bubble_for(region):
        box = region['pixels']
        matches = [(area(b['pixels']), index) for index, b in enumerate(bubbles)
                   if b['score'] >= .5 and intersection(box, b['pixels']) / max(1, area(box)) >= .90]
        return min(matches)[1] if matches else None

    for parent in ordered:
        if id(parent) in consumed:
            continue
        x0, y0, x1, y1 = parent['pixels']
        width, height = x1 - x0, y1 - y0
        children = []
        for child in ordered:
            if child is parent or id(child) in consumed:
                continue
            a = child['pixels']
            cw, ch = a[2] - a[0], a[3] - a[1]
            # Whole-block and column boxes can disagree at a glyph edge.
            # Permit a small per-edge overhang, then expand the final bounds
            # and re-read all strips. Never use this slack for dropping a crop.
            margin = cw * .25
            near_contained = (
                intersection(a, parent['pixels']) / max(1, area(a)) >= .90
                and a[0] >= x0 - margin
                and a[1] >= y0 - margin
                and a[2] <= x1 + margin
                and a[3] <= y1 + margin
            )
            if (0 < area(a) < area(parent['pixels']) * .45 and cw <= width * .35
                    and ch >= cw * 1.8 and .55 <= ch / height <= .95
                    and near_contained
                    and parent['score'] >= child['score'] - .15):
                children.append(child)
        if not 2 <= len(children) <= 8:
            result.append(parent)
            continue
        children.sort(key=lambda r: r['pixels'][0])
        widths = sorted(r['pixels'][2] - r['pixels'][0] for r in children)
        typical_width = widths[len(widths) // 2]
        aligned = widths[-1] / widths[0] <= 1.8
        gaps = []
        for left, right in zip(children, children[1:]):
            a, b = left['pixels'], right['pixels']
            gap = b[0] - a[2]
            vertical_overlap = max(0, min(a[3], b[3]) - max(a[1], b[1]))
            if (
                gap < 0
                or gap > typical_width * .75
                or vertical_overlap / min(a[3] - a[1], b[3] - b[1]) < .65
            ):
                aligned = False
            gaps.append(gap)
        assignments = {bubble_for(child) for child in children} - {None}
        if not aligned or len(assignments) > 1:
            result.append(parent)
            continue
        # Account for small detector edge jitter, including the first glyph.
        bounds = [min(x0, *(r['pixels'][0] for r in children)),
                  min(y0, *(r['pixels'][1] for r in children)),
                  max(x1, *(r['pixels'][2] for r in children)),
                  max(y1, *(r['pixels'][3] for r in children))]
        typical_gap = sorted(gaps)[len(gaps) // 2]
        cuts = [(a['pixels'][2] + b['pixels'][0]) / 2 for a, b in zip(children, children[1:])]
        if children[0]['pixels'][0] - bounds[0] > typical_width * .6:
            cuts.append(children[0]['pixels'][0] - typical_gap / 2)
        if bounds[2] - children[-1]['pixels'][2] > typical_width * .6:
            cuts.append(children[-1]['pixels'][2] + typical_gap / 2)
        cuts = [bounds[0], *sorted(cuts), bounds[2]]
        parts = [[a, bounds[1], b, bounds[3]] for a, b in zip(cuts, cuts[1:])]
        result.append({**parent, 'pixels': bounds, 'ocr_parts': list(reversed(parts)), 'layout': 'vertical-columns'})
        consumed.update(id(child) for child in children)
    return result


def recognition_boxes(region):
    """Validate an optional complete, right-to-left partition of the text box."""
    import math
    box = region.get('box')
    def valid(value):
        return (isinstance(value, list) and len(value) == 4
                and all(isinstance(n, (int, float)) and math.isfinite(n) for n in value)
                and value[0] >= 0 and value[1] >= 0 and value[2] > 0 and value[3] > 0
                and value[0] + value[2] <= 1000.01 and value[1] + value[3] <= 1000.01)
    if not valid(box):
        raise ValueError('Vùng nằm ngoài ảnh hoặc tọa độ không hợp lệ.')
    parts = region.get('ocrParts')
    if parts is None:
        return [box]
    if region.get('layout') != 'vertical-columns' or not isinstance(parts, list) or not 2 <= len(parts) <= 16:
        raise ValueError('Danh sách cột OCR không hợp lệ.')
    right = box[0] + box[2]
    for part in parts:
        if (not valid(part) or abs(part[0] + part[2] - right) > .01
                or abs(part[1] - box[1]) > .01 or abs(part[3] - box[3]) > .01):
            raise ValueError('Các cột OCR phải phủ toàn bộ vùng, không hở hoặc chồng nhau.')
        right = part[0]
    if abs(right - box[0]) > .01:
        raise ValueError('Các cột OCR không phủ hết vùng chữ.')
    return parts


def normalized_region(region, index, width, height):
    """Normalize display bounds and an optional complete OCR partition."""
    import math
    x0, y0, x1, y1 = region['pixels']
    pad = max(2, min(x1 - x0, y1 - y0) * .025)
    x0, y0, x1, y1 = max(0, x0 - pad), max(0, y0 - pad), min(width, x1 + pad), min(height, y1 + pad)
    nx, ny = math.floor(x0 / width * 1000), math.floor(y0 / height * 1000)
    nw, nh = min(1000, math.ceil(x1 / width * 1000)) - nx, min(1000, math.ceil(y1 / height * 1000)) - ny
    result = {
        'id': f'r{index + 1}',
        'box': [nx, ny, nw, nh],
        'kind': region['kind'],
        'direction': 'vertical' if region.get('ocr_parts') or y1 - y0 > (x1 - x0) * 1.3 else 'horizontal',
        'confidence': region['score'],
        'background': '#ffffff',
        'color': '#171717',
    }
    if region.get('ocr_parts'):
        cuts = (
            [nx]
            + [max(nx + 1, min(nx + nw - 1, round(p[2] / width * 1000))) for p in region['ocr_parts'][1:]]
            + [nx + nw]
        )
        cuts = sorted(set(cuts))
        if len(cuts) >= 3:
            result['layout'] = 'vertical-columns'
            result['ocrParts'] = [[a, ny, b - a, nh] for a, b in reversed(list(zip(cuts, cuts[1:])))]
            recognition_boxes(result)
    return result
