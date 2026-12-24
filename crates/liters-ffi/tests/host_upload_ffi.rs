//! The host-executed upload API as Swift/Kotlin see it: `prepare_push`,
//! an upload the "app" performs itself (a `Content-Length` PUT from the
//! prepared file, the shape of iOS `uploadTask(with:fromFile:)`), then
//! `complete_push` with title-cased response headers — delivered to a
//! *different* `LitersWriter` instance, as a background session relaunch
//! would. Covers the FFI record mapping; the protocol itself is covered by
//! `crates/liters/tests/host_upload.rs`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use liters_ffi::{HttpHeader, LitersWriter, PreparedUpload, Storage};
use liters_storage::{DirReplicaClient, HttpServer, HttpServerOptions};
use rusqlite::Connection;

fn upload(u: &PreparedUpload) -> (u16, Vec<HttpHeader>, Vec<u8>) {
    let rest = u.url.strip_prefix("http://").unwrap();
    let (authority, path) = rest.split_at(rest.find('/').unwrap());
    let mut s = TcpStream::connect(authority).unwrap();
    let mut head = format!(
        "{} {path} HTTP/1.1\r\nHost: {authority}\r\nContent-Length: {}\r\nConnection: close\r\n",
        u.method, u.size
    );
    for h in &u.headers {
        head.push_str(&format!("{}: {}\r\n", h.name, h.value));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes()).unwrap();
    std::io::copy(&mut std::fs::File::open(&u.file_path).unwrap(), &mut s).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = Vec::new();
    for l in lines {
        let (k, v) = l.split_once(':').unwrap();
        // URLSession's allHeaderFields spelling.
        let name = if k.eq_ignore_ascii_case("x-liters-protocol") {
            "X-Liters-Protocol"
        } else {
            k
        };
        headers.push(HttpHeader {
            name: name.into(),
            value: v.trim().into(),
        });
    }
    assert!(
        !headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("transfer-encoding")),
        "PUT acknowledgements are Content-Length framed"
    );
    (status, headers, raw[split + 4..].to_vec())
}

#[test]
fn prepare_upload_complete_across_writer_instances() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("app.db");
    let bucket = tmp.path().join("bucket");
    let conn = Connection::open(&db).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
        .unwrap();
    conn.execute("INSERT INTO t (v) VALUES ('a')", []).unwrap();

    let mut srv = HttpServer::bind(
        "127.0.0.1:0",
        Arc::new(DirReplicaClient::new(&bucket)),
        HttpServerOptions {
            writable: true,
            auth_token: Some("ffi-test-token-123".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let storage = || Storage::Http {
        url: format!("http://127.0.0.1:{}", srv.local_addr().port()),
        auth_token: Some("ffi-test-token-123".into()),
    };

    let w = LitersWriter::new(db.to_string_lossy().into_owned(), storage()).unwrap();
    let p = w.prepare_push().unwrap();
    assert!(p.snapshotted);
    let u = p.upload.unwrap();
    assert_eq!(
        (u.method.as_str(), u.level, u.min_txid, u.max_txid),
        ("PUT", 0, 1, 1)
    );
    assert!(u.headers.iter().any(|h| h.name == "authorization"));
    w.close();

    let (status, headers, body) = upload(&u);
    assert_eq!(status, 200);

    let w2 = LitersWriter::new(db.to_string_lossy().into_owned(), storage()).unwrap();
    let c = w2
        .complete_push(
            u.level,
            u.min_txid,
            u.max_txid,
            status,
            headers.clone(),
            body.clone(),
        )
        .unwrap();
    assert!(!c.already_complete);
    assert_eq!(c.remote_txid, 1);
    let dup = w2
        .complete_push(u.level, u.min_txid, u.max_txid, status, headers, body)
        .unwrap();
    assert!(dup.already_complete);
    w2.abandon_push().unwrap();
    let p = w2.prepare_push().unwrap();
    assert!(p.upload.is_none(), "bucket is current: {p:?}");
    assert!(!p.snapshotted);
    w2.close();
    srv.shutdown();
}
