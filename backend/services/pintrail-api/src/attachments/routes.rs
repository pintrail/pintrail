use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use uuid::Uuid;

use super::mime::{classify, sanitize_filename};
use super::model::{
    Attachment, AttachmentView, ProcessingStatus, UpdateAttachmentRequest, UploadIntentRequest,
};
use crate::authors::extractors::RequireEditor;
use crate::authors::model::Author;
use crate::error::{AppError, AppResult};
use crate::identity::Identity;
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/artifacts/{id}/attachments", get(list_for_artifact_route))
        .route(
            "/artifacts/{id}/attachments/upload-intent",
            post(upload_intent),
        )
        .route("/attachments/{id}/complete", post(complete_upload))
        .route("/attachments/{id}/pdf/{page}", get(open_pdf_page))
        .route("/attachments/{id}/image", get(open_image_source))
        .route("/attachments/{id}/text", get(open_text_note))
        .route(
            "/attachments/{id}",
            get(detail).patch(update).delete(remove),
        )
}

async fn open_text_note(
    _identity: Identity,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> AppResult<impl IntoResponse> {
    let key: String = sqlx::query_scalar(
        "SELECT f.original_storage_key FROM attachments f
         WHERE f.id = $1 AND f.kind = 'text' AND f.status = 'processed'
           AND f.original_mime_type = 'text/plain' AND artifact_is_published(f.artifact_id)
           AND EXISTS (SELECT 1 FROM search_documents d
                       WHERE d.attachment_id = f.id AND d.source_kind = 'text')",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound("text note"))?;
    let url = state.storage.presigned_get(&key).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Redirect::temporary(&url),
    ))
}

async fn open_image_source(
    _identity: Identity,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> AppResult<impl IntoResponse> {
    let key: String = sqlx::query_scalar(
        "SELECT f.processed_storage_key FROM attachments f
         WHERE f.id = $1 AND f.kind = 'image' AND f.status = 'processed'
           AND f.processed_mime_type = 'image/webp' AND f.processed_storage_key IS NOT NULL
           AND artifact_is_published(f.artifact_id)
           AND EXISTS (SELECT 1 FROM search_documents d
                       WHERE d.attachment_id = f.id
                         AND (d.source_kind = 'image_ocr' OR (d.source_kind = 'image_caption'
                              AND d.caption_hash = search_caption_hash(f.caption))))",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound("image source"))?;
    let url = state.storage.presigned_get(&key).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Redirect::temporary(&url),
    ))
}

/// Open the original file rather than the WebP preview. Issue a fresh signed
/// URL only after checking that this published attachment still has the page.
async fn open_pdf_page(
    _identity: Identity,
    State(state): State<AppState>,
    Path((id, page)): Path<(Uuid, i32)>,
) -> AppResult<impl IntoResponse> {
    let key: String = sqlx::query_scalar(
        "SELECT f.original_storage_key FROM attachments f
         WHERE f.id = $1 AND f.kind = 'pdf' AND f.status = 'processed'
           AND artifact_is_published(f.artifact_id)
           AND EXISTS (SELECT 1 FROM search_documents d
                       WHERE d.attachment_id = f.id AND d.source_kind = 'pdf' AND d.page_number = $2)",
    )
    .bind(id)
    .bind(page)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound("PDF page"))?;
    let url = state.storage.presigned_get(&key).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Redirect::temporary(&format!("{url}#page={page}")),
    ))
}

const SELECT_COLUMNS: &str = r#"
    id, artifact_id, kind, position, caption, original_filename,
    original_mime_type, original_storage_key, status, processed_storage_key,
    processed_mime_type, width, height, duration_seconds, size_bytes,
    error_message, created_at, updated_at
"#;

/// Turns a row into its wire form, minting a presigned URL for whichever
/// object is currently the best one to show.
///
/// Called per attachment because each URL is individually signed. Fine for the
/// handful an artifact carries; if a listing ever spans hundreds, these should
/// be generated concurrently.
async fn to_view(state: &AppState, row: Attachment) -> AppResult<AttachmentView> {
    // Prefer processed output, but fall back to the original so a photo shows
    // up straight after upload rather than as a gap until the worker runs.
    let (key, mime) = match (&row.processed_storage_key, &row.processed_mime_type) {
        (Some(key), Some(mime)) => (Some(key.clone()), mime.clone()),
        _ => match row.status {
            // A pending upload has no bytes yet, and a failed one has nothing
            // worth showing.
            ProcessingStatus::PendingUpload | ProcessingStatus::Failed => {
                (None, row.original_mime_type.clone())
            }
            _ => (
                Some(row.original_storage_key.clone()),
                row.original_mime_type.clone(),
            ),
        },
    };

    let url = match key {
        Some(key) => Some(state.storage.presigned_get(&key).await?),
        None => None,
    };

    Ok(AttachmentView {
        id: row.id,
        artifact_id: row.artifact_id,
        kind: row.kind,
        position: row.position,
        caption: row.caption,
        original_filename: row.original_filename,
        status: row.status,
        mime_type: mime,
        width: row.width,
        height: row.height,
        duration_seconds: row.duration_seconds,
        size_bytes: row.size_bytes,
        error_message: row.error_message,
        url,
        created_at: row.created_at,
    })
}

/// Attachments for one artifact, ready to embed.
///
/// Exposed for `artifacts::routes` so artifact detail can include media
/// without reaching into the `attachments` table itself -- each module owns
/// its own tables (docs/DESIGN.md §2.3).
pub async fn list_for_artifact(
    state: &AppState,
    artifact_id: Uuid,
    include_pending: bool,
) -> AppResult<Vec<AttachmentView>> {
    let rows = sqlx::query_as::<_, Attachment>(&format!(
        r#"
        SELECT {SELECT_COLUMNS}
        FROM attachments
        WHERE artifact_id = $1
          AND ($2 OR status <> 'pending_upload')
        ORDER BY position, created_at
        "#
    ))
    .bind(artifact_id)
    .bind(include_pending)
    .fetch_all(&state.db)
    .await?;

    let mut views = Vec::with_capacity(rows.len());
    for row in rows {
        views.push(to_view(state, row).await?);
    }
    Ok(views)
}

async fn list_for_artifact_route(
    identity: Identity,
    State(state): State<AppState>,
    Path(artifact_id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    crate::artifacts::routes::ensure_visible(&state, &identity, artifact_id).await?;
    // Readers see finished media; authors also see intents still awaiting
    // bytes, which they need in order to manage a half-finished upload.
    let attachments = list_for_artifact(&state, artifact_id, identity.is_author()).await?;
    Ok(Json(json!({ "attachments": attachments })))
}

/// Step one of an upload: reserve a row and hand back a presigned PUT URL.
///
/// The bytes go straight from the client to the bucket, never through this
/// process (DESIGN.md §2.5).
async fn upload_intent(
    editor: RequireEditor,
    State(state): State<AppState>,
    Path(artifact_id): Path<Uuid>,
    Json(body): Json<UploadIntentRequest>,
) -> AppResult<(StatusCode, Json<Value>)> {
    let media = classify(&body.mime_type)?;
    let filename = sanitize_filename(&body.filename);

    // Also checks the artifact exists. Only its owner (or an admin) adds media.
    crate::audit::ensure_can_modify(&state.db, &editor.0, artifact_id).await?;

    let attachment_id = Uuid::new_v4();

    // The key is derived entirely from server-generated values. Building it
    // from the client's filename would invite both collisions and traversal.
    let storage_key = format!(
        "originals/{artifact_id}/{attachment_id}.{}",
        media.extension
    );

    // Append by default rather than colliding at position 0.
    let position = match body.position {
        Some(p) if p >= 0 => p,
        _ => sqlx::query_scalar::<_, Option<i32>>(
            "SELECT max(position) FROM attachments WHERE artifact_id = $1",
        )
        .bind(artifact_id)
        .fetch_one(&state.db)
        .await?
        .map(|max| max + 1)
        .unwrap_or(0),
    };

    sqlx::query(
        r#"
        INSERT INTO attachments (
            id, artifact_id, kind, position, caption, original_filename,
            original_mime_type, original_storage_key, status
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'pending_upload')
        "#,
    )
    .bind(attachment_id)
    .bind(artifact_id)
    .bind(media.kind)
    .bind(position)
    .bind(body.caption.as_deref().map(str::trim))
    .bind(&filename)
    .bind(media.canonical_mime)
    .bind(&storage_key)
    .execute(&state.db)
    .await?;

    let upload_url = state
        .storage
        .presigned_put(&storage_key, media.canonical_mime)
        .await?;

    tracing::info!(
        actor = %editor.0.id,
        %artifact_id,
        %attachment_id,
        "upload intent issued"
    );

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "attachment_id": attachment_id,
            "upload_url": upload_url,
            "expires_in_seconds": state.settings.presign_ttl.as_secs(),
            // The PUT must carry this exact header: it is signed into the URL,
            // so an upload claiming a different type will be rejected by the
            // bucket rather than silently stored as something else.
            "required_headers": { "content-type": media.canonical_mime },
        })),
    ))
}

/// Step two: confirm the bytes landed, then hand the row to the worker.
///
/// The object is verified against the bucket rather than taken on trust. A
/// client that skipped the PUT would otherwise queue a processing job for an
/// object that does not exist, and the worker would fail it.
async fn complete_upload(
    editor: RequireEditor,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    let row = sqlx::query_as::<_, Attachment>(&format!(
        "SELECT {SELECT_COLUMNS} FROM attachments WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound("attachment"))?;

    crate::audit::ensure_can_modify(&state.db, &editor.0, row.artifact_id).await?;

    // Idempotent: a client retrying after a dropped response should not
    // re-queue work that is already underway or finished.
    if row.status != ProcessingStatus::PendingUpload {
        return Ok(Json(json!({
            "attachment_id": row.id,
            "status": row.status,
            "note": "already completed",
        })));
    }

    let Some(size) = state.storage.head(&row.original_storage_key).await? else {
        return Err(AppError::BadRequest(
            "no object found at the upload URL; PUT the file before completing".into(),
        ));
    };

    // A presigned PUT cannot reject an oversized body while it streams, so the
    // limit is enforced here -- and the object is removed rather than left to
    // occupy the bucket.
    let max = state.settings.max_upload_bytes;
    if size > max {
        state.storage.delete(&row.original_storage_key).await?;

        sqlx::query("UPDATE attachments SET status = 'failed', error_message = $2 WHERE id = $1")
            .bind(id)
            .bind(format!(
                "upload of {size} bytes exceeds the {max} byte limit"
            ))
            .execute(&state.db)
            .await?;

        return Err(AppError::BadRequest(format!(
            "upload of {size} bytes exceeds the {max} byte limit"
        )));
    }

    // Only now does the row become visible to the worker's SKIP LOCKED poll.
    // Attributed, so the artifact's history records who added the photo.
    let mut tx = crate::audit::begin_as(&state.db, editor.0.id).await?;
    sqlx::query("UPDATE attachments SET status = 'queued', size_bytes = $2 WHERE id = $1")
        .bind(id)
        .bind(size)
        .execute(&mut *tx)
        .await?;
    crate::audit::touch(&mut tx, &editor.0, row.artifact_id).await?;
    tx.commit().await?;

    tracing::info!(actor = %editor.0.id, attachment_id = %id, size, "upload completed, queued");

    Ok(Json(json!({
        "attachment_id": id,
        "status": "queued",
        "size_bytes": size,
    })))
}

async fn detail(
    identity: Identity,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    let row = sqlx::query_as::<_, Attachment>(&format!(
        "SELECT {SELECT_COLUMNS} FROM attachments WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound("attachment"))?;
    crate::artifacts::routes::ensure_visible(&state, &identity, row.artifact_id)
        .await
        .map_err(|_| AppError::NotFound("attachment"))?;

    Ok(Json(json!({ "attachment": to_view(&state, row).await? })))
}

async fn update(
    editor: RequireEditor,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateAttachmentRequest>,
) -> AppResult<Json<Value>> {
    let row = patch_attachment(&state, &editor.0, id, body).await?;
    Ok(Json(json!({ "attachment": to_view(&state, row).await? })))
}

pub(crate) async fn patch_attachment(
    state: &AppState,
    author: &Author,
    id: Uuid,
    body: UpdateAttachmentRequest,
) -> AppResult<Attachment> {
    if body.caption.is_none() && body.position.is_none() {
        return Err(AppError::BadRequest(
            "provide at least one of caption or position".into(),
        ));
    }

    if matches!(body.position, Some(p) if p < 0) {
        return Err(AppError::BadRequest("position must not be negative".into()));
    }
    if body
        .caption
        .as_ref()
        .and_then(Option::as_ref)
        .is_some_and(|caption| caption.chars().count() > 500)
    {
        return Err(AppError::BadRequest(
            "A caption can contain up to 500 characters.".into(),
        ));
    }

    let artifact_id: Uuid = sqlx::query_scalar("SELECT artifact_id FROM attachments WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound("attachment"))?;
    let mut tx = crate::audit::begin_as(&state.db, author.id).await?;
    crate::audit::ensure_can_modify(&mut *tx, author, artifact_id).await?;
    let row = sqlx::query_as::<_, Attachment>(&format!(
        r#"
        UPDATE attachments SET
            caption  = CASE WHEN $2 THEN $3 ELSE caption END,
            position = COALESCE($4, position)
        WHERE id = $1
        RETURNING {SELECT_COLUMNS}
        "#
    ))
    .bind(id)
    .bind(body.caption.is_some())
    .bind(body.caption.clone().flatten())
    .bind(body.position)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AppError::NotFound("attachment"))?;
    crate::audit::touch(&mut tx, author, artifact_id).await?;
    tx.commit().await?;

    Ok(row)
}

/// Deletes the row and both objects.
///
/// The row goes first: a failed object delete leaves an orphan in the bucket,
/// which is wasted space, while the reverse order would leave a row pointing
/// at nothing, which is a broken image for every client.
async fn remove(
    editor: RequireEditor,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> AppResult<Json<Value>> {
    let artifact_id: Uuid = sqlx::query_scalar("SELECT artifact_id FROM attachments WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound("attachment"))?;
    let mut tx = crate::audit::begin_as(&state.db, editor.0.id).await?;
    crate::audit::ensure_can_modify(&mut *tx, &editor.0, artifact_id).await?;
    let row = sqlx::query_as::<_, Attachment>(&format!(
        "DELETE FROM attachments WHERE id = $1 RETURNING {SELECT_COLUMNS}"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AppError::NotFound("attachment"))?;
    crate::audit::touch(&mut tx, &editor.0, artifact_id).await?;
    tx.commit().await?;

    for key in [Some(row.original_storage_key), row.processed_storage_key]
        .into_iter()
        .flatten()
    {
        if let Err(err) = state.storage.delete(&key).await {
            tracing::warn!(error = ?err, %key, "orphaned object: row deleted but object remains");
        }
    }

    tracing::info!(actor = %editor.0.id, attachment_id = %id, "attachment deleted");

    Ok(Json(json!({ "deleted": true })))
}
