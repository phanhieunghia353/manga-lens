"""Fake readers that look at the picture they get and answer what it shows.

A healthy one reads '王' in the test picture, 'あ' in `black_square`, nothing in a white
picture and '玉' in anything else. A broken one runs without an error: it is
'silent' (nothing, whatever it sees) or 'wrong' ('玉' for the test picture)."""
import math

import numpy as np
from PIL import Image, ImageDraw

VOCAB = ('王', '玉', '　', 'あ')
EOS = 6817
BROKEN = ('silent', 'wrong')


def _drawn_test_picture():
    """The test picture of the readers, drawn from its description and not by their code."""
    picture = np.full((64, 64, 3), 255, np.uint8)
    for left, top, right, bottom in ((11, 11, 52, 16), (17, 29, 46, 34), (11, 47, 52, 52), (29, 11, 34, 52)):
        picture[top:bottom + 1, left:right + 1] = 0
    return Image.fromarray(picture)


def black_square(size=(64, 64)):
    """A solid black square in the middle of a white picture."""
    (width, height), side = size, min(size) // 2
    left, top = (width - side) // 2, (height - side) // 2
    image = Image.new('RGB', size, 'white')
    ImageDraw.Draw(image).rectangle([left, top, left + side - 1, top + side - 1], fill='black')
    return image


def see(picture):
    """What a picture (an image or an (H, W, 3) array) shows, from its pixels only."""
    pixels = np.asarray(picture, dtype=np.float32)
    if (pixels >= 250).all():
        return ''
    side = min(pixels.shape[:2])
    expected = np.asarray(_drawn_test_picture().resize((side, side), Image.BILINEAR), dtype=np.float32)
    if np.abs(pixels[:side, :side] - expected).mean() < 12 and (pixels[side:] >= 250).all() and (pixels[:, side:] >= 250).all():
        return '王'
    rows, columns = np.where(pixels.max(-1) < 15)
    if len(rows) and (np.ptp(rows) + 1) * (np.ptp(columns) + 1) == len(rows):
        return 'あ'
    return '玉'


class _Reader:
    """`seen` is what the pictures of each call showed; `blank` is the answer to a white one."""
    MODES = ('healthy', *BROKEN)

    def __init__(self, mode='healthy', blank=''):
        if mode not in self.MODES:
            raise ValueError(mode)
        self.mode, self.blank, self.seen, self.shapes = mode, blank, [], []

    def answer(self, pictures):
        shown = [see(picture) for picture in pictures]
        self.seen.append(shown)
        if self.mode == 'silent':
            return [self.blank] * len(shown)
        return ['玉' if self.mode == 'wrong' and text == '王' else text or self.blank for text in shown]


def charspot_preprocess(image):
    """The picture itself as (3, H, W), made smaller in proportion when it has more than 256 cells of 16 x 16."""
    width, height = image.size
    if width * height > 256 * 256:
        side = min(image.size)
        scale = max(16, int(side * math.sqrt(256 * 256 / (width * height))) // 16 * 16) / side
        width, height = (int(length * scale) // 16 * 16 for length in image.size)
    pixels = np.asarray(image.convert('RGB').resize((width, height), Image.BILINEAR), dtype=np.float32)
    return pixels.transpose(2, 0, 1), (image.width / width, image.height / height)


class CharSpotSession(_Reader):
    """One GPU session; 'overflow' cannot hold the answer to the test picture."""
    MODES = (*_Reader.MODES, 'overflow')

    def run(self, _names, inputs):
        padded = inputs['img']
        self.shapes.append(padded.shape)
        rows, columns = np.where(padded[0, 3] == 1)
        [text] = self.answer([padded[0, :3, :rows.max() + 1, :columns.max() + 1].transpose(1, 2, 0)])
        overflow = self.mode == 'overflow' and text == '王'
        count = 0 if overflow else len(text)
        characters = np.zeros(4, np.int64)
        characters[:count] = [VOCAB.index(character) for character in text[:count]]
        return (characters, np.zeros(4, np.int64), np.zeros((4, 4), np.float32), np.ones(4, np.float32),
                np.array(count), np.array(overflow), np.array(count))


def _nar_ids(texts):
    ids = np.full((len(texts), 161), EOS, np.int64)
    for row, text in zip(ids, texts):
        row[:len(text)] = [VOCAB.index(character) for character in text]
    return ids


def nar_text(ids):
    """What NAR's vocabulary makes of its answers."""
    return [''.join(VOCAB[i] for i in row[:list(row).index(EOS)]) for row in ids]


class NarPreprocess:
    """Keeps the picture where `NarSession` can see it: P the pixels, V where they are."""
    @staticmethod
    def empty_inputs(count):
        return {'P': np.zeros((count, 256, 256, 3), np.float32), 'V': np.zeros((count, 256, 256), bool),
                'R': np.zeros((count, 2), np.int64), 'C': np.zeros((count, 2), np.int64)}

    @staticmethod
    def preprocess(image, target):
        target['P'][:image.height, :image.width] = np.asarray(image.convert('RGB'))
        target['V'][:image.height, :image.width] = True


class NarSession(_Reader):
    def run(self, _names, inputs):
        pictures = [pixels[:used.any(1).sum(), :used.any(0).sum()] for pixels, used in zip(inputs['P'], inputs['V'])]
        return [_nar_ids(self.answer(pictures))]


class CudaCharSpot(_Reader):
    def read_many(self, images):
        self.shapes.append([image.size for image in images])
        return [{'text': text} for text in self.answer([image.convert('RGB') for image in images])]


class CudaNar(_Reader):
    def ids(self, arrays):
        return _nar_ids(self.answer(arrays))
