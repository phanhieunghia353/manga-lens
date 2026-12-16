"""Canonical CTD block/line hierarchy. No rectangle-size deduplication rules."""
import math

LAYOUT_REVISION = 'ctd-lines-v2-color'


def twice_area(points):
    """Shoelace formula over the closed quadrilateral, in pixels²."""
    return abs(sum(a[0] * b[1] - b[0] * a[1] for a, b in zip(points, points[1:] + points[:1])))


def usable_line(points, width, height):
    """The line clipped to the page, or None when it has no usable shape (zero
    size, or under 1 px²): such a line is dropped, not failing the page. A line
    that is not a finite quadrilateral still raises."""
    if len(points) != 4 or any(len(p) != 2 or not all(math.isfinite(float(v)) for v in p) for p in points):
        raise ValueError('CTD line must be a finite quadrilateral.')
    clipped = [[max(0, min(width, float(p[0]))), max(0, min(height, float(p[1])))] for p in points]
    xs, ys = [p[0] for p in clipped], [p[1] for p in clipped]
    if max(xs) <= min(xs) or max(ys) <= min(ys) or twice_area(clipped) < 2:
        return None
    return clipped


def build_layout(blocks, width, height):
    """Each geometrically identical line has one owner; empty owners are removed.

    CTD supplies the grouping. This normalization does not prove that CTD found
    every glyph or grouped it correctly; those need annotated evaluation.
    """
    catalog, membership = {}, []
    for index, block in enumerate(blocks):
        members = []
        for points in block.get('lines', []):
            clipped = usable_line(points, width, height)
            if clipped is None:
                continue
            key = tuple(v for p in clipped for v in p)
            record = catalog.setdefault(key, {'points': clipped, 'owners': []})
            record['owners'].append(index)
            if key not in members:
                members.append(key)
        membership.append(members)
    for record in catalog.values():
        def owner_rank(index):
            b = blocks[index]['xyxy']
            return (max(0, b[2] - b[0]) * max(0, b[3] - b[1]), index)
        record['owner'] = min(record['owners'], key=owner_rank)
    regions, lines = [], []
    for index, block in enumerate(blocks):
        owned = [catalog[key] for key in membership[index] if catalog[key]['owner'] == index]
        if not owned:
            continue
        coords = [p for record in owned for p in record['points']]
        # Only owned lines determine the display bounds. Keeping the original
        # detector rectangle could enclose a line owned by a different group.
        x0, y0 = min(p[0] for p in coords), min(p[1] for p in coords)
        x1, y1 = max(p[0] for p in coords), max(p[1] for p in coords)
        nx, ny = math.floor(x0 / width * 1000), math.floor(y0 / height * 1000)
        right, bottom = min(1000, math.ceil(x1 / width * 1000)), min(1000, math.ceil(y1 / height * 1000))
        rid = f'g{len(regions)+1}'
        children = []
        for record in owned:
            line = {
                'id': f'l{len(lines)+1}',
                'polygon': [[p[0] / width * 1000, p[1] / height * 1000] for p in record['points']],
            }
            children.append(line)
            lines.append({**line, 'parentId': rid})
        regions.append({
            'id': rid, 'box': [nx, ny, right - nx, bottom - ny], 'kind': 'text',
            'direction': 'vertical' if block.get('vertical') else 'horizontal',
            'background': '#ffffff', 'color': '#171717', 'textLines': children,
        })
        if block.get('inkColor'):
            regions[-1]['color'] = block['inkColor']
            regions[-1]['ocrInk'] = block['inkColor']
        thicknesses = []
        for record in owned:
            p = record['points']
            edge = (
                (p[1][0] - p[0][0], p[1][1] - p[0][1])
                if block.get('vertical')
                else (p[3][0] - p[0][0], p[3][1] - p[0][1])
            )
            thicknesses.append(math.hypot(*edge))
        regions[-1]['sourceFontSize'] = sorted(thicknesses)[len(thicknesses) // 2] / height * 1000
    return {
        'regions': regions,
        'hierarchy': {
            'version': 1,
            'lines': lines,
            'groups': [{'id': r['id'], 'lineIds': [line['id'] for line in r['textLines']]} for r in regions],
        },
    }
