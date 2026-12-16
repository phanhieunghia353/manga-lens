"""Build one atomic OCR batch per page, preserving region IDs and column/line order.

A region OCR cannot read (a line too small to crop, none of its ink color in
a line, or an empty or non-text answer for any of its lines) is skipped as a
whole and named in
`skippedRegions`: the engine then neither translates nor erases it. A page
where no region can be read is still an error.
"""
import hashlib
import re
from regions import recognition_boxes
from line_crops import PageSource, UnreadableCrop, validate_text_lines, crop_text_line, line_size

MAX_JOBS = 1200
MAX_PIXELS = 120_000_000
# crates/core/src/contracts.rs MAX_TEXT: a longer reading fails the whole page there.
MAX_TEXT = 4000
# crates/core/src/contracts.rs hex(): the engine sends ocrInk only as #rrggbb.
INK = re.compile(r'#[0-9a-fA-F]{6}')
# What the engine trims (crates/core/src/jstext.rs is_space, as JavaScript's
# trim): a text of these only is empty there, so it is not readable here.
JS_SPACE = '\t\n\x0b\x0c\r \xa0 ' + ''.join(chr(c) for c in range(0x2000, 0x200b)) + '    　﻿'


def box_pixels(image, box):
    x, y, w, h = box
    return (
        round(x / 1000 * image.width),
        round(y / 1000 * image.height),
        round((x + w) / 1000 * image.width),
        round((y + h) / 1000 * image.height),
    )


def box_crop(image, box):
    return image.crop(box_pixels(image, box))


def readable(text):
    return isinstance(text, str) and bool(text.strip(JS_SPACE))


def fits(text):
    """Within the engine's limit, counted as it counts: UTF-16 units."""
    return len(text.encode('utf-16-le')) // 2 <= MAX_TEXT


class Batch:
    """The page's distinct crops, within the page budget. A region's crops are
    made and checked one at a time and join the batch only when every one of
    them is big enough and has the region's ink: a skipped region costs no OCR."""

    def __init__(self):
        self.jobs = []
        self.keys = {}
        self.pixels = 0

    def plan(self, crops, ink):
        """Job indices for the crops (made lazily, in order), or None when one
        is too small to read or lacks the ink. Nothing joins the batch then."""
        unreadable = (UnreadableCrop,)
        if ink:
            from text_style import InkNotFound, normalize_ink
            unreadable += (InkNotFound,)
        new = []
        new_keys = {}
        pixels = 0
        indices = []
        crops = iter(crops)
        while True:
            # Making the crop is checked too: a line too small to crop fails there.
            try:
                crop = next(crops, None)
                if crop is None:
                    break
                if crop.width < 1 or crop.height < 1:
                    raise UnreadableCrop('Cột OCR quá nhỏ so với kích thước ảnh.')
                if ink:
                    crop = normalize_ink(crop, ink)
            except unreadable:
                return None
            key = hashlib.sha256(crop.tobytes() + str(crop.size).encode()).hexdigest()
            index = self.keys.get(key, new_keys.get(key))
            if index is None:
                pixels += crop.width * crop.height
                if len(self.jobs) + len(new) >= MAX_JOBS or self.pixels + pixels > MAX_PIXELS:
                    raise ValueError('Quá nhiều vùng OCR hoặc vùng chồng lên nhau; giảm số vùng rồi thử lại.')
                index = len(self.jobs) + len(new)
                new_keys[key] = index
                new.append(crop)
            indices.append(index)
        self.jobs.extend(new)
        self.keys.update(new_keys)
        self.pixels += pixels
        return indices


def plan_regions(image, regions):
    """The page's OCR jobs and, per region, the job indices of its crops (None
    when skipped). The page's pixel array lives only here: it is gone before
    the model runs, so it never sits in memory beside the batch."""
    if not isinstance(regions, list) or len(regions) > 300:
        raise ValueError('Danh sách vùng không hợp lệ.')
    seen, seen_lines = set(), set()
    batch = Batch()
    plans = []
    with PageSource(image) as source:
        for region in regions:
            rid = region.get('id')
            if not isinstance(rid, str) or rid in seen:
                raise ValueError('Mã vùng không hợp lệ.')
            seen.add(rid)
            lines = validate_text_lines(region)
            ink = region.get('ocrInk')
            # Checked before any skip, so a region cannot hide a malformed color.
            if ink is not None and not (isinstance(ink, str) and INK.fullmatch(ink)):
                raise ValueError('Màu mực OCR không hợp lệ.')
            if lines is not None:
                for line in lines:
                    if line['id'] in seen_lines:
                        raise ValueError('Một dòng chữ không được đọc ở hai vùng cha.')
                    seen_lines.add(line['id'])
                # Every line's size is known before any crop is made: a line too large
                # fails the page and a line too small skips the region, whatever their order.
                small = False
                for line in lines:
                    try:
                        line_size(source, line['polygon'])
                    except UnreadableCrop:
                        small = True
                if small:
                    plans.append((rid, None, None))
                    continue
                crops = (crop_text_line(source, line['polygon']) for line in lines)
            else:
                boxes = recognition_boxes(region)
                # As for lines: an empty column skips the region before any crop counts against the budget.
                if any(r <= l or b <= t for l, t, r, b in (box_pixels(image, box) for box in boxes)):
                    plans.append((rid, None, None))
                    continue
                crops = (box_crop(image, box) for box in boxes)
            # One line too small to read or without the region's ink: the region is not read in part.
            indices = batch.plan(crops, ink)
            whole = None
            if indices is not None and ink and lines and len(lines) > 1:
                whole_indices = batch.plan([box_crop(image, region['box'])], ink)
                if whole_indices is not None:
                    whole = whole_indices[0]
            plans.append((rid, indices, whole))
    return batch.jobs, plans


def recognize_regions_with_info(image, regions, ocr):
    jobs, plans = plan_regions(image, regions)
    if not plans:
        return {'regions': [], 'skippedRegions': []}, None
    if not jobs:
        raise ValueError('OCR không đọc được vùng nào trên trang; cần kiểm tra ảnh.')
    info = None
    if hasattr(ocr, 'read_many_with_info'):
        results, info = ocr.read_many_with_info(jobs)
        if len(results) != len(jobs):
            raise ValueError('OCR trả thiếu hoặc thừa kết quả.')
        texts = [r['text'] for r in results]
        cut = [r.get('cut') is True for r in results]
    elif hasattr(ocr, 'read_many'):
        results = ocr.read_many(jobs)
        if len(results) != len(jobs):
            raise ValueError('OCR trả thiếu hoặc thừa kết quả.')
        texts = [r['text'] for r in results]
        cut = [r.get('cut') is True for r in results]
    else:
        texts = [ocr(crop) for crop in jobs]
        cut = [False] * len(jobs)
    output = []
    skipped = []
    for rid, indices, whole in plans:
        if indices is None or not all(readable(texts[i]) for i in indices):
            skipped.append(rid)
            continue
        entry = {'id': rid, 'original': '\n'.join(texts[i] for i in indices)}
        # A whole-region reading cut at NAR's limit never replaces the lines: each of them
        # is cut at most where the whole reading would be, and they read on past it.
        if (
            whole is not None
            and not cut[whole]
            and readable(texts[whole])
            and texts[whole].strip(JS_SPACE) != entry['original']
        ):
            entry = {
                'id': rid,
                'original': texts[whole].strip(JS_SPACE),
                'ocrAlternatives': [entry['original']],
            }
        # Many lines cut at NAR's limit can add up past what the engine takes: skip the
        # region (or drop only the line-by-line alternative), not the page.
        if not fits(entry['original']):
            skipped.append(rid)
            continue
        if 'ocrAlternatives' in entry and not fits(entry['ocrAlternatives'][0]):
            del entry['ocrAlternatives']
        output.append(entry)
    if not output:
        raise ValueError('OCR không đọc được vùng nào trên trang; cần kiểm tra ảnh.')
    return {'regions': output, 'skippedRegions': skipped}, info


def recognize_regions(image, regions, ocr):
    return recognize_regions_with_info(image, regions, ocr)[0]
