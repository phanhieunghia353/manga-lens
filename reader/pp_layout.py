"""PP line grouping and image-derived glyph masks.

PP's detection polygons carry no learned glyph segmentation; the mask is derived
from image ink inside each line (complex backgrounds can still be selected). No
model, app config or source image is loaded or modified here.
"""
import math
import re

import cv2
import numpy as np

REVISION = 'pp-layout-mask-v3'  # Furigana is folded into host lines and single glyphs join their line.
POLICY = {
    'crossGapThickness': 1.25, 'inlineGapThickness': .70,
    'minimumAlongOverlap': .55, 'maximumThicknessRatio': 1.8,
    'maximumAngleDegrees': 15, 'colorHueBoundary': 18,
    'backgroundQuantization': 24, 'backgroundColorDistance': 38,
    'maximumMaskDilation': 3, 'maximumInkFraction': .65,
    'vividInkSaturation': 170, 'vividInkValue': 150,
    'vividInkMinimumSeedFraction': .08, 'vividInkColorDistance': 55,
    'maximumWhiteOutlineRadius': 6, 'rubyThicknessRatio': .70,
    'note': 'Fixed exploratory heuristics; no image IDs, sites or manual coordinates.'}


def _pixels(points, width, height):
    if (not isinstance(points, list) or len(points) != 4
            or any(not isinstance(p, list) or len(p) != 2
                   or any(isinstance(v, bool) or not isinstance(v, (int, float))
                          or not math.isfinite(v) or not 0 <= v <= 1000 for v in p)
                   for p in points)):
        raise ValueError('Expected finite normalized quadrilateral inside source')
    return np.array(points, np.float32) * [width / 1000, height / 1000]


def _degenerate(pixels, width, height):
    """Under 1 px², not convex, or covering no pixel of the page once rasterized
    (a sliver on the page edge rounds onto the row or column past it)."""
    corners = pixels.astype(np.float32)
    if abs(cv2.contourArea(corners)) < 1 or not cv2.isContourConvex(corners):
        return True
    rounded = np.round(pixels).astype(np.int32)
    x0, y0 = max(0, int(rounded[:, 0].min())), max(0, int(rounded[:, 1].min()))
    x1, y1 = min(width, int(rounded[:, 0].max()) + 1), min(height, int(rounded[:, 1].max()) + 1)
    return x1 <= x0 or y1 <= y0 or not _raster(pixels, (y1 - y0, x1 - x0), (x0, y0)).any()


def is_degenerate(points, width, height):
    """Whether a well-formed line has no usable shape: the detector drops such a
    line instead of failing the page. Malformed points still raise."""
    return _degenerate(_pixels(points, width, height), width, height)


def _polygon(points, width, height):
    pixels = _pixels(points, width, height)
    if _degenerate(pixels, width, height):
        raise ValueError('Degenerate or non-convex polygon')
    return pixels


def _raster(points, shape, origin=(0, 0)):
    """The polygon filled into a window of the page whose top left is `origin`.
    Corners are rounded on the page, then moved: rounding after the move would
    differ at half pixels (round half to even) from the drop rule's raster."""
    result = np.zeros(shape, np.uint8)
    cv2.fillPoly(result, [np.round(points).astype(np.int32) - np.asarray(origin, np.int32)], 255)
    return result


def line_ink(rgb, points):
    """Robust local ring background, contrast seed, bounded outline dilation.

    Ambiguous/background-art cases stay visible with reasons; never silently
    promote them to safe masks or paint the parent bounding rectangle.
    """
    height, width = rgb.shape[:2]
    edges = [np.linalg.norm(points[(i + 1) % 4] - points[i]) for i in range(4)]
    thickness = max(1., float(min(edges)))
    margin = max(3, min(24, round(thickness * .35)))
    x0 = max(0, int(np.floor(points[:, 0].min())) - margin - 4)
    y0 = max(0, int(np.floor(points[:, 1].min())) - margin - 4)
    x1 = min(width, int(np.ceil(points[:, 0].max())) + margin + 5)
    y1 = min(height, int(np.ceil(points[:, 1].max())) + margin + 5)
    crop = rgb[y0:y1, x0:x1]
    inside = _raster(points, crop.shape[:2], (x0, y0))
    outer = cv2.dilate(inside, cv2.getStructuringElement(cv2.MORPH_ELLIPSE, (margin * 2 + 1, margin * 2 + 1)))
    ring = (outer > 0) & (inside == 0)
    samples = crop[ring]
    reasons = []
    if len(samples) < 8:
        reasons.append('insufficient-background-ring')
        samples = crop[inside > 0]
    quantized = samples.astype(np.int32) // POLICY['backgroundQuantization']
    bins, inverse, counts = np.unique(quantized, axis=0, return_inverse=True, return_counts=True)
    dominant = int(counts.argmax())
    background = np.median(samples[inverse == dominant], axis=0)
    distance = np.max(abs(crop.astype(np.float32) - background), axis=2)
    ring_agreement = float((np.max(abs(samples.astype(float) - background), axis=1) < 38).mean())
    if ring_agreement < .65:
        reasons.append('nonuniform-background')
    # Local contrast prevents selecting broad flat color changes as whole shapes.
    gray = cv2.cvtColor(crop, cv2.COLOR_RGB2GRAY)
    radius = max(3, min(31, round(thickness * .32)))
    kernel = cv2.getStructuringElement(cv2.MORPH_ELLIPSE, (radius * 2 + 1, radius * 2 + 1))
    black = cv2.morphologyEx(gray, cv2.MORPH_BLACKHAT, kernel)
    white = cv2.morphologyEx(gray, cv2.MORPH_TOPHAT, kernel)
    contrast = np.maximum(black, white)
    seed = ((inside > 0) & (distance >= POLICY['backgroundColorDistance']) & (contrast >= 20)).astype(np.uint8) * 255
    initial_fraction = float((seed > 0).sum() / max(1, (inside > 0).sum()))
    hsv = cv2.cvtColor(crop, cv2.COLOR_RGB2HSV)
    eligible = (seed > 0) & (hsv[:, :, 1] > 100) & (hsv[:, :, 2] > 65)
    dark = (seed > 0) & (hsv[:, :, 2] < 75)
    hue, ink_color = None, None
    if eligible.sum() >= 8 and eligible.sum() / max(1, int(eligible.sum() + dark.sum())) >= .60:
        hues = hsv[:, :, 0][eligible]
        hbins = np.bincount((hues // 8).astype(int), minlength=23)
        selected = eligible & (hsv[:, :, 0] // 8 == hbins.argmax())
        hue = float(np.median(hsv[:, :, 0][selected]))
        color = np.median(crop[selected], axis=0).astype(int)
        ink_color = '#' + ''.join(f'{v:02x}' for v in color)
    # A vivid foreground model can separate colored type from a darker picture
    # with a similar hue. This branch is color-agnostic and never keyed by page.
    # Keep grouping style derived from the original seed so mask changes
    # do not alter group membership.
    vivid = ((seed > 0) & (hsv[:, :, 1] >= POLICY['vividInkSaturation'])
             & (hsv[:, :, 2] >= POLICY['vividInkValue']))
    mask_method, reference = 'ring-background-local-contrast', None
    if vivid.sum() >= max(8, np.count_nonzero(seed) * POLICY['vividInkMinimumSeedFraction']):
        bins = np.bincount((hsv[:, :, 0][vivid] // 8).astype(int), minlength=23)
        selected = vivid & (hsv[:, :, 0] // 8 == bins.argmax())
        reference = np.median(crop[selected], axis=0)
        ref_hue = float(np.median(hsv[:, :, 0][selected]))
        hue_distance = abs(hsv[:, :, 0].astype(float) - ref_hue)
        distinct_color = vivid & (np.minimum(hue_distance, 180 - hue_distance) > POLICY['colorHueBoundary'])
        multicolor = np.count_nonzero(distinct_color) > .20 * np.count_nonzero(vivid)
        if multicolor:
            reasons.append('multiple-vivid-colors-in-polygon')
        core = ((inside > 0) & (np.minimum(hue_distance, 180 - hue_distance) < 12)
                & (np.max(abs(crop.astype(float) - reference), axis=2) < POLICY['vividInkColorDistance']))
        if np.any(core) and not multicolor:
            distance_to_core = cv2.distanceTransform((~core).astype(np.uint8), cv2.DIST_L2, 3)
            outline_radius = max(1, min(POLICY['maximumWhiteOutlineRadius'], round(thickness * .13)))
            outline = ((inside > 0) & (gray >= 210) & (hsv[:, :, 1] < 70)
                       & (distance_to_core <= outline_radius))
            seed = (core | outline).astype(np.uint8) * 255
            mask_method = 'vivid-ink-with-local-white-outline'
    # Keep tiny punctuation as well as large characters: no fixed minimum-area filter.
    count, labels, stats, _ = cv2.connectedComponentsWithStats(seed)
    if count > 1 and max(stats[1:, cv2.CC_STAT_AREA]) / max(1, int((inside > 0).sum())) > .40:
        reasons.append('large-connected-foreground')
    fraction = float((seed > 0).sum() / max(1, (inside > 0).sum()))
    if fraction > POLICY['maximumInkFraction']:
        reasons.append('dense-foreground')
    if not np.any(seed):
        reasons.append('no-contrast-seed')
    dilation = max(1, min(POLICY['maximumMaskDilation'], round(thickness * .045)))
    brush = cv2.getStructuringElement(cv2.MORPH_ELLIPSE, (dilation * 2 + 1, dilation * 2 + 1))
    allowed = cv2.dilate(inside, brush)
    candidate = cv2.bitwise_and(cv2.dilate(seed, brush), allowed)
    return {'offset': [x0, y0], 'mask': candidate, 'allowed': allowed,
            'hue': hue, 'inkColor': ink_color, 'background': [float(v) for v in background],
            'backgroundAgreement': ring_agreement, 'seedFraction': fraction,
            'initialSeedFraction': initial_fraction, 'maskMethod': mask_method,
            'maskReferenceColor': [float(v) for v in reference] if reference is not None else None,
            'reviewReasons': reasons, 'dilationPixels': dilation}


def _describe(region, rgb):
    height, width = rgb.shape[:2]
    confidence = region.get('confidence', 0)
    if (
        isinstance(confidence, bool)
        or not isinstance(confidence, (int, float))
        or not math.isfinite(confidence)
        or not 0 <= confidence <= 1
    ):
        raise ValueError('Invalid source confidence')
    points = _polygon(region.get('polygon'), width, height)
    rect = cv2.minAreaRect(points.astype(np.float32))
    corners = cv2.boxPoints(rect)
    edges = [corners[(i + 1) % 4] - corners[i] for i in range(4)]
    axis = max(edges, key=np.linalg.norm)
    axis = axis / max(1e-6, np.linalg.norm(axis))
    vertical = abs(axis[1]) > abs(axis[0])
    if axis[1 if vertical else 0] < 0:
        axis = -axis
    normal = np.array([axis[1], -axis[0]])
    thickness = min(rect[1])
    length = max(rect[1])
    return {'id': region['id'], 'points': points, 'axis': axis, 'normal': normal,
            'vertical': bool(vertical), 'thickness': float(thickness), 'length': float(length),
            'square': length / max(thickness, 1e-6) < 1.35,
            'bounds': [float(points[:, 0].min()), float(points[:, 1].min()),
                       float(points[:, 0].max()), float(points[:, 1].max())],
            'confidence': float(confidence), 'ink': line_ink(rgb, points)}


def _span(points, axis):
    values = points @ axis
    return float(values.min()), float(values.max())


def _gap(a, b):
    return max(0, max(a[0], b[0]) - min(a[1], b[1]))


def _overlap(a, b):
    return max(0, min(a[1], b[1]) - max(a[0], b[0])) / max(1, min(a[1] - a[0], b[1] - b[0]))


def _barrier(rgb, a, b):
    """Detect a long dark boundary in the corridor between adjacent columns/rows."""
    aa, bb = a['bounds'], b['bounds']
    if a['vertical']:
        left, right = sorted([aa, bb], key=lambda p: p[0])
        x0, x1 = math.ceil(left[2]) + 1, math.floor(right[0])
        y0, y1 = math.ceil(max(aa[1], bb[1])), math.floor(min(aa[3], bb[3]))
    else:
        top, bottom = sorted([aa, bb], key=lambda p: p[1])
        y0, y1 = math.ceil(top[3]) + 1, math.floor(bottom[1])
        x0, x1 = math.ceil(max(aa[0], bb[0])), math.floor(min(aa[2], bb[2]))
    x0, y0 = max(0, x0), max(0, y0)
    x1, y1 = min(rgb.shape[1], x1), min(rgb.shape[0], y1)
    if x1 - x0 < 2 or y1 - y0 < 2:
        return False
    dark = np.max(rgb[y0:y1, x0:x1], axis=2) < 65
    support = dark.mean(axis=0 if a['vertical'] else 1)
    return bool(np.any(support > .72))


def merge_ruby(regions, width, height):
    """Fold furigana into the line it annotates, like CTD's columns.

    A ruby line is much thinner than an adjacent main line, sits right of a
    vertical line or above a horizontal one, and lies within its length. It
    stays in the host polygon so it is erased with the text, but is never read
    or translated as a separate line. Returns (regions, {ruby id: host id}).
    """
    boxes = []
    for region in regions:
        p = np.array(region['polygon'], float) * [width / 1000, height / 1000]
        boxes.append((p[:, 0].min(), p[:, 1].min(), p[:, 0].max(), p[:, 1].max()))
    # Every host at once: a page of thousands of lines must not hold the detector.
    hx0, hy0, hx1, hy1 = np.array(boxes, float).reshape(-1, 4).T
    hw, hh = hx1 - hx0, hy1 - hy0
    upright = hh >= hw  # vertical host: ruby column on its right; else: ruby row above it
    thick = np.where(upright, hw, hh)

    def overlaps(low, high, lows, highs):
        return (np.maximum(0, np.minimum(high, highs) - np.maximum(low, lows))
                / np.maximum(1, np.minimum(high - low, highs - lows)))
    hosts = {}
    for r, (rx0, ry0, rx1, ry1) in enumerate(boxes):
        gap = np.where(upright, rx0 - hx1, hy0 - ry1)
        fits = (
            (np.where(upright, rx1 - rx0, ry1 - ry0) <= thick * POLICY['rubyThicknessRatio'])
            & (-thick * .25 <= gap)
            & (gap <= thick * .5)
        )
        fits &= np.where(upright, overlaps(ry0, ry1, hy0, hy1), overlaps(rx0, rx1, hx0, hx1)) >= .6
        fits &= np.where(upright, ry1 - ry0 <= hh * 1.05, rx1 - rx0 <= hw * 1.05)
        fits[r] = False
        if fits.any():
            hosts[r] = int(np.argmin(np.where(fits, gap, np.inf)))
    # A ruby never hosts another ruby: follow the chain to the main line (cycles are dropped).
    resolved = {}
    for r, h in hosts.items():
        seen = {r}
        while h in hosts and h not in seen:
            seen.add(h)
            h = hosts[h]
        if h not in hosts:
            resolved[r] = h
    hosts = resolved
    rubies = {}
    for r, h in hosts.items():
        rubies.setdefault(h, []).append(r)
    output, merged = [], {}
    for index, region in enumerate(regions):
        if index in hosts:
            merged[region['id']] = regions[hosts[index]]['id']
            continue
        members = [index] + rubies.get(index, [])
        if len(members) == 1:
            output.append(region)
            continue
        x0, y0 = min(boxes[m][0] for m in members), min(boxes[m][1] for m in members)
        x1, y1 = max(boxes[m][2] for m in members), max(boxes[m][3] for m in members)
        quad = [[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
        output.append({
            **region,
            'polygon': [[min(1000., x / width * 1000), min(1000., y / height * 1000)] for x, y in quad],
        })
    return output, merged


def compatible(a, b, rgb):
    if a['square'] and b['square']:
        return False
    if a['square'] or b['square']:
        # A single-character fragment has no reliable orientation: it may only
        # continue the neighbouring line along that line's own axis.
        line, glyph = (b, a) if a['square'] else (a, b)
        ratio = max(line['thickness'], glyph['thickness']) / max(1e-6, min(line['thickness'], glyph['thickness']))
        lm, gm = _span(line['points'], line['axis']), _span(glyph['points'], line['axis'])
        lc, gc = _span(line['points'], line['normal']), _span(glyph['points'], line['normal'])
        return bool(ratio <= POLICY['maximumThicknessRatio'] and _overlap(lc, gc) >= .55
                    and _gap(lm, gm) <= line['thickness'] * POLICY['inlineGapThickness'])
    if a['vertical'] != b['vertical']:
        return False
    ratio = max(a['thickness'], b['thickness']) / max(1e-6, min(a['thickness'], b['thickness']))
    if ratio > POLICY['maximumThicknessRatio']:
        return False
    angle = math.degrees(math.acos(float(np.clip(abs(a['axis'] @ b['axis']), 0, 1))))
    if angle > POLICY['maximumAngleDegrees']:
        return False
    ah, bh = a['ink']['hue'], b['ink']['hue']
    if ah is not None and bh is not None and min(abs(ah - bh), 180 - abs(ah - bh)) > POLICY['colorHueBoundary']:
        return False
    axis, normal = a['axis'], a['normal']
    am, bm = _span(a['points'], axis), _span(b['points'], axis)
    ac, bc = _span(a['points'], normal), _span(b['points'], normal)
    thickness = min(a['thickness'], b['thickness'])
    # Fragments along one column/row and neighboring parallel columns/rows.
    inline = _overlap(ac, bc) >= .55 and _gap(am, bm) <= thickness * POLICY['inlineGapThickness']
    across = (_overlap(am, bm) >= POLICY['minimumAlongOverlap']
              and _gap(ac, bc) <= thickness * POLICY['crossGapThickness']
              and abs(am[0] - bm[0]) <= max(thickness * 1.8, min(a['length'], b['length']) * .25)
              and not _barrier(rgb, a, b))
    return bool(inline or across)


def neighbours(lines):
    """For line i, the later lines that could be `compatible` with it, in order.

    Compatible lines overlap along one direction of the first line's frame and lie
    at most a POLICY gap of a thickness apart along the other, so their boxes in that frame
    are that close. A box in a tilted frame reaches at most its diagonal, under
    sqrt(2) diameters, beyond the line itself. Lines whose upright boxes are farther
    apart than all of that are never compared: a hostile page of thousands of lines
    would otherwise cost millions of comparisons.
    """
    if not lines:
        return lambda i: []
    bounds = np.array([v['bounds'] for v in lines])
    thickness = np.array([v['thickness'] for v in lines])
    reach = np.array(
        [max(float(np.linalg.norm(p - q)) for p in v['points'] for q in v['points']) for v in lines]
    ) * math.sqrt(2)

    gap = max(POLICY['crossGapThickness'], POLICY['inlineGapThickness'])

    def later(i):
        rest = slice(i + 1, None)
        margin = gap * np.maximum(thickness[i], thickness[rest]) + reach[i] + reach[rest] + 2
        x = np.maximum(bounds[i, 0], bounds[rest, 0]) - np.minimum(bounds[i, 2], bounds[rest, 2])
        y = np.maximum(bounds[i, 1], bounds[rest, 1]) - np.minimum(bounds[i, 3], bounds[rest, 3])
        return (np.flatnonzero((x <= margin) & (y <= margin)) + i + 1).tolist()
    return later


def adapt(image, predictions):
    if image.width * image.height > 40_000_000 or max(image.size) > 16384:
        raise ValueError('Image exceeds research/production raster limits')
    rgb = np.asarray(image.convert('RGB'))
    height, width = rgb.shape[:2]
    regions = predictions.get('regions')
    if not isinstance(regions, list) or len(regions) > 3000:
        raise ValueError('Invalid PP region list')
    if any(not isinstance(r, dict) for r in regions):
        raise ValueError('Invalid source region')
    ids = [r.get('id') for r in regions]
    if (any(not isinstance(v, str) or not re.fullmatch(r'[A-Za-z0-9_-]{1,80}', v) for v in ids)
            or len(set(ids)) != len(ids)):
        raise ValueError('Invalid or duplicate source line IDs')
    for r in regions:
        _polygon(r.get('polygon'), width, height)  # validate before geometry merging
    regions, ruby = merge_ruby(regions, width, height)
    lines = [_describe(r, rgb) for r in regions]
    parent = list(range(len(lines)))

    def root(i):
        while parent[i] != i:
            parent[i] = parent[parent[i]]
            i = parent[i]
        return i
    links = []
    near = neighbours(lines)
    # What each group holds, by its root: hues, and the directions of its lines.
    hues = [{v['ink']['hue']} - {None} for v in lines]
    directions = [set() if v['square'] else {v['vertical']} for v in lines]
    for i, a in enumerate(lines):
        for j in near(i):
            if compatible(a, lines[j], rgb):
                keep, join = root(i), root(j)
                if keep != join:
                    # A color boundary must hold across the whole connected group,
                    # not merely pairwise through an uncolored intermediate line.
                    # Within each group it holds already.
                    if any(
                        min(abs(h - b), 180 - abs(h - b)) > POLICY['colorHueBoundary']
                        for h in hues[keep]
                        for b in hues[join]
                    ):
                        continue
                    # Likewise one direction per group: a single glyph must not bridge a column and a row.
                    if len(directions[keep] | directions[join]) > 1:
                        continue
                    parent[join] = keep
                    hues[keep] |= hues[join]
                    directions[keep] |= directions[join]
                links.append([a['id'], lines[j]['id']])
    groups = {}
    for i, line in enumerate(lines):
        groups.setdefault(root(i), []).append(line)
    ordered = sorted(groups.values(), key=lambda group: (min(v['bounds'][1] for v in group),
                                                       -max(v['bounds'][2] for v in group)))
    mask = np.zeros((height, width), np.uint8)
    allowed_mask = mask.copy()
    output, records = [], []
    for index, members in enumerate(ordered):
        directions = [v['vertical'] for v in members if not v['square']]
        vertical = directions[0] if directions else members[0]['vertical']
        # Japanese column order: right-to-left; fragments top-to-bottom.
        # Full page panel order is not solved by this provisional group sorting.
        cross_axis = 0 if vertical else 1
        lanes = []
        for line in sorted(members, key=lambda v: v['bounds'][cross_axis], reverse=vertical):
            span = (line['bounds'][cross_axis], line['bounds'][cross_axis + 2])
            matches = [(i, _overlap(span, lane['span'])) for i, lane in enumerate(lanes)]
            matching = [i for i, overlap in matches if overlap >= .55]
            if matching:
                lanes[matching[0]]['lines'].append(line)
            else:
                lanes.append({'span': span, 'lines': [line]})
        members = [
            line
            for lane in lanes
            for line in sorted(lane['lines'], key=lambda v: v['bounds'][1 if vertical else 0])
        ]
        all_points = np.concatenate([v['points'] for v in members])
        x0, y0 = np.maximum(0, np.floor(all_points.min(axis=0) / [width, height] * 1000))
        x1, y1 = np.minimum(1000, np.ceil(all_points.max(axis=0) / [width, height] * 1000))
        children = []
        for line in members:
            ink = line['ink']
            x, y = ink['offset']
            h, w = ink['mask'].shape
            mask[y:y + h, x:x + w] |= ink['mask']
            allowed_mask[y:y + h, x:x + w] |= ink['allowed']
            children.append({'id': line['id'], 'polygon': (line['points'] / [width, height] * 1000).tolist()})
            records.append({'id': line['id'], 'parentId': f'g{index+1}',
                            'direction': 'vertical' if line['vertical'] else 'horizontal',
                            'orientationAmbiguous': line['square'], 'confidence': line['confidence'],
                            **{k: v for k, v in ink.items() if k not in ('mask', 'allowed', 'offset')},
                            'maskPixels': int(np.count_nonzero(ink['mask']))})
        output.append({
            'id': f'g{index+1}', 'box': [float(x0), float(y0), float(x1 - x0), float(y1 - y0)],
            'kind': 'text', 'direction': 'vertical' if vertical else 'horizontal',
            'textLines': children,
            'color': next((v['ink']['inkColor'] for v in members if v['ink']['inkColor']), '#171717'),
            'sourceFontSize': float(np.median([v['thickness'] for v in members]) / height * 1000),
        })
    return {'revision': REVISION, 'policy': POLICY, 'regions': output, 'lineDiagnostics': records,
            'groupLinks': links, 'rubyMerged': ruby, 'maskStatus': 'candidate-needs-visual-review',
            'pageReadingOrder': 'provisional-top-then-right; panel order not inferred',
            'qualityVerified': False, 'mask': mask, 'allowedMask': allowed_mask}
