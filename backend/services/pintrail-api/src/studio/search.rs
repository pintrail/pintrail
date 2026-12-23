use axum::extract::{rejection::QueryRejection, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum_extra::extract::cookie::CookieJar;
use minijinja::context;
use serde::Deserialize;

use super::routes::{base_ctx, environment, respond, session_token};
use crate::authors::extractors::AuthenticatedAuthor;
use crate::error::{AppError, AppResult};
use crate::identity::Identity;
use crate::search::{run_search, SearchMode};
use crate::state::AppState;

#[derive(Default, Deserialize)]
pub(super) struct SearchForm {
    q: Option<String>,
    #[serde(default)]
    mode: SearchMode,
}

pub(super) async fn page(
    author: AppResult<AuthenticatedAuthor>,
    State(state): State<AppState>,
    jar: CookieJar,
    mut headers: HeaderMap,
    form: Result<Query<SearchForm>, QueryRejection>,
) -> AppResult<Response> {
    let author = match author {
        Err(AppError::Unauthorized) if headers.contains_key("hx-request") => {
            return Ok((StatusCode::NO_CONTENT, [("HX-Redirect", "/studio/login")]).into_response());
        }
        Err(AppError::PasswordChangeRequired) if headers.contains_key("hx-request") => {
            return Ok((
                StatusCode::NO_CONTENT,
                [("HX-Redirect", "/studio/password")],
            )
                .into_response());
        }
        other => other?,
    };
    let base = base_ctx(&author.0, &session_token(&jar));
    let identity = Identity::Author(author.into_inner());
    let mut results = None;
    let mut error = None;
    let form = match form {
        Ok(Query(form)) => form,
        Err(_) => {
            error = Some("Choose meaning, keyword, or hybrid search and try again.".to_owned());
            SearchForm::default()
        }
    };
    let enabled = state.search.is_some();
    let q = form.q.as_deref().unwrap_or_default().trim();
    if enabled && form.q.is_some() {
        match run_search(&state, &identity, q, 2, form.mode).await {
            Ok(response) => results = Some(response.results),
            Err(AppError::BadRequest(message)) => error = Some(message),
            Err(AppError::TooManyRequests) => {
                error = Some("Too many searches. Wait a minute and try again.".into());
            }
            Err(AppError::ServiceUnavailable(message)) => error = Some(message.into()),
            Err(failure) => {
                tracing::error!(error = ?failure, "Studio search failed");
                error = Some("Search could not finish. Please try again.".into());
            }
        }
    }
    if headers.contains_key("hx-history-restore-request") {
        headers.remove("hx-request");
    }
    let html = respond(
        &environment(),
        &headers,
        "studio_search.html",
        context! {
            title => "Search artifacts",
            enabled => enabled,
            ask_enabled => crate::ask::available(&state),
            ask_url => if q.is_empty() { "/studio/ask".into() } else {
                format!("/studio/ask?q={}", super::finder::encode(q.chars().take(4096).collect::<String>().as_str()))
            },
            q => q.chars().take(4096).collect::<String>(),
            mode => form.mode,
            results => results,
            error => error,
            ..base
        },
    )?;
    // The same URL serves both a private page and an htmx fragment.
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::VARY, "HX-Request, HX-History-Restore-Request"),
        ],
        html,
    )
        .into_response())
}
