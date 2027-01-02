param(
  [string]$OutDir = "resources\models",
  [switch]$IncludeExtraPacks,
  [switch]$IncludeV6,
  [switch]$V6Only,
  [ValidateSet("small", "tiny", "medium")]
  [string]$V6Tier = "small",
  [switch]$IncludeLayout
)

$ErrorActionPreference = "Stop"
New-Item -ItemType Directory -Path $OutDir -Force | Out-Null

function Get-ModelFile($Url, $FileName) {
  $dest = Join-Path $OutDir $FileName
  Write-Host "Downloading $FileName ..."
  curl.exe -sSL --retry 3 --retry-delay 2 --fail -o $dest $Url
  if ($LASTEXITCODE -ne 0) {
    throw "Failed to download $FileName from $Url"
  }
}

if (-not $V6Only) {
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

  if ($IncludeExtraPacks) {
    $v5Files += @(
      "korean_PP-OCRv5_rec_mobile_infer.onnx",
      "ppocrv5_korean_dict.txt",
      "arabic_PP-OCRv5_rec_mobile_infer.onnx",
      "ppocrv5_arabic_dict.txt",
      "devanagari_PP-OCRv5_rec_mobile_infer.onnx",
      "ppocrv5_devanagari_dict.txt"
    )
  }

  foreach ($f in $v5Files) {
    Get-ModelFile ($v5Base + $f) $f
  }
}

Get-ModelFile `
  "https://huggingface.co/monkt/paddleocr-onnx/resolve/main/preprocessing/textline-orientation/PP-LCNet_x1_0_textline_ori.onnx" `
  "ch_ppocr_mobile_v2.0_cls_infer.onnx"

if ($IncludeV6 -or $V6Only) {
  $detRepo = "https://huggingface.co/PaddlePaddle/PP-OCRv6_${V6Tier}_det_onnx/resolve/main/"
  $recRepo = "https://huggingface.co/PaddlePaddle/PP-OCRv6_${V6Tier}_rec_onnx/resolve/main/"
  Get-ModelFile ($detRepo + "inference.onnx") "PP-OCRv6_${V6Tier}_det.onnx"
  Get-ModelFile ($recRepo + "inference.onnx") "PP-OCRv6_${V6Tier}_rec.onnx"
  Get-ModelFile ($recRepo + "inference.yml")  "PP-OCRv6_${V6Tier}_rec.yml"
}

if ($IncludeLayout) {
  Get-ModelFile "https://huggingface.co/PaddlePaddle/PP-DocLayoutV3_onnx/resolve/main/inference.onnx" "PP-DocLayoutV3.onnx"
  Get-ModelFile "https://huggingface.co/PaddlePaddle/PP-DocLayoutV3_onnx/resolve/main/inference.yml"  "PP-DocLayoutV3.yml"
  Get-ModelFile "https://huggingface.co/PaddlePaddle/SLANet_plus_onnx/resolve/main/inference.onnx"    "SLANet_plus.onnx"
  Get-ModelFile "https://huggingface.co/PaddlePaddle/SLANet_plus_onnx/resolve/main/inference.yml"     "SLANet_plus.yml"
}

Write-Host "Done. Models saved to $OutDir"
Write-Host "Set RALVAH_MODELS_DIR=$((Resolve-Path $OutDir).Path)"
