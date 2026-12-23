//! Recover native and scanned PDF text while preserving original page numbers.

use std::time::Duration;

use tokio::time::{timeout_at, Instant};

use crate::attachment_text::{append_chunks, Chunk};
use crate::ocr;

const PAGE_LIMIT: usize = 50;
const OCR_BUDGET: Duration = Duration::from_secs(20);

pub struct Extraction {
    pub chunks: Vec<Chunk>,
    pub incomplete_ocr: bool,
}

pub async fn extract(pdf: &[u8]) -> anyhow::Result<Extraction> {
    // Poppler emits one form feed per physical page, including scanned pages.
    // Its text-stream order keeps fact-sheet labels together across columns.
    let output = ocr::run(
        "pdftotext",
        &[
            "-raw",
            "-l",
            &PAGE_LIMIT.to_string(),
            "-enc",
            "UTF-8",
            "-",
            "-",
        ],
        pdf,
        512 * 1024,
        Duration::from_secs(15),
    )
    .await?;
    let native = String::from_utf8(output)?;
    let deadline = Instant::now() + OCR_BUDGET;
    let mut extraction = Extraction {
        chunks: Vec::new(),
        incomplete_ocr: false,
    };
    for (index, text) in pages(&native).enumerate() {
        let page = index as i32 + 1;
        if text.chars().any(char::is_alphanumeric) {
            append_chunks(&mut extraction.chunks, text, Some(page), false);
        } else if Instant::now() >= deadline {
            extraction.incomplete_ocr = true;
        } else {
            match timeout_at(deadline, ocr::pdf_page(pdf, page)).await {
                Ok(Ok(text)) => append_chunks(&mut extraction.chunks, &text, Some(page), true),
                Ok(Err(error)) => {
                    tracing::warn!(page, %error, "skipped PDF page OCR");
                    extraction.incomplete_ocr = true;
                }
                Err(_) => extraction.incomplete_ocr = true,
            }
        }
    }
    Ok(extraction)
}

fn pages(text: &str) -> impl Iterator<Item = &str> {
    // The final form feed ends the last page. It does not start a new one.
    text.strip_suffix('\x0c')
        .unwrap_or(text)
        .split('\x0c')
        .take(PAGE_LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_blank_pages_without_inventing_a_trailing_page() {
        let pages: Vec<_> = pages(" first page\x0c\x0cthird page\x0c\x0c").collect();
        assert_eq!(pages, [" first page", "", "third page", ""]);
    }
}
