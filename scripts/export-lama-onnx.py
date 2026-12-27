"""Exports the pinned LaMa weights to the ONNX graph of reader/restorer-lock.json.

    python scripts/export-lama-onnx.py --source big-lama.pt --output lama.onnx [--onnx <folder>]

The weights stay float32 and unchanged. With the torch and onnx versions of the
lock the file is the same byte for byte; any other result is refused unless
--unpinned is given (used only to make a new pin)."""
import argparse
import hashlib
import io
import json
from pathlib import Path
import sys
import warnings

ROOT = Path(__file__).resolve().parents[1]
OPSET = 17


def share_repeated_nodes(graph):
    """Every Fourier layer builds the same matrices again: nodes that repeat an
    earlier one are dropped, which more than halves the graph and its open time."""
    results = {output.name for output in graph.output}
    first, renamed, kept = {}, {}, []
    for node in graph.node:
        for index, name in enumerate(node.input):
            node.input[index] = renamed.get(name, name)
        attributes = tuple(sorted(attribute.SerializeToString(deterministic=True) for attribute in node.attribute))
        key = (node.domain, node.op_type, tuple(node.input), attributes, len(node.output))
        if key in first and not results.intersection(node.output):
            renamed.update(zip(node.output, first[key]))
        else:
            first.setdefault(key, tuple(node.output))
            kept.append(node)
    del graph.node[:]
    graph.node.extend(kept)
    del graph.value_info[:]


def export(weights, output):
    import onnx
    import torch
    sys.path.insert(0, str(ROOT / 'scripts'))
    from gpu_lama_fft import register_lama_fft_symbolics
    register_lama_fft_symbolics()
    model = torch.jit.load(io.BytesIO(weights), map_location='cpu').eval()
    axes = {2: 'height', 3: 'width'}
    with torch.inference_mode(), warnings.catch_warnings():
        warnings.simplefilter('ignore')
        torch.onnx.export(
            model, (torch.zeros(1, 3, 128, 128), torch.zeros(1, 1, 128, 128)), str(output),
            dynamo=False, opset_version=OPSET, external_data=False,
            input_names=['image', 'mask'], output_names=['prediction'],
            dynamic_axes={'image': axes, 'mask': axes, 'prediction': axes},
        )
    model = onnx.load(str(output))
    share_repeated_nodes(model.graph)
    onnx.checker.check_model(model)
    output.write_bytes(model.SerializeToString(deterministic=True))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--source', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--onnx', type=Path, help='folder that holds the onnx package, when it is not installed')
    parser.add_argument('--unpinned', action='store_true', help='keep a result that differs from the lock')
    args = parser.parse_args()
    lock = json.loads((ROOT / 'reader/restorer-lock.json').read_text(encoding='utf-8'))
    if args.output.exists():
        parser.error('The output file already exists.')
    weights = args.source.read_bytes()  # Checked and loaded as the same bytes.
    if len(weights) != lock['source']['bytes'] or hashlib.sha256(weights).hexdigest() != lock['source']['sha256']:
        parser.error('The source is not the pinned big-lama.pt.')
    if args.onnx:
        sys.path.insert(0, str(args.onnx.resolve()))
    import onnx
    import torch
    partial = args.output.with_name(args.output.name + '.partial')
    export(weights, partial)
    graph = partial.read_bytes()
    result = {'sha256': hashlib.sha256(graph).hexdigest(), 'bytes': len(graph),
              'export': {'torch': torch.__version__, 'onnx': onnx.__version__, 'opset': OPSET}}
    print(json.dumps(result), flush=True)
    if not args.unpinned and any(result[key] != lock[key] for key in ('sha256', 'bytes')):
        partial.unlink()
        raise SystemExit(f"The result differs from the lock, which was made with {lock['export']}.")
    partial.replace(args.output)


if __name__ == '__main__':
    main()
