#!/usr/bin/env bash
set -euo pipefail

OUT_DIR="resources/models"
INCLUDE_EXTRA=0
for arg in "$@"; do
  if [ "$arg" = "--extra" ]; then
    INCLUDE_EXTRA=1
  else
    OUT_DIR="$arg"
  fi
done
mkdir -p "$OUT_DIR"

V5_BASE="https://huggingface.co/ogkalu/ppocr-v5-onnx/resolve/main"
FILES=(
  ch_PP-OCRv5_mobile_det.onnx
  latin_PP-OCRv5_rec_mobile_infer.onnx
  ppocrv5_latin_dict.txt
  ch_PP-OCRv5_rec_mobile_infer.onnx
  ppocrv5_dict.txt
  eslav_PP-OCRv5_rec_mobile_infer.onnx
  ppocrv5_eslav_dict.txt
)
if [ "$INCLUDE_EXTRA" -eq 1 ]; then
  FILES+=(
    korean_PP-OCRv5_rec_mobile_infer.onnx
    ppocrv5_korean_dict.txt
    arabic_PP-OCRv5_rec_mobile_infer.onnx
    ppocrv5_arabic_dict.txt
    devanagari_PP-OCRv5_rec_mobile_infer.onnx
    ppocrv5_devanagari_dict.txt
  )
fi
for f in "${FILES[@]}"
do
  echo "Downloading $f ..."
  curl -fsSL --retry 3 --retry-delay 2 -o "$OUT_DIR/$f" "$V5_BASE/$f"
done

echo "Downloading ch_ppocr_mobile_v2.0_cls_infer.onnx ..."
curl -fsSL --retry 3 --retry-delay 2 -o "$OUT_DIR/ch_ppocr_mobile_v2.0_cls_infer.onnx" \
  "https://huggingface.co/monkt/paddleocr-onnx/resolve/main/preprocessing/textline-orientation/PP-LCNet_x1_0_textline_ori.onnx"

echo "Done. Models saved to $OUT_DIR"
echo "export RALVAH_MODELS_DIR=$(cd "$OUT_DIR" && pwd)"
