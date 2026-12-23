//! Search passages for PDFs and images.

use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

// A short UTF-8 byte budget leaves room for all supported embedding models.
const CHUNK_BYTES: usize = 240;

#[derive(Clone, Copy)]
pub enum SourceKind {
    Pdf,
    ImageOcr,
    Text,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::ImageOcr => "image_ocr",
            Self::Text => "text",
        }
    }
}

pub fn plain_text_chunks(bytes: &[u8]) -> anyhow::Result<Vec<Chunk>> {
    // Keep each field note cheap to index, even with the smallest model.
    anyhow::ensure!(bytes.len() <= 128 * 1024, "text note exceeds 128 KiB");
    let text = std::str::from_utf8(bytes)?;
    anyhow::ensure!(!text.contains('\0'), "text note contains a NUL byte");
    let mut chunks = Vec::new();
    append_chunks(
        &mut chunks,
        text.strip_prefix('\u{feff}').unwrap_or(text),
        None,
        false,
    );
    Ok(chunks)
}

pub struct Chunk {
    pub page: Option<i32>,
    pub text: String,
    pub is_ocr: bool,
}

/// Split one page or image at word boundaries whenever possible.
pub fn append_chunks(chunks: &mut Vec<Chunk>, text: &str, page: Option<i32>, is_ocr: bool) {
    let make_chunk = |text| Chunk { page, text, is_ocr };
    let mut passage = String::new();
    for word in text.split_whitespace() {
        if !passage.is_empty() && passage.len() + 1 + word.len() > CHUNK_BYTES {
            chunks.push(make_chunk(std::mem::take(&mut passage)));
        }
        // An unusually long URL or word still has to fit the input budget.
        let mut remaining = word;
        while remaining.len() > CHUNK_BYTES {
            let end = remaining.floor_char_boundary(CHUNK_BYTES);
            chunks.push(make_chunk(remaining[..end].to_owned()));
            remaining = &remaining[end..];
        }
        if !passage.is_empty() {
            passage.push(' ');
        }
        passage.push_str(remaining);
    }
    if !passage.is_empty() {
        chunks.push(make_chunk(passage));
    }
}

/// Write a complete set of passages within the caller's transaction.
/// Unchanged rows keep their IDs and embeddings when an attachment is indexed again.
pub async fn save_chunks(
    connection: &mut PgConnection,
    artifact_id: Uuid,
    attachment_id: Uuid,
    source_kind: &str,
    chunks: &[Chunk],
    caption_hash: Option<&str>,
) -> anyhow::Result<u64> {
    let pages: Vec<_> = chunks.iter().map(|chunk| chunk.page).collect();
    let texts: Vec<_> = chunks.iter().map(|chunk| chunk.text.as_str()).collect();
    let ocr: Vec<_> = chunks.iter().map(|chunk| chunk.is_ocr).collect();
    let hashes: Vec<_> = chunks
        .iter()
        .map(|chunk| format!("{:x}", Sha256::digest(chunk.text.as_bytes())))
        .collect();
    let written = sqlx::query(
        r#"
        INSERT INTO search_documents
            (artifact_id, attachment_id, source_kind, chunk_index, page_number, content, content_hash, is_ocr, caption_hash)
        SELECT $1, $2, $3, (position - 1)::int, page, content, hash, is_ocr, $8
        FROM unnest($4::int[], $5::text[], $6::text[], $7::bool[])
             WITH ORDINALITY AS c(page, content, hash, is_ocr, position)
        ON CONFLICT (artifact_id, attachment_id, source_kind, chunk_index) DO UPDATE
        SET page_number = EXCLUDED.page_number, content = EXCLUDED.content,
            content_hash = EXCLUDED.content_hash, is_ocr = EXCLUDED.is_ocr,
            caption_hash = EXCLUDED.caption_hash
        WHERE search_documents.content_hash <> EXCLUDED.content_hash
           OR search_documents.page_number IS DISTINCT FROM EXCLUDED.page_number
           OR search_documents.is_ocr <> EXCLUDED.is_ocr
           OR search_documents.caption_hash IS DISTINCT FROM EXCLUDED.caption_hash
        "#,
    )
    .bind(artifact_id)
    .bind(attachment_id)
    .bind(source_kind)
    .bind(&pages)
    .bind(&texts)
    .bind(&hashes)
    .bind(&ocr)
    .bind(caption_hash)
    .execute(&mut *connection)
    .await?
    .rows_affected();
    let removed = sqlx::query(
        "DELETE FROM search_documents WHERE artifact_id = $1 AND attachment_id = $2
           AND source_kind = $3 AND chunk_index >= $4",
    )
    .bind(artifact_id)
    .bind(attachment_id)
    .bind(source_kind)
    .bind(chunks.len() as i32)
    .execute(&mut *connection)
    .await?
    .rows_affected();
    Ok(written + removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_notes_accept_utf8_bom_and_reject_binary_or_oversized_inputs() {
        let note = plain_text_chunks("\u{feff}École\r\nRoof runoff".as_bytes()).unwrap();
        assert_eq!(note[0].text, "École Roof runoff");
        assert!(!note[0].is_ocr);
        assert!(note[0].page.is_none());
        assert!(plain_text_chunks(b" \r\n ").unwrap().is_empty());
        assert!(plain_text_chunks(b"a\0b").is_err());
        assert!(plain_text_chunks(&[0xff]).is_err());
        assert!(plain_text_chunks(&vec![b'a'; 128 * 1024 + 1]).is_err());
    }

    #[test]
    fn preserves_utf8_and_marks_the_origin_of_each_passage() {
        let mut chunks = Vec::new();
        append_chunks(
            &mut chunks,
            &format!("{} answer", "é".repeat(240)),
            Some(3),
            true,
        );
        assert_eq!(chunks.len(), 3);
        assert!(chunks
            .iter()
            .all(|chunk| chunk.page == Some(3) && chunk.is_ocr));
        assert!(chunks.iter().all(|chunk| chunk.text.len() <= CHUNK_BYTES));
        assert_eq!(chunks[2].text, "answer");
        append_chunks(&mut chunks, "image   label", None, true);
        assert_eq!(chunks[3].text, "image label");
        assert_eq!(chunks[3].page, None);
    }
}
