use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Form;
use axum_extra::extract::cookie::CookieJar;
use minijinja::{context, Value};
use serde::Deserialize;

use super::routes::{base_ctx, environment, require_csrf, respond, session_token};
use crate::ask::{self, AnswerResponse};
use crate::authors::extractors::AuthenticatedAuthor;
use crate::error::{AppError, AppResult};
use crate::identity::Identity;
use crate::state::AppState;

#[derive(Deserialize)]
pub(super) struct AskForm {
    question: String,
    csrf_token: String,
}

#[derive(Deserialize)]
pub(super) struct AskQuery {
    q: Option<String>,
}

pub(super) async fn page(
    author: AppResult<AuthenticatedAuthor>,
    State(state): State<AppState>,
    jar: CookieJar,
    mut headers: HeaderMap,
    Query(query): Query<AskQuery>,
) -> AppResult<Response> {
    let author = match author {
        Ok(author) => author,
        Err(error) => return auth_response(error, &headers),
    };
    if headers.contains_key("hx-history-restore-request") {
        headers.remove("hx-request");
    }
    render_page(
        &state,
        &headers,
        base_ctx(&author.0, &session_token(&jar)),
        query.q.as_deref().unwrap_or_default(),
        None,
        None,
    )
}

pub(super) async fn submit(
    author: AppResult<AuthenticatedAuthor>,
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Form(form): Form<AskForm>,
) -> AppResult<Response> {
    let author = match author {
        Ok(author) => author,
        Err(error) => return auth_response(error, &headers),
    };
    require_csrf(&jar, &form.csrf_token)?;
    let base = base_ctx(&author.0, &session_token(&jar));
    let identity = Identity::Author(author.into_inner());
    let (result, error) = match ask::answer(&state, &identity, &form.question).await {
        Ok(result) => (Some(result), None),
        Err(AppError::BadRequest(message)) => (None, Some(message)),
        Err(AppError::TooManyRequests) => (
            None,
            Some("Too many questions. Try again in a minute.".into()),
        ),
        Err(AppError::ServiceUnavailable(message)) => (None, Some(message.into())),
        Err(error) => {
            tracing::error!(?error, "Studio Q&A failed");
            (
                None,
                Some("Q&A could not finish. Try again in a moment.".into()),
            )
        }
    };
    render_page(&state, &headers, base, &form.question, result, error)
}

fn auth_response(error: AppError, headers: &HeaderMap) -> AppResult<Response> {
    let redirect = match error {
        AppError::Unauthorized => "/studio/login",
        AppError::PasswordChangeRequired => "/studio/password",
        other => return Err(other),
    };
    if headers.contains_key("hx-request") {
        Ok((StatusCode::NO_CONTENT, [("HX-Redirect", redirect)]).into_response())
    } else {
        Err(error)
    }
}

fn render_page(
    state: &AppState,
    headers: &HeaderMap,
    base: Value,
    question: &str,
    result: Option<AnswerResponse>,
    error: Option<String>,
) -> AppResult<Response> {
    let sources = result.as_ref().map(AnswerResponse::cited_artifacts);
    let question: String = question.trim().chars().take(4096).collect();
    let html = respond(
        &environment(),
        headers,
        "studio_ask.html",
        context! {
            title => "Ask a question",
            enabled => ask::available(state),
            external_provider => matches!(state.answers, Some(ask::Provider::Anthropic(_))),
            pdf_sources => state.answers.as_ref().is_some_and(ask::Provider::allows_pdf),
            text_sources => state.answers.as_ref().is_some_and(ask::Provider::allows_text),
            search_url => if question.is_empty() { "/studio/search".into() }
                else { format!("/studio/search?q={}", super::finder::encode(&question)) },
            question => question,
            result => &result,
            sources => sources,
            error => error,
            ..base
        },
    )?;
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::VARY, "HX-Request, HX-History-Restore-Request"),
        ],
        html,
    )
        .into_response())
}
