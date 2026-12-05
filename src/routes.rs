use crate::allowlist::require_allowlisted_table;
use crate::auth::require_jwt;
use crate::config::ServeConfig;
use crate::db::Db;
use crate::error::{AppResult, ServerError};
use crate::prefer::{CountMethod, Preference, ReturnMethod, parse_preference};
use crate::query::{
    MutationRangeKind, RequestQuery, SelectParams, compile_content_range, compile_delete,
    compile_exact_count, compile_insert, compile_select, compile_update, compile_update_single,
    mutation_content_range,
};
use crate::state::AppState;
use crate::token_cache::{TokenFileCache, check_token_file};
use axum::body::{Body, Bytes};
use axum::extract::rejection::{BytesRejection, FailedToBufferBody};
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Router, middleware};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder as ConnectionBuilder;
use hyper_util::service::TowerToHyperService;
use serde_json::{Map, Value as JsonValue};
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

pub struct App {
    router: Router,
    addr: SocketAddr,
    /// How long a request may take to deliver its whole head.
    head_timeout: Duration,
}

impl App {
    /// Serve until SIGINT or SIGTERM. Connections that are idle when the
    /// signal arrives are closed at once; requests in flight are let finish.
    pub async fn run(self) -> AppResult<()> {
        use tokio::sync::watch;

        let listener = TcpListener::bind(self.addr)
            .await
            .map_err(ServerError::internal)?;
        tracing::info!(addr = %self.addr, "server started");

        let mut connections = ConnectionBuilder::new(TokioExecutor::new());
        // A request head that is not complete within the budget ends its
        // connection. hyper applies this timeout only when it has a timer,
        // and `axum::serve`, which this accept loop stands in for, sets
        // none: without one, a client that dribbles a request line holds its
        // connection for good. hyper counts from the first byte, so this is
        // about requests that have started; a connection on which nothing
        // ever arrives, and a keep-alive connection idling between requests,
        // are left to a reverse proxy's idle timeout.
        connections
            .http1()
            .timer(TokioTimer::new())
            .header_read_timeout(self.head_timeout);

        // Shutdown is signalled by dropping `shutting_down`, whose receivers
        // every connection holds; the connections still being served each
        // hold a receiver of `open`, so it is empty once all of them are done.
        let (shutting_down, shutdown_rx) = watch::channel(());
        tokio::spawn(async move {
            shutdown_signal().await;
            drop(shutdown_rx);
        });
        let (open, open_rx) = watch::channel(());

        loop {
            let accepted = tokio::select! {
                _ = shutting_down.closed() => break,
                accepted = listener.accept() => accepted,
            };
            let (stream, peer) = match accepted {
                Ok(accepted) => accepted,
                Err(err) => {
                    tracing::debug!("could not accept a connection: {err}");
                    continue;
                }
            };
            let shutting_down = shutting_down.clone();
            let open_rx = open_rx.clone();
            let service = TowerToHyperService::new(self.router.clone());
            let connection = connections
                .serve_connection_with_upgrades(TokioIo::new(stream), service)
                .into_owned();
            tokio::spawn(async move {
                let mut connection = pin!(connection);
                let result = tokio::select! {
                    result = connection.as_mut() => result,
                    _ = shutting_down.closed() => {
                        // Lets a request in flight finish, and closes an idle
                        // connection now.
                        connection.as_mut().graceful_shutdown();
                        connection.as_mut().await
                    }
                };
                if let Err(err) = result {
                    tracing::debug!("connection from {peer} ended early: {err}");
                }
                drop(open_rx);
            });
        }

        // No new connections now; the open ones finish what they are doing.
        drop(open_rx);
        drop(listener);
        drop(shutting_down);
        open.closed().await;
        Ok(())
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
    let db = Db::open(&config.db_dsn, config.db_pool_max, config.foreign_keys)?;
    // Never read when auth is disabled; the cache only stats on read.
    let token_cache = TokenFileCache::new(config.auth_token_file().cloned().unwrap_or_default());
    let state = Arc::new(AppState::new(
        db,
        config.allowlist(),
        token_cache,
        config.auth_disabled,
        config.require_exp,
    ));

    let addr = parse_addr(&config.http_addr)?;
    let limits = HttpLimits {
        max_body_bytes: config.max_body_bytes,
        request_timeout: config.request_timeout(),
    };
    let router = api_router(state, limits, config.verbose, &config.cors_origin);
    Ok(App {
        router,
        addr,
        head_timeout: limits.request_timeout,
    })
}

pub fn build_test_app(state: Arc<AppState>) -> Router {
    api_router(state, HttpLimits::default(), false, &[])
}

/// Like `build_test_app`, but with CORS origins for tests of the CORS layer.
pub fn build_test_app_with_cors(state: Arc<AppState>, cors_origins: &[String]) -> Router {
    api_router(state, HttpLimits::default(), false, cors_origins)
}

/// Like `build_test_app`, but with the HTTP limits a server would get from
/// its flags, so tests can exercise the body cap and the request timeout.
pub fn build_test_app_with_limits(state: Arc<AppState>, limits: HttpLimits) -> Router {
    api_router(state, limits, false, &[])
}

/// Resource limits of the HTTP layer, applied to every route.
#[derive(Debug, Clone, Copy)]
pub struct HttpLimits {
    /// Largest request body accepted on the write routes.
    pub max_body_bytes: usize,
    /// Budget for one request. Its whole head has to arrive within the
    /// budget, counted from its first byte, and the rest of the request —
    /// body and database work — has to finish within it.
    pub request_timeout: Duration,
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self {
            max_body_bytes: crate::config::DEFAULT_MAX_BODY_BYTES,
            request_timeout: Duration::from_secs(crate::config::DEFAULT_REQUEST_TIMEOUT_SECS),
        }
    }
}

fn api_router(
    state: Arc<AppState>,
    limits: HttpLimits,
    verbose: bool,
    cors_origins: &[String],
) -> Router {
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
        .layer(DefaultBodyLimit::max(limits.max_body_bytes))
        .with_state(state);

    // Inside CORS so that a timed-out request still carries the CORS headers
    // a browser needs to read the 408, and outside everything else so that
    // the whole of the request falls under the one budget.
    let budget = limits.request_timeout;
    router = router.layer(middleware::from_fn(move |req, next| {
        request_timeout(req, next, budget)
    }));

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

/// One time budget for the request once its head has arrived. The handler
/// future includes reading the request body, so a client that announces a
/// body and then stops sending is answered rather than waited on; a head
/// that never completes is cut off by hyper's header read timeout, which
/// `App::run` arms with the same budget. When the budget runs out the
/// handler is dropped, which cancels everything still waiting on it — a
/// place in the database queue included. Work already handed to a blocking
/// thread (a SQLite call) runs to completion on its own.
async fn request_timeout(req: Request, next: middleware::Next, budget: Duration) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    match tokio::time::timeout(budget, next.run(req)).await {
        Ok(response) => response,
        Err(_) => {
            tracing::warn!(%method, path, budget_secs = budget.as_secs(), "request timed out");
            ServerError::request_timeout().into_response()
        }
    }
}

/// Body of a write request that declared a JSON content type.
///
/// Checks `Content-Type` before reading anything, so an unsupported media type
/// is reported without pulling the body in, and renders the size limit as the
/// regular JSON error shape instead of axum's plain-text rejection. The limit
/// itself is axum's `DefaultBodyLimit` (see [`HttpLimits::max_body_bytes`]).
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

/// Headers of every response with a JSON body. Remote consumers' SDKs gate
/// JSON decoding on `Content-Type`, so it is declared even where Go omits it
/// (intentional divergence, see README).
fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    security_headers(&mut headers);
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers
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
    // The query string is decoded once and validated in full up front; the
    // count and the `Content-Range` header reuse the same parsed request.
    let query = RequestQuery::parse(&uri);
    let params = SelectParams::parse(&table, &query, &headers)?;
    let (rows, _) = state.db_query_json(compile_select(&params)).await?;

    // Go parses preferences only after the select has run, so an invalid
    // query surfaces before an invalid Prefer header does.
    let preference = parse_preference(&headers)?;

    let mut status = StatusCode::OK;
    let mut total = "*".to_string();
    if preference.count == CountMethod::Exact {
        status = StatusCode::PARTIAL_CONTENT;
        total = state
            .db_query_count(compile_exact_count(&params))
            .await?
            .to_string();
    }

    let mut response_headers = json_headers();
    response_headers.insert("Range-Unit", HeaderValue::from_static("items"));
    response_headers.insert(
        "Content-Range",
        HeaderValue::from_str(&compile_content_range(&params, &total))
            .map_err(ServerError::internal)?,
    );

    Ok((status, response_headers, Body::from(rows)).into_response())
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
    let compiled = compile_insert(&table, &RequestQuery::parse(&uri), &rows, preference)?;

    // PostgREST: POST is 201 Created; body only with return=representation.
    if preference.return_method == ReturnMethod::Representation {
        let (returned, affected) = state.db_query_json(compiled).await?;
        return Ok(json_mutation(
            StatusCode::CREATED,
            preference,
            MutationRangeKind::InsertOrDelete,
            affected,
            returned,
        ));
    }

    let affected = state.db_execute(compiled).await?;
    Ok(empty_mutation(
        StatusCode::CREATED,
        preference,
        Some(MutationRangeKind::InsertOrDelete),
        affected,
    ))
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
    let compiled = compile_update(&table, &RequestQuery::parse(&uri), &row, false, preference)?;

    // PostgREST PATCH: 204 empty by default; 200 + rows with return=representation.
    if preference.return_method == ReturnMethod::Representation {
        let (returned, affected) = state.db_query_json(compiled).await?;
        return Ok(json_mutation(
            StatusCode::OK,
            preference,
            MutationRangeKind::Update,
            affected,
            returned,
        ));
    }

    let affected = state.db_execute(compiled).await?;
    Ok(empty_mutation(
        StatusCode::NO_CONTENT,
        preference,
        Some(MutationRangeKind::Update),
        affected,
    ))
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
    let compiled = compile_update_single(&table, &RequestQuery::parse(&uri), &row, preference)?;

    // PUT is our single-row update (not a PostgREST verb); same status shape as PATCH.
    if preference.return_method == ReturnMethod::Representation {
        let (returned, affected) = state.db_query_json(compiled).await?;
        return Ok(json_mutation(
            StatusCode::OK,
            preference,
            MutationRangeKind::Update,
            affected,
            returned,
        ));
    }

    let affected = state.db_execute(compiled).await?;
    Ok(empty_mutation(
        StatusCode::NO_CONTENT,
        preference,
        Some(MutationRangeKind::Update),
        affected,
    ))
}

async fn handle_delete(
    State(state): State<Arc<AppState>>,
    Path(table): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> AppResult<Response> {
    let preference = parse_preference(&headers)?;
    let compiled = compile_delete(&table, &RequestQuery::parse(&uri), preference)?;

    // PostgREST DELETE: 204 empty by default; 200 + rows with return=representation.
    if preference.return_method == ReturnMethod::Representation {
        let (returned, affected) = state.db_query_json(compiled).await?;
        return Ok(json_mutation(
            StatusCode::OK,
            preference,
            MutationRangeKind::InsertOrDelete,
            affected,
            returned,
        ));
    }

    let affected = state.db_execute(compiled).await?;
    Ok(empty_mutation(
        StatusCode::NO_CONTENT,
        preference,
        Some(MutationRangeKind::InsertOrDelete),
        affected,
    ))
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

/// PostgREST-shaped empty mutation (or 405) response: no body and no
/// `Content-Type`, so clients that gate JSON decoding on the media type do
/// not try to parse nothing. Mutations carry `Content-Range`; 405 does not.
fn empty_mutation(
    status: StatusCode,
    preference: Preference,
    range: Option<MutationRangeKind>,
    affected: usize,
) -> Response {
    let mut headers = HeaderMap::new();
    security_headers(&mut headers);
    apply_mutation_headers(&mut headers, preference, range, affected);
    (status, headers).into_response()
}

/// A response whose body is JSON text that was serialized upstream, row by
/// row, rather than built as `serde_json::Value`s first.
fn json_mutation(
    status: StatusCode,
    preference: Preference,
    range: MutationRangeKind,
    affected: usize,
    body: Vec<u8>,
) -> Response {
    let mut headers = json_headers();
    apply_mutation_headers(&mut headers, preference, Some(range), affected);
    (status, headers, Body::from(body)).into_response()
}

fn apply_mutation_headers(
    headers: &mut HeaderMap,
    preference: Preference,
    range: Option<MutationRangeKind>,
    affected: usize,
) {
    if let Some(kind) = range {
        let value = mutation_content_range(kind, affected, preference.count == CountMethod::Exact);
        headers.insert(
            "Content-Range",
            HeaderValue::from_str(&value).expect("Content-Range is ASCII"),
        );
    }
    if let Some(applied) = preference.preference_applied() {
        headers.insert(
            "Preference-Applied",
            HeaderValue::from_str(&applied).expect("Preference-Applied is ASCII"),
        );
    }
}

/// Go's mux answers 405 with an empty body when the path matches a table
/// route but the method is not one of GET/POST/PATCH/PUT/DELETE. Registered
/// before the `route_layer`s so the auth and allowlist middleware still wrap
/// it: an unauthenticated request to an unsupported method answers 401, not
/// 405, matching Go.
async fn method_not_allowed() -> Response {
    empty_mutation(
        StatusCode::METHOD_NOT_ALLOWED,
        Preference::default(),
        None,
        0,
    )
}
