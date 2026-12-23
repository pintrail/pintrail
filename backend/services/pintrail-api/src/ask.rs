//! Grounded Q&A using published descriptions and attachment passages.
mod anthropic;

use std::collections::HashSet;
use std::time::Duration;

use axum::extract::{rejection::JsonRejection, State};
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{AppError, AppResult};
use crate::identity::Identity;
use crate::rate_limit::ASK_PER_ACCOUNT;
use crate::search::run_passage_search;
use crate::state::AppState;

#[derive(Debug, Clone)]
pub(crate) enum Provider {
    Preview,
    Anthropic(anthropic::Anthropic),
}

impl Provider {
    pub(crate) fn allows_text(&self) -> bool {
        match self {
            Self::Preview => true,
            Self::Anthropic(provider) => provider.allows_text(),
        }
    }

    pub(crate) fn allows_pdf(&self) -> bool {
        match self {
            Self::Preview => true,
            Self::Anthropic(provider) => provider.allows_pdf(),
        }
    }

    pub(crate) fn configured(search_enabled: bool, preview: bool) -> anyhow::Result<Option<Self>> {
        let selected = std::env::var("ASK_PROVIDER").unwrap_or_default();
        let selected = selected.trim();
        if selected.is_empty() && !preview {
            return Ok(None);
        }
        anyhow::ensure!(search_enabled, "Q&A requires SEARCH_ENABLED=true");
        match selected {
            "" | "preview" => Ok(Some(Self::Preview)),
            "anthropic" => Ok(Some(Self::Anthropic(anthropic::Anthropic::from_env()?))),
            _ => anyhow::bail!("ASK_PROVIDER must be preview or anthropic"),
        }
    }
}

pub(crate) fn router() -> Router<AppState> {
    Router::new().route("/ask", post(ask))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
    question: String,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AnswerStatus {
    Answered,
    InsufficientEvidence,
}

#[derive(Serialize)]
struct Citation {
    artifact_id: Uuid,
    name: String,
    quote: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pdf: Option<PdfSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_attachment_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text_attachment_id: Option<Uuid>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    is_ocr: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
struct PdfSource {
    attachment_id: Uuid,
    page_number: i32,
}

#[derive(Serialize)]
pub(crate) struct AnswerResponse {
    status: AnswerStatus,
    answer: Option<String>,
    citations: Vec<Citation>,
}

#[derive(Serialize)]
pub(crate) struct CitedArtifact<'a> {
    artifact_id: Uuid,
    name: &'a str,
    quotes: Vec<&'a str>,
    pdf: Option<PdfSource>,
    image_attachment_id: Option<Uuid>,
    text_attachment_id: Option<Uuid>,
    is_ocr: bool,
}

impl AnswerResponse {
    /// Group quotes that point to the same description, image, or PDF page.
    pub(crate) fn cited_artifacts(&self) -> Vec<CitedArtifact<'_>> {
        let mut artifacts: Vec<CitedArtifact<'_>> = Vec::new();
        for citation in &self.citations {
            if let Some(artifact) = artifacts.iter_mut().find(|artifact| {
                artifact.artifact_id == citation.artifact_id
                    && artifact.pdf == citation.pdf
                    && artifact.image_attachment_id == citation.image_attachment_id
                    && artifact.text_attachment_id == citation.text_attachment_id
                    && artifact.is_ocr == citation.is_ocr
            }) {
                artifact.quotes.push(&citation.quote);
            } else {
                artifacts.push(CitedArtifact {
                    artifact_id: citation.artifact_id,
                    name: &citation.name,
                    quotes: vec![&citation.quote],
                    pdf: citation.pdf,
                    image_attachment_id: citation.image_attachment_id,
                    text_attachment_id: citation.text_attachment_id,
                    is_ocr: citation.is_ocr,
                });
            }
        }
        artifacts
    }
}

#[derive(sqlx::FromRow)]
struct Source {
    id: Uuid,
    name: String,
    description: String,
    #[sqlx(default)]
    document_id: Option<Uuid>,
    #[sqlx(default)]
    attachment_id: Option<Uuid>,
    #[sqlx(default)]
    page_number: Option<i32>,
    #[sqlx(default)]
    is_ocr: bool,
    #[sqlx(default)]
    is_text: bool,
}

impl Source {
    fn pdf(&self) -> Option<PdfSource> {
        Some(PdfSource {
            attachment_id: self.attachment_id?,
            page_number: self.page_number?,
        })
    }

    fn image_attachment_id(&self) -> Option<Uuid> {
        self.attachment_id
            .filter(|_| self.page_number.is_none() && !self.is_text)
    }

    fn text_attachment_id(&self) -> Option<Uuid> {
        self.attachment_id.filter(|_| self.is_text)
    }
}

#[derive(Deserialize)]
struct Draft {
    status: DraftStatus,
    answer: String,
    evidence: Vec<Evidence>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum DraftStatus {
    Answered,
    InsufficientEvidence,
}

#[derive(Deserialize)]
struct Evidence {
    /// One-based position in the context supplied to the provider.
    source: usize,
    quote: String,
}

/// Implementations receive only the approved text prepared for this question.
trait AnswerProvider {
    async fn answer(
        &self,
        question: &str,
        sources: &[Source],
    ) -> Result<Option<Draft>, ProviderError>;
}

#[derive(Debug, thiserror::Error)]
enum ProviderError {
    #[error("answer provider is busy")]
    Busy,
    #[error("answer provider connection failed or timed out")]
    Unavailable,
    #[error("answer provider returned HTTP {0}")]
    UpstreamStatus(u16),
    #[error("answer provider returned an unusable response")]
    InvalidResponse,
    #[error("answer provider declined the question")]
    Refused,
}

struct ExtractivePreview;

impl AnswerProvider for ExtractivePreview {
    async fn answer(
        &self,
        question: &str,
        sources: &[Source],
    ) -> Result<Option<Draft>, ProviderError> {
        if comparison_names(question).is_some() {
            let mut summaries = Vec::new();
            let mut evidence = Vec::new();
            for (index, source) in sources.iter().enumerate() {
                let description = source.description.replace("\r\n", "\n");
                let Some(passage) = passages(&description).next() else {
                    return Ok(None);
                };
                summaries.push(format!("{}\n{passage}", source.name));
                evidence.push(Evidence {
                    source: index + 1,
                    quote: passage.to_owned(),
                });
            }
            return Ok(Some(Draft {
                status: DraftStatus::Answered,
                answer: summaries.join("\n\n"),
                evidence,
            }));
        }
        let terms: HashSet<_> = words(question)
            .filter(|word| {
                !matches!(
                    word.as_str(),
                    "a" | "an"
                        | "the"
                        | "is"
                        | "are"
                        | "what"
                        | "where"
                        | "which"
                        | "can"
                        | "i"
                        | "in"
                        | "on"
                        | "at"
                        | "of"
                        | "to"
                        | "this"
                        | "it"
                        | "does"
                        | "do"
                )
            })
            .collect();
        // A local test provider quotes text. Its word check is deliberately
        // conservative and is not a judgment of relevance or factual entailment.
        if terms.len() < 2 {
            return Ok(None);
        }
        for (index, source) in sources.iter().enumerate() {
            let description = source.description.replace("\r\n", "\n");
            for paragraph in passages(&description) {
                let passage_words: HashSet<_> = words(paragraph).collect();
                if terms.is_subset(&passage_words) {
                    return Ok(Some(Draft {
                        status: DraftStatus::Answered,
                        answer: paragraph.to_owned(),
                        evidence: vec![Evidence {
                            source: index + 1,
                            quote: paragraph.to_owned(),
                        }],
                    }));
                }
            }
        }
        Ok(None)
    }
}

fn passages(description: &str) -> impl Iterator<Item = &str> {
    description
        .split("\n\n")
        .map(str::trim)
        .filter(|paragraph| (12..=700).contains(&paragraph.chars().count()))
}

fn comparison_names(question: &str) -> Option<[&str; 2]> {
    let question = question.trim_end_matches('?').trim();
    let lower = question.to_ascii_lowercase();
    let names = lower.strip_prefix("compare ")?;
    let split = names.find(" vs ")?;
    let first = question["compare ".len().."compare ".len() + split].trim();
    let second = question["compare ".len() + split + " vs ".len()..].trim();
    (!first.is_empty() && !second.is_empty()).then_some([first, second])
}

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
}

pub(crate) fn available(state: &AppState) -> bool {
    state.answers.is_some() && state.search.is_some()
}

async fn ask(
    identity: Identity,
    State(state): State<AppState>,
    body: Result<Json<Question>, JsonRejection>,
) -> AppResult<impl IntoResponse> {
    let Json(body) = body.map_err(|_| AppError::BadRequest("provide a JSON question".into()))?;
    let response = answer(&state, &identity, &body.question).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(response)))
}

pub(crate) async fn answer(
    state: &AppState,
    identity: &Identity,
    question: &str,
) -> AppResult<AnswerResponse> {
    let Some(provider) = state.answers.as_ref().filter(|_| available(state)) else {
        return Err(AppError::ServiceUnavailable("Q&A preview is not enabled"));
    };
    let question = question.trim();
    if question.is_empty() || question.len() > 4096 {
        return Err(AppError::BadRequest(
            "Enter a question of at most 4096 UTF-8 bytes.".into(),
        ));
    }
    state.limiter.check(
        &format!("ask:{:?}:{}", identity.owner_type(), identity.id()),
        ASK_PER_ACCOUNT,
    )?;
    let comparison = comparison_names(question);
    let sources = if let Some(names) = comparison {
        let sources = tokio::time::timeout(
            Duration::from_secs(3),
            sqlx::query_as::<_, Source>(
                "WITH matches AS (
                 SELECT a.id, a.name, left(a.description,4000) AS description, target.position,
                        count(*) OVER (PARTITION BY target.position) AS matching_names
                 FROM unnest($1::text[]) WITH ORDINALITY AS target(name, position)
                 JOIN artifacts a ON lower(btrim(a.name)) = lower(target.name)
                 WHERE artifact_is_published(a.id) AND btrim(a.description) <> ''
             )
             SELECT id,name,description FROM matches WHERE matching_names = 1 ORDER BY position",
            )
            .bind(names.as_slice())
            .fetch_all(&state.db),
        )
        .await
        .map_err(source_timeout)??;
        if sources.len() != 2 || sources[0].id == sources[1].id {
            return Ok(insufficient());
        }
        sources
    } else {
        search_sources(state, identity, question, provider).await?
    };
    let response = match provider {
        Provider::Preview => {
            answer_from_sources(&ExtractivePreview, question, &sources, comparison.is_some())
                .await?
        }
        Provider::Anthropic(provider) => {
            answer_from_sources(provider, question, &sources, comparison.is_some()).await?
        }
    };
    // Generation can take seconds. Recheck publication and the actual text
    // before returning an answer so a withdrawn source disappears immediately.
    if matches!(response.status, AnswerStatus::Answered)
        && !sources_still_current(state, &sources).await?
    {
        return Ok(insufficient());
    }
    tracing::info!(
        source_count = sources.len(),
        answered = matches!(response.status, AnswerStatus::Answered),
        "Q&A completed"
    );
    Ok(response)
}

fn source_timeout(_: tokio::time::error::Elapsed) -> AppError {
    AppError::ServiceUnavailable("source lookup timed out; try again shortly")
}

async fn sources_still_current(state: &AppState, sources: &[Source]) -> AppResult<bool> {
    let ids: Vec<_> = sources.iter().map(|source| source.id).collect();
    let names: Vec<_> = sources.iter().map(|source| source.name.as_str()).collect();
    let descriptions: Vec<_> = sources
        .iter()
        .map(|source| source.description.as_str())
        .collect();
    let documents: Vec<_> = sources.iter().map(|source| source.document_id).collect();
    let pages: Vec<_> = sources.iter().map(|source| source.page_number).collect();
    let ocr: Vec<_> = sources.iter().map(|source| source.is_ocr).collect();
    let current: i64 = tokio::time::timeout(Duration::from_secs(3), sqlx::query_scalar(
        "SELECT count(*) FROM artifacts a
         JOIN unnest($1::uuid[], $2::text[], $3::text[], $4::uuid[], $5::int[], $6::bool[])
              AS source(id,name,description,document_id,page_number,is_ocr) ON source.id = a.id
         LEFT JOIN search_documents d ON d.id = source.document_id AND d.artifact_id = a.id
         LEFT JOIN attachments f ON f.id = d.attachment_id
         WHERE artifact_is_published(a.id) AND a.name = source.name
           AND CASE WHEN source.document_id IS NULL THEN left(a.description,4000) = source.description
               ELSE d.source_kind IN ('pdf', 'image_ocr', 'image_caption', 'text') AND f.status = 'processed'
                    AND d.page_number IS NOT DISTINCT FROM source.page_number
                    AND d.is_ocr = source.is_ocr AND d.content = source.description
                    AND (d.source_kind <> 'image_caption' OR d.caption_hash = search_caption_hash(f.caption)) END",
    ).bind(&ids).bind(&names).bind(&descriptions).bind(&documents).bind(&pages).bind(&ocr).fetch_one(&state.db)).await.map_err(source_timeout)??;
    Ok(current as usize == sources.len())
}

async fn search_sources(
    state: &AppState,
    identity: &Identity,
    question: &str,
    provider: &Provider,
) -> AppResult<Vec<Source>> {
    let mut source_kinds = vec!["artifact", "image_caption"];
    if provider.allows_pdf() {
        source_kinds.push("pdf");
    }
    if provider.allows_text() {
        source_kinds.push("text");
    }
    if matches!(provider, Provider::Preview) {
        source_kinds.push("image_ocr");
    }
    let result = run_passage_search(state, identity, question, &source_kinds).await?;
    let ids: Vec<_> = result.results.iter().map(|hit| hit.document_id).collect();
    // Use the matched attachment passage or the live artifact description. Recheck
    // publication here as well as in retrieval before building the prompt.
    Ok(tokio::time::timeout(
        Duration::from_secs(3),
        sqlx::query_as::<_, Source>(
            "SELECT a.id, a.name, CASE WHEN d.attachment_id IS NOT NULL THEN d.content
                        ELSE left(a.description,4000) END AS description,
                    CASE WHEN d.attachment_id IS NOT NULL THEN d.id END AS document_id,
                    d.attachment_id, d.page_number, d.is_ocr, (d.source_kind = 'text') AS is_text
             FROM search_documents d JOIN artifacts a ON a.id = d.artifact_id
             LEFT JOIN attachments f ON f.id = d.attachment_id
             WHERE d.id = ANY($1) AND artifact_is_published(a.id) AND d.source_kind = ANY($2)
               AND ((d.source_kind = 'artifact' AND btrim(a.description) <> '')
                 OR (d.source_kind = 'pdf' AND f.kind = 'pdf' AND f.status = 'processed' AND d.page_number > 0)
                 OR (d.source_kind = 'image_ocr' AND f.kind = 'image' AND f.status = 'processed')
                 OR (d.source_kind = 'image_caption' AND f.kind = 'image' AND f.status = 'processed'
                     AND d.caption_hash = search_caption_hash(f.caption))
                 OR (d.source_kind = 'text' AND f.kind = 'text' AND f.status = 'processed'))
             ORDER BY array_position($1,d.id)",
        )
        .bind(&ids)
        .bind(&source_kinds)
        .fetch_all(&state.db),
    )
    .await
    .map_err(source_timeout)??)
}

fn insufficient() -> AnswerResponse {
    AnswerResponse {
        status: AnswerStatus::InsufficientEvidence,
        answer: None,
        citations: vec![],
    }
}

fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

async fn answer_from_sources(
    provider: &impl AnswerProvider,
    question: &str,
    sources: &[Source],
    comparison: bool,
) -> AppResult<AnswerResponse> {
    if sources.is_empty() {
        return Ok(insufficient());
    }
    let draft = provider.answer(question, sources).await.map_err(|error| {
        tracing::warn!(%error, "Q&A answer provider failed");
        AppError::ServiceUnavailable("The answer provider could not finish. Try again shortly.")
    })?;
    let Some(draft) = draft else {
        return Ok(insufficient());
    };
    validate_draft(draft, sources, comparison)
}

fn validate_draft(draft: Draft, sources: &[Source], comparison: bool) -> AppResult<AnswerResponse> {
    if matches!(draft.status, DraftStatus::InsufficientEvidence) {
        return Ok(insufficient());
    }
    if draft.evidence.len() > 8 || draft.answer.chars().count() > 2400 {
        return Err(anyhow::anyhow!("answer provider exceeded the response limits").into());
    }
    let mut citations = Vec::new();
    for evidence in draft.evidence {
        let source = evidence
            .source
            .checked_sub(1)
            .and_then(|index| sources.get(index))
            .ok_or_else(|| anyhow::anyhow!("answer cited a source outside the approved context"))?;
        let quote = normalized(&evidence.quote);
        if !(12..=700).contains(&quote.chars().count())
            || !normalized(&source.description).contains(&quote)
        {
            return Err(anyhow::anyhow!(
                "answer cited text that is absent from the supplied source"
            )
            .into());
        }
        if !citations.iter().any(|c: &Citation| {
            c.artifact_id == source.id
                && c.pdf == source.pdf()
                && c.image_attachment_id == source.image_attachment_id()
                && c.text_attachment_id == source.text_attachment_id()
                && c.quote == quote
        }) {
            citations.push(Citation {
                artifact_id: source.id,
                name: source.name.clone(),
                quote,
                pdf: source.pdf(),
                image_attachment_id: source.image_attachment_id(),
                text_attachment_id: source.text_attachment_id(),
                is_ocr: source.is_ocr,
            });
        }
    }
    if citations.is_empty() || draft.answer.trim().is_empty() {
        return Err(anyhow::anyhow!("answer provider returned an empty or uncited answer").into());
    }
    if comparison
        && sources.iter().any(|source| {
            !citations
                .iter()
                .any(|citation| citation.artifact_id == source.id)
        })
    {
        return Ok(insufficient());
    }
    Ok(AnswerResponse {
        status: AnswerStatus::Answered,
        answer: Some(draft.answer),
        citations,
    })
}
