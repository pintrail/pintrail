//! Index or refresh the text of attachments without rerunning media processing.

use anyhow::Context;
use pintrail_storage::Storage;
use sqlx::PgPool;
use uuid::Uuid;

use crate::attachment_text::{self, append_chunks, SourceKind};
use crate::{ocr, pdf_text};

#[derive(sqlx::FromRow)]
struct Attachment {
    id: Uuid,
    artifact_id: Uuid,
    storage_key: String,
}

enum Outcome {
    Indexed,
    NoText,
    Skipped,
}

pub async fn run(
    db: &PgPool,
    storage: &Storage,
    kind: SourceKind,
    refresh: bool,
) -> anyhow::Result<()> {
    let (media_kind, label) = match kind {
        SourceKind::Pdf => ("pdf", "PDF"),
        SourceKind::ImageOcr => ("image", "Image"),
        SourceKind::Text => ("text", "Text"),
    };
    let mut after: Option<Uuid> = None;
    let mut indexed = 0;
    let mut no_text = 0;
    let mut skipped = 0;
    let mut failed = 0;
    loop {
        // Move past every attempted ID so that a blank or broken PDF cannot
        // keep the command on the same batch.
        let batch = sqlx::query_as::<_, Attachment>(
            r#"
            SELECT f.id, f.artifact_id,
                   CASE WHEN f.kind = 'image' THEN f.processed_storage_key ELSE f.original_storage_key END AS storage_key
            FROM attachments f JOIN artifacts a ON a.id = f.artifact_id
            WHERE f.kind = $2::text::attachment_kind AND f.status = 'processed' AND a.deleted_at IS NULL
              AND (f.kind <> 'image' OR f.processed_storage_key IS NOT NULL)
              AND ($1::uuid IS NULL OR f.id > $1)
              AND ($4 OR NOT EXISTS (
                  SELECT 1 FROM search_documents d
                  WHERE d.artifact_id = f.artifact_id AND d.attachment_id = f.id AND d.source_kind = $3
              ))
            ORDER BY f.id
            LIMIT 50
            "#,
        )
        .bind(after)
        .bind(media_kind)
        .bind(kind.as_str())
        .bind(refresh)
        .fetch_all(db)
        .await?;
        let Some(last) = batch.last() else {
            break;
        };
        after = Some(last.id);
        for attachment in batch {
            match index_attachment(db, storage, &attachment, kind, refresh).await {
                Ok(Outcome::Indexed) => indexed += 1,
                Ok(Outcome::NoText) => no_text += 1,
                Ok(Outcome::Skipped) => skipped += 1,
                Err(err) => {
                    failed += 1;
                    tracing::warn!(attachment_id = %attachment.id, error = %err, "attachment backfill failed");
                }
            }
        }
    }

    println!("{label} backfill: indexed {indexed}, no text recovered {no_text}, skipped {skipped}, failed {failed}.");
    anyhow::ensure!(
        failed == 0,
        "{failed} attachments could not be indexed; rerun to retry"
    );
    Ok(())
}

async fn index_attachment(
    db: &PgPool,
    storage: &Storage,
    attachment: &Attachment,
    kind: SourceKind,
    refresh: bool,
) -> anyhow::Result<Outcome> {
    // Read and parse outside the transaction. Only the final database write
    // needs to lock the attachment.
    let bytes = storage
        .get(&attachment.storage_key)
        .await
        .context("read attachment for text indexing")?;
    let chunks = match kind {
        SourceKind::Pdf => {
            let extraction = pdf_text::extract(&bytes).await?;
            anyhow::ensure!(!extraction.incomplete_ocr, "PDF OCR was incomplete");
            extraction.chunks
        }
        SourceKind::ImageOcr => {
            let text = ocr::image(&bytes).await?;
            let mut chunks = Vec::new();
            append_chunks(&mut chunks, &text, None, true);
            chunks
        }
        SourceKind::Text => attachment_text::plain_text_chunks(&bytes)?,
    };
    if chunks.is_empty() && !refresh {
        return Ok(Outcome::NoText);
    }

    let mut tx = db.begin().await?;
    let current: Option<Uuid> = sqlx::query_scalar(
        "SELECT f.id
         FROM attachments f JOIN artifacts a ON a.id = f.artifact_id
         WHERE f.id = $1 AND f.artifact_id = $2
           AND (CASE WHEN f.kind = 'image' THEN f.processed_storage_key ELSE f.original_storage_key END) = $3
           AND f.status = 'processed' AND a.deleted_at IS NULL
         FOR UPDATE OF f",
    )
    .bind(attachment.id)
    .bind(attachment.artifact_id)
    .bind(&attachment.storage_key)
    .fetch_optional(&mut *tx)
    .await?;
    if current.is_none() {
        return Ok(Outcome::Skipped);
    }

    // Another worker may have saved passages while we were reading the PDF.
    // Check again after acquiring the lock so we see its committed rows.
    let already_indexed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM search_documents
         WHERE artifact_id = $1 AND attachment_id = $2 AND source_kind = $3)",
    )
    .bind(attachment.artifact_id)
    .bind(attachment.id)
    .bind(kind.as_str())
    .fetch_one(&mut *tx)
    .await?;
    if already_indexed && !refresh {
        return Ok(Outcome::Skipped);
    }

    attachment_text::save_chunks(
        &mut tx,
        attachment.artifact_id,
        attachment.id,
        kind.as_str(),
        &chunks,
        None,
    )
    .await?;
    tx.commit().await?;
    tracing::info!(attachment_id = %attachment.id, passages = chunks.len(), "backfilled attachment");
    Ok(if chunks.is_empty() {
        Outcome::NoText
    } else {
        Outcome::Indexed
    })
}
