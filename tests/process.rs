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
    /// The server's stdout and stderr, as one log: `tracing` writes request
    /// and start-up lines to stdout, fatal errors to stderr. Kept alive so it
    /// can be read while the server runs or if it dies early.
    log: tempfile::NamedTempFile,
}

impl Server {
    fn log(&self) -> String {
        std::fs::read_to_string(self.log.path()).unwrap()
    }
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

/// Run the real binary with the given database target and token file, plus
/// any extra flags, and fail if it exits before it starts listening.
fn start(db_target: &str, token_file: &Path, extra_args: &[&str]) -> Server {
    let port = free_port();
    let log = tempfile::NamedTempFile::new().unwrap();
    // One file description for both streams, so their lines interleave in the
    // order the server wrote them.
    let log_file = log.reopen().unwrap();
    let log_stdout = log_file.try_clone().unwrap();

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
            .args(extra_args)
            .stdout(Stdio::from(log_stdout))
            .stderr(Stdio::from(log_file))
            .spawn()
            .unwrap(),
        port,
        log,
    };

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(status) = server.child.try_wait().unwrap() {
            panic!("server exited early with {status}: {}", server.log());
        }
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return server;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("server did not start listening: {}", server.log());
}

/// Everything the server sends on a connection until it is closed. The close
/// can arrive as a reset: a server that answers without having read the whole
/// request (a timed-out body) drops the socket with data still queued, which
/// the peer sees as `ECONNRESET` rather than a quiet end of stream.
fn read_until_closed(stream: &mut TcpStream) -> String {
    let mut response = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => response.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&response).into_owned()
}

/// The server log without `tracing`'s ANSI colour codes, which it emits
/// whether or not stdout is a terminal.
fn plain_log(server: &Server) -> String {
    let mut plain = String::with_capacity(server.log().len());
    let mut in_escape = false;
    for ch in server.log().chars() {
        match ch {
            '\x1b' => in_escape = true,
            'm' if in_escape => in_escape = false,
            _ if !in_escape => plain.push(ch),
            _ => {}
        }
    }
    plain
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
    Db::open(target, 1, false)
        .unwrap()
        .execute_sql(
            "CREATE TABLE test (id INTEGER PRIMARY KEY); INSERT INTO test (id) VALUES (1);",
        )
        .unwrap();

    let mut server = start(target, &token_file, &[]);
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
    Db::open(db.to_str().unwrap(), 1, false)
        .unwrap()
        .execute_sql(
            "CREATE TABLE test (id INTEGER PRIMARY KEY); INSERT INTO test (id) VALUES (1);",
        )
        .unwrap();

    let uri = format!("file:{}?mode=ro", db.display());
    let server = start(&uri, &token_file, &[]);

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

/// A client that announces a request body and then stops sending is answered
/// with 408 once `--request-timeout-secs` runs out, instead of holding its
/// connection and handler for as long as it cares to wait. Before the timeout
/// existed this request simply hung.
#[test]
fn a_stalled_request_body_is_reaped_by_the_timeout() {
    let (dir, token, token_file) = credentials();
    let db = dir.path().join("books.db");
    let target = db.to_str().unwrap();
    Db::open(target, 1, false)
        .unwrap()
        .execute_sql("CREATE TABLE test (id INTEGER PRIMARY KEY);")
        .unwrap();

    let mut server = start(target, &token_file, &["--request-timeout-secs", "1"]);

    // A POST whose body is announced as 500 bytes, of which 6 ever arrive.
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let started = Instant::now();
    write!(
        stream,
        "POST /test HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: 500\r\n\r\n{{\"id\":"
    )
    .unwrap();
    let response = read_until_closed(&mut stream);
    assert!(response.starts_with("HTTP/1.1 408"), "{response}");
    // HTTP/1 writes header names in lower-case.
    let headers = response.to_ascii_lowercase();
    assert!(
        headers.contains("content-type: application/json"),
        "{response}"
    );
    assert!(
        headers.contains("x-content-type-options: nosniff"),
        "{response}"
    );
    assert!(
        response.contains(r#"{"message":"Request Timeout"}"#),
        "{response}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(9),
        "took {:?}; the budget is one second",
        started.elapsed()
    );

    // The server is no worse for it.
    assert!(server.child.try_wait().unwrap().is_none(), "server exited");
    let status = request(server.port, "GET", "/test?select=id", &token, "");
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
}

/// A file database is put in WAL mode and served by the pool asked for.
#[test]
fn a_file_database_is_served_from_wal_with_the_configured_pool() {
    let (dir, token, token_file) = credentials();
    let db = dir.path().join("books.db");
    let target = db.to_str().unwrap();
    Db::open(target, 1, false)
        .unwrap()
        .execute_sql(
            "CREATE TABLE test (id INTEGER PRIMARY KEY); INSERT INTO test (id) VALUES (1);",
        )
        .unwrap();

    let server = start(target, &token_file, &["--db-pool-max", "3"]);
    let status = request(server.port, "GET", "/test?select=id", &token, "");
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");

    // WAL keeps committed transactions in a sidecar file until a checkpoint.
    assert!(db.with_extension("db-wal").exists(), "no -wal file");
    // The start-up log tells the operator what it opened.
    let log = plain_log(&server);
    assert!(log.contains("pool=3 wal=true"), "{log}");
}

/// A client that starts a request and never finishes its *head* — a request
/// line that trails off, or a single lone byte — holds its connection for no
/// longer than the budget. hyper counts from the first byte and closes the
/// connection when the head is not complete in time, but only when it has
/// been given a timer, which `axum::serve` never gave it. (A connection on
/// which nothing is ever sent is not covered: nothing has started.)
#[test]
fn a_stalled_request_head_is_reaped_by_the_timeout() {
    let (dir, token, token_file) = credentials();
    let target = dir.path().join("books.db");
    let target = target.to_str().unwrap();
    Db::open(target, 1, false)
        .unwrap()
        .execute_sql("CREATE TABLE test (id INTEGER PRIMARY KEY)")
        .unwrap();

    let mut server = start(target, &token_file, &["--request-timeout-secs", "1"]);
    for (what, bytes) in [
        (
            "a request line that trails off",
            &b"GET /test HTTP/1.1\r\nHost: loc"[..],
        ),
        ("a single byte and nothing more", &b"G"[..]),
    ] {
        let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let started = Instant::now();
        stream.write_all(bytes).unwrap();
        let response = read_until_closed(&mut stream);
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{what}: the connection stayed open for {:?}",
            started.elapsed()
        );
        assert!(!response.starts_with("HTTP/1.1 200"), "{what}: {response}");
    }

    // The server is no worse for it.
    assert!(server.child.try_wait().unwrap().is_none(), "server exited");
    let status = request(server.port, "GET", "/test?select=id", &token, "");
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
}

/// SIGTERM stops the listener, but a request already in flight is let to
/// finish, and the server then exits cleanly.
#[cfg(unix)]
#[test]
fn a_request_in_flight_is_let_to_finish_on_sigterm() {
    let (dir, token, token_file) = credentials();
    let db = dir.path().join("books.db");
    let target = db.to_str().unwrap();
    Db::open(target, 1, false)
        .unwrap()
        .execute_sql("CREATE TABLE test (id INTEGER PRIMARY KEY)")
        .unwrap();

    // Someone else holds the write lock, so the insert below is in flight,
    // waiting for it, when the signal arrives.
    let blocker = rusqlite::Connection::open(&db).unwrap();
    blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();

    let mut server = start(target, &token_file, &[]);
    let port = server.port;
    let insert = {
        let token = token.clone();
        std::thread::spawn(move || request(port, "POST", "/test", &token, r#"{"id":1}"#))
    };
    std::thread::sleep(Duration::from_millis(250));

    let signaled = Command::new("kill")
        .args(["-TERM", &server.child.id().to_string()])
        .status()
        .unwrap();
    assert!(signaled.success(), "could not send SIGTERM");

    // Nothing new is accepted after the signal has been seen...
    let mut accepting = true;
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(50));
        if TcpStream::connect(("127.0.0.1", port)).is_err() {
            accepting = false;
            break;
        }
    }
    assert!(!accepting, "still accepting connections after SIGTERM");

    // ...while the request in flight completes as soon as it can, and the
    // server exits cleanly once it has.
    blocker.execute_batch("COMMIT").unwrap();
    let status = insert.join().unwrap();
    assert!(status.starts_with("HTTP/1.1 201"), "{status}");
    let exit = server.child.wait().unwrap();
    assert!(exit.success(), "{exit}");
}

/// A token without `exp` is refused once `--require-exp` is set.
#[test]
fn require_exp_is_enforced_by_the_real_binary() {
    let (dir, token, token_file) = credentials();
    let target = dir.path().join("books.db");
    let target = target.to_str().unwrap();
    Db::open(target, 1, false)
        .unwrap()
        .execute_sql("CREATE TABLE test (id INTEGER PRIMARY KEY);")
        .unwrap();

    // `token` carries `exp`; one without it is accepted by default.
    let env = make_env(&[], "");
    let without_exp = env.mint(&serde_json::json!({"sub": "u1"}));
    let server = start(target, &token_file, &[]);
    let ok = request(server.port, "GET", "/test?select=id", &without_exp, "");
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");

    let server = start(target, &token_file, &["--require-exp"]);
    let refused = request(server.port, "GET", "/test?select=id", &without_exp, "");
    assert!(refused.starts_with("HTTP/1.1 401"), "{refused}");
    let ok = request(server.port, "GET", "/test?select=id", &token, "");
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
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

/// The new flags are there for operators to find.
#[test]
fn binary_documents_its_flags() {
    let output = Command::new(BIN)
        .arg("serve")
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    for flag in [
        "--db-pool-max",
        "--max-body-bytes",
        "--request-timeout-secs",
        "--require-exp",
    ] {
        assert!(
            stdout.contains(flag),
            "{flag} missing from --help:\n{stdout}"
        );
    }
}
