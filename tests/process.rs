//! Process-level checks against the real binary: things an in-process
//! `oneshot` test cannot see, such as whether the server survives a request
//! (stack limits are a property of the runtime's threads, not of the router)
//! and what the CLI does before any request is served.
mod common;

use common::make_env;
use sqlite_rest_rs::db::Db;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_sqlite_rest_rs");

struct Server {
    child: Child,
    port: u16,
    /// Start-up log; kept alive so it can be read if the server dies early.
    _log: tempfile::NamedTempFile,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Run the real binary with the given database target and fail if it exits
/// before it starts listening.
fn start(db_target: &str, token_file: &Path) -> Server {
    let port = free_port();
    let log = tempfile::NamedTempFile::new().unwrap();
    let log_file = log.reopen().unwrap();

    // From here on the child is owned by `Server`, so every exit path (early
    // exit, panic) reaps it.
    let mut server = Server {
        child: Command::new(BIN)
            .args([
                "serve",
                "--db-dsn",
                db_target,
                "--auth-token-file",
                token_file.to_str().unwrap(),
                "--security-allow-table",
                "test",
                "--http-addr",
                &format!("127.0.0.1:{port}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file))
            .spawn()
            .unwrap(),
        port,
        _log: log,
    };

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(status) = server.child.try_wait().unwrap() {
            let err = std::fs::read_to_string(server._log.path()).unwrap();
            panic!("server exited early with {status}: {err}");
        }
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return server;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("server did not start listening");
}

/// One raw HTTP/1.1 request over TCP; returns the status line.
fn request(port: u16, method: &str, target: &str, token: &str, body: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    write!(
        stream,
        "{method} {target} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(!response.is_empty(), "connection closed without a response");
    response.lines().next().unwrap().to_string()
}

/// A fresh directory holding a token file (secret `topsecret`) and the token
/// that matches it; `(token, token_file)`.
fn credentials() -> (tempfile::TempDir, String, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let env = make_env(&[], "");
    let token_file = dir.path().join("test.token");
    std::fs::copy(env.token_file.path(), &token_file).unwrap();
    (dir, env.token, token_file)
}

/// Deeply nested filters once overflowed a worker thread's stack and aborted
/// the whole process. The parser now refuses them, and the server must answer
/// the next request as if nothing happened.
#[test]
fn server_survives_deeply_nested_filters() {
    let (dir, token, token_file) = credentials();
    let db = dir.path().join("books.db");
    let target = db.to_str().unwrap();
    Db::open(target)
        .unwrap()
        .execute_sql(
            "CREATE TABLE test (id INTEGER PRIMARY KEY); INSERT INTO test (id) VALUES (1);",
        )
        .unwrap();

    let mut server = start(target, &token_file);
    for depth in [3_000, 10_000] {
        let chain = format!("{}(id.eq.1)", "not.".repeat(depth));
        let status = request(
            server.port,
            "GET",
            &format!("/test?select=id&or={chain}"),
            &token,
            "",
        );
        assert!(
            status.starts_with("HTTP/1.1 400"),
            "depth {depth}: {status}"
        );

        let chain = format!("{}id.eq.1{}", "and(".repeat(depth), ")".repeat(depth));
        let status = request(
            server.port,
            "GET",
            &format!("/test?select=id&or={chain}"),
            &token,
            "",
        );
        assert!(
            status.starts_with("HTTP/1.1 400"),
            "depth {depth}: {status}"
        );
    }

    // Still up, and still answering ordinary requests.
    let status = request(server.port, "GET", "/test?select=id", &token, "");
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    assert!(server.child.try_wait().unwrap().is_none(), "server exited");
}

/// A go-sqlite3 style DSN is refused at startup rather than opening an empty
/// database literally named after the DSN.
#[test]
fn go_sqlite3_dsn_is_refused_at_startup() {
    let (dir, _token, token_file) = credentials();
    let dsn = format!(
        "{}?_journal_mode=WAL",
        dir.path().join("books.db").display()
    );

    let output = Command::new(BIN)
        .args([
            "serve",
            "--db-dsn",
            &dsn,
            "--auth-token-file",
            token_file.to_str().unwrap(),
            "--security-allow-table",
            "test",
            "--http-addr",
            "127.0.0.1:0",
        ])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("file:books.db?mode=ro"), "{err}");
    assert!(!dir.path().join("books.db?_journal_mode=WAL").exists());
}

#[test]
fn empty_db_target_is_refused_at_startup() {
    let (_dir, _token, token_file) = credentials();
    let output = Command::new(BIN)
        .args([
            "serve",
            "--db-dsn",
            "",
            "--auth-token-file",
            token_file.to_str().unwrap(),
            "--security-allow-table",
            "test",
            "--http-addr",
            "127.0.0.1:0",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("empty"));
}

/// A SQLite `file:` URI is the supported way to pass open-time options.
#[test]
fn read_only_uri_starts_and_serves_reads_only() {
    let (dir, token, token_file) = credentials();
    let db = dir.path().join("books.db");
    Db::open(db.to_str().unwrap())
        .unwrap()
        .execute_sql(
            "CREATE TABLE test (id INTEGER PRIMARY KEY); INSERT INTO test (id) VALUES (1);",
        )
        .unwrap();

    let uri = format!("file:{}?mode=ro", db.display());
    let server = start(&uri, &token_file);

    let status = request(server.port, "GET", "/test?select=id", &token, "");
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    let status = request(server.port, "POST", "/test", &token, r#"{"id":2}"#);
    assert!(status.starts_with("HTTP/1.1 500"), "{status}");
}

/// A token file readable by group or other local users would let them mint
/// tokens; refuse to start until it is chmod 600.
#[test]
#[cfg(unix)]
fn world_readable_token_file_is_refused_at_startup() {
    let (_dir, _token, token_file) = credentials();
    std::fs::write(&token_file, b"topsecret").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    let output = Command::new(BIN)
        .args([
            "serve",
            "--db-dsn",
            "unused.db",
            "--auth-token-file",
            token_file.to_str().unwrap(),
            "--security-allow-table",
            "test",
            "--http-addr",
            "127.0.0.1:0",
        ])
        .current_dir(tempfile::tempdir().unwrap().path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("group/world-readable"), "{err}");
}

/// An empty token file would make every token forgeable; refuse to start.
#[test]
fn empty_token_file_is_refused_at_startup() {
    let (_dir, _token, token_file) = credentials();
    std::fs::write(&token_file, b"").unwrap();

    let output = Command::new(BIN)
        .args([
            "serve",
            "--db-dsn",
            "unused.db",
            "--auth-token-file",
            token_file.to_str().unwrap(),
            "--security-allow-table",
            "test",
            "--http-addr",
            "127.0.0.1:0",
        ])
        .current_dir(tempfile::tempdir().unwrap().path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("--auth-token-file"), "{err}");
    assert!(err.contains("is empty"), "{err}");
}

/// The binary reports its own name and the crate version from Cargo.toml.
#[test]
fn binary_reports_its_own_version() {
    let output = Command::new(BIN).arg("--version").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.trim(),
        format!("sqlite_rest_rs {}", env!("CARGO_PKG_VERSION"))
    );
}
