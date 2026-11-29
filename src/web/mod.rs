mod asset_forms;
mod asset_handlers;
mod asset_views;
mod edit_revision;
mod error;
mod forms;
mod handlers;
mod navigation;
mod origins;
mod portfolio_handlers;
mod price_refresh;
mod query;
mod split_forms;
mod split_handlers;
mod state;
mod tables;
mod transaction_handlers;
mod views;

#[cfg(test)]
mod tests;

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderValue, Method, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use origins::AllowedOrigins;
pub use origins::{InvalidPublicUrl, PublicUrl};
use state::AppState;

use crate::store::Store;
use error::WebError;

pub const DEFAULT_PRICE_REFRESH_SECONDS: u64 = 5 * 60;

pub struct WebOptions {
    /// Address to listen on; loopback unless the interface runs behind a
    /// reverse proxy, for example in a container.
    pub listen: std::net::IpAddr,
    pub port: u16,
    /// Origin the reverse proxy serves the interface under, accepted in
    /// addition to the local addresses.
    pub public_url: Option<PublicUrl>,
    pub price_refresh_interval: std::time::Duration,
}

impl Default for WebOptions {
    fn default() -> Self {
        Self {
            listen: std::net::Ipv4Addr::LOCALHOST.into(),
            port: 3000,
            public_url: None,
            price_refresh_interval: std::time::Duration::from_secs(DEFAULT_PRICE_REFRESH_SECONDS),
        }
    }
}

pub fn run(store: Store, options: WebOptions) -> anyhow::Result<()> {
    anyhow::ensure!(
        std::time::Instant::now()
            .checked_add(options.price_refresh_interval)
            .is_some(),
        "price refresh interval is too large"
    );
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(store, options))
}

async fn serve(store: Store, options: WebOptions) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind((options.listen, options.port)).await?;
    let address = listener.local_addr()?;
    let public_url = options.public_url.as_ref().map(ToString::to_string);
    tracing::info!(%address, public_url, store = %store.path().display(), "starting web interface");
    match &options.public_url {
        Some(url) => println!("Tuifolio: {url}\nPress Ctrl+C to stop."),
        None => println!(
            "Tuifolio: http://127.0.0.1:{}\nPress Ctrl+C to stop.",
            address.port()
        ),
    }
    let origins = AllowedOrigins::new(address.port(), options.public_url.as_ref());
    let state = AppState::new(store, origins);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let refresh = price_refresh::start(state.clone(), options.price_refresh_interval, stopped);
    let result = axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown(stop.clone()))
        .await;
    stop.send_replace(true);
    refresh.await?;
    result?;
    Ok(())
}

async fn shutdown(stop: tokio::sync::watch::Sender<bool>) {
    shutdown_signal().await;
    tracing::info!("stopping web interface");
    stop.send_replace(true);
}

/// Ctrl+C, or SIGTERM from `docker stop` and systemd. Without a handler a
/// process running as PID 1 in a container ignores SIGTERM and is killed.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    result = tokio::signal::ctrl_c() => log_signal_error(result),
                    _ = terminate.recv() => {}
                }
                return;
            }
            Err(error) => tracing::error!(%error, "could not listen for SIGTERM"),
        }
    }
    log_signal_error(tokio::signal::ctrl_c().await);
}

fn log_signal_error(result: std::io::Result<()>) {
    if let Err(error) = result {
        tracing::error!(%error, "could not listen for shutdown signal");
    }
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(handlers::overview))
        .route("/health", get(health))
        .route("/portfolios", get(handlers::portfolios))
        .route(
            "/portfolios/new",
            get(portfolio_handlers::new_portfolio).post(portfolio_handlers::save_portfolio),
        )
        .route("/portfolios/{id}", get(handlers::portfolio))
        .route("/transactions", get(handlers::transactions))
        .merge(transaction_routes())
        .merge(asset_routes())
        .route("/base", post(handlers::change_base))
        .route("/static/{name}", get(static_asset))
        .fallback(handlers::not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            local_requests,
        ))
        .with_state(state)
}

fn transaction_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/transactions/new",
            get(transaction_handlers::new_transaction)
                .post(transaction_handlers::create_transaction),
        )
        .route(
            "/transactions/{id}/edit",
            get(transaction_handlers::edit_transaction).post(transaction_handlers::save_edit),
        )
        .route(
            "/transactions/{id}/delete",
            post(transaction_handlers::remove_transaction),
        )
}

fn asset_routes() -> Router<AppState> {
    Router::new()
        .route("/assets", get(asset_handlers::assets))
        .route(
            "/assets/new",
            get(asset_handlers::new_asset).post(asset_handlers::create_asset),
        )
        .route(
            "/assets/{id}",
            get(asset_handlers::asset).post(asset_handlers::update_asset),
        )
        .route("/assets/{id}/prices", post(asset_handlers::create_price))
        .route("/assets/{id}/splits", post(split_handlers::save))
        .route("/assets/{id}/splits/delete", post(split_handlers::delete))
        .route("/assets/sync", post(asset_handlers::sync_prices))
}

/// Liveness for monitors and reverse proxies: a plain "ok" that reveals no
/// portfolio data, so a forward-auth proxy can leave it unauthenticated.
async fn health(State(state): State<AppState>) -> Response {
    if state.is_healthy() {
        (axum::http::StatusCode::OK, "ok").into_response()
    } else {
        (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "datastore unavailable",
        )
            .into_response()
    }
}

async fn local_requests(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if let Err(error) = validate_local_request(&state, &request) {
        return error.into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"));
    response
}

fn validate_local_request(state: &AppState, request: &Request) -> Result<(), WebError> {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    if !host.is_some_and(|host| state.origins.allows_host(host)) {
        return Err(WebError::forbidden(
            "Use the address printed when Tuifolio started.",
        ));
    }
    if request.method() != Method::GET && request.method() != Method::HEAD {
        validate_origin(request, &state.origins)?;
    }
    Ok(())
}

fn validate_origin(request: &Request, origins: &AllowedOrigins) -> Result<(), WebError> {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    if !origin.is_some_and(|origin| origins.allows_origin(origin)) {
        tracing::warn!("rejected a cross-origin write request");
        return Err(WebError::forbidden(
            "This form must be submitted from Tuifolio.",
        ));
    }
    Ok(())
}

async fn static_asset(axum::extract::Path(name): axum::extract::Path<String>) -> Response {
    let (content_type, content): (&str, &[u8]) = match name.as_str() {
        "style.css" => (
            "text/css; charset=utf-8",
            include_bytes!("../../static/style.css"),
        ),
        "app.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../static/app.js"),
        ),
        "privacy.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../static/privacy.js"),
        ),
        "htmx.min.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../static/htmx.min.js"),
        ),
        "plex-sans-latin.woff2" => (
            "font/woff2",
            include_bytes!("../../static/plex-sans-latin.woff2"),
        ),
        _ => return WebError::not_found().into_response(),
    };
    ([(header::CONTENT_TYPE, content_type)], Body::from(content)).into_response()
}
