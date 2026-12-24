//! Host-executed uploads: `Writer::prepare_push` / `complete_upload` /
//! `abandon_upload`, the API an iOS app drives from a background
//! `URLSession` (`uploadTask(with:fromFile:)`), whose transfer happens outside
//! liters and whose completion may arrive in a different process.
//!
//! The "host" here is a hand-rolled HTTP/1.1 client that does what URLSession
//! does with an upload-from-file task: one `PUT` with a `Content-Length` body
//! read straight from the prepared file, response headers reported in
//! title case. The receiver is a real writable liters `HttpServer` over a dir
//! bucket, so fencing, idempotent re-push and listing-line acknowledgements
//! are the production ones.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;

use liters::{
    DirReplicaClient, HostWriteResponse, PreparedUpload, Replica, ReplicaClient, ReplicaOptions,
    Writer, WriterOptions,
};
use liters_storage::{HttpReplicaClient, HttpServer, HttpServerOptions};
use ltx::Txid;
use rusqlite::Connection;

fn server(bucket: &Path, auth_token: Option<&str>) -> HttpServer {
    HttpServer::bind(
        "127.0.0.1:0",
        Arc::new(DirReplicaClient::new(bucket)),
        HttpServerOptions {
            writable: true,
            auth_token: auth_token.map(str::to_owned),
            ..HttpServerOptions::default()
        },
    )
    .unwrap()
}

fn url_of(srv: &HttpServer) -> String {
    format!("http://127.0.0.1:{}", srv.local_addr().port())
}

fn client(srv: &HttpServer) -> Box<dyn ReplicaClient> {
    Box::new(HttpReplicaClient::new(url_of(srv)).unwrap())
}

fn open_writer(db: &Path, srv: &HttpServer) -> Writer {
    Writer::open(db, client(srv), WriterOptions::default()).unwrap()
}

fn create_db(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    // The writer owns checkpointing (see LitersWriter::new).
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, v BLOB)")
        .unwrap();
    conn
}

fn insert_rows(conn: &Connection, tag: &str, n: usize) {
    for j in 0..n {
        conn.execute("INSERT INTO t (v) VALUES (?1)", [format!("{tag}-{j}")])
            .unwrap();
    }
}

fn rows_of(path: &Path) -> Vec<(i64, Vec<u8>)> {
    let conn =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let ok: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ok, "ok");
    let mut stmt = conn
        .prepare("SELECT id, CAST(v AS BLOB) FROM t ORDER BY id")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap()
}

/// Restores the bucket into a fresh replica and returns its rows.
fn restored_rows(tmp: &Path, bucket: &Path, name: &str) -> (Txid, Vec<(i64, Vec<u8>)>) {
    let path = tmp.join(name);
    let mut r = Replica::open(
        &path,
        Box::new(DirReplicaClient::new(bucket)),
        ReplicaOptions::default(),
    );
    let res = r.sync().unwrap();
    drop(r);
    (res.to_txid, rows_of(&path))
}

/// Title-cases a header name the way URLSession reports it.
fn title_case(name: &str) -> String {
    name.split('-')
        .map(|p| {
            let mut c = p.chars();
            match c.next() {
                Some(f) => f.to_ascii_uppercase().to_string() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("-")
}

/// What an iOS `uploadTask(with:fromFile:)` does: a `Content-Length` PUT whose
/// body is read from the file at `u.path`. `drop_auth` omits the
/// authorization header (to exercise the 401 mapping).
fn host_upload(u: &PreparedUpload, drop_auth: bool) -> HostWriteResponse {
    host_upload_from(u, std::fs::File::open(&u.path).unwrap(), drop_auth)
}

/// [`host_upload`] from a file handle opened earlier — the system daemon holds
/// the file open for the transfer, so an unlink after that point does not
/// affect what it sends.
fn host_upload_from(
    u: &PreparedUpload,
    mut f: std::fs::File,
    drop_auth: bool,
) -> HostWriteResponse {
    let rest = u.request.url.strip_prefix("http://").unwrap();
    let (authority, path) = rest.split_at(rest.find('/').unwrap());
    let mut s = TcpStream::connect(authority).unwrap();
    let mut head = format!(
        "{} {path} HTTP/1.1\r\nhost: {authority}\r\ncontent-length: {}\r\nconnection: close\r\n",
        u.request.method, u.size
    );
    for (k, v) in &u.request.headers {
        if drop_auth && k == "authorization" {
            continue;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes()).unwrap();
    std::io::copy(&mut f, &mut s).unwrap();
    s.flush().unwrap();

    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = Vec::new();
    let mut chunked = false;
    for l in lines {
        let (k, v) = l.split_once(':').unwrap();
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_string());
        if k == "transfer-encoding" && v.eq_ignore_ascii_case("chunked") {
            chunked = true;
        }
        headers.push((title_case(&k), v));
    }
    if chunked {
        body = dechunk(&body);
    }
    HostWriteResponse {
        status,
        headers,
        body,
    }
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n").unwrap();
        let n = usize::from_str_radix(std::str::from_utf8(&b[..eol]).unwrap().trim(), 16).unwrap();
        b = &b[eol + 2..];
        if n == 0 {
            return out;
        }
        out.extend_from_slice(&b[..n]);
        b = &b[n + 2..];
    }
}

/// Drives prepare → host upload → complete until the bucket is current.
/// Returns (files uploaded, whether any capture snapshotted).
fn drain(w: &mut Writer) -> (u64, bool) {
    let mut n = 0;
    let mut snapshotted = false;
    loop {
        let p = w.prepare_push().unwrap();
        snapshotted |= p.snapshotted;
        let Some(u) = p.upload else {
            return (n, snapshotted);
        };
        assert_eq!(p.pending_files, p.txid.0 - p.remote_txid.0);
        let resp = host_upload(&u, false);
        assert_eq!(
            resp.status,
            200,
            "{:?}",
            String::from_utf8_lossy(&resp.body)
        );
        let c = w
            .complete_upload(u.level, u.min_txid, u.max_txid, resp)
            .unwrap();
        assert!(!c.already_complete);
        assert_eq!(c.remote_txid, u.max_txid);
        n += 1;
    }
}

fn l0_files(bucket: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(bucket.join("ltx/0"))
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

#[test]
fn prepare_then_complete_replicates_and_restores() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("app.db");
    let bucket = tmp.path().join("bucket");
    let conn = create_db(&db);
    let mut srv = server(&bucket, None);
    let mut w = open_writer(&db, &srv);

    insert_rows(&conn, "a", 50);
    let first = w.prepare_push().unwrap();
    assert!(
        first.snapshotted,
        "the first capture of a fresh lineage is a snapshot"
    );
    let u = first.upload.clone().unwrap();
    assert_eq!((u.min_txid, u.max_txid), (Txid(1), Txid(1)));
    assert_eq!(u.request.method, "PUT");
    assert!(u
        .request
        .url
        .ends_with("/ltx/0/0000000000000001-0000000000000001.ltx"));
    assert_eq!(u.size, std::fs::metadata(&u.path).unwrap().len());
    // Preparing twice without completing describes the same transfer.
    let again = w.prepare_push().unwrap();
    assert_eq!(again.upload, first.upload);

    let resp = host_upload(&u, false);
    let c = w.complete_upload(0, Txid(1), Txid(1), resp).unwrap();
    assert!(!c.already_complete && !c.more_pending);
    assert!(
        w.prepare_push().unwrap().upload.is_none(),
        "bucket is current"
    );

    // Several commits between prepares: each lands as its own L0, uploaded
    // one at a time in order.
    for batch in 0..3 {
        insert_rows(&conn, &format!("b{batch}"), 20);
        let (n, snap) = drain(&mut w);
        assert_eq!(n, 1);
        assert!(!snap, "steady-state host uploads are incremental");
    }
    assert_eq!(l0_files(&bucket).len(), 4);

    // The in-process push path is untouched and interoperates.
    insert_rows(&conn, "sync", 10);
    let r = w.push().unwrap();
    assert_eq!(
        (r.uploaded, r.remote_txid, r.snapshotted),
        (1, Txid(5), false)
    );

    srv.shutdown();
    let (txid, rows) = restored_rows(tmp.path(), &bucket, "replica.db");
    assert_eq!(txid, Txid(5));
    assert_eq!(rows, rows_of(&db));
    assert_eq!(rows.len(), 120);
}

#[test]
fn abandon_then_prepare_again_is_safe_whether_or_not_the_upload_landed() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("app.db");
    let bucket = tmp.path().join("bucket");
    let conn = create_db(&db);
    let mut srv = server(&bucket, None);
    let mut w = open_writer(&db, &srv);

    insert_rows(&conn, "a", 30);
    drain(&mut w);

    // 1. Abandoned before anything was sent: the same file is prepared again.
    insert_rows(&conn, "b", 30);
    let p = w.prepare_push().unwrap();
    let u = p.upload.clone().unwrap();
    w.abandon_upload();
    let p2 = w.prepare_push().unwrap();
    assert_eq!(p2.upload, Some(u.clone()));
    assert!(!p2.snapshotted);

    // 2. Abandoned AFTER the transfer landed (outcome unknown to the host):
    // the next prepare's lineage check recognises the file as ours by
    // content — no rebaseline, no snapshot — and moves on.
    assert_eq!(host_upload(&u, false).status, 200);
    w.abandon_upload();
    let p3 = w.prepare_push().unwrap();
    assert!(
        p3.upload.is_none(),
        "the landed upload was adopted, not re-planned"
    );
    assert_eq!(p3.remote_txid, u.max_txid);
    insert_rows(&conn, "c", 30);
    let p4 = w.prepare_push().unwrap();
    assert!(
        !p4.snapshotted,
        "a lost acknowledgement must not cost a snapshot"
    );
    assert_eq!(p4.upload.as_ref().unwrap().min_txid, Txid(u.max_txid.0 + 1));
    drain(&mut w);

    srv.shutdown();
    let (_, rows) = restored_rows(tmp.path(), &bucket, "replica.db");
    assert_eq!(rows, rows_of(&db));
}

#[test]
fn completion_delivered_to_a_reopened_writer() {
    // The background-URLSession shape: prepare in one process, the transfer
    // finishes while the app is dead, and the completion is delivered to a
    // fresh process with a fresh Writer.
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("app.db");
    let bucket = tmp.path().join("bucket");
    let conn = create_db(&db);
    let mut srv = server(&bucket, None);
    {
        let mut w = open_writer(&db, &srv);
        insert_rows(&conn, "a", 30);
        drain(&mut w);
    }

    let mut w = open_writer(&db, &srv);
    insert_rows(&conn, "b", 30);
    let u = w.prepare_push().unwrap().upload.unwrap();
    drop(w); // "crash" with the upload handed to the system

    let resp = host_upload(&u, false);
    let mut w = open_writer(&db, &srv); // relaunched for the completion event
    let c = w
        .complete_upload(u.level, u.min_txid, u.max_txid, resp.clone())
        .unwrap();
    assert!(!c.already_complete);
    // A duplicate delivery is a no-op.
    let dup = w
        .complete_upload(u.level, u.min_txid, u.max_txid, resp)
        .unwrap();
    assert!(dup.already_complete);

    let p = w.prepare_push().unwrap();
    assert!(p.upload.is_none());
    insert_rows(&conn, "c", 30);
    let (n, snap) = drain(&mut w);
    assert_eq!(n, 1);
    assert!(!snap, "reopen + completion must not degrade to a snapshot");

    srv.shutdown();
    let (_, rows) = restored_rows(tmp.path(), &bucket, "replica.db");
    assert_eq!(rows, rows_of(&db));
}

#[test]
fn crash_with_completion_lost_or_upload_never_sent() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("app.db");
    let bucket = tmp.path().join("bucket");
    let conn = create_db(&db);
    let mut srv = server(&bucket, None);
    {
        let mut w = open_writer(&db, &srv);
        insert_rows(&conn, "a", 30);
        drain(&mut w);
    }

    // (a) Prepared, never sent, process died: the reopened writer prepares the
    // very same file again.
    let u = {
        let mut w = open_writer(&db, &srv);
        insert_rows(&conn, "b", 30);
        w.prepare_push().unwrap().upload.unwrap()
    };
    {
        let mut w = open_writer(&db, &srv);
        let p = w.prepare_push().unwrap();
        let again = p.upload.unwrap();
        assert_eq!(
            (again.min_txid, again.size, &again.path),
            (u.min_txid, u.size, &u.path)
        );
        // (b) Now it IS sent, and the completion is lost with the process.
        assert_eq!(host_upload(&again, false).status, 200);
    }
    let mut w = open_writer(&db, &srv);
    let p = w.prepare_push().unwrap();
    assert!(
        p.upload.is_none(),
        "the unacknowledged upload is recognised by content"
    );
    assert!(!p.snapshotted);
    insert_rows(&conn, "c", 30);
    let (n, snap) = drain(&mut w);
    assert_eq!((n, snap), (1, false));

    srv.shutdown();
    let (_, rows) = restored_rows(tmp.path(), &bucket, "replica.db");
    assert_eq!(rows, rows_of(&db));
}

#[test]
fn push_racing_a_prepared_upload_and_stale_completions() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("app.db");
    let bucket = tmp.path().join("bucket");
    let conn = create_db(&db);
    let mut srv = server(&bucket, None);
    let mut w = open_writer(&db, &srv);
    insert_rows(&conn, "a", 30);
    drain(&mut w);

    insert_rows(&conn, "b", 30);
    let u = w.prepare_push().unwrap().upload.unwrap();
    let in_flight = std::fs::File::open(&u.path).unwrap(); // handed to the system
                                                           // A foreground push() gets there first (and may prune the file).
    insert_rows(&conn, "c", 30);
    let r = w.push().unwrap();
    assert_eq!(r.uploaded, 2);
    // The background transfer still runs: an exact re-push is accepted...
    let resp = host_upload_from(&u, in_flight, false);
    assert_eq!(resp.status, 200);
    // ...and its completion is a no-op.
    let c = w.complete_upload(0, u.min_txid, u.max_txid, resp).unwrap();
    assert!(c.already_complete);

    // A completion for a file that is not next is refused without changing
    // state.
    let far = Txid(r.remote_txid.0 + 5);
    let e = w
        .complete_upload(
            0,
            far,
            far,
            HostWriteResponse {
                status: 200,
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(e.to_string().contains("stale upload completion"), "{e}");
    assert!(w.prepare_push().unwrap().upload.is_none());
    srv.shutdown();
}

#[test]
fn server_errors_map_like_push_and_leave_state_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("app.db");
    let bucket = tmp.path().join("bucket");
    let conn = create_db(&db);
    let token = "test-token-0123456789";
    let mut srv = server(&bucket, Some(token));
    let c = HttpReplicaClient::with_options(
        url_of(&srv),
        liters::HttpClientOptions {
            auth_token: Some(token.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut w = Writer::open(&db, Box::new(c), WriterOptions::default()).unwrap();
    insert_rows(&conn, "a", 30);
    let u = w.prepare_push().unwrap().upload.unwrap();
    assert!(u
        .request
        .headers
        .contains(&("authorization".to_string(), format!("Bearer {token}"))));

    let resp = host_upload(&u, true);
    assert_eq!(resp.status, 401);
    let e = w
        .complete_upload(0, u.min_txid, u.max_txid, resp)
        .unwrap_err();
    assert!(
        matches!(
            e,
            liters::Error::Storage(liters::StorageError::Unauthorized(_))
        ),
        "{e:?}"
    );

    // A response that is not from a liters server at all.
    let e = w
        .complete_upload(
            0,
            u.min_txid,
            u.max_txid,
            HostWriteResponse {
                status: 200,
                headers: vec![],
                body: b"ok".to_vec(),
            },
        )
        .unwrap_err();
    assert!(e.to_string().contains("not a liters server"), "{e}");

    // Nothing advanced: the same upload is prepared again and then succeeds.
    let p = w.prepare_push().unwrap();
    assert_eq!(p.upload.as_ref().map(|x| x.min_txid), Some(u.min_txid));
    let (n, _) = drain(&mut w);
    assert_eq!(n, 1);
    srv.shutdown();
}

#[test]
fn foreign_file_at_the_next_txid_is_not_mistaken_for_a_lost_ack() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("app.db");
    let bucket = tmp.path().join("bucket");
    let conn = create_db(&db);
    let mut srv = server(&bucket, None);
    let mut w = open_writer(&db, &srv);
    insert_rows(&conn, "a", 30);
    drain(&mut w);

    insert_rows(&conn, "b", 30);
    let u = w.prepare_push().unwrap().upload.unwrap();
    w.abandon_upload();
    // Another writer placed a file at the same TXID with the same pages and
    // size: only its header (capture timestamp, WAL salt) and so its CRC
    // (trailer) differ.
    let bytes = reencode_with_other_timestamp(&u.path);
    assert_eq!(bytes.len() as u64, u.size);
    assert_ne!(bytes, std::fs::read(&u.path).unwrap());
    DirReplicaClient::new(&bucket)
        .write_ltx_file(0, u.min_txid, u.max_txid, &mut &bytes[..])
        .unwrap();

    // This prepare's lineage check rebaselines onto the foreign head (its
    // own capture already ran, so nothing is left to upload)...
    let p = w.prepare_push().unwrap();
    assert_eq!((p.upload.is_none(), p.remote_txid), (true, u.max_txid));
    // ...and the next capture is the rebaseline snapshot. Had the foreign
    // file been adopted as a lost acknowledgement, it would be incremental.
    let p = w.prepare_push().unwrap();
    assert!(
        p.snapshotted,
        "a foreign head must force the rebaseline snapshot"
    );
    let next = p.upload.unwrap();
    assert_eq!(next.min_txid, Txid(u.max_txid.0 + 1));
    srv.shutdown();
}

/// A valid LTX file with the same pages and size as `path` but another
/// capture's header (timestamp, WAL salt) — and therefore another CRC.
fn reencode_with_other_timestamp(path: &Path) -> Vec<u8> {
    let mut dec = ltx::Decoder::new(std::fs::File::open(path).unwrap());
    dec.decode_header().unwrap();
    let mut hdr = *dec.header();
    hdr.timestamp += 1;
    // A different device's capture describes a different WAL.
    hdr.wal_salt1 ^= 0x5a5a_5a5a;
    let mut enc = ltx::Encoder::new(Vec::new());
    enc.encode_header(hdr).unwrap();
    let mut data = vec![0u8; hdr.page_size as usize];
    while let Some(ph) = dec.decode_page(&mut data).unwrap() {
        enc.encode_page(ph.pgno, &data).unwrap();
    }
    enc.finish().unwrap().0
}

#[test]
fn large_snapshot_is_uploaded_from_the_l0_file_without_a_copy() {
    // A database bigger than any in-memory buffer should be: ~24 MiB of
    // incompressible pages, so the snapshot L0 is about that size on disk.
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("app.db");
    let bucket = tmp.path().join("bucket");
    let conn = create_db(&db);
    {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let tx = conn.unchecked_transaction().unwrap();
        for _ in 0..384 {
            let mut blob = vec![0u8; 64 << 10];
            for b in blob.iter_mut() {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                *b = seed as u8;
            }
            tx.execute("INSERT INTO t (v) VALUES (?1)", [blob]).unwrap();
        }
        tx.commit().unwrap();
    }
    let mut srv = server(&bucket, None);
    let mut w = open_writer(&db, &srv);
    let p = w.prepare_push().unwrap();
    assert!(p.snapshotted);
    let u = p.upload.unwrap();
    assert!(u.size > 20 << 20, "snapshot L0 is {} bytes", u.size);

    // The body is the writer's own L0 file — no spool or copy beside it
    // (only other L0s, e.g. the post-checkpoint capture).
    let meta = u.path.parent().unwrap();
    for e in std::fs::read_dir(meta).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        assert!(
            ltx::parse_filename(&name).is_some(),
            "unexpected file beside the L0: {name}"
        );
    }

    let resp = host_upload(&u, false);
    assert_eq!(resp.status, 200);
    let c = w.complete_upload(0, u.min_txid, u.max_txid, resp).unwrap();
    assert_eq!(c.remote_txid, Txid(1));
    let stored = std::fs::metadata(bucket.join("ltx/0").join(u.path.file_name().unwrap()))
        .unwrap()
        .len();
    assert_eq!(stored, u.size);
    drain(&mut w);
    drop(w);
    srv.shutdown();
    let (_, rows) = restored_rows(tmp.path(), &bucket, "replica.db");
    assert_eq!(rows, rows_of(&db));
}
