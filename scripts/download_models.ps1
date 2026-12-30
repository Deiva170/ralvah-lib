param(
  [string]$OutDir = "resources\models"
)

$ErrorActionPreference = "Stop"
New-Item -ItemType Directory -Path $OutDir -Force | Out-Null

$v5Base = "https://huggingface.co/ogkalu/ppocr-v5-onnx/resolve/main/"
$v5Files = @(
  "ch_PP-OCRv5_mobile_det.onnx",
  "latin_PP-OCRv5_rec_mobile_infer.onnx",
  "ppocrv5_latin_dict.txt",
  "ch_PP-OCRv5_rec_mobile_infer.onnx",
  "ppocrv5_dict.txt",
  "eslav_PP-OCRv5_rec_mobile_infer.onnx",
  "ppocrv5_eslav_dict.txt"
)

foreach ($f in $v5Files) {
  $dest = Join-Path $OutDir $f
  Write-Host "Downloading $f ..."
  curl.exe -sSL --retry 3 --retry-delay 2 --fail -o $dest ($v5Base + $f)
}

$clsDest = Join-Path $OutDir "ch_ppocr_mobile_v2.0_cls_infer.onnx"
Write-Host "Downloading ch_ppocr_mobile_v2.0_cls_infer.onnx ..."
curl.exe -sSL --retry 3 --retry-delay 2 --fail -o $clsDest "https://huggingface.co/monkt/paddleocr-onnx/resolve/main/preprocessing/textline-orientation/PP-LCNet_x1_0_textline_ori.onnx"

Write-Host "Done. Models saved to $OutDir"
Write-Host "Set RALVAH_MODELS_DIR=$((Resolve-Path $OutDir).Path)"
