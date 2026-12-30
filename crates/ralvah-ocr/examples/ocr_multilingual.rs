use std::env;
use std::str::FromStr;

use ralvah_ocr::{run_ocr_with_lang, GpuMode, OcrError, OcrLangProfile, OcrMode};

fn main() -> Result<(), OcrError> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!(
            "Usage: cargo run -p ralvah-ocr --example ocr_multilingual -- <image_or_pdf> [latin|auto|multi|cyrillic]"
        );
        return Ok(());
    }
    let lang = match args.get(2) {
        Some(raw) => OcrLangProfile::from_str(raw)?,
        None => OcrLangProfile::Latin,
    };
    let res = run_ocr_with_lang(&args[1], OcrMode::Precise, GpuMode::Auto, lang)?;
    println!(
        "[{} | {} | {} ms | {} pages]\n\n{}",
        res.profile, res.backend, res.duration_ms, res.pages, res.text
    );
    Ok(())
}
