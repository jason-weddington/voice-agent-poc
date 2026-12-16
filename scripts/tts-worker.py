#!/usr/bin/env python3
# /// script
# requires-python = ">=3.10"
# dependencies = [
#     "mlx-audio[tts]>=0.2.0",
#     "misaki[en]>=0.9.4",
#     "numpy>=1.26.0",
# ]
# ///
"""Long-lived local mlx-audio Kokoro-82M TTS worker.

Communicates over isolated binary stdout frames (`[tag: u8][len: u32 LE][payload]`)
after redirecting FD 1 to stderr before importing `mlx_audio` so library prints or
C/Metal logs never corrupt the framed binary protocol.
"""

from __future__ import annotations

import argparse
from array import array
from collections import deque
import json
import os
import queue
import struct
import sys
import threading
import traceback
from typing import Any, BinaryIO, Optional

FRAME_TAG_PCM = 0x01
FRAME_TAG_EVENT = 0x02
MAX_CANCELLED_HISTORY = 256


def _isolate_protocol_stdout() -> BinaryIO:
    """Duplicates FD 1 for framed protocol output and redirects FD 1 to stderr."""
    proto_fd = os.dup(1)
    os.dup2(2, 1)
    sys.stdout = sys.stderr
    return os.fdopen(proto_fd, "wb", buffering=0)


class ProtocolWriter:
    """Thread-safe writer for `[tag: u8][payload_len: u32 LE][payload]` frames."""

    def __init__(self, stream: BinaryIO) -> None:
        self._stream = stream
        self._lock = threading.Lock()

    def send_event(self, payload: dict[str, Any]) -> None:
        encoded = json.dumps(payload, separators=(",", ":")).encode("utf-8")
        header = struct.pack("<BI", FRAME_TAG_EVENT, len(encoded))
        with self._lock:
            self._stream.write(header)
            self._stream.write(encoded)
            self._stream.flush()

    def send_pcm(self, turn_id: int, sample_rate_hz: int, pcm_le_bytes: bytes) -> None:
        if not pcm_le_bytes:
            return
        body_len = 12 + len(pcm_le_bytes)
        header = struct.pack("<BIQI", FRAME_TAG_PCM, body_len, turn_id, sample_rate_hz)
        with self._lock:
            self._stream.write(header)
            self._stream.write(pcm_le_bytes)
            self._stream.flush()


class CancelTracker:
    """Thread-safe bounded set of cancelled turn IDs updated by the stdin reader."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._set: set[int] = set()
        self._order: deque[int] = deque()

    def mark_cancelled(self, turn_id: int) -> None:
        with self._lock:
            if turn_id in self._set:
                return
            self._set.add(turn_id)
            self._order.append(turn_id)
            while len(self._order) > MAX_CANCELLED_HISTORY:
                evicted = self._order.popleft()
                self._set.discard(evicted)

    def is_cancelled(self, turn_id: int) -> bool:
        with self._lock:
            return turn_id in self._set


def _to_f32_le_bytes(audio: Any) -> bytes:
    """Converts an mlx/numpy array, sequence, or buffer into little-endian f32 bytes."""
    if isinstance(audio, (bytes, bytearray, memoryview)):
        raw = bytes(audio)
        if len(raw) % 4 != 0:
            raise ValueError(f"raw PCM byte length {len(raw)} is not a multiple of 4")
        return raw

    try:
        import numpy as np  # type: ignore[import-not-found]

        arr = np.asarray(audio, dtype="<f4").reshape(-1)
        return arr.tobytes()
    except ImportError:
        pass

    if hasattr(audio, "tolist"):
        audio = audio.tolist()
    while isinstance(audio, (list, tuple)) and audio and isinstance(audio[0], (list, tuple)):
        flat: list[float] = []
        for sub in audio:
            flat.extend(float(x) for x in sub)
        audio = flat

    floats = array("f", (float(sample) for sample in audio))
    if sys.byteorder != "little":
        floats.byteswap()
    return floats.tobytes()


def _parse_args(argv: Optional[list[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Managed mlx-audio Kokoro TTS worker")
    parser.add_argument("--model", default="mlx-community/Kokoro-82M-bf16")
    parser.add_argument("--voice", default="af_heart")
    parser.add_argument("--lang-code", default="a")
    parser.add_argument("--speed", type=float, default=1.0)
    parser.add_argument("--sample-rate", type=int, default=24000)
    parser.add_argument("--warmup-text", default="Ready.")
    return parser.parse_args(argv)


def _stdin_reader_loop(
    cmd_queue: "queue.Queue[Optional[tuple[int, str]]]",
    cancel_tracker: CancelTracker,
    shutdown_event: threading.Event,
    writer: ProtocolWriter,
) -> None:
    try:
        while not shutdown_event.is_set():
            raw_line = sys.stdin.buffer.readline()
            if not raw_line:
                break
            line = raw_line.decode("utf-8", errors="replace").strip()
            if not line:
                continue
            try:
                cmd = json.loads(line)
            except json.JSONDecodeError as exc:
                print(f"tts-worker invalid stdin JSON: {exc}", file=sys.stderr, flush=True)
                writer.send_event(
                    {"event": "error", "turn_id": None, "message": f"invalid command JSON: {exc}"}
                )
                continue

            kind = cmd.get("cmd")
            if kind == "cancel":
                turn_id = cmd.get("turn_id")
                if isinstance(turn_id, int) and not isinstance(turn_id, bool):
                    cancel_tracker.mark_cancelled(turn_id)
            elif kind == "synth":
                turn_id = cmd.get("turn_id")
                text = cmd.get("text")
                if (
                    isinstance(turn_id, int)
                    and not isinstance(turn_id, bool)
                    and isinstance(text, str)
                ):
                    cmd_queue.put((turn_id, text))
                else:
                    writer.send_event(
                        {
                            "event": "error",
                            "turn_id": (
                                turn_id
                                if isinstance(turn_id, int) and not isinstance(turn_id, bool)
                                else None
                            ),
                            "message": "synth command requires integer turn_id and string text",
                        }
                    )
            elif kind == "shutdown":
                break
            else:
                writer.send_event(
                    {
                        "event": "error",
                        "turn_id": None,
                        "message": f"unknown worker command: {kind!r}",
                    }
                )
    finally:
        shutdown_event.set()
        cmd_queue.put(None)


def _synthesize_turn(
    model: Any,
    args: argparse.Namespace,
    turn_id: int,
    text: str,
    cancel_tracker: CancelTracker,
    shutdown_event: threading.Event,
    writer: ProtocolWriter,
) -> None:
    if shutdown_event.is_set() or cancel_tracker.is_cancelled(turn_id):
        writer.send_event({"event": "cancelled", "turn_id": turn_id})
        return

    gen = model.generate(
        text=text,
        voice=args.voice,
        speed=args.speed,
        lang_code=args.lang_code,
    )
    try:
        for result in gen:
            if shutdown_event.is_set() or cancel_tracker.is_cancelled(turn_id):
                writer.send_event({"event": "cancelled", "turn_id": turn_id})
                return

            audio = getattr(result, "audio", result)
            sr = getattr(result, "sample_rate", None)
            sample_rate_hz = (
                int(sr)
                if isinstance(sr, int) and not isinstance(sr, bool) and sr > 0
                else int(args.sample_rate)
            )
            pcm_bytes = _to_f32_le_bytes(audio)

            if shutdown_event.is_set() or cancel_tracker.is_cancelled(turn_id):
                writer.send_event({"event": "cancelled", "turn_id": turn_id})
                return

            writer.send_pcm(turn_id, sample_rate_hz, pcm_bytes)
    finally:
        close_fn = getattr(gen, "close", None)
        if callable(close_fn):
            try:
                close_fn()
            except Exception:
                pass

    if shutdown_event.is_set() or cancel_tracker.is_cancelled(turn_id):
        writer.send_event({"event": "cancelled", "turn_id": turn_id})
    else:
        writer.send_event({"event": "done", "turn_id": turn_id})


def main(argv: Optional[list[str]] = None) -> int:
    # Isolate protocol FD 1 before importing mlx_audio so noisy imports/logs go to stderr.
    proto_stream = _isolate_protocol_stdout()
    writer = ProtocolWriter(proto_stream)
    args = _parse_args(argv)

    try:
        from mlx_audio.tts.utils import load_model  # type: ignore[import-not-found]

        model = load_model(args.model)
        ready_sample_rate = int(args.sample_rate)
        if args.warmup_text:
            for chunk in model.generate(
                text=args.warmup_text,
                voice=args.voice,
                speed=args.speed,
                lang_code=args.lang_code,
            ):
                sr = getattr(chunk, "sample_rate", None)
                if isinstance(sr, int) and not isinstance(sr, bool) and sr > 0:
                    ready_sample_rate = int(sr)
    except Exception as exc:
        traceback.print_exc(file=sys.stderr)
        try:
            writer.send_event({"event": "error", "turn_id": None, "message": str(exc)})
        except Exception:
            pass
        return 1

    writer.send_event(
        {
            "event": "ready",
            "sample_rate_hz": ready_sample_rate,
            "model": args.model,
        }
    )

    cmd_queue: "queue.Queue[Optional[tuple[int, str]]]" = queue.Queue()
    cancel_tracker = CancelTracker()
    shutdown_event = threading.Event()
    reader = threading.Thread(
        target=_stdin_reader_loop,
        args=(cmd_queue, cancel_tracker, shutdown_event, writer),
        daemon=True,
    )
    reader.start()

    while not shutdown_event.is_set():
        item = cmd_queue.get()
        if item is None:
            break
        turn_id, text = item
        try:
            _synthesize_turn(
                model,
                args,
                turn_id,
                text,
                cancel_tracker,
                shutdown_event,
                writer,
            )
        except Exception as exc:
            traceback.print_exc(file=sys.stderr)
            writer.send_event({"event": "error", "turn_id": turn_id, "message": str(exc)})

    reader.join(timeout=1.0)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
