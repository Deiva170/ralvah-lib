use std::env;

fn main() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: cargo run -p ralvah-office --example pdf_to_docx -- <input.pdf> [output.docx]");
        return Ok(());
    }
    let out = args.get(2).map(String::as_str);
    let saved = ralvah_office::convert_pdf_for_edit(&args[1], "docx", out)?;
    println!("Converted to {saved}");
    Ok(())
}
