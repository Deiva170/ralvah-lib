use ralvah_office::{convert_pdf_for_edit, OfficeResult, PdfExportTarget};
use std::env;
use std::path::Path;

fn main() -> OfficeResult<()> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: cargo run -p ralvah-office --example pdf_to_docx -- <input.pdf> [output.docx]");
        return Ok(());
    }
    let out = args.get(2).map(Path::new);
    let saved = convert_pdf_for_edit(&args[1], PdfExportTarget::Docx, out)?;
    println!("Converted to {}", saved.display());
    Ok(())
}
