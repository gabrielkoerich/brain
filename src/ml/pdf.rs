use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::config::Extract;
use crate::ml::image;

// Pages with fewer alphanumeric characters than this are scans and go to OCR
const MIN_TEXT_CHARS: usize = 20;
const OCR_DPI: &str = "150";

/**
 * Extract a PDF to markdown with one `## Page N` section per page.
 * `pdf_extractor = "docling"` in `[extract]` uses docling for the whole file, anything else uses
 * `pdftotext` and sends the pages that have no text layer through the image model. An OCR
 * failure fails the whole file, so the PDF stays in inbox and is retried
 **/
pub(crate) fn extract(path: &Path, config: &Extract) -> Result<String> {
    if config.docling() {
        return docling_markdown(path);
    }

    let text = pdftotext(path)?;
    let mut pages: Vec<&str> = text.split('\x0c').collect();
    if pages.last().is_some_and(|last| last.trim().is_empty()) {
        pages.pop();
    }

    let mut out = String::new();
    for (i, page) in pages.iter().enumerate() {
        let n = i + 1;
        let mut body = page.trim().to_string();
        if alnum_count(&body) < MIN_TEXT_CHARS {
            body = ocr_page(path, n, config).with_context(|| format!("ocr page {n}"))?;
        }
        let _ = write!(out, "## Page {n}\n\n{body}\n\n");
    }
    if out.is_empty() {
        bail!("no pages in {}", path.display());
    }
    Ok(out)
}

fn alnum_count(text: &str) -> usize {
    text.chars().filter(|c| c.is_alphanumeric()).count()
}

fn run(cmd: &mut Command, name: &str) -> Result<Vec<u8>> {
    let output = cmd.output().with_context(|| format!("run {name}"))?;
    if !output.status.success() {
        bail!(
            "{name} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn pdftotext(path: &Path) -> Result<String> {
    let out = run(
        Command::new("pdftotext").arg("-layout").arg(path).arg("-"),
        "pdftotext",
    )?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn ocr_page(path: &Path, page: usize, config: &Extract) -> Result<String> {
    let dir = tempfile::tempdir().context("create temp dir")?;
    let prefix = dir.path().join("page");
    let n = page.to_string();
    run(
        Command::new("pdftoppm")
            .args(["-r", OCR_DPI, "-f", &n, "-l", &n, "-png", "-singlefile"])
            .arg(path)
            .arg(&prefix),
        "pdftoppm",
    )?;
    let png = fs::read(prefix.with_extension("png")).context("read page image")?;
    Ok(image::describe(config, &png)?.text)
}

fn docling_markdown(path: &Path) -> Result<String> {
    let dir = tempfile::tempdir().context("create temp dir")?;
    run(
        Command::new("docling")
            .args(["--to", "md", "--output"])
            .arg(dir.path())
            .arg(path),
        "docling",
    )?;
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("doc");
    let md = dir.path().join(format!("{stem}.md"));
    fs::read_to_string(&md).with_context(|| format!("read {}", md.display()))
}
