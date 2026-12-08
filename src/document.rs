use std::{
    fs,
    io::{Cursor, Read, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use zip::ZipArchive;

pub fn kind(url: &str, content_type: Option<&str>) -> Option<DocumentKind> {
    let mime = content_type
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let path = url.split('?').next().unwrap_or(url).to_ascii_lowercase();

    if mime == "application/pdf" || path.ends_with(".pdf") {
        Some(DocumentKind::Pdf)
    } else if mime == "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        || path.ends_with(".docx")
    {
        Some(DocumentKind::Docx)
    } else if mime == "application/msword" || path.ends_with(".doc") {
        Some(DocumentKind::Doc)
    } else if matches!(
        mime.as_str(),
        "image/png" | "image/jpeg" | "image/tiff" | "image/webp" | "image/bmp"
    ) || path.ends_with(".png")
        || path.ends_with(".jpg")
        || path.ends_with(".jpeg")
        || path.ends_with(".tif")
        || path.ends_with(".tiff")
        || path.ends_with(".webp")
        || path.ends_with(".bmp")
    {
        Some(DocumentKind::Image)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentKind {
    Pdf,
    Docx,
    Doc,
    Image,
}

pub fn extract_pdf(bytes: &[u8], ocr: bool) -> Result<String> {
    let text = match extract_embedded_pdf_text(bytes) {
        Ok(text) => text.replace('\r', "").trim().to_owned(),
        Err(error) if ocr => {
            tracing::debug!(%error, "embedded PDF text extraction failed; falling back to OCR");
            String::new()
        }
        Err(error) => return Err(error),
    };
    if !text.is_empty() {
        return Ok(text);
    }
    if !ocr {
        return Ok(String::new());
    }

    let dir = temp_dir("extractrs-pdf-ocr");
    fs::write(dir.join("input.pdf"), bytes).context("could not create temporary PDF")?;
    let pages = dir.join("page");
    let rendered = Command::new("pdftoppm")
        .args(["-png", "-r", "150"])
        .arg(dir.join("input.pdf"))
        .arg(&pages)
        .output()
        .context("pdftoppm is required for OCR on scanned PDFs")?;
    if !rendered.status.success() {
        let _ = fs::remove_dir_all(&dir);
        anyhow::bail!(
            "could not render PDF pages for OCR: {}",
            String::from_utf8_lossy(&rendered.stderr).trim()
        );
    }
    let ocr_result = tesseract_directory(&dir);
    let _ = fs::remove_dir_all(&dir);
    let ocr_text = ocr_result?;
    if ocr_text.trim().is_empty() {
        if !text.is_empty() {
            Ok(text)
        } else {
            anyhow::bail!("OCR produced no text; install pdftoppm and tesseract")
        }
    } else {
        Ok(ocr_text)
    }
}

fn extract_embedded_pdf_text(bytes: &[u8]) -> Result<String> {
    let mut child = match Command::new("pdftotext")
        .args(["-layout", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return catch_unwind(AssertUnwindSafe(|| pdf_extract::extract_text_from_mem(bytes)))
                .map_err(|_| {
                    anyhow::anyhow!(
                        "PDF text extraction panicked on an unsupported font encoding; install Poppler's pdftotext or rerun with --ocr"
                    )
                })?
                .context("could not extract embedded PDF text");
        }
        Err(error) => return Err(error).context("could not start pdftotext"),
    };
    child
        .stdin
        .take()
        .context("pdftotext did not open standard input")?
        .write_all(bytes)
        .context("could not send PDF data to pdftotext")?;
    let output = child
        .wait_with_output()
        .context("could not read pdftotext output")?;
    anyhow::ensure!(
        output.status.success(),
        "pdftotext failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn extract_docx(bytes: &[u8]) -> Result<String> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).context("invalid DOCX archive")?;
    let mut xml = String::new();
    archive
        .by_name("word/document.xml")
        .context("DOCX is missing word/document.xml")?
        .read_to_string(&mut xml)
        .context("could not read DOCX document.xml")?;

    let mut text = String::new();
    let mut remaining = xml.as_str();
    while let Some(start) = remaining.find('<') {
        text.push_str(&remaining[..start]);
        let Some(end) = remaining[start..].find('>') else {
            break;
        };
        let tag = &remaining[start + 1..start + end];
        let closing = tag.starts_with('/');
        let tag_name = tag
            .trim_start_matches(['/', ' ', '?'])
            .split([' ', '/'])
            .next()
            .unwrap_or_default();
        if !closing && (tag_name.ends_with(":p") || tag_name == "p") {
            text.push('\n');
        }
        remaining = &remaining[start + end + 1..];
    }
    Ok(decode_entities(&text)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n"))
}

pub fn extract_doc(bytes: &[u8]) -> Result<String> {
    let dir = temp_dir("extractrs-doc");
    let input = dir.join("input.doc");
    fs::write(&input, bytes).context("could not create temporary DOC file")?;
    let output = Command::new("libreoffice")
        .args(["--headless", "--convert-to", "txt:Text", "--outdir"])
        .arg(&dir)
        .arg(&input)
        .output()
        .context("libreoffice is required to extract legacy .doc files")?;
    let text_path = dir.join("input.txt");
    let text = if output.status.success() && text_path.exists() {
        fs::read_to_string(&text_path).unwrap_or_default()
    } else {
        String::new()
    };
    let _ = fs::remove_dir_all(&dir);
    anyhow::ensure!(
        !text.trim().is_empty(),
        "could not extract text from the DOC file"
    );
    Ok(text.trim().to_owned())
}

pub fn extract_image(bytes: &[u8], extension: &str) -> Result<String> {
    let dir = temp_dir("extractrs-image");
    let input = dir.join(format!("input.{extension}"));
    fs::write(&input, bytes).context("could not create temporary image")?;
    let text = tesseract_file(&input)?;
    let _ = fs::remove_dir_all(&dir);
    anyhow::ensure!(
        !text.trim().is_empty(),
        "OCR produced no text; install tesseract"
    );
    Ok(text)
}

fn tesseract_directory(dir: &Path) -> Result<String> {
    let mut entries = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("page"))
                && path.extension().is_some_and(|ext| ext == "png")
        })
        .collect::<Vec<_>>();
    entries.sort();
    entries
        .iter()
        .map(|path| tesseract_file(path))
        .collect::<Result<Vec<_>>>()
        .map(|pages| {
            pages
                .into_iter()
                .filter(|text| !text.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        })
}

fn tesseract_file(path: &Path) -> Result<String> {
    let output = Command::new("tesseract")
        .arg(path)
        .arg("stdout")
        .arg("-l")
        .arg("nep+eng")
        .output()
        .context("tesseract is required for OCR; install Tesseract with Nepali (nep) and English (eng) language data")?;
    anyhow::ensure!(
        output.status.success(),
        "Tesseract OCR failed (ensure nep and eng language data are installed): {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn temp_dir(prefix: &str) -> std::path::PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nonce}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    dir
}

fn decode_entities(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}
