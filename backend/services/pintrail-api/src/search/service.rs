use sqlx::PgPool;

use super::{Retrieval, SearchMode, SearchResponse};
use crate::error::{AppError, AppResult};

#[cfg(feature = "semantic-search")]
use {
    super::SearchResult,
    pintrail_embeddings::{
        retrieval, storage, EmbeddingError, EmbeddingProvider, InputKind, ModelInfo,
    },
    std::{
        sync::{Arc, Mutex},
        time::Duration,
    },
    tokio::sync::Semaphore,
};

#[derive(Clone)]
pub struct SearchService {
    #[cfg(feature = "semantic-search")]
    provider: Arc<Mutex<Box<dyn EmbeddingProvider>>>,
    #[cfg(feature = "semantic-search")]
    model: ModelInfo,
    #[cfg(feature = "semantic-search")]
    slots: Arc<Semaphore>,
    #[cfg(feature = "semantic-search")]
    deadline: Duration,
}

impl std::fmt::Debug for SearchService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchService").finish_non_exhaustive()
    }
}

impl SearchService {
    pub async fn configured(db: &PgPool, enabled: bool) -> anyhow::Result<Option<Self>> {
        if !enabled {
            return Ok(None);
        }
        #[cfg(not(feature = "semantic-search"))]
        {
            let _ = db;
            anyhow::bail!(
                "SEARCH_ENABLED requires rebuilding pintrail-api with --features semantic-search"
            );
        }
        #[cfg(feature = "semantic-search")]
        {
            let installed: bool =
                sqlx::query_scalar("SELECT to_regclass('search_embeddings') IS NOT NULL")
                    .fetch_one(db)
                    .await?;
            anyhow::ensure!(installed, "Search embedding schema is missing; install the reviewed pgvector schema before setting SEARCH_ENABLED");
            let config = pintrail_embeddings::Config::from_env()?;
            let provider = tokio::task::spawn_blocking(move || {
                pintrail_embeddings::LocalProvider::new(config)
            })
            .await??;
            let service = Self::from_provider(provider)?;
            tracing::info!(model=%service.model.name, dimension=service.model.dimension, "search model loaded once");
            Ok(Some(service))
        }
    }

    #[cfg(feature = "semantic-search")]
    pub(super) fn from_provider(
        provider: impl EmbeddingProvider + 'static,
    ) -> anyhow::Result<Self> {
        let model = provider.model_info().clone();
        // Fail at initialization if vector storage cannot identify this model.
        storage::fingerprint(&model)?;
        Ok(Self {
            provider: Arc::new(Mutex::new(Box::new(provider))),
            model,
            slots: Arc::new(Semaphore::new(1)),
            deadline: Duration::from_secs(10),
        })
    }

    pub async fn query(
        &self,
        db: &PgPool,
        query: String,
        limit: i64,
        mode: SearchMode,
    ) -> AppResult<SearchResponse> {
        self.retrieve(db, query, limit, mode, Retrieval::Artifacts)
            .await
    }

    pub(super) async fn query_passages(
        &self,
        db: &PgPool,
        question: String,
        limit: i64,
        source_kinds: &[&str],
    ) -> AppResult<SearchResponse> {
        self.retrieve(
            db,
            question,
            limit,
            SearchMode::Semantic,
            Retrieval::Passages(source_kinds),
        )
        .await
    }

    async fn retrieve(
        &self,
        db: &PgPool,
        query: String,
        limit: i64,
        mode: SearchMode,
        retrieval: Retrieval<'_>,
    ) -> AppResult<SearchResponse> {
        #[cfg(not(feature = "semantic-search"))]
        {
            let _ = (db, query, limit, mode, retrieval);
            Err(AppError::ServiceUnavailable("search is not enabled"))
        }
        #[cfg(feature = "semantic-search")]
        {
            // No unbounded queue of CPU jobs. Hold the permit through retrieval.
            // The blocking task keeps its own reference so request cancellation
            // or timeout cannot release capacity while inference is still running.
            let permit =
                Arc::new(self.slots.clone().try_acquire_owned().map_err(|_| {
                    AppError::ServiceUnavailable("search is busy; try again shortly")
                })?);
            let operation = async {
                let vector = if mode == SearchMode::Keyword {
                    None
                } else {
                    let cpu_permit = permit.clone();
                    let provider = self.provider.clone();
                    let text = query.clone();
                    Some(
                        tokio::task::spawn_blocking(move || {
                            let _keep_capacity = cpu_permit;
                            let mut provider = provider.lock().map_err(|_| {
                                EmbeddingError::Inference("embedding session is unavailable".into())
                            })?;
                            let mut vectors = provider.embed(&[&text], InputKind::Query)?;
                            if vectors.len() != 1 {
                                return Err(EmbeddingError::InvalidOutput(
                                    "expected one query vector".into(),
                                ));
                            }
                            Ok(vectors.remove(0))
                        })
                        .await
                        .map_err(|e| AppError::Internal(e.into()))?
                        .map_err(embedding_error)?,
                    )
                };

                let mut tx = db.begin().await?;
                // Both candidate lists must see the same document/publication
                // snapshot, even when an author edits during retrieval.
                sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
                    .execute(&mut *tx)
                    .await?;
                // A client-side timeout alone does not stop PostgreSQL work.
                sqlx::query("SET LOCAL statement_timeout = '3s'")
                    .execute(&mut *tx)
                    .await?;
                let hits = match (mode, retrieval) {
                    (SearchMode::Keyword, _) => retrieval::keyword_on(&mut tx, &query, limit).await,
                    (_, Retrieval::Passages(source_kinds)) => storage::search_passages_on(
                        &mut tx,
                        &self.model,
                        vector.as_deref().expect("semantic query vector"),
                        limit,
                        source_kinds,
                        requested_attachment_phrase(&query).as_deref(),
                    )
                    .await
                    .map(retrieval::from_semantic),
                    (SearchMode::Semantic, _) => storage::search_on(
                        &mut tx,
                        &self.model,
                        vector.as_deref().expect("semantic query vector"),
                        limit,
                    )
                    .await
                    .map(retrieval::from_semantic),
                    (SearchMode::Hybrid, _) => {
                        retrieval::hybrid_on(
                            &mut tx,
                            &self.model,
                            vector.as_deref().expect("hybrid query vector"),
                            &query,
                            limit,
                        )
                        .await
                    }
                }
                .map_err(storage_error)?;
                tx.commit().await?;
                let results: Vec<_> = hits
                    .into_iter()
                    .map(|hit| SearchResult {
                        artifact_id: hit.artifact_id,
                        document_id: hit.document_id,
                        attachment_id: hit.attachment_id,
                        page_number: hit.page_number,
                        is_ocr: hit.is_ocr,
                        source_kind: hit.source_kind,
                        name: hit.name,
                        is_topic: hit.is_topic,
                        snippet: hit.snippet,
                        score: hit.score,
                        semantic_score: hit.semantic_score,
                        keyword_score: hit.keyword_score,
                    })
                    .collect();
                Ok(SearchResponse {
                    query,
                    mode,
                    model: (mode != SearchMode::Keyword).then(|| self.model.name.clone()),
                    score_kind: mode.score_kind(),
                    count: results.len(),
                    results,
                })
            };
            let result = tokio::time::timeout(self.deadline, operation)
                .await
                .map_err(|_| AppError::ServiceUnavailable("search timed out; try again shortly"))?;
            drop(permit);
            result
        }
    }
}

/// Preserve a short lookup or the subject of "What construction type does ...?"
/// as an exact-text attachment cue. Broader questions use semantic retrieval.
#[cfg(feature = "semantic-search")]
fn requested_attachment_phrase(query: &str) -> Option<String> {
    let lowered = query.trim_end_matches('?').to_lowercase();
    let words: Vec<_> = lowered.split_whitespace().collect();
    let phrase = match words.as_slice() {
        ["what" | "which", rest @ ..] => {
            let verb = rest.iter().position(|word| {
                matches!(*word, "is" | "are" | "was" | "were" | "does" | "do" | "did")
            })?;
            &rest[..verb]
        }
        ["how" | "why" | "when" | "where" | "who", ..] => return None,
        words => words,
    };
    ((2..=5).contains(&phrase.len())
        && phrase
            .iter()
            .all(|word| word.chars().all(char::is_alphanumeric)))
    .then(|| phrase.join(" "))
}

#[cfg(feature = "semantic-search")]
fn embedding_error(error: EmbeddingError) -> AppError {
    match error {
        EmbeddingError::InputTooLong { limit, .. } => AppError::BadRequest(format!(
            "q exceeds the embedding model's {limit}-token input limit; shorten the question"
        )),
        EmbeddingError::EmptyInput { .. } => AppError::BadRequest("q must contain text".into()),
        other => AppError::Internal(other.into()),
    }
}

#[cfg(feature = "semantic-search")]
fn storage_error(error: storage::StorageError) -> AppError {
    if let storage::StorageError::Database(sqlx::Error::Database(ref db)) = error {
        if db.code().as_deref() == Some("57014") {
            return AppError::ServiceUnavailable("search timed out; try again shortly");
        }
    }
    AppError::Internal(error.into())
}

#[cfg(all(test, feature = "semantic-search"))]
mod tests;
