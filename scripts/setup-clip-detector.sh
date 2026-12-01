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
  uv pip install --python "$root/venv/bin/python" 'nudenet==3.4.2'
else
  "$root/venv/bin/python" -m pip install 'nudenet==3.4.2'
fi
url='https://huggingface.co/IamTheStormThatIsApproaching/joytag-onnx-Q8_0-quantized/resolve/9829c49ee97c55ad42f23c619a9925a77dabc54c'
stage=$(mktemp -d "$root/models/.install-XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
fetch() {
  local file="$1" sha="$2"
  if (cd "$root/models" && printf '%s  %s\n' "$sha" "$file" | shasum -a 256 -c - >/dev/null 2>&1); then return; fi
  curl -fLsS --retry 3 "$url/$file" -o "$stage/$file"
  (cd "$stage" && printf '%s  %s\n' "$sha" "$file" | shasum -a 256 -c -)
  mv "$stage/$file" "$root/models/$file"
}
fetch joytag-Q8_0.onnx 888419d6832b2e39404c6051842e04cacf71cf33f4ce0cb9096874e4f32eec01
fetch top_tags.txt 32b1963a234af848643b2bbf47d8eff1f1c7889406810c57b980f41b2b9e01d0
echo 'Local clip models installed.'
