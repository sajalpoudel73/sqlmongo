//! HTTP API + embedded static frontend.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{json, Value};
use tower_http::cors::{AllowOrigin, CorsLayer};

use crate::db::{redact_uri, ApiError, AppState};

#[derive(RustEmbed)]
#[folder = "static/"]
struct Assets;

type Shared = Arc<AppState>;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let code = match self.stage {
            "parse" | "translate" => StatusCode::BAD_REQUEST,
            "connect" => StatusCode::CONFLICT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (code, Json(json!({"error": self.message, "stage": self.stage}))).into_response()
    }
}

pub fn router(state: Shared) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/connect", post(connect))
        .route("/api/connections", get(connections).post(save_connection))
        .route("/api/connections/{id}", axum::routing::delete(delete_connection))
        .route("/api/connections/{id}/connect", post(connect_saved))
        .route("/api/table", get(table_page))
        .route("/api/database", post(database))
        .route("/api/schema", get(schema))
        .route("/api/fields", get(fields))
        .route("/api/query", post(query))
        .route("/api/translate", post(translate))
        .fallback(static_handler)
        .layer(
            CorsLayer::new()
                .allow_origin(AllowOrigin::list([
                    HeaderValue::from_static("http://tauri.localhost"),
                    HeaderValue::from_static("https://tauri.localhost"),
                    HeaderValue::from_static("tauri://localhost"),
                ]))
                .allow_methods([Method::GET, Method::POST, Method::DELETE])
                .allow_headers([header::CONTENT_TYPE]),
        )
        .with_state(state)
}

async fn status_json(st: &AppState) -> Value {
    match st.conn().await {
        Ok(c) => json!({
            "connected": true,
            "database": c.db_name,
            "uri": redact_uri(&c.uri),
            "databases": st.databases().await,
            "defaultUri": redact_uri(&st.default_uri),
        }),
        Err(_) => json!({"connected": false, "defaultUri": redact_uri(&st.default_uri)}),
    }
}

async fn status(State(st): State<Shared>) -> Json<Value> {
    Json(status_json(&st).await)
}

#[derive(Deserialize)]
struct ConnectReq {
    uri: String,
    database: Option<String>,
}

async fn connect(State(st): State<Shared>, Json(r): Json<ConnectReq>) -> Result<Json<Value>, ApiError> {
    st.connect(r.uri.trim(), r.database.as_deref())
        .await
        .map_err(|e| ApiError { stage: "connect_failed", message: e.to_string() })?;
    Ok(Json(status_json(&st).await))
}

#[derive(Deserialize)]
struct SaveConnectionReq {
    name: String,
    uri: String,
    database: Option<String>,
}

async fn connections() -> Result<Json<Value>, ApiError> {
    let items = crate::vault::list()
        .map_err(|_| ApiError { stage: "vault", message: "Could not read the connection vault".into() })?;
    Ok(Json(json!({"connections": items})))
}

async fn save_connection(Json(r): Json<SaveConnectionReq>) -> Result<Json<Value>, ApiError> {
    let options = mongodb::options::ClientOptions::parse(r.uri.trim())
        .await
        .map_err(|_| ApiError { stage: "parse", message: "Invalid MongoDB connection string".into() })?;
    let database = r.database
        .filter(|database| !database.trim().is_empty())
        .or(options.default_database);
    let item = crate::vault::save(&r.name, r.uri.trim(), database)
        .map_err(|e| ApiError { stage: "vault", message: e.to_string() })?;
    Ok(Json(json!({"connection": item})))
}

async fn connect_saved(State(st): State<Shared>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    let (saved, uri) = crate::vault::get(&id)
        .map_err(|_| ApiError { stage: "vault", message: "Could not load the saved connection".into() })?;
    st.connect(&uri, saved.database.as_deref())
        .await
        .map_err(|e| ApiError { stage: "connect_failed", message: e.to_string() })?;
    Ok(Json(status_json(&st).await))
}

async fn delete_connection(Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    crate::vault::delete(&id)
        .map_err(|_| ApiError { stage: "vault", message: "Could not delete the saved connection".into() })?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct DbReq {
    database: String,
}

async fn database(State(st): State<Shared>, Json(r): Json<DbReq>) -> Result<Json<Value>, ApiError> {
    st.use_db(r.database.trim()).await?;
    Ok(Json(status_json(&st).await))
}

async fn schema(State(st): State<Shared>) -> Result<Json<Value>, ApiError> {
    let names = st.collection_names().await?;
    let out: Vec<Value> = names
        .into_iter()
        .map(|name| json!({"name": name, "type": "collection", "count": null}))
        .collect();
    let c = st.conn().await?;
    Ok(Json(json!({"database": c.db_name, "collections": out})))
}

#[derive(Deserialize)]
struct FieldsQ {
    collection: String,
    refresh: Option<bool>,
}

async fn fields(State(st): State<Shared>, Query(q): Query<FieldsQ>) -> Result<Json<Value>, ApiError> {
    let s = st.sample(&q.collection, q.refresh.unwrap_or(false)).await?;
    Ok(Json(json!({"fields": s.fields, "sampled": s.sampled})))
}

#[derive(Deserialize)]
struct TableQ {
    collection: String,
    page: Option<usize>,
    #[serde(rename = "pageSize")]
    page_size: Option<usize>,
}

async fn table_page(State(st): State<Shared>, Query(q): Query<TableQ>) -> Result<Json<Value>, ApiError> {
    let page_size = q.page_size.unwrap_or(100).clamp(1, 500);
    let out = st.table_page(&q.collection, q.page.unwrap_or(0), page_size).await?;
    Ok(Json(serde_json::to_value(out).unwrap()))
}

#[derive(Deserialize)]
struct QueryReq {
    sql: String,
    #[serde(rename = "maxRows")]
    max_rows: Option<usize>,
}

async fn query(State(st): State<Shared>, Json(r): Json<QueryReq>) -> Result<Json<Value>, ApiError> {
    let max = r.max_rows.unwrap_or(1000).clamp(1, 50_000);
    let out = st.run_sql(&r.sql, max).await?;
    Ok(Json(serde_json::to_value(out).unwrap()))
}

async fn translate(State(st): State<Shared>, Json(r): Json<QueryReq>) -> Result<Json<Value>, ApiError> {
    let (collection, pipeline) = st.translate(&r.sql).await?;
    Ok(Json(json!({"collection": collection, "pipeline": pipeline})))
}

async fn static_handler(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    let (file, name) = match Assets::get(path) {
        Some(f) => (f, path),
        None if !path.contains('.') && !path.starts_with("api/") => match Assets::get("index.html") {
            Some(f) => (f, "index.html"),
            None => return StatusCode::NOT_FOUND.into_response(),
        },
        None => return StatusCode::NOT_FOUND.into_response(),
    };
    let mime = mime_guess::from_path(name).first_or_octet_stream();
    let cache = if name.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    (
        [(header::CONTENT_TYPE, mime.as_ref().to_string()), (header::CACHE_CONTROL, cache.to_string())],
        file.data.into_owned(),
    )
        .into_response()
}
