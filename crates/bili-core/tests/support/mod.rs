#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

/// Create a unique isolated temporary directory for tests.
pub fn temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

/// Pre-seed a synthetic `fingerprint.config` so `BiliClient::ensure_fingerprint`
/// never attempts to reach the external network during offline tests.
pub fn seed_synthetic_fingerprint(config_dir: &std::path::Path) {
    std::fs::create_dir_all(config_dir).expect("create config dir");
    let fp = config_dir.join("fingerprint.config");
    if !fp.exists() {
        std::fs::write(
            fp,
            "i-wanna-go-back=-1; buvid3=TEST-BUVID3-OFFLINE; buvid4=TEST-BUVID4-OFFLINE; b_lsid=TEST_0; _uuid=00000000-0000-0000-0000-000000000000infoc",
        )
        .expect("write synthetic fingerprint");
    }
}

/// Generate deterministic synthetic media bytes carrying both position and version tags.
/// Guarantees equal-length sources A and B differ at every chunk boundary.
pub fn synthetic_bytes(len: usize, version: u8) -> Vec<u8> {
    (0..len)
        .map(|i| {
            let mix = (i as u32)
                .wrapping_mul(37)
                .wrapping_add((i >> 8) as u32 * 17)
                .wrapping_add((i >> 16) as u32 * 13)
                .wrapping_add(version as u32 * 73);
            (mix & 0xFF) as u8
        })
        .collect()
}

/// Parsed HTTP request snapshot recorded by the local mock server.
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub path: String,
    pub range: Option<(u64, Option<u64>)>,
    pub raw_range: Option<String>,
    pub if_range: Option<String>,
    pub accept_encoding: Option<String>,
    pub sent_range: Option<(u64, u64)>,
}

/// Read HTTP request headers from a local mock TCP socket.
pub async fn read_http_request(stream: &mut TcpStream) -> String {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&buf).to_string()
}

pub fn parse_path(req: &str) -> String {
    req.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string()
}

pub fn parse_header(req: &str, name: &str) -> Option<String> {
    for line in req.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case(name) {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

pub fn parse_range(raw: &str) -> Option<(u64, Option<u64>)> {
    let spec = raw.trim().strip_prefix("bytes=")?;
    let (s, e) = spec.split_once('-')?;
    let start = s.trim().parse::<u64>().ok()?;
    let end = if e.trim().is_empty() {
        None
    } else {
        Some(e.trim().parse::<u64>().ok()?)
    };
    Some((start, end))
}

pub async fn write_206(
    sock: &mut TcpStream,
    data: &[u8],
    start: u64,
    end: u64,
    total: u64,
    etag: Option<&str>,
) {
    let slice = &data[start as usize..=end as usize];
    let etag_hdr = etag.map(|e| format!("ETag: {e}\r\n")).unwrap_or_default();
    let header = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\n{etag_hdr}Connection: close\r\n\r\n",
        slice.len()
    );
    let _ = sock.write_all(header.as_bytes()).await;
    let _ = sock.write_all(slice).await;
}

pub async fn spawn_range_server(
    data: Arc<Vec<u8>>,
    etag: Option<&'static str>,
) -> (
    String,
    Arc<Mutex<Vec<RecordedRequest>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let records = Arc::new(Mutex::new(Vec::new()));
    let rec_clone = records.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let d = data.clone();
            let rec = rec_clone.clone();
            tokio::spawn(async move {
                let req = read_http_request(&mut sock).await;
                let path = parse_path(&req);
                let raw_range = parse_header(&req, "range");
                let range = raw_range.as_deref().and_then(parse_range);
                let if_range = parse_header(&req, "if-range");
                let accept_encoding = parse_header(&req, "accept-encoding");
                let total = d.len() as u64;
                let mut sent_range = None;

                if let Some((start, end_opt)) = range {
                    if start >= total {
                        let resp = format!(
                            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let end = end_opt.unwrap_or(total - 1).min(total - 1);
                        sent_range = Some((start, end));
                        write_206(&mut sock, &d, start, end, total, etag).await;
                    }
                } else {
                    let etag_hdr = etag.map(|e| format!("ETag: {e}\r\n")).unwrap_or_default();
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n{etag_hdr}Connection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&d).await;
                }

                rec.lock().unwrap().push(RecordedRequest {
                    path,
                    range,
                    raw_range,
                    if_range,
                    accept_encoding,
                    sent_range,
                });
            });
        }
    });
    (format!("http://{addr}"), records, handle)
}
