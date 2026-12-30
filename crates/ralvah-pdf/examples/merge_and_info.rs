use std::env;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: cargo run -p ralvah-pdf --example merge_and_info -- <input.pdf> [second.pdf output.pdf]");
        return Ok(());
    }
    let info = ralvah_pdf::pdf_info(&args[1])?;
    println!("{} -> {} pages (encrypted: {})", info.path, info.page_count, info.encrypted);

    if args.len() >= 4 {
        let out = ralvah_pdf::merge_pdfs(&[&args[1], &args[2]], &args[3])?;
        println!("Merged into {}", out.display());
    }
    Ok(())
}
