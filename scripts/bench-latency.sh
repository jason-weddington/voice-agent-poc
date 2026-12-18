#!/usr/bin/env bash
# Live Apple Silicon sub-800 ms mouth-to-ear latency benchmark for voice-cli (outside scripts/gate.sh).
set -euo pipefail
cd "$(dirname "$0")/.."

OLLAMA_URL="${OLLAMA_URL:-http://127.0.0.1:11434}"
OLLAMA_MODEL="${OLLAMA_MODEL:-qwen4:35b-a3b-dflash2-nvfp4}"
TTS_VOICE="${TTS_VOICE:-}"
TTS_MODEL="${TTS_MODEL:-mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit}"
TTS_SCRIPT="${TTS_SCRIPT:-scripts/tts-worker.py}"
MODEL_DIR="${VOICE_MODEL_DIR:-${HOME:-}/.local/share/voice-agent-poc/models}"
SILERO_FILENAME="ggml-silero-v6.2.0.bin"

mode="run"
wav_path=""
runs=3
budget_ms=800

usage() {
  cat <<'EOF'
usage: scripts/bench-latency.sh [--help | --check] --wav <path> [OPTIONS]

Modes:
  --help                 Show this help message and exit 0
  --check                Verify live prerequisites and fail closed if anything is missing

Options:
  --wav <path>           Input WAV fixture to replay across benchmark runs (required unless --help/--check)
  --runs <N>             Number of replay iterations to measure (default: 3)
  --budget-ms <N>        Maximum allowed median mouth_to_ear_ms latency (default: 800)
  --ollama-url <url>     Ollama HTTP base URL (default: http://127.0.0.1:11434)
  --ollama-model <tag>   Ollama model tag (default: qwen4:35b-a3b-dflash2-nvfp4)
  --tts-voice <voice>    Optional TTS voice preset (defaults per model when omitted)
  --tts-model <model>    MLX TTS model ID or alias (qwen3, qwen3-1.7b, qwen3-0.6b, chatterbox, soprano, or low-resource kokoro; default: mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit)
  --tts-script <path>    Path to tts-worker.py (default: scripts/tts-worker.py)
  --model-dir <dir>      Speech model cache directory (default: $VOICE_MODEL_DIR or ~/.local/share/voice-agent-poc/models)
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    --check)
      mode="check"
      shift
      ;;
    --wav)
      wav_path="$2"
      shift 2
      ;;
    --runs)
      runs="$2"
      shift 2
      ;;
    --budget-ms)
      budget_ms="$2"
      shift 2
      ;;
    --ollama-url)
      OLLAMA_URL="$2"
      shift 2
      ;;
    --ollama-model)
      OLLAMA_MODEL="$2"
      shift 2
      ;;
    --tts-voice)
      TTS_VOICE="$2"
      shift 2
      ;;
    --tts-model)
      TTS_MODEL="$2"
      shift 2
      ;;
    --tts-script)
      TTS_SCRIPT="$2"
      shift 2
      ;;
    --model-dir)
      MODEL_DIR="$2"
      shift 2
      ;;
    *)
      echo "bench-latency.sh: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

check_prereqs() {
  local require_models=$1
  local missing=0

  for tool in cargo uv python3; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      echo "bench-latency.sh: missing required tool '$tool' in PATH" >&2
      missing=1
    fi
  done

  if [ ! -f "$TTS_SCRIPT" ]; then
    echo "bench-latency.sh: missing TTS worker script at '$TTS_SCRIPT'" >&2
    missing=1
  fi

  if [ "$require_models" = "true" ]; then
    if [ ! -f "$MODEL_DIR/$SILERO_FILENAME" ]; then
      echo "bench-latency.sh: missing Silero VAD model '$MODEL_DIR/$SILERO_FILENAME'" >&2
      missing=1
    fi
    if ! find "$MODEL_DIR" -maxdepth 2 -iname '*parakeet*' -print -quit 2>/dev/null | grep -q .; then
      echo "bench-latency.sh: missing Parakeet TDT 0.6B v3 model under '$MODEL_DIR'" >&2
      missing=1
    fi
    if [ -n "$wav_path" ] && [ ! -f "$wav_path" ]; then
      echo "bench-latency.sh: WAV fixture not found at '$wav_path'" >&2
      missing=1
    fi
  fi

  if command -v python3 >/dev/null 2>&1; then
    if ! python3 - "$OLLAMA_URL" "$OLLAMA_MODEL" <<'PY'
import json
import sys
import urllib.request

base_url = sys.argv[1].rstrip("/")
target_model = sys.argv[2]
try:
    with urllib.request.urlopen(f"{base_url}/api/tags", timeout=3.0) as resp:
        payload = json.load(resp)
except Exception as exc:
    print(f"bench-latency.sh: Ollama unreachable at {base_url}/api/tags: {exc}", file=sys.stderr)
    sys.exit(1)

models = [m.get("name", "") for m in payload.get("models", []) if isinstance(m, dict)]
if target_model not in models:
    print(
        f"bench-latency.sh: Ollama model '{target_model}' not installed at {base_url} (available: {models})",
        file=sys.stderr,
    )
    sys.exit(1)
PY
    then
      missing=1
    fi
  fi

  if [ "$missing" -ne 0 ]; then
    echo "bench-latency.sh: prerequisite check failed" >&2
    exit 1
  fi
}

if [ "$mode" = "check" ]; then
  check_prereqs "true"
  echo "bench-latency.sh: all live prerequisites satisfied (ollama=$OLLAMA_URL model=$OLLAMA_MODEL budget_ms=$budget_ms)"
  exit 0
fi

if [ -z "$wav_path" ]; then
  echo "bench-latency.sh: --wav <path> is required" >&2
  usage >&2
  exit 2
fi
if [ ! -f "$wav_path" ]; then
  echo "bench-latency.sh: WAV file not found: '$wav_path'" >&2
  exit 1
fi
if ! [[ "$runs" =~ ^[1-9][0-9]*$ ]]; then
  echo "bench-latency.sh: --runs must be a positive integer (got '$runs')" >&2
  exit 2
fi
if ! [[ "$budget_ms" =~ ^[1-9][0-9]*$ ]]; then
  echo "bench-latency.sh: --budget-ms must be a positive integer (got '$budget_ms')" >&2
  exit 2
fi

check_prereqs "false"

cargo build --locked --release -p voice-cli
cli_bin="target/release/voice-cli"
if [ ! -x "$cli_bin" ]; then
  echo "bench-latency.sh: built binary not found at '$cli_bin'" >&2
  exit 1
fi

results_file=$(mktemp "${TMPDIR:-/tmp}/voice-bench.XXXXXX")
trap 'rm -f "$results_file"' EXIT

cli_args=(
  --replay "$wav_path"
  --ollama-url "$OLLAMA_URL"
  --ollama-model "$OLLAMA_MODEL"
  --tts-model "$TTS_MODEL"
  --tts-script "$TTS_SCRIPT"
  --model-dir "$MODEL_DIR"
  --json
)
[ -n "$TTS_VOICE" ] && cli_args+=(--tts-voice "$TTS_VOICE")

for run_idx in $(seq 1 "$runs"); do
  echo "bench-latency.sh: run $run_idx/$runs..." >&2
  "$cli_bin" "${cli_args[@]}" >> "$results_file"
done

python3 - "$results_file" "$budget_ms" <<'PY'
import json
import statistics
import sys

path = sys.argv[1]
budget_ms = int(sys.argv[2])

reports = []
with open(path, "r", encoding="utf-8") as fh:
    for line in fh:
        line = line.strip()
        if line:
            reports.append(json.loads(line))

completed = [r for r in reports if r.get("outcome") == "completed" and r.get("mouth_to_ear_ms") is not None]
if not completed:
    print("bench-latency.sh: no completed turns with mouth_to_ear_ms recorded", file=sys.stderr)
    sys.exit(1)

metrics = [
    "mouth_to_ear_ms",
    "stt_latency_ms",
    "llm_ttft_latency_ms",
    "first_clause_latency_ms",
    "tts_ttfa_latency_ms",
    "dac_queue_latency_ms",
]

print(f"Completed turns: {len(completed)} (budget: {budget_ms} ms)")
for metric in metrics:
    vals = sorted(r[metric] for r in completed if r.get(metric) is not None)
    if not vals:
        print(f"  {metric}: n/a")
        continue
    med = statistics.median(vals)
    p95_idx = min(len(vals) - 1, int(round(0.95 * (len(vals) - 1))))
    print(f"  {metric}: min={vals[0]}ms median={med:.1f}ms p95={vals[p95_idx]}ms max={vals[-1]}ms")

mte = sorted(r["mouth_to_ear_ms"] for r in completed)
median_mte = statistics.median(mte)
if median_mte > budget_ms:
    print(f"bench-latency.sh: FAIL median mouth_to_ear_ms={median_mte:.1f}ms exceeds budget {budget_ms}ms", file=sys.stderr)
    sys.exit(1)

print(f"bench-latency.sh: PASS median mouth_to_ear_ms={median_mte:.1f}ms <= {budget_ms}ms")
PY
