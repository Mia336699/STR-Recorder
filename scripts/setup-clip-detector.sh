#!/bin/bash
# Install optional free, local inference dependencies for the macOS recorder.
set -euo pipefail
root="${STR_CLIP_DETECTOR_DIR:-$HOME/Library/Application Support/com.mia.str-recorder/clip-detector}"
mkdir -p "$root/models"
if ! test -x "$root/venv/bin/python"; then
  if command -v uv >/dev/null; then uv venv --python 3.11 "$root/venv"
  else python3 -m venv "$root/venv"; fi
fi
if command -v uv >/dev/null; then
  uv pip install --python "$root/venv/bin/python" 'numpy>=1.26,<3' 'onnxruntime>=1.20,<2'
else
  "$root/venv/bin/python" -m pip install 'numpy>=1.26,<3' 'onnxruntime>=1.20,<2'
fi
url='https://huggingface.co/kinkyrvn/nevermore/resolve/4073646a040264b7a9dd14d973d90d2aa03fdbee/det_v2_big'
stage=$(mktemp -d "$root/models/.install-XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
fetch() {
  local file="$1" sha="$2"
  if (cd "$root/models" && printf '%s  %s\n' "$sha" "$file" | shasum -a 256 -c - >/dev/null 2>&1); then return; fi
  curl -fLsS --retry 3 "$url/$file" -o "$stage/$file"
  (cd "$stage" && printf '%s  %s\n' "$sha" "$file" | shasum -a 256 -c -)
  mv "$stage/$file" "$root/models/$file"
}
fetch det_v2_big_640.onnx 816a25ac5fb79235dea867fa52e021b79c847b35013205328ee724d5c0262000
echo 'Nevermore Big installed for local highlights.'
