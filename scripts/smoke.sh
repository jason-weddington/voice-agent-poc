#!/usr/bin/env bash
# Live Apple Silicon acoustic and replay smoke validation for voice-cli (outside scripts/gate.sh).
set -euo pipefail
cd "$(dirname "$0")/.."

OLLAMA_URL="${OLLAMA_URL:-http://127.0.0.1:11434}"
OLLAMA_MODEL="${OLLAMA_MODEL:-qwen4:35b-a3b-dflash2-nvfp4}"
TTS_VOICE="${TTS_VOICE:-}"
TTS_MODEL="${TTS_MODEL:-mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit}"
TTS_SCRIPT="${TTS_SCRIPT:-scripts/tts-worker.py}"
MODEL_DIR="${VOICE_MODEL_DIR:-${HOME:-}/.local/share/voice-agent-poc/models}"
SILERO_FILENAME="ggml-silero-v6.2.0.bin"
PARAKEET_FILENAME="parakeet-tdt-0.6b-v3-q8_0.gguf"

mode="live"
wav_path=""
max_turns=""
json_flag=""

usage() {
  cat <<'EOF'
usage: scripts/smoke.sh [--help | --check | --replay <wav> | --live] [OPTIONS]

Modes:
  --help                 Show this help message and exit 0
  --check                Verify live prerequisites (cargo, uv, Ollama model, speech models) and fail closed
  --replay <wav>         Run voice-cli deterministic replay against <wav> using live Ollama/TTS/ASR
  --live                 Run live 1:1 microphone/speaker conversation (default)

Options:
  --ollama-url <url>     Ollama HTTP base URL (default: http://127.0.0.1:11434)
  --ollama-model <tag>   Ollama model tag (default: qwen4:35b-a3b-dflash2-nvfp4)
  --tts-voice <voice>    Optional TTS voice preset (defaults per model when omitted)
  --tts-model <model>    MLX TTS model ID or alias (qwen3, qwen3-1.7b, qwen3-0.6b, chatterbox, soprano, or low-resource kokoro; default: mlx-community/Qwen3-TTS-12Hz-1.7B-CustomVoice-8bit)
  --tts-script <path>    Path to tts-worker.py (default: scripts/tts-worker.py)
  --model-dir <dir>      Speech model cache directory (default: $VOICE_MODEL_DIR or ~/.local/share/voice-agent-poc/models)
  --max-turns <N>        Stop cleanly after N concluded turns (default in --live: 1)
  --json                 Emit JSON-lines telemetry from voice-cli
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
    --live)
      mode="live"
      shift
      ;;
    --replay)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "smoke.sh: --replay requires a <wav> path" >&2
        exit 2
      fi
      mode="replay"
      wav_path="$2"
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
    --max-turns)
      max_turns="$2"
      shift 2
      ;;
    --json)
      json_flag="--json"
      shift
      ;;
    *)
      echo "smoke.sh: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

check_prereqs() {
  local require_models=$1
  local missing=0

  if ! command -v cargo >/dev/null 2>&1; then
    echo "smoke.sh: missing required tool 'cargo' in PATH" >&2
    missing=1
  fi
  if ! command -v uv >/dev/null 2>&1; then
    echo "smoke.sh: missing required tool 'uv' for scripts/tts-worker.py" >&2
    missing=1
  fi
  if ! command -v python3 >/dev/null 2>&1; then
    echo "smoke.sh: missing required tool 'python3'" >&2
    missing=1
  fi
  if [ ! -f "$TTS_SCRIPT" ]; then
    echo "smoke.sh: missing TTS worker script at '$TTS_SCRIPT'" >&2
    missing=1
  fi

  if [ "$require_models" = "true" ]; then
    if [ ! -f "$MODEL_DIR/$SILERO_FILENAME" ]; then
      echo "smoke.sh: missing Silero VAD model '$MODEL_DIR/$SILERO_FILENAME' (run voice-cli or populate --model-dir)" >&2
      missing=1
    fi
    if [ ! -f "$MODEL_DIR/$PARAKEET_FILENAME" ] && ! find "$MODEL_DIR" -maxdepth 2 -iname '*parakeet*' -print -quit 2>/dev/null | grep -q .; then
      echo "smoke.sh: missing Parakeet TDT 0.6B v3 model under '$MODEL_DIR'" >&2
      missing=1
    fi
  fi

  if command -v python3 >/dev/null 2>&1; then
    if ! python3 - "$OLLAMA_URL" "$OLLAMA_MODEL" <<'PY'
import json
import sys
import urllib.error
import urllib.request

base_url = sys.argv[1].rstrip("/")
target_model = sys.argv[2]
try:
    with urllib.request.urlopen(f"{base_url}/api/tags", timeout=3.0) as resp:
        payload = json.load(resp)
except Exception as exc:
    print(f"smoke.sh: Ollama unreachable at {base_url}/api/tags: {exc}", file=sys.stderr)
    sys.exit(1)

models = [m.get("name", "") for m in payload.get("models", []) if isinstance(m, dict)]
if target_model not in models:
    print(
        f"smoke.sh: Ollama model '{target_model}' not installed at {base_url} (available: {models})",
        file=sys.stderr,
    )
    sys.exit(1)
PY
    then
      missing=1
    fi
  fi

  if [ "$missing" -ne 0 ]; then
    echo "smoke.sh: prerequisite check failed" >&2
    exit 1
  fi
}

if [ "$mode" = "check" ]; then
  check_prereqs "true"
  echo "smoke.sh: all live prerequisites satisfied (ollama=$OLLAMA_URL model=$OLLAMA_MODEL model_dir=$MODEL_DIR)"
  exit 0
fi

if [ "$mode" = "replay" ]; then
  if [ ! -f "$wav_path" ]; then
    echo "smoke.sh: replay WAV file not found: '$wav_path'" >&2
    exit 1
  fi
  check_prereqs "false"
  cli_args=(
    --replay "$wav_path"
    --ollama-url "$OLLAMA_URL"
    --ollama-model "$OLLAMA_MODEL"
    --tts-model "$TTS_MODEL"
    --tts-script "$TTS_SCRIPT"
    --model-dir "$MODEL_DIR"
  )
  [ -n "$TTS_VOICE" ] && cli_args+=(--tts-voice "$TTS_VOICE")
  [ -n "$max_turns" ] && cli_args+=(--max-turns "$max_turns")
  [ -n "$json_flag" ] && cli_args+=("$json_flag")
  exec cargo run --release --locked --quiet -p voice-cli -- "${cli_args[@]}"
fi

check_prereqs "false"
if [ -z "$max_turns" ]; then
  max_turns="1"
fi
cli_args=(
  --ollama-url "$OLLAMA_URL"
  --ollama-model "$OLLAMA_MODEL"
  --tts-model "$TTS_MODEL"
  --tts-script "$TTS_SCRIPT"
  --model-dir "$MODEL_DIR"
  --max-turns "$max_turns"
)
[ -n "$TTS_VOICE" ] && cli_args+=(--tts-voice "$TTS_VOICE")
[ -n "$json_flag" ] && cli_args+=("$json_flag")
exec cargo run --release --locked --quiet -p voice-cli -- "${cli_args[@]}"
