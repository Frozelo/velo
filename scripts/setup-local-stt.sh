#!/usr/bin/env bash
set -euo pipefail

DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/velo/local-stt"
VENV_DIR="$DATA_DIR/venv"
HF_CACHE="$DATA_DIR/hf-cache"
MODEL="${VELO_LOCAL_STT_MODEL:-gigaam-v3-e2e-rnnt}"
QUANT="${VELO_LOCAL_STT_QUANT:-int8}"

mkdir -p "$DATA_DIR" "$HF_CACHE"

if command -v uv >/dev/null 2>&1; then
    UV_BIN="$(command -v uv)"
elif [ -x "$DATA_DIR/uv" ]; then
    UV_BIN="$DATA_DIR/uv"
elif [ -x "/tmp/velo-bench/uv" ]; then
    cp /tmp/velo-bench/uv "$DATA_DIR/uv"
    chmod +x "$DATA_DIR/uv"
    UV_BIN="$DATA_DIR/uv"
else
    echo "Downloading standalone uv into $DATA_DIR..."
    curl -LsSf https://github.com/astral-sh/uv/releases/latest/download/uv-x86_64-unknown-linux-gnu.tar.gz \
        | tar -xz -C "$DATA_DIR" --strip-components=1
    UV_BIN="$DATA_DIR/uv"
fi

if [ ! -x "$VENV_DIR/bin/python" ]; then
    echo "Creating isolated Python 3.12 environment in $VENV_DIR..."
    "$UV_BIN" venv --python 3.12 "$VENV_DIR"
fi

echo "Installing onnx-asr (CPU) into $VENV_DIR..."
"$UV_BIN" pip install --python "$VENV_DIR/bin/python" 'onnx-asr[cpu,hub]'

if [ -d "/tmp/velo-bench/hf/hub" ] && [ ! -d "$HF_CACHE/hub" ]; then
    echo "Copying cached model files from /tmp/velo-bench/hf..."
    cp -a /tmp/velo-bench/hf/. "$HF_CACHE/"
fi

echo "Pre-downloading and verifying $MODEL ($QUANT)..."
HF_HOME="$HF_CACHE" "$VENV_DIR/bin/python" -c "import onnx_asr; onnx_asr.load_model('$MODEL', quantization='$QUANT'); print('Model ready!')"

echo "Done. To enable the local STT daemon:"
echo "  cp velo-local-stt.service ~/.config/systemd/user/"
echo "  systemctl --user daemon-reload"
echo "  systemctl --user enable --now velo-local-stt.service"
