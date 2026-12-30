param(
    [Parameter(Mandatory = $true)]
    [string]$DocsDir,

    [string]$OutDir = '',
    [string]$PdfiumPath = '',
    [string]$ModelsDir = '',
    [switch]$RunOcr
)

$ErrorActionPreference = 'Stop'

if (-not (Test-Path -LiteralPath $DocsDir -PathType Container)) {
    throw "DocsDir does not exist: $DocsDir"
}

$RepoRoot = Split-Path -Parent $PSScriptRoot
$Manifest = Join-Path $RepoRoot 'Cargo.toml'

if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path ([System.IO.Path]::GetTempPath()) 'ralvah_fidelity_bench_out'
}
if (-not [string]::IsNullOrWhiteSpace($PdfiumPath)) {
    $env:RALVAH_PDFIUM_PATH = $PdfiumPath
}
if (-not [string]::IsNullOrWhiteSpace($ModelsDir)) {
    $env:RALVAH_MODELS_DIR = $ModelsDir
}

cargo run --release --manifest-path $Manifest -p ralvah-office --example fidelity_bench -- $DocsDir $OutDir
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

if ($RunOcr) {
    $OcrOut = Join-Path $OutDir 'ocr'
    New-Item -ItemType Directory -Force -Path $OcrOut | Out-Null
    $Images = Get-ChildItem -LiteralPath $DocsDir -File | Where-Object {
        $_.Extension.ToLowerInvariant() -in @('.jpg', '.jpeg', '.png')
    } | Sort-Object Name
    foreach ($img in $Images) {
        Write-Host "`n[OCR] $($img.Name)"
        $txt = cargo run --release --manifest-path $Manifest -p ralvah-ocr --example ocr_multilingual -- $img.FullName latin
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "OCR failed on $($img.Name) (exit $LASTEXITCODE)"
            continue
        }
        $safe = ($img.BaseName -replace '[^a-zA-Z0-9]+', '_').Trim('_').ToLowerInvariant()
        $outTxt = Join-Path $OcrOut "$safe.txt"
        $txt | Out-File -FilePath $outTxt -Encoding utf8
    }
}
