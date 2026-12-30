use std::env;

fn main() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: cargo run -p ralvah-ocr --example ocr_multilingual -- <image_or_pdf> [latin|auto|multi|cyrillic]");
        return Ok(());
    }
    let lang = args.get(2).map(String::as_str).unwrap_or("latin");
    let res = ralvah_ocr::run_ocr_with_lang(&args[1], "precise", "auto", lang)?;
    println!("[{} | {} | {} ms | {} pages]\n\n{}", res.profile, res.backend, res.duration_ms, res.pages, res.text);
    Ok(())
}
