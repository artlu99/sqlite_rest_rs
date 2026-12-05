#![allow(dead_code)] // shared helpers; not every test file uses every symbol

use axum::Router;
use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde::Serialize;
use sqlite_rest_rs::db::Db;
use sqlite_rest_rs::routes::{
    HttpLimits, build_test_app, build_test_app_with_cors, build_test_app_with_limits,
};
use sqlite_rest_rs::state::AppState;
use sqlite_rest_rs::token_cache::TokenFileCache;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use tempfile::NamedTempFile;
use tower::ServiceExt;

#[derive(Serialize)]
struct Claims {
    sub: String,
    exp: i64,
}

/// Unix timestamp `seconds` from now, for minting valid test tokens.
pub fn now_plus(seconds: i64) -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + seconds
}

pub struct TestEnv {
    pub state: Arc<AppState>,
    pub token: String,
    pub token_file: NamedTempFile,
}

impl TestEnv {
    pub fn app(&self) -> Router {
        build_test_app(self.state.clone())
    }

    pub fn app_with_cors(&self, origins: &[&str]) -> Router {
        build_test_app_with_cors(
            self.state.clone(),
            &origins.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(),
        )
    }

    /// The same routes with the HTTP limits a server takes from its flags.
    pub fn app_with_limits(&self, limits: HttpLimits) -> Router {
        build_test_app_with_limits(self.state.clone(), limits)
    }

    pub fn bearer(&self) -> String {
        format!("Bearer {}", self.token)
    }

    pub fn mint_token_for_secret(&self, secret: &[u8]) -> String {
        encode(
            &Header::new(Algorithm::HS256),
            &Claims {
                sub: "test".into(),
                exp: now_plus(3600),
            },
            &EncodingKey::from_secret(secret),
        )
        .unwrap()
    }

    /// HS256 token with arbitrary claims, signed with the env's secret.
    pub fn mint(&self, claims: &serde_json::Value) -> String {
        self.mint_with(Algorithm::HS256, claims)
    }

    /// Token with arbitrary claims under any HMAC algorithm, signed with the
    /// env's secret.
    pub fn mint_with(&self, algorithm: Algorithm, claims: &serde_json::Value) -> String {
        encode(
            &Header::new(algorithm),
            claims,
            &EncodingKey::from_secret(b"topsecret"),
        )
        .unwrap()
    }

    pub fn rewrite_secret(&self, secret: &[u8]) {
        std::fs::write(self.token_file.path(), secret).unwrap();
        // The token cache reloads whenever the file's mtime differs from the
        // one it cached. Advance the timestamp explicitly instead of sleeping
        // past a filesystem's (possibly whole-second) resolution.
        let file = std::fs::File::options()
            .write(true)
            .open(self.token_file.path())
            .unwrap();
        let modified = file.metadata().unwrap().modified().unwrap();
        file.set_modified(modified + std::time::Duration::from_secs(1))
            .unwrap();
    }
}

/// An environment over a private in-memory database: one connection, since
/// no other connection could see its tables. Most tests want exactly that.
pub fn make_env(allow: &[&str], schema_sql: &str) -> TestEnv {
    env_with(
        Db::open_in_memory().unwrap(),
        allow,
        schema_sql,
        false,
        false,
    )
}

/// Like [`make_env`], with `PRAGMA foreign_keys=ON` (the `--foreign-keys` flag).
pub fn make_env_with_foreign_keys(allow: &[&str], schema_sql: &str) -> TestEnv {
    env_with(
        Db::open_in_memory_with_foreign_keys().unwrap(),
        allow,
        schema_sql,
        false,
        false,
    )
}

/// Env with JWT auth disabled (`--auth-disabled`).
pub fn make_env_no_auth(allow: &[&str], schema_sql: &str) -> TestEnv {
    env_with(
        Db::open_in_memory().unwrap(),
        allow,
        schema_sql,
        true,
        false,
    )
}

/// Env with `--require-exp`: tokens must carry an `exp` claim.
pub fn make_env_exp_required(allow: &[&str], schema_sql: &str) -> TestEnv {
    env_with(
        Db::open_in_memory().unwrap(),
        allow,
        schema_sql,
        false,
        true,
    )
}

/// Env over a file-backed database in `dir`, where the connection pool and
/// WAL journalling apply, as they do for a real server.
pub fn make_env_on_disk(dir: &Path, pool_max: usize, allow: &[&str], schema_sql: &str) -> TestEnv {
    make_env_on_disk_with(dir, pool_max, allow, schema_sql, false)
}

/// Like [`make_env_on_disk`], optionally with foreign-key enforcement.
pub fn make_env_on_disk_with(
    dir: &Path,
    pool_max: usize,
    allow: &[&str],
    schema_sql: &str,
    foreign_keys: bool,
) -> TestEnv {
    let target = dir.join("test.db");
    env_with(
        Db::open(target.to_str().unwrap(), pool_max, foreign_keys).unwrap(),
        allow,
        schema_sql,
        false,
        false,
    )
}

/// An environment over a database the test opened itself.
pub fn make_env_on(db: Db, allow: &[&str], schema_sql: &str) -> TestEnv {
    env_with(db, allow, schema_sql, false, false)
}

fn env_with(
    db: Db,
    allow: &[&str],
    schema_sql: &str,
    auth_disabled: bool,
    require_exp: bool,
) -> TestEnv {
    if !schema_sql.is_empty() {
        db.execute_sql(schema_sql).unwrap();
    }

    let token_file = NamedTempFile::new().unwrap();
    let secret = b"topsecret".to_vec();
    std::fs::write(token_file.path(), &secret).unwrap();

    let state = Arc::new(AppState::new(
        db,
        allow
            .iter()
            .map(|s| (*s).to_string())
            .collect::<HashSet<_>>(),
        // Never read when auth is disabled; the cache only stats on read.
        TokenFileCache::new(token_file.path()),
        auth_disabled,
        require_exp,
    ));

    let token = encode(
        &Header::new(Algorithm::HS256),
        &Claims {
            sub: "test".into(),
            exp: now_plus(3600),
        },
        &EncodingKey::from_secret(&secret),
    )
    .unwrap();

    TestEnv {
        state,
        token,
        token_file,
    }
}

pub fn books_env(allow: &[&str]) -> TestEnv {
    make_env(
        allow,
        "CREATE TABLE books (
            id INTEGER PRIMARY KEY,
            title TEXT NOT NULL,
            author TEXT NOT NULL,
            price REAL NOT NULL
         );",
    )
}

pub async fn body_bytes(body: Body) -> axum::body::Bytes {
    body.collect().await.unwrap().to_bytes()
}

/// A request body that delivers `first` and then never ends — a client that
/// announced more and stopped sending. Kept alive for as long as the returned
/// body is.
pub fn stalling_body(first: &[u8]) -> Body {
    use futures_util::StreamExt as _;
    let first = Ok(first.to_vec());
    let chunks =
        futures_util::stream::once(async move { first }).chain(futures_util::stream::pending::<
            Result<Vec<u8>, std::io::Error>,
        >());
    Body::from_stream(chunks)
}

pub async fn body_json(body: Body) -> serde_json::Value {
    let bytes = body_bytes(body).await;
    if bytes.is_empty() {
        return serde_json::Value::Null;
    }
    serde_json::from_slice(&bytes).unwrap()
}

pub async fn send(app: Router, req: Request<Body>) -> Response<Body> {
    app.oneshot(req).await.unwrap()
}

pub fn get(uri: &str, auth: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("Authorization", auth)
        .body(Body::empty())
        .unwrap()
}

pub fn json_req(method: &str, uri: &str, auth: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", auth)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

pub fn json_req_prefer(
    method: &str,
    uri: &str,
    auth: &str,
    prefer: &str,
    body: &str,
) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", auth)
        .header("Content-Type", "application/json")
        .header("Prefer", prefer)
        .body(Body::from(body.to_string()))
        .unwrap()
}

pub async fn assert_json_message(resp: Response<Body>, status: StatusCode, message: &str) {
    assert_eq!(resp.status(), status);
    let v = body_json(resp.into_body()).await;
    assert_eq!(v["message"], message);
}
