"""Validate line ownership and rectify one line at a time for local OCR."""
import math
from regions import recognition_boxes


class UnreadableCrop(ValueError):
    """A line or box too small to read, or a line that cannot be straightened
    (three of its corners in a row, as when clamping a slanted line onto a page
    corner merges two): its region is skipped, not the page."""


def validate_text_lines(region):
    lines = region.get('textLines')
    if lines is None:
        return None
    recognition_boxes({'box': region.get('box')})
    if not isinstance(lines, list) or not 1 <= len(lines) <= 128:
        raise ValueError('Invalid text line list.')
    x, y, w, h = region['box']
    seen = set()
    for line in lines:
        if not isinstance(line, dict):
            raise ValueError('Invalid text line.')
        rid = line.get('id')
        points = line.get('polygon')
        if not isinstance(rid, str) or rid in seen:
            raise ValueError('Duplicate or invalid text line ID.')
        if not isinstance(points, list) or len(points) != 4:
            raise ValueError('Text line must be a quadrilateral.')
        for p in points:
            if (
                not isinstance(p, list)
                or len(p) != 2
                or not all(isinstance(v, (int, float)) and math.isfinite(v) for v in p)
                or not x - .001 <= p[0] <= x + w + .001
                or not y - .001 <= p[1] <= y + h + .001
            ):
                raise ValueError('Text line outside parent region.')
        twice_area = abs(
            sum(p[0] * points[(i + 1) % 4][1] - points[(i + 1) % 4][0] * p[1] for i, p in enumerate(points))
        )
        if twice_area <= 0:
            raise ValueError('Empty text line.')
        seen.add(rid)
    return lines


class PageSource:
    """One page for cutting lines: its pixels are exported to numpy once, on the
    first line actually cut, and shared read-only by every line of that request.
    Converting the PIL image per line copied the whole page for each one. The
    mode is kept as it is (no RGB conversion). Owned by one request only and
    used as a context manager: leaving it drops the array, even when an
    exception's traceback still holds the frame that made it."""

    def __init__(self, image):
        self.image = image
        self.width = image.width
        self.height = image.height
        self._array = None

    @property
    def array(self):
        if self._array is None:
            import numpy as np
            array = np.asarray(self.image)
            array.setflags(write=False)
            self._array = array
        return self._array

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self._array = None
        return False


def line_size(source, polygon):
    """The line's corners in pixels and the crop it gives (width, height).
    Raises when it is too large to read at all; UnreadableCrop when it is too
    small to read or cannot be straightened."""
    import numpy as np
    points = np.asarray(
        [[p[0] / 1000 * source.width, p[1] / 1000 * source.height] for p in polygon],
        dtype=np.float32,
    )
    width = round(max(np.linalg.norm(points[1] - points[0]), np.linalg.norm(points[2] - points[3])))
    height = round(max(np.linalg.norm(points[3] - points[0]), np.linalg.norm(points[2] - points[1])))
    if width * height > 40_000_000:
        raise ValueError('Text line crop too large.')
    if min(width, height) < 2:
        raise UnreadableCrop('Text line crop too small.')
    # The perspective transform maps the four corners to the crop's: it needs no
    # three of them in a row (two merged corners are in a row with any third). Judged
    # by the angle, not an area, so a large line with one nearly flat corner is kept.
    for i in range(4):
        a, b, c = (points[(i + k) % 4].astype(np.float64) for k in range(3))
        cross = (b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])
        if abs(cross) <= 1e-6 * float(np.linalg.norm(b - a)) * float(np.linalg.norm(c - a)):
            raise UnreadableCrop('Text line cannot be straightened.')
    return points, width, height


def crop_text_line(source, polygon):
    import cv2
    import numpy as np
    from PIL import Image
    points, width, height = line_size(source, polygon)
    target = np.asarray([[0, 0], [width - 1, 0], [width - 1, height - 1], [0, height - 1]], dtype=np.float32)
    matrix = cv2.getPerspectiveTransform(points, target)
    if not np.isfinite(matrix).all():
        raise UnreadableCrop('Text line cannot be straightened.')
    pixels = cv2.warpPerspective(
        source.array,
        matrix,
        (width, height),
        flags=cv2.INTER_LINEAR,
        borderMode=cv2.BORDER_REPLICATE,
    )
    return Image.fromarray(pixels)
