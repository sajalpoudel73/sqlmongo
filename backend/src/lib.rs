mod api;
mod convert;
mod db;
mod expr;
mod plan;
pub mod seed;
mod vault;

use std::sync::Arc;

pub use api::router;
pub use db::{redact_uri, AppState};

pub async fn serve(addr: &str, state: Arc<AppState>) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(state)).await?;
    Ok(())
}

pub async fn serve_listener(
    listener: std::net::TcpListener,
    state: Arc<AppState>,
) -> anyhow::Result<()> {
    listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    axum::serve(listener, router(state)).await?;
    Ok(())
}
