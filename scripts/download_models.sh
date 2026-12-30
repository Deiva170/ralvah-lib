#!/usr/bin/env bash
set -euo pipefail

OUT_DIR="${1:-resources/models}"
mkdir -p "$OUT_DIR"

V5_BASE="https://huggingface.co/ogkalu/ppocr-v5-onnx/resolve/main"
for f in \
  ch_PP-OCRv5_mobile_det.onnx \
  latin_PP-OCRv5_rec_mobile_infer.onnx \
  ppocrv5_latin_dict.txt \
  ch_PP-OCRv5_rec_mobile_infer.onnx \
  ppocrv5_dict.txt \
  eslav_PP-OCRv5_rec_mobile_infer.onnx \
  ppocrv5_eslav_dict.txt
do
  echo "Downloading $f ..."
  curl -fsSL --retry 3 --retry-delay 2 -o "$OUT_DIR/$f" "$V5_BASE/$f"
done

echo "Downloading ch_ppocr_mobile_v2.0_cls_infer.onnx ..."
curl -fsSL --retry 3 --retry-delay 2 -o "$OUT_DIR/ch_ppocr_mobile_v2.0_cls_infer.onnx" \
  "https://huggingface.co/monkt/paddleocr-onnx/resolve/main/preprocessing/textline-orientation/PP-LCNet_x1_0_textline_ori.onnx"

echo "Done. Models saved to $OUT_DIR"
echo "export RALVAH_MODELS_DIR=$(cd "$OUT_DIR" && pwd)"
