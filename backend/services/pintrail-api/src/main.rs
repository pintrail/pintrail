mod admin;
mod artifacts;
mod ask;
mod attachments;
mod audit;
mod authors;
mod build_info;
mod cli;
mod client_ip;
mod comments;
mod config;
mod crypto;
mod error;
mod identity;
mod mail;
mod rate_limit;
mod readers;
mod search;
mod serde_util;
mod state;
mod studio;
mod trails;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use tower_http::trace::TraceLayer;

use crate::config::Settings;
use crate::error::AppResult;
use crate::state::AppState;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // "Running since" on the System tab and in /health.
    build_info::mark_started();

    // .env is a developer convenience; in Docker the vars come from compose.
    let _ = dotenvy::dotenv();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "pintrail_api=debug,tower_http=debug,info".into()),
        )
        .init();

    // Arguments are handled before configuration is even read. `help` and
    // `healthcheck` have no business requiring a full, valid environment: a
    // healthcheck that needs DATABASE_URL to confirm the process is alive
    // would report a container as unhealthy for the wrong reason, and `help`
    // should work anywhere.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.iter().map(String::as_str).collect::<Vec<_>>();

    match command.as_slice() {
        ["help" | "--help" | "-h"] => {
            print!("{}", cli::USAGE);
            return Ok(());
        }
        ["healthcheck"] => {
            // Only BIND_ADDR matters here, and it has a default.
            let addr = std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".into());
            return cli::healthcheck(&addr);
        }
        [] | ["migrate"] | ["create-author", _, _] | ["reset-password", _] => {}
        other => {
            eprint!(
                "unrecognized command: {}\n\n{}",
                other.join(" "),
                cli::USAGE
            );
            std::process::exit(2);
        }
    }

    let settings = Settings::from_env()?;
    let bind_addr = settings.bind_addr.clone();

    let mut state = AppState::connect(settings).await?;

    // Ignoring migrations the database has but this binary lacks is what
    // makes a code-only rollback possible: after a deploy applies a new
    // (additive) migration, the previous image must still start against the
    // newer schema. Without this sqlx refuses with VersionMissing.
    let mut migrator = sqlx::migrate!("../../migrations");
    migrator.set_ignore_missing(true);
    migrator.run(&state.db).await?;

    // Operator commands run against the migrated database, then exit.
    match command.as_slice() {
        // The deploy script runs this as its own step, so a failing migration
        // stops the deploy before any running container is replaced.
        ["migrate"] => {
            println!("migrations up to date");
            return Ok(());
        }
        ["create-author", email, role] => {
            return cli::create_author(&state.db, email, role).await;
        }
        ["reset-password", email] => {
            return cli::reset_password(&state.db, email).await;
        }
        _ => {}
    }

    // Stale rate-limit buckets would otherwise accumulate one entry per
    // client address ever seen.
    rate_limit::spawn_sweeper(state.limiter.clone(), std::time::Duration::from_secs(3600));

    // Operator commands above never need model files. Load once, after schema
    // migration and before accepting requests; disabled by default.
    state.search =
        search::SearchService::configured(&state.db, state.settings.search_enabled).await?;
    state.answers =
        ask::Provider::configured(state.search.is_some(), state.settings.ask_preview_enabled)?;

    let app = router(state);

    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    tracing::info!(addr = %bind_addr, "pintrail-api listening");

    // ConnectInfo carries the peer address, which rate limiting keys on when
    // no trusted proxy header is present.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    Ok(())
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/health/ready", get(ready))
        .merge(authors::router())
        .merge(readers::router())
        .merge(artifacts::router())
        .merge(search::router())
        .merge(ask::router())
        .merge(attachments::router())
        .merge(trails::router())
        .merge(comments::router())
        // The panel is merged last and wrapped so an expired session lands on
        // the sign-in page rather than a bare JSON 401.
        .merge(admin::system::api_router())
        .merge(admin::router().layer(axum::middleware::from_fn(admin::redirect_unauthenticated)))
        .merge(studio::assets::router())
        .merge(studio::router().layer(axum::middleware::from_fn(studio::redirect_unauthenticated)))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Liveness: the process is up. Deliberately does not touch the database, so
/// an orchestrator does not restart a healthy API during a database blip.
///
/// Also reports which build is running, so a deploy can be checked from a
/// browser: `commit` is the git commit CI built the image from ("dev" outside
/// an image).
async fn health() -> Json<Value> {
    let build = build_info::current();
    Json(json!({
        "status": "ok",
        "service": "pintrail-api",
        "commit": build.commit,
        "built_at": build.built_at,
        "started_at": build.started_at,
    }))
}

/// Readiness: the process can actually serve requests, database included.
async fn ready(State(state): State<AppState>) -> AppResult<Json<Value>> {
    sqlx::query("SELECT 1").execute(&state.db).await?;
    Ok(Json(json!({ "status": "ready" })))
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }

    tracing::info!("shutdown signal received");
}
