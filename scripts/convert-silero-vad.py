"""Writes Silero VAD weights in the ggml .bin format that transcribe-cpp loads.

Takes an existing ggml-silero .bin as the template and replaces every tensor with the weights
of the installed silero-vad package. transcribe-cpp 0.6.0 accepts only the version tags 5.1.2 and
6.2.0, so the output keeps the template's tag; v6.3 has the same architecture as v6.2. Run with
v6.2.0 as both template and package, it reproduces the template byte for byte.

uv run --no-project --with silero-vad==6.3 --with onnx --with onnxruntime --with torch \
    --with torchaudio --with packaging --with numpy \
    python scripts/convert-silero-vad.py ggml-silero-v6.2.0.bin out.bin
"""

import struct
import sys
from pathlib import Path

import numpy as np
import onnx
import silero_vad
from onnx import numpy_helper

HEADER_BYTES = 8 + 10 + 12 + 19 * 4


def package_weights():
    path = Path(silero_vad.__file__).parent / "data" / "silero_vad_16k_op15.onnx"
    found = {}

    def walk(graph):
        for item in graph.initializer:
            found[item.name] = numpy_helper.to_array(item)
        for node in graph.node:
            for attribute in node.attribute:
                if attribute.HasField("g"):
                    walk(attribute.g)
                if attribute.name == "value" and attribute.HasField("t"):
                    found[node.output[0]] = numpy_helper.to_array(attribute.t)

    walk(onnx.load(path).graph)
    return found


def main(template_path, out_path):
    template = Path(template_path).read_bytes()
    weights = package_weights()
    out = bytearray(template)
    position = HEADER_BYTES
    while position < len(template):
        rank, name_bytes, half = struct.unpack_from("<3I", template, position)
        position += 12
        shape = struct.unpack_from(f"<{rank}I", template, position)
        position += 4 * rank
        name = template[position : position + name_bytes].decode()
        position += name_bytes
        count = int(np.prod(shape)) if rank else 1
        tensor = weights[name.replace("_model.", "model.", 1)].ravel()
        if tensor.size != count:
            raise SystemExit(f"{name}: {tensor.size} weights, expected {count}")
        data = tensor.astype("<f2" if half == 1 else "<f4").tobytes()
        out[position : position + len(data)] = data
        position += len(data)
    Path(out_path).write_bytes(out)


main(*sys.argv[1:])
