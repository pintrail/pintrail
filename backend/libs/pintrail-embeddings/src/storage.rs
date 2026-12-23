//! Optional PostgreSQL storage. Inference must finish before calling `save`.
use crate::{validate_vectors, EmbeddingError, ModelInfo};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error(transparent)]
    Embedding(#[from] EmbeddingError),
    #[error("model metadata must include the loaded revision, repository and pipeline")]
    MissingIdentity,
    #[error("source document changed or disappeared; regenerate its embedding")]
    StaleSource,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Document {
    pub id: Uuid,
    pub artifact_id: Uuid,
    pub content: String,
    pub content_hash: String,
}

#[derive(Clone, Debug, sqlx::FromRow, serde::Serialize)]
pub struct Hit {
    pub artifact_id: Uuid,
    pub document_id: Uuid,
    pub attachment_id: Option<Uuid>,
    pub page_number: Option<i32>,
    pub is_ocr: bool,
    pub source_kind: String,
    pub name: String,
    pub is_topic: bool,
    pub similarity: f64,
    pub snippet: String,
}

pub async fn migrate(pool: &PgPool) -> Result<(), StorageError> {
    // This database already contains the normal API migrations.
    sqlx::migrate!("./migrations")
        .set_ignore_missing(true)
        .run(pool)
        .await?;
    Ok(())
}

pub fn fingerprint(model: &ModelInfo) -> Result<String, StorageError> {
    if model.name.is_empty()
        || model.repository.is_empty()
        || model.pipeline_version.is_empty()
        || model.revision.as_deref().is_none_or(str::is_empty)
        || !(1..=16000).contains(&model.dimension)
    {
        return Err(StorageError::MissingIdentity);
    }
    // Include every inference setting recorded in ModelInfo, including token limit.
    let identity = serde_json::to_vec(model).expect("model metadata is serializable");
    Ok(format!("{:x}", Sha256::digest(identity)))
}

pub(crate) fn vector_literal(vector: &[f32], dimension: usize) -> Result<String, StorageError> {
    validate_vectors(&[vector.to_vec()], 1, dimension)?;
    // Bind as data, then cast in PostgreSQL. Never interpolate it into SQL.
    Ok(format!(
        "[{}]",
        vector
            .iter()
            .map(f32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    ))
}

pub async fn documents(pool: &PgPool) -> Result<Vec<Document>, StorageError> {
    Ok(sqlx::query_as(
        "SELECT id, artifact_id, content, content_hash FROM search_documents ORDER BY id",
    )
    .fetch_all(pool)
    .await?)
}

pub async fn save(
    pool: &PgPool,
    document: &Document,
    model: &ModelInfo,
    vector: &[f32],
) -> Result<(), StorageError> {
    let fingerprint = fingerprint(model)?;
    let value = vector_literal(vector, model.dimension)?;
    let mut tx = pool.begin().await?;
    save_on(&mut tx, document, model, &fingerprint, &value).await?;
    tx.commit().await?;
    Ok(())
}

// Saving a vector and completing its indexing job can share one transaction.
pub(crate) async fn save_on(
    connection: &mut sqlx::PgConnection,
    document: &Document,
    model: &ModelInfo,
    fingerprint: &str,
    value: &str,
) -> Result<(), StorageError> {
    // Locks only the short write, not the expensive model computation.
    let current: Option<String> =
        sqlx::query_scalar("SELECT content_hash FROM search_documents WHERE id=$1 FOR SHARE")
            .bind(document.id)
            .fetch_optional(&mut *connection)
            .await?;
    if current.as_deref() != Some(document.content_hash.as_str()) {
        return Err(StorageError::StaleSource);
    }
    sqlx::query(
        r#"
        INSERT INTO search_embeddings
            (document_id, model_fingerprint, model_name, model_repository, model_revision,
             pipeline_version, dimension, source_content_hash, embedding)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9::text::vector)
        ON CONFLICT (document_id, model_fingerprint) DO UPDATE
        SET source_content_hash=EXCLUDED.source_content_hash, embedding=EXCLUDED.embedding
        WHERE search_embeddings.source_content_hash IS DISTINCT FROM EXCLUDED.source_content_hash
           OR search_embeddings.embedding <> EXCLUDED.embedding
    "#,
    )
    .bind(document.id)
    .bind(fingerprint)
    .bind(&model.name)
    .bind(&model.repository)
    .bind(&model.revision)
    .bind(&model.pipeline_version)
    .bind(model.dimension as i32)
    .bind(&document.content_hash)
    .bind(value)
    .execute(&mut *connection)
    .await?;
    Ok(())
}

/// Public retrieval: permission filtering happens before LIMIT. Exact cosine
/// scanning is intentional for the small initial dataset; no ANN index yet.
pub async fn search(
    pool: &PgPool,
    model: &ModelInfo,
    query: &[f32],
    limit: i64,
) -> Result<Vec<Hit>, StorageError> {
    let mut connection = pool.acquire().await?;
    search_on(&mut connection, model, query, limit).await
}

/// Allows the API to enforce a transaction-local statement timeout. Shares
/// exactly the same model, source-version and publication filters as the CLI.
pub async fn search_on(
    connection: &mut sqlx::PgConnection,
    model: &ModelInfo,
    query: &[f32],
    limit: i64,
) -> Result<Vec<Hit>, StorageError> {
    search_constrained_on(connection, model, query, limit, None).await
}

/// Q&A can cite several passages from the same artifact, up to three per
/// artifact so a single long attachment cannot consume all of the context.
pub async fn search_passages_on(
    connection: &mut sqlx::PgConnection,
    model: &ModelInfo,
    query: &[f32],
    limit: i64,
    source_kinds: &[&str],
    exact_phrase: Option<&str>,
) -> Result<Vec<Hit>, StorageError> {
    rank_documents(
        connection,
        model,
        query,
        Ranking {
            limit,
            required_text: None,
            per_artifact: 3,
            source_kinds: Some(source_kinds),
            exact_phrase,
        },
    )
    .await
}

/// Hybrid queries with explicit phrases/exclusions constrain vector candidates
/// before their limit, rather than filtering an already-truncated result list.
pub(crate) async fn search_constrained_on(
    connection: &mut sqlx::PgConnection,
    model: &ModelInfo,
    query: &[f32],
    limit: i64,
    required_text: Option<&str>,
) -> Result<Vec<Hit>, StorageError> {
    rank_documents(
        connection,
        model,
        query,
        Ranking {
            limit,
            required_text,
            per_artifact: 1,
            source_kinds: None,
            exact_phrase: None,
        },
    )
    .await
}

struct Ranking<'a> {
    limit: i64,
    required_text: Option<&'a str>,
    per_artifact: i64,
    source_kinds: Option<&'a [&'a str]>,
    exact_phrase: Option<&'a str>,
}

async fn rank_documents(
    connection: &mut sqlx::PgConnection,
    model: &ModelInfo,
    query: &[f32],
    ranking: Ranking<'_>,
) -> Result<Vec<Hit>, StorageError> {
    let fingerprint = fingerprint(model)?;
    let value = vector_literal(query, model.dimension)?;
    Ok(sqlx::query_as(
        r#"
        WITH candidates AS (
        SELECT d.artifact_id, d.id AS document_id,
               d.attachment_id, d.source_kind, d.page_number, d.is_ocr, a.name, a.is_topic,
               1 - (e.embedding <=> $1::text::vector) AS similarity,
               left(CASE WHEN d.attachment_id IS NOT NULL THEN d.content ELSE a.description END, 280) AS snippet,
               (d.attachment_id IS NOT NULL AND $8::text IS NOT NULL
                AND strpos(' ' || regexp_replace(lower(d.content), '[^[:alnum:]]+', ' ', 'g') || ' ',
                           ' ' || lower($8) || ' ') > 0) AS phrase_match
        FROM search_embeddings e JOIN search_documents d ON d.id=e.document_id
        JOIN artifacts a ON a.id=d.artifact_id
        LEFT JOIN attachments f ON f.id=d.attachment_id
        WHERE e.model_fingerprint=$2 AND e.dimension=$3
          AND e.source_content_hash=d.content_hash
          AND a.deleted_at IS NULL AND artifact_is_published(a.id)
          AND (d.attachment_id IS NULL OR f.status = 'processed')
          AND (d.source_kind <> 'image_caption' OR d.caption_hash = search_caption_hash(f.caption))
          AND ($7::text[] IS NULL OR d.source_kind = ANY($7))
          AND ($5::text IS NULL OR d.search_terms @@ websearch_to_tsquery('english', $5))
        ), best_phrase AS (
            -- Prefer a fact-sheet label such as "Construction type:" to a
            -- mention of those words in a section heading or paragraph.
            SELECT document_id FROM candidates WHERE phrase_match
            ORDER BY (strpos(lower(snippet), lower($8) || ':') > 0) DESC,
                     similarity DESC, document_id LIMIT 1
        ), documents AS (
            SELECT c.*, (p.document_id IS NOT NULL) AS requested_phrase,
                   row_number() OVER (
                       PARTITION BY c.artifact_id
                       ORDER BY (p.document_id IS NOT NULL) DESC, c.similarity DESC, c.document_id
                   ) AS artifact_rank
            FROM candidates c LEFT JOIN best_phrase p USING (document_id)
        )
        SELECT * FROM documents WHERE artifact_rank <= $6
        ORDER BY requested_phrase DESC, similarity DESC, document_id
        LIMIT $4
    "#,
    )
    .bind(value)
    .bind(fingerprint)
    .bind(model.dimension as i32)
    .bind(ranking.limit.clamp(1, 100))
    .bind(ranking.required_text)
    .bind(ranking.per_artifact)
    .bind(ranking.source_kinds)
    .bind(ranking.exact_phrase)
    .fetch_all(connection)
    .await?)
}
