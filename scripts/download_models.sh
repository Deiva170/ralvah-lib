#!/usr/bin/env bash
set -euo pipefail

OUT_DIR="resources/models"
INCLUDE_EXTRA=0
INCLUDE_V6=0
V6_ONLY=0
V6_TIER="small"
INCLUDE_LAYOUT=0

for arg in "$@"; do
  case "$arg" in
    --extra) INCLUDE_EXTRA=1 ;;
    --v6) INCLUDE_V6=1 ;;
    --v6-only) V6_ONLY=1 ;;
    --v6-tier=*) V6_TIER="${arg#*=}" ;;
    --layout) INCLUDE_LAYOUT=1 ;;
    *) OUT_DIR="$arg" ;;
  esac
done

case "$V6_TIER" in
  small|tiny|medium) ;;
  *) echo "Invalid --v6-tier='$V6_TIER' (expected small, tiny, or medium)" >&2; exit 1 ;;
esac

mkdir -p "$OUT_DIR"

dl() {
  local url="$1"
  local file="$2"
  echo "Downloading $file ..."
  curl -fsSL --retry 3 --retry-delay 2 -o "$OUT_DIR/$file" "$url"
}

if [ "$V6_ONLY" -eq 0 ]; then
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
  for f in "${FILES[@]}"; do
    dl "$V5_BASE/$f" "$f"
  done
fi

dl "https://huggingface.co/monkt/paddleocr-onnx/resolve/main/preprocessing/textline-orientation/PP-LCNet_x1_0_textline_ori.onnx" \
  "ch_ppocr_mobile_v2.0_cls_infer.onnx"

if [ "$INCLUDE_V6" -eq 1 ] || [ "$V6_ONLY" -eq 1 ]; then
  dl "https://huggingface.co/PaddlePaddle/PP-OCRv6_${V6_TIER}_det_onnx/resolve/main/inference.onnx" "PP-OCRv6_${V6_TIER}_det.onnx"
  dl "https://huggingface.co/PaddlePaddle/PP-OCRv6_${V6_TIER}_rec_onnx/resolve/main/inference.onnx" "PP-OCRv6_${V6_TIER}_rec.onnx"
  dl "https://huggingface.co/PaddlePaddle/PP-OCRv6_${V6_TIER}_rec_onnx/resolve/main/inference.yml"  "PP-OCRv6_${V6_TIER}_rec.yml"
fi

if [ "$INCLUDE_LAYOUT" -eq 1 ]; then
  dl "https://huggingface.co/PaddlePaddle/PP-DocLayoutV3_onnx/resolve/main/inference.onnx" "PP-DocLayoutV3.onnx"
  dl "https://huggingface.co/PaddlePaddle/PP-DocLayoutV3_onnx/resolve/main/inference.yml"  "PP-DocLayoutV3.yml"
  dl "https://huggingface.co/PaddlePaddle/SLANet_plus_onnx/resolve/main/inference.onnx"    "SLANet_plus.onnx"
  dl "https://huggingface.co/PaddlePaddle/SLANet_plus_onnx/resolve/main/inference.yml"     "SLANet_plus.yml"
fi

echo "Done. Models saved to $OUT_DIR"
echo "export RALVAH_MODELS_DIR=$(cd "$OUT_DIR" && pwd)"
