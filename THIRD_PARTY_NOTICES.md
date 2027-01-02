# Third-Party Notices

All original Rust code in `ralvah-pdf`, `ralvah-ocr`, and `ralvah-office` is licensed under the **MIT License** (see `LICENSE`).

The following external components and optional runtime assets are governed by their own open-source licenses and are **not** relicensed under MIT:

| Component | Usage | License | Source |
|---|---|---|---|
| **PaddleOCR PP-OCRv5 ONNX weights & dicts** | Optional external model files downloaded via `scripts/download_models.*` | Apache 2.0 | https://github.com/PaddlePaddle/PaddleOCR · https://huggingface.co/ogkalu/ppocr-v5-onnx |
| **PaddleOCR PP-OCRv6 / PP-DocLayoutV3 / SLANet_plus ONNX weights** | Optional external unified multilingual OCR, neural layout, and table structure models downloaded via `scripts/download_models.*` | Apache 2.0 | https://github.com/PaddlePaddle/PaddleOCR · https://huggingface.co/PaddlePaddle |
| **ONNX Runtime** (via `ort`) | Inference runtime for PP-OCRv5/v6, layout, and optional GPU EPs | MIT | https://github.com/microsoft/onnxruntime |
| **PDFium** (`pdfium.dll` / `libpdfium.so` / `libpdfium.dylib`) | External runtime library bound via `pdfium-render` | Apache 2.0 / BSD-3-Clause | https://pdfium.googlesource.com/pdfium/ |
| **hayro** | Optional pure-Rust PDF rasterizer behind `render-pure` / `pdf-pure` | MIT / Apache 2.0 | https://github.com/LaurenzV/hayro |
| **krilla / fontdb / ttf-parser** | Pure-Rust crates for Office/HTML → PDF & PDF/A-2b rendering and font metrics | MIT / Apache 2.0 | https://github.com/LaurenzV/krilla |
