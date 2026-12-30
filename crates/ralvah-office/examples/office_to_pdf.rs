use ralvah_office::{office_to_pdf, pdf_to_pdfa, OfficeResult};
use std::path::Path;

fn main() -> OfficeResult<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: cargo run --example office_to_pdf -- <input.docx|xlsx|pptx|odt|rtf|html|md|txt> [output.pdf] [--pdfa]");
        return Ok(());
    }
    let input = &args[1];
    let pdfa = args.iter().any(|a| a == "--pdfa");
    let output = args
        .get(2)
        .filter(|a| !a.starts_with("--"))
        .map(Path::new);

    let saved = if pdfa {
        let out = output.unwrap_or_else(|| Path::new("output_pdfa.pdf"));
        pdf_to_pdfa(input, out)?
    } else {
        office_to_pdf(input, output)?
    };

    println!("Generated PDF: {}", saved.display());
    Ok(())
}
