//! Reusable real-world document fidelity benchmark for `ralvah-office` + `ralvah-pdf`.
//!
//! Usage:
//!   cargo run --release --manifest-path ralvah-lib/Cargo.toml -p ralvah-office \
//!     --example fidelity_bench -- <docs_dir> [out_dir]
//!
//! Or via environment variables:
//!   RALVAH_BENCH_DIR=<docs_dir> RALVAH_BENCH_OUT=<out_dir>
//!
//! Zero personal paths are hardcoded. Produces `report.md`, `report.json`, and
//! page-1 (plus page-2 when multi-page) PNG renders inside `out_dir`.

use ralvah_office::{
    convert_pdf_for_edit, load_editable_document, office_to_pdf, pdf_to_pdfa, EditableDocument,
    PdfExportTarget,
};
use ralvah_pdf::layout::extract_pdf_visual_document;
use ralvah_pdf::{
    add_signature, bind_pdfium, pdf_info, pdf_to_images, compress_pdf, ImageOutputFormat,
};
use std::collections::HashSet;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::time::Instant;

fn slugify(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_underscore = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "doc".to_string()
    } else if trimmed.len() > 48 {
        trimmed[..48].trim_end_matches('_').to_string()
    } else {
        trimmed.to_string()
    }
}

fn json_esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn extract_pdf_text_and_dims(path: &Path) -> Result<(usize, f32, f32, String), String> {
    let pdfium = bind_pdfium().map_err(|e| e.to_string())?;
    let doc = pdfium
        .load_pdf_from_file(path, None)
        .map_err(|e| e.to_string())?;
    let count = doc.pages().len() as usize;
    let (w_pt, h_pt) = if count > 0 {
        doc.pages()
            .get(0)
            .map(|p| (p.width().value, p.height().value))
            .unwrap_or((0.0, 0.0))
    } else {
        (0.0, 0.0)
    };
    let mut full = String::new();
    for i in 0..count {
        if let Ok(p) = doc.pages().get(i as i32) {
            if let Ok(t) = p.text() {
                full.push('\n');
                full.push_str(&t.all());
            }
        }
    }
    Ok((count, w_pt, h_pt, full))
}

fn tokenize(s: &str) -> HashSet<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .map(|t| t.to_lowercase())
        .filter(|t| t.chars().count() >= 3)
        .collect()
}

fn token_retention(orig: &str, converted: &str) -> (usize, usize, f32) {
    let t1 = tokenize(orig);
    let t2 = tokenize(converted);
    if t1.is_empty() {
        return (0, 0, 100.0);
    }
    let kept = t1.iter().filter(|tok| t2.contains(*tok)).count();
    (kept, t1.len(), (kept as f32 / t1.len() as f32) * 100.0)
}

fn render_preview_pages(pdf: &Path, out_dir: &Path, tag: &str) {
    let tmp = out_dir.join("_renders").join(tag);
    let _ = fs::create_dir_all(&tmp);
    if let Ok(paths) = pdf_to_images(pdf, &tmp, ImageOutputFormat::Png, 110) {
        if let Some(first) = paths.first() {
            let _ = fs::copy(first, out_dir.join(format!("{tag}_p1.png")));
        }
        if let Some(second) = paths.get(1) {
            let _ = fs::copy(second, out_dir.join(format!("{tag}_p2.png")));
        }
    }
    let _ = fs::remove_dir_all(&tmp);
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let docs_arg = args
        .get(1)
        .cloned()
        .or_else(|| env::var("RALVAH_BENCH_DIR").ok());
    let Some(docs_dir_str) = docs_arg else {
        eprintln!(
            "Usage: cargo run --release --manifest-path ralvah-lib/Cargo.toml -p ralvah-office --example fidelity_bench -- <docs_dir> [out_dir]"
        );
        eprintln!("   or set RALVAH_BENCH_DIR and optionally RALVAH_BENCH_OUT.");
        process::exit(2);
    };

    let docs_dir = PathBuf::from(&docs_dir_str);
    if !docs_dir.is_dir() {
        eprintln!("Benchmark docs directory does not exist: {}", docs_dir.display());
        process::exit(2);
    }

    let out_dir = args
        .get(2)
        .cloned()
        .or_else(|| env::var("RALVAH_BENCH_OUT").ok())
        .map(PathBuf::from)
        .unwrap_or_else(|| env::temp_dir().join("ralvah_fidelity_bench_out"));

    if let Err(e) = fs::create_dir_all(&out_dir) {
        eprintln!("Failed to create output dir '{}': {e}", out_dir.display());
        process::exit(1);
    }

    let mut files: Vec<PathBuf> = fs::read_dir(&docs_dir)
        .expect("read docs_dir")
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.is_file())
        .collect();
    files.sort_by(|a, b| {
        a.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase()
            .cmp(
                &b.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_lowercase(),
            )
    });

    let mut pdf_files = Vec::new();
    let mut office_files = Vec::new();
    let mut signature_png: Option<PathBuf> = None;

    for p in files {
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let name_lower = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "pdf" => pdf_files.push(p),
            "docx" | "odt" | "rtf" | "xlsx" | "pptx" => office_files.push(p),
            "png" if signature_png.is_none()
                && (name_lower.contains("firma") || name_lower.contains("sign")) =>
            {
                signature_png = Some(p);
            }
            _ => {}
        }
    }

    let mut md = String::new();
    let mut json_entries: Vec<String> = Vec::new();
    let mut compress_regressions = 0usize;

    md.push_str("# Ralvah Real-World Fidelity Benchmark\n\n");
    md.push_str(&format!(
        "- PDFs tested: {}\n- Office files tested: {}\n\n",
        pdf_files.len(),
        office_files.len()
    ));

    // 1. PDF -> DOCX -> PDF (+ PPTX if landscape, XLSX if tables, compression check)
    println!("=== PDF ROUNDTRIP BENCHMARK ({} files) ===", pdf_files.len());
    md.push_str("## 1. PDF Roundtrip (`PDF -> DOCX -> PDF`)\n\n");
    md.push_str("| File | Pages | DOCX B | RT PDF B | PDF->DOCX ms | DOCX->PDF ms | Tokens | Compress |\n");
    md.push_str("| --- | --- | ---: | ---: | ---: | ---: | ---: | --- |\n");

    let mut pptx_rows = String::new();
    let mut xlsx_rows = String::new();

    for src in &pdf_files {
        let fname = src.file_name().unwrap_or_default().to_string_lossy().to_string();
        let stem = src.file_stem().unwrap_or_default().to_string_lossy().to_string();
        let tag = slugify(&stem);

        let info = match pdf_info(src) {
            Ok(i) => i,
            Err(e) => {
                println!("  [ERR info] {fname}: {e}");
                md.push_str(&format!("| `{fname}` | ERR: {e} | - | - | - | - | - | - |\n"));
                continue;
            }
        };
        let (orig_pages, w_pt, h_pt, orig_text) = match extract_pdf_text_and_dims(src) {
            Ok(v) => v,
            Err(e) => {
                println!("  [ERR text] {fname}: {e}");
                md.push_str(&format!("| `{fname}` | ERR: {e} | - | - | - | - | - | - |\n"));
                continue;
            }
        };
        render_preview_pages(src, &out_dir, &format!("{tag}_orig"));

        // Compression check (monotonic invariant: compressed_bytes <= original_bytes)
        let comp_out = out_dir.join(format!("{tag}_compressed.pdf"));
        let (comp_str, comp_orig_b, comp_new_b) = match compress_pdf(src, &comp_out, 65, 150) {
            Ok(res) => {
                if res.compressed_bytes > res.original_bytes {
                    compress_regressions += 1;
                }
                let saved_pct = if res.original_bytes > 0 {
                    (1.0 - (res.compressed_bytes as f64 / res.original_bytes as f64)) * 100.0
                } else {
                    0.0
                };
                (
                    format!("{} -> {} ({saved_pct:.1}%)", res.original_bytes, res.compressed_bytes),
                    res.original_bytes,
                    res.compressed_bytes,
                )
            }
            Err(e) => (format!("ERR: {e}"), info.file_size, 0),
        };

        // PDF -> DOCX -> PDF
        let docx_out = out_dir.join(format!("{tag}.docx"));
        let pdf_out = out_dir.join(format!("{tag}_rt.pdf"));
        let t0 = Instant::now();
        let res_docx = convert_pdf_for_edit(src, PdfExportTarget::Docx, Some(&docx_out));
        let dt_docx = t0.elapsed().as_millis();

        let (mut rt_pages, mut docx_sz, mut rt_sz, mut dt_pdf, mut kept, mut total, mut pct) =
            (0usize, 0u64, 0u64, 0u128, 0usize, 0usize, 0.0f32);
        let mut status_ok = false;

        match res_docx {
            Ok(_) => {
                docx_sz = fs::metadata(&docx_out).map(|m| m.len()).unwrap_or(0);
                let t1 = Instant::now();
                match office_to_pdf(&docx_out, Some(&pdf_out)) {
                    Ok(_) => {
                        dt_pdf = t1.elapsed().as_millis();
                        rt_sz = fs::metadata(&pdf_out).map(|m| m.len()).unwrap_or(0);
                        let (rp, _, rtxt) = extract_pdf_text_and_dims(&pdf_out)
                            .map(|(c, _, _, t)| (c, 0.0, t))
                            .unwrap_or((0, 0.0, String::new()));
                        rt_pages = rp;
                        (kept, total, pct) = token_retention(&orig_text, &rtxt);
                        render_preview_pages(&pdf_out, &out_dir, &format!("{tag}_rt"));
                        status_ok = true;
                        println!(
                            "  [{tag}] {orig_pages}->{rt_pages}p | docx={docx_sz} B ({dt_docx}ms) | pdf={rt_sz} B ({dt_pdf}ms) | tok={kept}/{total} ({pct:.1}%) | comp={comp_str}"
                        );
                        md.push_str(&format!(
                            "| `{fname}` | {orig_pages} -> {rt_pages} | {docx_sz} | {rt_sz} | {dt_docx} | {dt_pdf} | {kept}/{total} ({pct:.1}%) | {comp_str} |\n"
                        ));
                    }
                    Err(e) => {
                        println!("  [{tag}] DOCX->PDF ERR: {e}");
                        md.push_str(&format!(
                            "| `{fname}` | {orig_pages} -> ERR | {docx_sz} | - | {dt_docx} | - | - | {comp_str} |\n"
                        ));
                    }
                }
            }
            Err(e) => {
                println!("  [{tag}] PDF->DOCX ERR: {e}");
                md.push_str(&format!(
                    "| `{fname}` | {orig_pages} -> ERR | - | - | {dt_docx} | - | - | {comp_str} |\n"
                ));
            }
        }

        // Landscape PDFs -> also benchmark PDF -> PPTX -> PDF
        let mut pptx_json = String::from("null");
        if w_pt > h_pt {
            let pptx_out = out_dir.join(format!("{tag}.pptx"));
            let pptx_pdf = out_dir.join(format!("{tag}_pptx_rt.pdf"));
            let tp0 = Instant::now();
            if convert_pdf_for_edit(src, PdfExportTarget::Pptx, Some(&pptx_out)).is_ok() {
                let dtp1 = tp0.elapsed().as_millis();
                let pptx_sz = fs::metadata(&pptx_out).map(|m| m.len()).unwrap_or(0);
                let tp1 = Instant::now();
                if office_to_pdf(&pptx_out, Some(&pptx_pdf)).is_ok() {
                    let dtp2 = tp1.elapsed().as_millis();
                    let (ppages, _, _, ptxt) =
                        extract_pdf_text_and_dims(&pptx_pdf).unwrap_or((0, 0.0, 0.0, String::new()));
                    let (pk, pt, ppct) = token_retention(&orig_text, &ptxt);
                    render_preview_pages(&pptx_pdf, &out_dir, &format!("{tag}_pptx_rt"));
                    println!(
                        "    [PPTX {tag}] {orig_pages}->{ppages}p | pptx={pptx_sz} B ({dtp1}ms) | pdf={dtp2}ms | tok={pk}/{pt} ({ppct:.1}%)"
                    );
                    let _ = writeln!(
                        pptx_rows,
                        "| `{fname}` | {orig_pages} -> {ppages} | {pptx_sz} | {dtp1} | {dtp2} | {pk}/{pt} ({ppct:.1}%) |"
                    );
                    pptx_json = format!(
                        "{{\"bytes\":{pptx_sz},\"pages\":{ppages},\"pdf_to_pptx_ms\":{dtp1},\"pptx_to_pdf_ms\":{dtp2},\"tokens_kept\":{pk},\"tokens_total\":{pt},\"token_pct\":{ppct:.2}}}"
                    );
                }
            }
        }

        // If visual doc contains tables -> also benchmark PDF -> XLSX
        let has_tables = extract_pdf_visual_document(src)
            .map(|v| v.pages.iter().any(|p| !p.tables.is_empty()))
            .unwrap_or(false);
        let mut xlsx_json = String::from("null");
        if has_tables {
            let xlsx_out = out_dir.join(format!("{tag}.xlsx"));
            let tx0 = Instant::now();
            if convert_pdf_for_edit(src, PdfExportTarget::Xlsx, Some(&xlsx_out)).is_ok() {
                let dtx = tx0.elapsed().as_millis();
                let xsz = fs::metadata(&xlsx_out).map(|m| m.len()).unwrap_or(0);
                if let Ok(EditableDocument::Spreadsheet { sheets, .. }) =
                    load_editable_document(&xlsx_out)
                {
                    let total_rows: usize = sheets.iter().map(|s| s.rows.len()).sum();
                    println!(
                        "    [XLSX {tag}] {dtx}ms | {xsz} B | {} sheets, {total_rows} rows",
                        sheets.len()
                    );
                    let _ = writeln!(
                        xlsx_rows,
                        "| `{fname}` | {xsz} | {dtx} | {} | {total_rows} |",
                        sheets.len()
                    );
                    xlsx_json = format!(
                        "{{\"bytes\":{xsz},\"ms\":{dtx},\"sheets\":{},\"rows\":{total_rows}}}",
                        sheets.len()
                    );
                }
            }
        }

        json_entries.push(format!(
            "    {{\"kind\":\"pdf\",\"file\":\"{}\",\"tag\":\"{tag}\",\"ok\":{status_ok},\"orig_pages\":{orig_pages},\"rt_pages\":{rt_pages},\"orig_bytes\":{},\"docx_bytes\":{docx_sz},\"rt_pdf_bytes\":{rt_sz},\"pdf_to_docx_ms\":{dt_docx},\"docx_to_pdf_ms\":{dt_pdf},\"tokens_kept\":{kept},\"tokens_total\":{total},\"token_pct\":{pct:.2},\"compress_orig_bytes\":{comp_orig_b},\"compress_new_bytes\":{comp_new_b},\"pptx\":{pptx_json},\"xlsx\":{xlsx_json}}}",
            json_esc(&fname),
            info.file_size
        ));
    }

    if !pptx_rows.is_empty() {
        md.push_str("\n## 2. Landscape `PDF -> PPTX -> PDF`\n\n");
        md.push_str("| File | Pages | PPTX B | PDF->PPTX ms | PPTX->PDF ms | Tokens |\n");
        md.push_str("| --- | --- | ---: | ---: | ---: | ---: |\n");
        md.push_str(&pptx_rows);
    }

    if !xlsx_rows.is_empty() {
        md.push_str("\n## 3. Tabular `PDF -> XLSX`\n\n");
        md.push_str("| File | XLSX B | ms | Sheets | Total Rows |\n");
        md.push_str("| --- | ---: | ---: | ---: | ---: |\n");
        md.push_str(&xlsx_rows);
    }

    // 2. Office -> PDF (+ PDF/A-2b check on first multi-page DOCX)
    println!("\n=== OFFICE -> PDF BENCHMARK ({} files) ===", office_files.len());
    md.push_str("\n## 4. Office -> PDF\n\n");
    md.push_str("| File | Pages | PDF B | ms | Tokens vs plain_text | PDF/A-2b |\n");
    md.push_str("| --- | ---: | ---: | ---: | ---: | --- |\n");

    let mut did_pdfa = false;
    for src in &office_files {
        let fname = src.file_name().unwrap_or_default().to_string_lossy().to_string();
        let stem = src.file_stem().unwrap_or_default().to_string_lossy().to_string();
        let ext = src
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let tag = format!("{}_{}", slugify(&stem), ext);

        let plain = match load_editable_document(src) {
            Ok(EditableDocument::RichText { plain_text, .. }) => plain_text,
            Ok(EditableDocument::Spreadsheet { sheets, .. }) => sheets
                .iter()
                .flat_map(|s| s.rows.iter().flatten().map(|c| c.as_str()))
                .collect::<Vec<_>>()
                .join(" "),
            Ok(EditableDocument::Presentation { slides, .. }) => slides
                .iter()
                .map(|s| format!("{} {}", s.title, s.body))
                .collect::<Vec<_>>()
                .join(" "),
            Err(e) => {
                println!("  [{tag}] load ERR: {e}");
                md.push_str(&format!("| `{fname}` | ERR: {e} | - | - | - | - |\n"));
                continue;
            }
        };

        let pdf_out = out_dir.join(format!("{tag}.pdf"));
        let t0 = Instant::now();
        match office_to_pdf(src, Some(&pdf_out)) {
            Ok(_) => {
                let dt = t0.elapsed().as_millis();
                let sz = fs::metadata(&pdf_out).map(|m| m.len()).unwrap_or(0);
                let (pages, _, _, ptxt) =
                    extract_pdf_text_and_dims(&pdf_out).unwrap_or((0, 0.0, 0.0, String::new()));
                let (kept, total, pct) = token_retention(&plain, &ptxt);
                render_preview_pages(&pdf_out, &out_dir, &tag);

                let mut pdfa_str = String::from("-");
                if !did_pdfa && ext == "docx" && pages >= 2 {
                    did_pdfa = true;
                    let pdfa_out = out_dir.join(format!("{tag}_pdfa.pdf"));
                    let ta = Instant::now();
                    match pdf_to_pdfa(src, &pdfa_out) {
                        Ok(_) => {
                            let raw = String::from_utf8_lossy(
                                &fs::read(&pdfa_out).unwrap_or_default(),
                            )
                            .into_owned();
                            let p2 = raw.contains("pdfaid:part>2<")
                                || raw.contains("pdfaid:part=\"2\"");
                            let cb = raw.contains("pdfaid:conformance>B<")
                                || raw.contains("pdfaid:conformance=\"B\"");
                            let asz = fs::metadata(&pdfa_out).map(|m| m.len()).unwrap_or(0);
                            pdfa_str = format!(
                                "ok ({}ms, {asz} B, part2={p2}, confB={cb})",
                                ta.elapsed().as_millis()
                            );
                        }
                        Err(e) => pdfa_str = format!("ERR: {e}"),
                    }
                }

                println!(
                    "  [{tag}] {pages}p | {sz} B ({dt}ms) | tok={kept}/{total} ({pct:.1}%) | pdfa={pdfa_str}"
                );
                md.push_str(&format!(
                    "| `{fname}` | {pages} | {sz} | {dt} | {kept}/{total} ({pct:.1}%) | {pdfa_str} |\n"
                ));
                json_entries.push(format!(
                    "    {{\"kind\":\"office\",\"file\":\"{}\",\"tag\":\"{tag}\",\"ok\":true,\"pages\":{pages},\"pdf_bytes\":{sz},\"ms\":{dt},\"tokens_kept\":{kept},\"tokens_total\":{total},\"token_pct\":{pct:.2},\"pdfa\":\"{}\"}}",
                    json_esc(&fname),
                    json_esc(&pdfa_str)
                ));
            }
            Err(e) => {
                println!("  [{tag}] office_to_pdf ERR: {e}");
                md.push_str(&format!("| `{fname}` | ERR: {e} | - | - | - | - |\n"));
            }
        }
    }

    // 3. Signature op check if both a PDF and a signature PNG exist
    if let (Some(sig), Some(pdf)) = (signature_png.as_ref(), pdf_files.first()) {
        let signed = out_dir.join("signed_sample.pdf");
        let t0 = Instant::now();
        match add_signature(pdf, &signed, sig, 1, 75.0, 85.0, 22.0) {
            Ok(_) => {
                let dt = t0.elapsed().as_millis();
                render_preview_pages(&signed, &out_dir, "signed_sample");
                md.push_str(&format!(
                    "\n## 5. Signature Overlay\n\n- `{}` on `{}`: OK ({dt} ms)\n",
                    sig.file_name().unwrap_or_default().to_string_lossy(),
                    pdf.file_name().unwrap_or_default().to_string_lossy()
                ));
                println!("\n[SIGNATURE] OK in {dt} ms");
            }
            Err(e) => {
                md.push_str(&format!("\n## 5. Signature Overlay\n\n- ERR: {e}\n"));
                println!("\n[SIGNATURE] ERR: {e}");
            }
        }
    }

    let report_md = out_dir.join("report.md");
    let report_json = out_dir.join("report.json");
    fs::write(&report_md, &md).expect("write report.md");
    let json = format!(
        "{{\n  \"compress_regressions\": {compress_regressions},\n  \"entries\": [\n{}\n  ]\n}}\n",
        json_entries.join(",\n")
    );
    fs::write(&report_json, &json).expect("write report.json");

    println!("\nReport saved to:\n  {}\n  {}", report_md.display(), report_json.display());
    if compress_regressions > 0 {
        eprintln!("FAIL: {compress_regressions} PDF(s) grew during compression!");
        process::exit(1);
    }
}
