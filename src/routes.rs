use crate::allowlist::require_allowlisted_table;
use crate::auth::require_jwt;
use crate::config::ServeConfig;
use crate::db::Db;
use crate::error::{AppResult, ServerError};
use crate::prefer::{CountMethod, ReturnMethod, parse_preference};
use crate::query::{
    compile_content_range, compile_delete, compile_exact_count, compile_insert, compile_select,
    compile_update, compile_update_single,
};
use crate::state::AppState;
use crate::token_cache::TokenFileCache;
use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, FailedToBufferBody};
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router, middleware};
use serde_json::{Map, Value as JsonValue};
use std::fs;
use std::net::SocketAddr;
use std::path::Path as FsPath;
use std::sync::Arc;
use tokio::net::TcpListener;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

pub struct App {
    router: Router,
    addr: SocketAddr,
}

impl App {
    pub async fn run(self) -> AppResult<()> {
        let listener = TcpListener::bind(self.addr)
            .await
            .map_err(ServerError::internal)?;
        tracing::info!(addr = %self.addr, "server started");
        axum::serve(listener, self.router)
            .with_graceful_shutdown(shutdown_signal())
            .await
            .map_err(ServerError::internal)
    }

    pub fn router(&self) -> Router {
        self.router.clone()
    }
}

pub fn build_app(config: ServeConfig) -> AppResult<App> {
    if config.auth_disabled {
        tracing::warn!(
            "--auth-disabled: every request is unauthenticated; the allowlist is the only access control"
        );
    } else {
        check_token_file(
            config
                .auth_token_file()
                .expect("auth enabled means a token file is configured"),
        )?;
    }
    let db = Db::open(&config.db_dsn)?;
    let state = Arc::new(AppState {
        db,
        allowlist: config.allowlist(),
        // Never read when auth is disabled; the cache only stats on read.
        token_cache: TokenFileCache::new(config.auth_token_file().cloned().unwrap_or_default()),
        auth_disabled: config.auth_disabled,
    });

    let addr = parse_addr(&config.http_addr)?;
    let router = api_router(state, config.verbose, &config.cors_origin);
    Ok(App { router, addr })
}

pub fn build_test_app(state: Arc<AppState>) -> Router {
    api_router(state, false, &[])
}

/// Like `build_test_app`, but with CORS origins for tests of the CORS layer.
pub fn build_test_app_with_cors(state: Arc<AppState>, cors_origins: &[String]) -> Router {
    api_router(state, false, cors_origins)
}

/// Fail fast on a token file that would make authentication meaningless:
/// empty, missing, or group/world-readable files are all fatal at startup.
fn check_token_file(path: &FsPath) -> AppResult<()> {
    match fs::metadata(path) {
        Ok(meta) if meta.len() == 0 => Err(ServerError::internal(format!(
            "--auth-token-file {} is empty: an empty secret lets anyone mint tokens",
            path.display()
        ))),
        Ok(meta) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let mode = meta.mode();
                if mode & 0o077 != 0 {
                    return Err(ServerError::internal(format!(
                        "--auth-token-file {} is group/world-readable (mode {:o}): \
                         chmod 600 it so other local users cannot mint tokens",
                        path.display(),
                        mode & 0o777
                    )));
                }
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Err(ServerError::internal(format!(
                "--auth-token-file {} does not exist: requests cannot be authenticated until it is provisioned",
                path.display()
            )))
        }
        Err(err) => Err(ServerError::internal(format!(
            "--auth-token-file {}: {err}",
            path.display()
        ))),
    }
}

/// Largest request body accepted on the write routes. A memory guard rather
/// than a feature limit: set far above any realistic payload.
pub const MAX_BODY_BYTES: usize = 100 * 1024 * 1024;

fn api_router(state: Arc<AppState>, verbose: bool, cors_origins: &[String]) -> Router {
    let table_routes = Router::new()
        .route(
            "/{table}",
            get(handle_select)
                .post(handle_insert)
                .patch(handle_update)
                .put(handle_update_single)
                .delete(handle_delete),
        )
        // Before the `route_layer`s: they wrap the fallback too, so 405s pass
        // through auth and the allowlist like every other response.
        .method_not_allowed_fallback(method_not_allowed)
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_allowlisted_table,
        ))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_jwt));

    let mut router = Router::new()
        .merge(table_routes)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state);

    if !cors_origins.is_empty() {
        let cors = if cors_origins.iter().any(|o| o == "*") {
            CorsLayer::permissive()
        } else {
            let origins: Vec<HeaderValue> = cors_origins
                .iter()
                .filter_map(|o| HeaderValue::from_str(o).ok())
                .collect();
            CorsLayer::new().allow_origin(origins)
        };
        router = router.layer(cors);
    }

    if verbose {
        router = router.layer(TraceLayer::new_for_http());
    }

    router
}

/// Body of a write request that declared a JSON content type.
///
/// Checks `Content-Type` before reading anything, so an unsupported media type
/// is reported without pulling the body in, and renders the size limit as the
/// regular JSON error shape instead of axum's plain-text rejection.
pub struct JsonPayload(pub Bytes);

impl<S: Send + Sync> FromRequest<S> for JsonPayload {
    type Rejection = ServerError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        ensure_json_content_type(req.headers())?;
        match Bytes::from_request(req, state).await {
            Ok(bytes) => Ok(Self(bytes)),
            Err(BytesRejection::FailedToBufferBody(FailedToBufferBody::LengthLimitError(_))) => {
                Err(ServerError::payload_too_large())
            }
            Err(other) => Err(ServerError::bad_request(other.body_text())),
        }
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        // Go handles both SIGINT and SIGTERM; containers stop with SIGTERM.
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

/// Names the implementation and its version on every response, success and
/// error alike. The value is our binary's name — deliberately not Go's
/// `sqlite-rest/<version>` — so operators can tell which server answered
/// (intentional divergence, see README).
fn server_header() -> HeaderValue {
    HeaderValue::from_str(&format!("sqlite_rest_rs/{}", env!("CARGO_PKG_VERSION")))
        .expect("server header is valid ASCII")
}

/// Security headers added to every response, success and error alike.
/// `nosniff` prevents a browser from interpreting a JSON response as HTML.
pub(crate) fn security_headers(headers: &mut HeaderMap) {
    headers.insert(header::SERVER, server_header());
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

fn parse_addr(raw: &str) -> AppResult<SocketAddr> {
    // Go default ":8080" means all interfaces; normalize for Rust SocketAddr.
    let normalized = if let Some(port) = raw.strip_prefix(':') {
        format!("0.0.0.0:{port}")
    } else {
        raw.to_string()
    };
    normalized
        .parse()
        .map_err(|err| ServerError::bad_request(format!("invalid --http-addr: {err}")))
}

async fn handle_select(
    State(state): State<Arc<AppState>>,
    Path(table): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> AppResult<Response> {
    let select = compile_select(&table, &uri, &headers)?;
    let rows = state.db_query_maps(select).await?;

    // Go parses preferences only after the select has run, so an invalid
    // query surfaces before an invalid Prefer header does.
    let preference = parse_preference(&headers)?;

    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    security_headers(&mut response_headers);

    let mut status = StatusCode::OK;
    let mut total = "*".to_string();
    if preference.count == CountMethod::Exact {
        status = StatusCode::PARTIAL_CONTENT;
        let count_q = compile_exact_count(&table, &uri)?;
        total = state.db_query_count(count_q).await?.to_string();
    }
    if let Some(range) = compile_content_range(&uri, &headers, &total) {
        response_headers.insert("Range-Unit", HeaderValue::from_static("items"));
        response_headers.insert(
            "Content-Range",
            HeaderValue::from_str(&range).map_err(ServerError::internal)?,
        );
    }

    Ok((status, response_headers, Json(rows)).into_response())
}

async fn handle_insert(
    State(state): State<Arc<AppState>>,
    Path(table): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: JsonPayload,
) -> AppResult<Response> {
    let preference = parse_preference(&headers)?;
    let rows = parse_payload_rows(&body.0)?;
    let compiled = compile_insert(&table, &uri, &rows, preference)?;

    if preference.return_method == ReturnMethod::Representation {
        let returned = state.db_query_maps(compiled).await?;
        return Ok(json_status(StatusCode::CREATED, returned));
    }

    state.db_execute(compiled).await?;
    Ok(empty_status(StatusCode::CREATED))
}

async fn handle_update(
    State(state): State<Arc<AppState>>,
    Path(table): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: JsonPayload,
) -> AppResult<Response> {
    let preference = parse_preference(&headers)?;
    let row = parse_payload_object(&body.0)?;
    let compiled = compile_update(&table, &uri, &row, false, preference)?;

    if preference.return_method == ReturnMethod::Representation {
        let returned = state.db_query_maps(compiled).await?;
        return Ok(json_status(StatusCode::ACCEPTED, returned));
    }

    state.db_execute(compiled).await?;
    Ok(empty_status(StatusCode::ACCEPTED))
}

async fn handle_update_single(
    State(state): State<Arc<AppState>>,
    Path(table): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: JsonPayload,
) -> AppResult<Response> {
    let preference = parse_preference(&headers)?;
    let row = parse_payload_object(&body.0)?;
    let compiled = compile_update_single(&table, &uri, &row, preference)?;

    if preference.return_method == ReturnMethod::Representation {
        let returned = state.db_query_maps(compiled).await?;
        return Ok(json_status(StatusCode::OK, returned));
    }

    state.db_execute(compiled).await?;
    Ok(empty_status(StatusCode::OK))
}

async fn handle_delete(
    State(state): State<Arc<AppState>>,
    Path(table): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> AppResult<Response> {
    let preference = parse_preference(&headers)?;
    let compiled = compile_delete(&table, &uri, preference)?;

    if preference.return_method == ReturnMethod::Representation {
        let returned = state.db_query_maps(compiled).await?;
        return Ok(json_status(StatusCode::ACCEPTED, returned));
    }

    state.db_execute(compiled).await?;
    Ok(empty_status(StatusCode::ACCEPTED))
}

fn parse_payload_rows(body: &Bytes) -> AppResult<Vec<Map<String, JsonValue>>> {
    // A payload that is not valid JSON is treated like an unsupported media
    // type, matching the status Go answers for it.
    let value: JsonValue =
        serde_json::from_slice(body).map_err(|_| ServerError::unsupported_media_type())?;
    match value {
        JsonValue::Array(items) => items
            .into_iter()
            .map(|item| match item {
                JsonValue::Object(map) => Ok(map),
                _ => Err(ServerError::unsupported_media_type()),
            })
            .collect(),
        JsonValue::Object(map) => Ok(vec![map]),
        // Go unmarshals `null` into a nil map without error -> empty payload.
        JsonValue::Null => Ok(vec![Map::new()]),
        _ => Err(ServerError::unsupported_media_type()),
    }
}

fn parse_payload_object(body: &Bytes) -> AppResult<Map<String, JsonValue>> {
    // Check order: columns first, then row count.
    let rows = parse_payload_rows(body)?;
    let has_columns = rows.iter().any(|row| !row.is_empty());
    if !has_columns {
        return Err(ServerError::bad_request("no columns to insert"));
    }
    if rows.len() > 1 {
        return Err(ServerError::bad_request("too many data to update"));
    }
    Ok(rows.into_iter().next().unwrap())
}

fn ensure_json_content_type(headers: &HeaderMap) -> AppResult<()> {
    let Some(raw) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return Err(ServerError::unsupported_media_type());
    };
    let mt = raw.split(';').next().unwrap_or_default().trim();
    if !mt.eq_ignore_ascii_case("application/json") {
        return Err(ServerError::unsupported_media_type());
    }
    Ok(())
}

/// Every response — success and error, with or without a body — declares the
/// API's media type. Remote consumers' SDKs gate JSON decoding on the header;
/// an empty 201/202/405 without `Content-Type` fails client-side even when
/// the status is correct. Go omits the header on empty bodies (intentional
/// divergence, see README).
fn empty_status(status: StatusCode) -> Response {
    let mut headers = HeaderMap::new();
    security_headers(&mut headers);
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    (status, headers).into_response()
}

/// Go's mux answers 405 with an empty body when the path matches a table
/// route but the method is not one of GET/POST/PATCH/PUT/DELETE. Registered
/// before the `route_layer`s so the auth and allowlist middleware still wrap
/// it: an unauthenticated request to an unsupported method answers 401, not
/// 405, matching Go.
async fn method_not_allowed() -> Response {
    empty_status(StatusCode::METHOD_NOT_ALLOWED)
}

fn json_status(status: StatusCode, body: impl serde::Serialize) -> Response {
    let mut headers = HeaderMap::new();
    security_headers(&mut headers);
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    (status, headers, Json(body)).into_response()
}
