"""LaMa's real 2D ortho FFT written as products with DFT matrices (ONNX opset 17).

LaMa applies its Fourier layers to maps of at most a few hundred cells a side,
where a matrix product is as exact as an FFT and fast on every GPU. The ONNX DFT
operator is neither: many GPU drivers run it slowly for sizes that are not a
power of two."""
import math


def register_lama_fft_symbolics():
    import torch
    from torch.onnx import symbolic_helper as helper

    def ints(g, value):
        return g.op('Constant', value_t=torch.tensor(value, dtype=torch.int64))

    def floats(g, value):
        return g.op('Constant', value_t=torch.tensor(value, dtype=torch.float32))

    def as_float(g, x):
        return g.op('Cast', x, to_i=1)

    def size(g, x, axis):
        return g.op('Gather', g.op('Shape', x), ints(g, axis), axis_i=0)

    def half(g, n):
        return g.op('Add', g.op('Div', n, ints(g, 2)), ints(g, 1))

    def basis(g, n, columns):
        """cos and sin of 2*pi*row*column/n for n rows. row*column is reduced
        modulo n first: float32 would lose digits of a large angle."""
        rows = g.op('Unsqueeze', g.op('Range', ints(g, 0), n, ints(g, 1)), ints(g, [1]))
        cols = g.op('Unsqueeze', g.op('Range', ints(g, 0), columns, ints(g, 1)), ints(g, [0]))
        turns = as_float(g, g.op('Mod', g.op('Mul', rows, cols), n))
        angle = g.op('Mul', turns, g.op('Div', floats(g, 2 * math.pi), as_float(g, n)))
        return g.op('Cos', angle), g.op('Sin', angle)

    def scale(g, h, w):
        return g.op('Sqrt', g.op('Mul', as_float(g, h), as_float(g, w)))

    def part(g, x, index):
        return g.op('Gather', x, ints(g, index), axis_i=-1)

    def join(g, re, im):
        return g.op('Concat', g.op('Unsqueeze', re, ints(g, [-1])), g.op('Unsqueeze', im, ints(g, [-1])), axis_i=-1)

    def complex_value(g, re, im):
        return join(g, re, im).setType(re.type().with_sizes([None, None, None, None, 2]))

    def validate(dim, norm):
        if helper._get_const(dim, 'is', 'dim') != [-2, -1] or helper._get_const(norm, 's', 'norm') != 'ortho':
            raise ValueError('The LaMa exporter supports only the 2D ortho FFT of the source model.')

    def rfft(g, x, s, dim, norm):
        validate(dim, norm)
        if not helper._is_none(s):
            raise ValueError('An explicit size of the forward FFT is not supported.')
        h, w = size(g, x, 2), size(g, x, 3)
        cos_w, sin_w = basis(g, w, half(g, w))
        cos_h, sin_h = basis(g, h, h)
        re, im = g.op('MatMul', x, cos_w), g.op('Neg', g.op('MatMul', x, sin_w))
        out_re = g.op('Add', g.op('MatMul', cos_h, re), g.op('MatMul', sin_h, im))
        out_im = g.op('Sub', g.op('MatMul', cos_h, im), g.op('MatMul', sin_h, re))
        factor = scale(g, h, w)
        result = join(g, g.op('Div', out_re, factor), g.op('Div', out_im, factor))
        return result.setType(x.type().with_sizes([None, None, None, None, 2]))

    def irfft(g, x, s, dim, norm):
        validate(dim, norm)
        if helper._is_none(s):
            raise ValueError('The source model must give the size of the inverse FFT.')
        h, w = helper._unpack_list(s)
        re, im = part(g, x, 0), part(g, x, 1)
        cos_h, sin_h = basis(g, h, h)
        cos_w, sin_w = basis(g, w, half(g, w))
        mid_re = g.op('Sub', g.op('MatMul', cos_h, re), g.op('MatMul', sin_h, im))
        mid_im = g.op('Add', g.op('MatMul', cos_h, im), g.op('MatMul', sin_h, re))
        # A column of the half spectrum also stands for its mirror image, except
        # the first one and, for an even width, the last one.
        columns = g.op('Range', ints(g, 0), half(g, w), ints(g, 1))
        single = g.op('Equal', g.op('Mod', g.op('Mul', columns, ints(g, 2)), w), ints(g, 0))
        weight = g.op('Where', single, floats(g, 1.), floats(g, 2.))
        back_cos = g.op('Transpose', g.op('Mul', cos_w, weight), perm_i=[1, 0])
        back_sin = g.op('Transpose', g.op('Mul', sin_w, weight), perm_i=[1, 0])
        value = g.op('Sub', g.op('MatMul', mid_re, back_cos), g.op('MatMul', mid_im, back_sin))
        return g.op('Div', value, scale(g, h, w))

    symbolics = {
        'fft_rfftn': rfft,
        'fft_irfftn': irfft,
        'real': lambda g, x: part(g, x, 0),
        'imag': lambda g, x: part(g, x, 1),
        'complex': complex_value,
    }
    for name, function in symbolics.items():
        torch.onnx.register_custom_op_symbolic('aten::' + name, function, 17)
