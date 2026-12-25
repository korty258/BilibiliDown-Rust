mod support;

use bili_core::downloader::TaskSignal;
use bili_core::error::BiliError;
use bili_core::model::{ClipInfo, DownloadFormat, DownloadMode, DownloadRequest, TaskStatus};
use bili_core::BiliEngine;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::{
    parse_header, parse_path, parse_range, read_http_request, seed_synthetic_fingerprint, temp_dir,
    write_206,
};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

async fn init_engine(dir: &Path, max_concurrent: usize, mt_count: usize) -> BiliEngine {
    seed_synthetic_fingerprint(dir);
    let engine = BiliEngine::init(dir).await.unwrap();
    let mut cfg = engine.get_config().await;
    cfg.save_path = dir.join("downloads").to_string_lossy().to_string();
    cfg.max_concurrent_downloads = max_concurrent;
    cfg.multi_thread_count = mt_count;
    cfg.multi_thread_min_file_size_mb = 0;
    cfg.max_fail_retry = 0;
    cfg.use_repo = false;
    cfg.save_to_repo = false;
    std::fs::create_dir_all(&cfg.save_path).unwrap();
    engine.update_config(cfg).await.unwrap();
    engine
}

fn make_clip(av_id: &str, cid: u64, title: &str, url: &str) -> ClipInfo {
    let mut links = BTreeMap::new();
    links.insert(0, url.to_string());
    ClipInfo {
        av_id: av_id.to_string(),
        cid,
        av_title: title.to_string(),
        title: "P1".to_string(),
        page: 1,
        remark: 1,
        pic_preview: url.to_string(),
        up_name: "Tester".to_string(),
        up_id: "1".to_string(),
        list_name: None,
        list_owner_name: None,
        list_owner_id: None,
        fav_time_ms: None,
        ctime_ms: None,
        duration_sec: None,
        available_qualities: vec![],
        links,
    }
}

fn make_req(clip: ClipInfo, qn: u32, mode: DownloadMode) -> DownloadRequest {
    DownloadRequest {
        clip,
        qn,
        format: Some(DownloadFormat::Dash),
        mode: Some(mode),
        download_danmaku: false,
        download_subtitle: false,
        download_cover: false,
    }
}

fn walk_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(root) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk_files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

fn find_first_part_min_len(root: &Path, min_len: u64) -> Option<PathBuf> {
    walk_files(root).into_iter().find(|p| {
        p.extension().is_some_and(|e| e == "part")
            && std::fs::metadata(p).is_ok_and(|m| m.len() >= min_len)
    })
}

fn find_manifests(root: &Path) -> Vec<PathBuf> {
    walk_files(root)
        .into_iter()
        .filter(|p| p.file_name().is_some_and(|n| n == "manifest.json"))
        .collect()
}

fn assert_pure_or_failed(
    dst: &Path,
    res: &bili_core::error::Result<u64>,
    expected: &[u8],
    label: &str,
) {
    const N: usize = 16_384;
    match res {
        Ok(n) => {
            assert_eq!(*n, N as u64, "{label}: wrong length {n}");
            let actual = std::fs::read(dst).unwrap();
            let count_a = actual.iter().filter(|&&b| b == b'A').count();
            let count_b = actual.iter().filter(|&&b| b == b'B').count();
            assert_eq!(
                actual,
                expected,
                "{label}: corrupted/mixed output (len={}, A={count_a}, B={count_b})",
                actual.len()
            );
        }
        Err(_) => {
            assert!(
                !dst.exists(),
                "{label}: failed run must not commit final file"
            );
        }
    }
}

async fn write_chunked_200(
    sock: &mut tokio::net::TcpStream,
    data: &[u8],
    send_len: usize,
    total_len: usize,
    etag_hdr: Option<&str>,
) {
    let e = etag_hdr
        .map(|v| format!("ETag: {v}\r\n"))
        .unwrap_or_default();
    let h =
        format!("HTTP/1.1 200 OK\r\nContent-Length: {total_len}\r\n{e}Connection: close\r\n\r\n");
    let _ = sock.write_all(h.as_bytes()).await;
    let _ = sock.write_all(&data[..send_len]).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
}

async fn pause_when_part_reaches(work_root: PathBuf, sig: TaskSignal, min_len: u64) {
    for _ in 0..800 {
        if find_first_part_min_len(&work_root, min_len).is_some() {
            sig.pause();
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

// =========================================================================
// NEON-R1-01a: Zero-cursor 200 strong B (pause at 4096) -> resume probe A
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_r2_01a_zero_cursor_200_strong_b_pause_resume() {
    const N: usize = 16_384;
    let a = Arc::new(vec![b'A'; N]);
    let b = Arc::new(vec![b'B'; N]);
    let pass = Arc::new(AtomicUsize::new(1));
    let reqs = Arc::new(Mutex::new(Vec::<String>::new()));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ps = pass.clone();
    let rs = reqs.clone();
    let da = a.clone();
    let db = b.clone();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let p = ps.clone();
            let r = rs.clone();
            let da = da.clone();
            let db = db.clone();
            tokio::spawn(async move {
                let raw = read_http_request(&mut sock).await;
                let range = parse_header(&raw, "range").unwrap_or_default();
                let ifr = parse_header(&raw, "if-range").unwrap_or_else(|| "-".into());
                r.lock().unwrap().push(format!("{range}:{ifr}"));
                let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                let end = end_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                if start == 0 && end_opt == Some(0) {
                    write_206(&mut sock, &da, 0, 0, N as u64, Some("\"A\"")).await;
                    return;
                }
                if p.load(Ordering::SeqCst) == 1 {
                    write_chunked_200(&mut sock, &db, 4096, N, Some("\"B\"")).await;
                } else {
                    write_206(&mut sock, &da, start, end, N as u64, Some("\"A\"")).await;
                }
            });
        }
    });

    let dir = temp_dir("p0_r2_01a");
    let engine = init_engine(&dir, 2, 1).await;
    let dst = dir.join("downloads").join("final.mp4");
    let url = format!("http://{addr}/asset");

    let sig = TaskSignal::new();
    let watcher = tokio::spawn(pause_when_part_reaches(
        dir.join("downloads").join(".bili-work"),
        sig.clone(),
        4096,
    ));
    let r1 = engine
        .downloads
        .download_direct_urls(std::slice::from_ref(&url), "BV01a", &dst, &sig)
        .await;
    let _ = watcher.await;
    assert!(matches!(r1, Err(BiliError::Paused)), "01a pass1={r1:?}");

    reqs.lock().unwrap().clear();
    pass.store(2, Ordering::SeqCst);
    let r2 = engine
        .downloads
        .download_direct_urls(&[url], "BV01a", &dst, &TaskSignal::new())
        .await;
    let r2_reqs = reqs.lock().unwrap().clone();
    println!("01a pass2 reqs={r2_reqs:?} res={r2:?}");
    assert_pure_or_failed(&dst, &r2, &a, "01a");

    srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// NEON-R1-01b: Non-zero 1536 A -> 200 full B (weak / missing / strong) + control
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_r2_01b_nonzero_200_weak_missing_strong_b_and_control() {
    const N: usize = 16_384;
    let a = Arc::new(vec![b'A'; N]);
    let b = Arc::new(vec![b'B'; N]);

    for case in ["control", "weak", "missing", "strong"] {
        let pass = Arc::new(AtomicUsize::new(1));
        let reqs = Arc::new(Mutex::new(Vec::<String>::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ps = pass.clone();
        let rs = reqs.clone();
        let da = a.clone();
        let db = b.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let p = ps.clone();
                let r = rs.clone();
                let da = da.clone();
                let db = db.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    let ifr = parse_header(&raw, "if-range").unwrap_or_else(|| "-".into());
                    r.lock().unwrap().push(format!("{range}:{ifr}"));
                    let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                    let end = end_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                    if start == 0 && end_opt == Some(0) {
                        write_206(&mut sock, &da, 0, 0, N as u64, Some("\"A\"")).await;
                        return;
                    }
                    let cur = p.load(Ordering::SeqCst);
                    if cur == 1 {
                        let h = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{N}\r\nContent-Length: {N}\r\nETag: \"A\"\r\nConnection: close\r\n\r\n",
                            N - 1
                        );
                        let _ = sock.write_all(h.as_bytes()).await;
                        let _ = sock.write_all(&da[..1536]).await;
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        return;
                    }
                    if cur == 2 && case != "control" {
                        let etag = match case {
                            "weak" => Some("W/\"B\""),
                            "strong" => Some("\"B\""),
                            _ => None,
                        };
                        write_chunked_200(&mut sock, &db, 4096, N, etag).await;
                        return;
                    }
                    write_206(&mut sock, &da, start, end, N as u64, Some("\"A\"")).await;
                });
            }
        });

        let dir = temp_dir(&format!("p0_r2_01b_{case}"));
        let engine = init_engine(&dir, 2, 1).await;
        let dst = dir.join("downloads").join("final.mp4");
        let url = format!("http://{addr}/asset");

        // Pass 1: seed 1536 A
        let sig1 = TaskSignal::new();
        let w1 = tokio::spawn(pause_when_part_reaches(
            dir.join("downloads").join(".bili-work"),
            sig1.clone(),
            1536,
        ));
        let r1 = engine
            .downloads
            .download_direct_urls(std::slice::from_ref(&url), "BV01b", &dst, &sig1)
            .await;
        let _ = w1.await;
        assert!(
            matches!(r1, Err(BiliError::Paused)),
            "01b/{case} pass1={r1:?}"
        );

        if case != "control" {
            // Pass 2: 200 B (weak / missing / strong), pause at 4096
            pass.store(2, Ordering::SeqCst);
            let sig2 = TaskSignal::new();
            let w2 = tokio::spawn(pause_when_part_reaches(
                dir.join("downloads").join(".bili-work"),
                sig2.clone(),
                4096,
            ));
            let r2 = engine
                .downloads
                .download_direct_urls(std::slice::from_ref(&url), "BV01b", &dst, &sig2)
                .await;
            let _ = w2.await;
            assert!(
                matches!(r2, Err(BiliError::Paused)),
                "01b/{case} pass2={r2:?}"
            );
        }

        reqs.lock().unwrap().clear();
        pass.store(3, Ordering::SeqCst);
        let r3 = engine
            .downloads
            .download_direct_urls(&[url], "BV01b", &dst, &TaskSignal::new())
            .await;
        let r3_reqs = reqs.lock().unwrap().clone();
        println!("01b/{case} final reqs={r3_reqs:?} res={r3:?}");
        if case == "control" {
            assert_eq!(r3.unwrap(), N as u64);
            assert!(
                r3_reqs.iter().any(|r| r.starts_with("bytes=1536-")),
                "01b control must resume from 1536, got {r3_reqs:?}"
            );
            assert_eq!(std::fs::read(&dst).unwrap(), *a);
        } else {
            assert_pure_or_failed(&dst, &r3, &a, &format!("01b/{case}"));
        }

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// =========================================================================
// NEON-R1-01c/d/e: First 206 missing ETag (single pause, single short,
//                  403 bounded, and 2-thread worker order swap + control)
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_r2_01c_01d_01e_first_206_missing_etag_all_paths() {
    const N: usize = 16_384;
    let a = Arc::new(vec![b'A'; N]);
    let b = Arc::new(vec![b'B'; N]);

    // 01c: single pause & single short auto-continue
    for case in ["zero206pause", "zero206short"] {
        let pass = Arc::new(AtomicUsize::new(1));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ps = pass.clone();
        let da = a.clone();
        let db = b.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let p = ps.clone();
                let da = da.clone();
                let db = db.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                    let end = end_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                    if start == 0 && end_opt == Some(0) {
                        write_206(&mut sock, &da, 0, 0, N as u64, Some("\"A\"")).await;
                        return;
                    }
                    if p.load(Ordering::SeqCst) == 1 && start == 0 {
                        if case == "zero206pause" {
                            let h = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{N}\r\nContent-Length: {N}\r\nConnection: close\r\n\r\n",
                                N - 1
                            );
                            let _ = sock.write_all(h.as_bytes()).await;
                            let _ = sock.write_all(&db[..4096]).await;
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        } else {
                            // No pause: return 0-4095 B missing ETag, then remainder will be A!
                            write_206(&mut sock, &db, 0, 4095, N as u64, None).await;
                        }
                        return;
                    }
                    write_206(&mut sock, &da, start, end, N as u64, Some("\"A\"")).await;
                });
            }
        });
        let dir = temp_dir(&format!("p0_r2_{case}"));
        let engine = init_engine(&dir, 2, 1).await;
        let dst = dir.join("downloads").join("final.mp4");
        let url = format!("http://{addr}/asset");
        if case == "zero206pause" {
            let r1 = engine
                .downloads
                .download_direct_urls(
                    std::slice::from_ref(&url),
                    "BV01c",
                    &dst,
                    &TaskSignal::new(),
                )
                .await;
            println!("01c/{case} pass1={r1:?}");
            assert!(r1.is_err(), "01c/{case} must reject missing-ETag first 206");
            assert!(!dst.exists());
            pass.store(2, Ordering::SeqCst);
            let r2 = engine
                .downloads
                .download_direct_urls(&[url], "BV01c", &dst, &TaskSignal::new())
                .await;
            assert_eq!(r2.unwrap(), N as u64);
            assert_eq!(std::fs::read(&dst).unwrap(), *a);
        } else {
            let r = engine
                .downloads
                .download_direct_urls(&[url], "BV01c", &dst, &TaskSignal::new())
                .await;
            println!("01c/{case} res={r:?}");
            assert_pure_or_failed(&dst, &r, &a, case);
        }
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 01d: 403 -> bounded 206 first chunk missing ETag B -> retry healthy A
    {
        let pass = Arc::new(AtomicUsize::new(1));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ps = pass.clone();
        let da = a.clone();
        let db = b.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let p = ps.clone();
                let da = da.clone();
                let db = db.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                    if start == 0 && end_opt == Some(0) {
                        write_206(&mut sock, &da, 0, 0, N as u64, Some("\"A\"")).await;
                    } else if end_opt.is_none() {
                        let _ = sock
                            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if p.load(Ordering::SeqCst) == 1 && start == 0 {
                        write_206(&mut sock, &db, 0, 4095, N as u64, None).await;
                    } else {
                        let end = end_opt.unwrap().min(N as u64 - 1);
                        write_206(&mut sock, &da, start, end, N as u64, Some("\"A\"")).await;
                    }
                });
            }
        });
        let dir = temp_dir("p0_r2_01d");
        let engine = init_engine(&dir, 2, 1).await;
        let dst = dir.join("downloads").join("final.mp4");
        let url = format!("http://{addr}/asset");
        let r1 = engine
            .downloads
            .download_direct_urls(
                std::slice::from_ref(&url),
                "BV01d",
                &dst,
                &TaskSignal::new(),
            )
            .await;
        println!("01d pass1={r1:?}");
        assert_pure_or_failed(&dst, &r1, &a, "01d pass1");
        if r1.is_err() {
            pass.store(2, Ordering::SeqCst);
            let r2 = engine
                .downloads
                .download_direct_urls(&[url], "BV01d", &dst, &TaskSignal::new())
                .await;
            assert_eq!(r2.unwrap(), N as u64);
            assert_eq!(std::fs::read(&dst).unwrap(), *a);
        }
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 01e: 2-thread workers where worker 0 (or worker 1) gets missing-ETag B, plus healthy control
    for bad_seg in [Some(0u64), Some(8192u64), None] {
        let pass = Arc::new(AtomicUsize::new(1));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let ps = pass.clone();
        let da = a.clone();
        let db = b.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let p = ps.clone();
                let da = da.clone();
                let db = db.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                    let end = end_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                    if start == 0 && end_opt == Some(0) {
                        write_206(&mut sock, &da, 0, 0, N as u64, Some("\"A\"")).await;
                        return;
                    }
                    if p.load(Ordering::SeqCst) == 1 && bad_seg == Some(start) {
                        write_206(&mut sock, &db, start, end, N as u64, None).await;
                        return;
                    }
                    write_206(&mut sock, &da, start, end, N as u64, Some("\"A\"")).await;
                });
            }
        });
        let dir = temp_dir(&format!("p0_r2_01e_{bad_seg:?}"));
        let engine = init_engine(&dir, 2, 2).await;
        let dst = dir.join("downloads").join("final.mp4");
        let url = format!("http://{addr}/asset");
        let r1 = engine
            .downloads
            .download_direct_urls(
                std::slice::from_ref(&url),
                "BV01e",
                &dst,
                &TaskSignal::new(),
            )
            .await;
        println!("01e bad_seg={bad_seg:?} pass1={r1:?}");
        if bad_seg.is_none() {
            assert_eq!(r1.unwrap(), N as u64);
            assert_eq!(std::fs::read(&dst).unwrap(), *a);
        } else {
            assert!(r1.is_err(), "01e bad_seg={bad_seg:?} must fail");
            assert!(!dst.exists());
            pass.store(2, Ordering::SeqCst);
            let r2 = engine
                .downloads
                .download_direct_urls(&[url], "BV01e", &dst, &TaskSignal::new())
                .await;
            assert_eq!(r2.unwrap(), N as u64);
            assert_eq!(std::fs::read(&dst).unwrap(), *a);
        }
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// =========================================================================
// NEON-R1-01f (R2-01): Self-contained v2-fixture takeover (no Neon/ or powershell)
// =========================================================================
fn test_stable_digest(domain: &str, fields: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"bili-v1\0");
    hasher.update((domain.len() as u64).to_be_bytes());
    hasher.update(domain.as_bytes());
    for f in fields {
        hasher.update((f.len() as u64).to_be_bytes());
        hasher.update(f.as_bytes());
    }
    hex::encode(hasher.finalize())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_r2_01f_real_v2_fixture_rejected_and_preserved() {
    use sha2::{Digest, Sha256};
    const N: usize = 16_384;
    const REQ_DIGEST: &str = "4c2f82a56edd2e3d3673f8a1c6c426dd79d66add52ba783012ff99332a285d39";
    const WS_ID: &str = "f90a2a6f-bce1-4056-a457-8b799c1a544d";
    const TRANSFER_DIGEST: &str =
        "cd9b225886153df8443b51cd7f11f2a6d149a1469b2dce1e6c2cb0b3a9cfb210";
    const ORIG_SOURCE_DIGEST: &str =
        "c7afccbf31eb5ab65cfc47d0b9bef6678409712f873028999c8789f207cb71f0";
    const PART_SHA256: &str = "725bcd6c66d02acf6ebeab9c92410e010ea22e336876256aaf05a211f4ce1902";

    let listener = match TcpListener::bind("127.0.0.1:4402").await {
        Ok(l) => l,
        Err(_) => TcpListener::bind("127.0.0.1:0").await.unwrap(),
    };
    let port = listener.local_addr().unwrap().port();
    let asset_url = format!("http://127.0.0.1:{port}/asset");
    let source_digest = test_stable_digest("source", &[asset_url.as_str()]);
    if port == 4402 {
        assert_eq!(source_digest, ORIG_SOURCE_DIGEST);
    }

    let part_bytes = vec![0x42u8; 4096];
    assert_eq!(hex::encode(Sha256::digest(&part_bytes)), PART_SHA256);

    let dir = temp_dir("p0_r2_01f");
    let dl_root = dir.join("downloads");
    let req_dir = dl_root.join(".bili-work").join("v1").join(REQ_DIGEST);
    let transfer_dir = req_dir.join(WS_ID).join(TRANSFER_DIGEST);
    std::fs::create_dir_all(&transfer_dir).unwrap();

    let manifest_json = format!(
        r#"{{
  "schema_version": 2,
  "request_digest": "{REQ_DIGEST}",
  "workspace_id": "{WS_ID}",
  "transfer_digest": "{TRANSFER_DIGEST}",
  "state": "paused",
  "identity": {{
    "av_id": "BVReview",
    "cid": 0,
    "page": 0,
    "real_qn": 0,
    "mode": "all",
    "stream_kind": "direct_helper",
    "track_id": null,
    "codec": null,
    "segment_index": 0,
    "total_segments": 1
  }},
  "source": {{
    "source_id_digest": "{source_digest}",
    "strong_etag": "\"A\"",
    "content_sha256": null,
    "total_bytes": 16384
  }},
  "layout_algo_version": 1,
  "transport_mode": "single",
  "segment_count": 1,
  "segments": [
    {{
      "index": 0,
      "start": 0,
      "end": 16383,
      "expected_len": 16384,
      "verified_len": 4096,
      "verified_sha256": "{PART_SHA256}",
      "filename": "seg-0000.part"
    }}
  ]
}}"#
    );
    let old_manifest = transfer_dir.join("manifest.json");
    let old_part = transfer_dir.join("seg-0000.part");
    std::fs::write(&old_manifest, manifest_json.as_bytes()).unwrap();
    std::fs::write(&old_part, &part_bytes).unwrap();

    let data_a = Arc::new(vec![b'A'; N]);
    let reqs = Arc::new(Mutex::new(Vec::<String>::new()));
    let rs = reqs.clone();
    let da = data_a.clone();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let r = rs.clone();
            let da = da.clone();
            tokio::spawn(async move {
                let raw = read_http_request(&mut sock).await;
                let range = parse_header(&raw, "range").unwrap_or_default();
                let path = parse_path(&raw);
                r.lock().unwrap().push(format!("{path}:{range}"));
                let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                let end = end_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                write_206(&mut sock, &da, start, end, N as u64, Some("\"A\"")).await;
            });
        }
    });

    let engine = init_engine(&dir, 2, 1).await;
    let dst = dl_root.join("final.mp4");
    let written = engine
        .downloads
        .download_direct_urls(&[asset_url], "BVReview", &dst, &TaskSignal::new())
        .await
        .unwrap();

    let recorded = reqs.lock().unwrap().clone();
    println!("01f v2-fixture port={port} reqs={recorded:?}");
    assert_eq!(written, N as u64);
    assert!(
        req_dir.join("owner.lock").is_file(),
        "01f must target the exact same <request_digest> directory"
    );
    assert!(
        !recorded.iter().any(|r| r.contains("bytes=4096-")),
        "01f must NOT reuse polluted v2-fixture checkpoint! reqs={recorded:?}"
    );
    assert!(
        recorded.iter().any(|r| r.contains("bytes=0-")),
        "01f must re-fetch from bytes=0-, reqs={recorded:?}"
    );
    assert_eq!(
        std::fs::read(&dst).unwrap(),
        *data_a,
        "01f output must be 16384 pure A"
    );
    assert!(
        old_manifest.is_file(),
        "01f old v2-fixture manifest must remain preserved on disk"
    );
    assert_eq!(
        std::fs::read(&old_part).unwrap(),
        part_bytes,
        "01f old v2-fixture seg-0000.part must remain untouched on disk"
    );

    srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// NEON-R1-02: 2 batches x 1000 rounds of lock-Busy vs cancel on 4 threads
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_r2_02_busy_lock_never_overwrites_accepted_cancel_2x1000() {
    let dir = temp_dir("p0_r2_02");
    let (req_reached_tx, mut req_reached_rx) = tokio::sync::watch::channel(false);
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let rr = req_reached_tx.clone();
            let mut rel = release_rx.clone();
            tokio::spawn(async move {
                const TOTAL_BYTES: usize = 65_536;
                let _ = read_http_request(&mut sock).await;
                let _ = rr.send(true);
                // Stream headers immediately and trickle 1 byte every 5s so reqwest's 30s
                // read_timeout never expires if the 2x1000 stress loop takes >30s on slow CI.
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {TOTAL_BYTES}\r\nConnection: close\r\n\r\n"
                );
                if sock.write_all(header.as_bytes()).await.is_err() {
                    return;
                }
                let _ = sock.flush().await;
                let mut sent = 0usize;
                let mut released = false;
                while sent < TOTAL_BYTES {
                    let wait_release = async {
                        let _ = rel.wait_for(|&v| v).await;
                    };
                    tokio::select! {
                        () = wait_release => {
                            released = true;
                            break;
                        }
                        () = tokio::time::sleep(Duration::from_secs(5)) => {
                            if sock.write_all(b"X").await.is_err() {
                                break;
                            }
                            let _ = sock.flush().await;
                            sent += 1;
                        }
                    }
                }
                if released && sent < TOTAL_BYTES {
                    let remaining = vec![b'X'; TOTAL_BYTES - sent];
                    let _ = sock.write_all(&remaining).await;
                    let _ = sock.flush().await;
                }
            });
        }
    });

    let eng1 = init_engine(&dir.join("e1"), 2, 1).await;
    let eng2 = init_engine(&dir.join("e2"), 4, 1).await;
    let shared_out = dir.join("shared_out");
    std::fs::create_dir_all(&shared_out).unwrap();
    for e in [&eng1, &eng2] {
        let mut cfg = e.get_config().await;
        cfg.save_path = shared_out.to_string_lossy().to_string();
        e.update_config(cfg).await.unwrap();
    }

    let url = format!("http://{addr}/hold.jpg");
    let req = make_req(
        make_clip("cvBusy", 1, "BusyHold", &url),
        80,
        DownloadMode::All,
    );

    // Engine 1 acquires owner.lock and blocks at server.
    let holder = eng1.enqueue_download(req.clone()).await;
    tokio::time::timeout(Duration::from_secs(5), req_reached_rx.wait_for(|&v| v))
        .await
        .expect("holder HTTP request did not reach server")
        .unwrap();

    // Verify normal uncancelled request on Engine 2 reports Busy error.
    let probe = eng2.downloads.download_and_wait(req.clone()).await;
    assert!(
        probe
            .as_ref()
            .is_err_and(|e| e.to_string().contains("资源正被其他任务使用")),
        "expected Busy error on second engine, got {probe:?}"
    );
    eng2.clear_finished_tasks().await;

    // 2 batches x 1000 rounds of interleaved enqueue + cancel on Engine 2 (multi_thread(4))!
    for batch in 1..=2 {
        let mut accepted = 0usize;
        let mut declined = 0usize;
        let mut cancelled = 0usize;
        let mut lost_to_busy = 0usize;
        let mut other = 0usize;
        let mut timeouts = 0usize;

        for i in 0..1000 {
            let item = eng2.enqueue_download(req.clone()).await;
            let cancel_res = tokio::time::timeout(Duration::from_secs(5), async {
                for _ in 0..(i % 150) {
                    std::hint::spin_loop();
                }
                eng2.cancel_task(&item.id).await
            })
            .await;
            let Ok(ca) = cancel_res else {
                timeouts += 1;
                continue;
            };
            let snap = eng2
                .list_tasks()
                .await
                .into_iter()
                .find(|s| s.id == item.id)
                .unwrap();
            if ca {
                accepted += 1;
                match snap.status {
                    TaskStatus::Cancelled => cancelled += 1,
                    TaskStatus::Failed
                        if snap
                            .error
                            .as_deref()
                            .unwrap_or("")
                            .contains("资源正被其他任务使用") =>
                    {
                        lost_to_busy += 1;
                    }
                    _ => other += 1,
                }
            } else {
                declined += 1;
                assert_eq!(
                    snap.status,
                    TaskStatus::Failed,
                    "declined busy task should already be settled Failed, got {:?}",
                    snap.status
                );
            }
            eng2.clear_finished_tasks().await;
        }

        println!(
            "NEON-R1-02 batch={batch}: attempts=1000 accepted={accepted} declined={declined} cancelled={cancelled} lost_to_busy={lost_to_busy} other={other} timeouts={timeouts}"
        );
        assert!(
            accepted > 0,
            "batch {batch}: must have non-empty accepted cancel samples"
        );
        assert_eq!(
            lost_to_busy, 0,
            "batch {batch}: accepted cancel overwritten by Busy!"
        );
        assert_eq!(
            other, 0,
            "batch {batch}: unexpected status after accepted cancel"
        );
        assert_eq!(timeouts, 0, "batch {batch}: timeout detected");
    }

    // Holder MUST still be active & untouched by Engine 2!
    let h_snap = eng1
        .list_tasks()
        .await
        .into_iter()
        .find(|s| s.id == holder.id)
        .unwrap();
    assert_eq!(h_snap.status, TaskStatus::Downloading);
    let _ = release_tx.send(true);
    assert!(eng1.cancel_task(&holder.id).await);

    srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// NEON-R1-04 (A07): Real locked part cleanup failure + clean retry from 0
// =========================================================================
#[cfg(target_os = "windows")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_r2_04_a07_locked_part_fails_cleanly_and_retries_from_zero() {
    use std::os::windows::fs::OpenOptionsExt;

    const N: usize = 16_384;
    let data_x = Arc::new(vec![b'X'; N]);
    let data_a = Arc::new(vec![b'A'; N]);
    let pass = Arc::new(AtomicUsize::new(1));
    let pass2_reqs = Arc::new(Mutex::new(Vec::<String>::new()));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ps = pass.clone();
    let r2s = pass2_reqs.clone();
    let dx = data_x.clone();
    let da = data_a.clone();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let p = ps.clone();
            let r2 = r2s.clone();
            let dx = dx.clone();
            let da = da.clone();
            tokio::spawn(async move {
                let raw = read_http_request(&mut sock).await;
                let range = parse_header(&raw, "range").unwrap_or_default();
                let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                let end = end_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                let cur = p.load(Ordering::SeqCst);
                if cur == 2 {
                    r2.lock().unwrap().push(range.clone());
                }
                if start == 0 && end_opt == Some(0) {
                    write_206(&mut sock, &da, 0, 0, N as u64, Some("\"A\"")).await;
                } else if cur == 1 {
                    let h = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{N}\r\nContent-Length: {N}\r\nETag: \"A\"\r\nConnection: close\r\n\r\n",
                        N - 1
                    );
                    let _ = sock.write_all(h.as_bytes()).await;
                    let _ = sock.write_all(&dx[..4096]).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                } else {
                    write_206(&mut sock, &da, start, end, N as u64, Some("\"A\"")).await;
                }
            });
        }
    });

    let dir = temp_dir("p0_r2_04");
    let engine = init_engine(&dir, 2, 1).await;
    let dl_root = dir.join("downloads");
    let sibling_dir = dl_root
        .join(".bili-work")
        .join("v1")
        .join("sibling_sentinel");
    std::fs::create_dir_all(&sibling_dir).unwrap();
    let sentinel = sibling_dir.join("keep.part");
    std::fs::write(&sentinel, b"SIBLING-SAFE").unwrap();

    let dst = dl_root.join("final.mp4");
    let url = format!("http://{addr}/asset");
    let sig = TaskSignal::new();
    let sig_c = sig.clone();
    let dl = engine.downloads.clone();
    let dst_t = dst.clone();
    let url_t = url.clone();
    let task = tokio::spawn(async move {
        dl.download_direct_urls(&[url_t], "BV04", &dst_t, &sig_c)
            .await
    });

    let part = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(p) = find_first_part_min_len(&dl_root.join(".bili-work"), 4096) {
                if !p.starts_with(&sibling_dir) {
                    break p;
                }
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("part did not appear");

    // Hold actual part file with READ|WRITE share (denies DELETE).
    let guard = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&part)
        .unwrap();
    sig.cancel();
    let r1 = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancel timeout")
        .unwrap();
    assert!(
        r1.as_ref().is_err_and(|e| e.to_string().contains("清理")),
        "expected explicit cleanup failure, got {r1:?}"
    );
    assert!(
        part.exists(),
        "locked actual part must remain on disk while locked"
    );
    assert!(
        find_manifests(&dl_root.join(".bili-work")).is_empty(),
        "manifest.json must be invalidated before remove_dir_all fails on locked part"
    );
    assert!(!dst.exists());
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"SIBLING-SAFE");

    // Release handle -> retry MUST NOT reuse cancelled X bytes (must request bytes=0- and produce pure A)!
    drop(guard);
    pass.store(2, Ordering::SeqCst);
    let r2 = engine
        .downloads
        .download_direct_urls(&[url], "BV04", &dst, &TaskSignal::new())
        .await
        .unwrap();
    assert_eq!(r2, N as u64);
    assert_eq!(std::fs::read(&dst).unwrap(), *data_a);
    let reqs2 = pass2_reqs.lock().unwrap().clone();
    println!("NEON-R1-04 retry reqs={reqs2:?}");
    assert!(
        reqs2.iter().any(|r| r.starts_with("bytes=0-")),
        "retry after failed cancel must restart from bytes=0-, got {reqs2:?}"
    );
    assert!(
        !reqs2.iter().any(|r| r.starts_with("bytes=4096-")),
        "retry must NOT reuse uncleaned cancelled checkpoint, got {reqs2:?}"
    );
    assert!(
        !part.exists(),
        "R2-02: previously locked cancelled part must be actually deleted after unlock & re-acquire: {}",
        part.display()
    );
    let leftover_parts: Vec<PathBuf> = walk_files(&dl_root.join(".bili-work"))
        .into_iter()
        .filter(|p| !p.starts_with(&sibling_dir) && p.extension().is_some_and(|e| e == "part"))
        .collect();
    assert!(
        leftover_parts.is_empty(),
        "R2-02: unexpected leftover .part files after retry: {leftover_parts:?}"
    );
    let pending_markers: Vec<PathBuf> = walk_files(&dl_root.join(".bili-work"))
        .into_iter()
        .filter(|p| p.file_name().is_some_and(|n| n == ".pending_cleanup"))
        .collect();
    assert!(
        pending_markers.is_empty(),
        "R2-02: .pending_cleanup marker must be cleared after draining: {pending_markers:?}"
    );
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"SIBLING-SAFE");

    srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// R2-06 (P0): Multi-response transfers require strong version proof
// =========================================================================
async fn write_206_custom(
    sock: &mut tokio::net::TcpStream,
    data: &[u8],
    start: u64,
    end: u64,
    total: u64,
    etag: Option<&str>,
) {
    let mut hdr = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n",
        data.len()
    );
    if let Some(t) = etag {
        hdr.push_str(&format!("ETag: {t}\r\n"));
    }
    hdr.push_str("\r\n");
    let _ = sock.write_all(hdr.as_bytes()).await;
    let _ = sock.write_all(data).await;
    let _ = sock.flush().await;
}

async fn write_302(sock: &mut tokio::net::TcpStream, location: &str) {
    let hdr = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = sock.write_all(hdr.as_bytes()).await;
    let _ = sock.flush().await;
}

async fn write_403(sock: &mut tokio::net::TcpStream) {
    let _ = sock
        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await;
    let _ = sock.flush().await;
}

async fn write_200_custom(sock: &mut tokio::net::TcpStream, data: &[u8], etag: Option<&str>) {
    let mut hdr = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n",
        data.len()
    );
    if let Some(t) = etag {
        hdr.push_str(&format!("ETag: {t}\r\n"));
    }
    hdr.push_str("\r\n");
    let _ = sock.write_all(hdr.as_bytes()).await;
    let _ = sock.write_all(data).await;
    let _ = sock.flush().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_r2_06_multi_response_requires_strong_version_proof() {
    #[derive(Clone, Copy)]
    enum Case {
        StrongGood,
        MtStrongGood,
        FullGood206,
        FullGood200,
        StrongThenMissing,
        StrongConflictMt,
        StrongConflictMtRev,
        StrongMissingFirstMt,
        StrongMissingLastMt,
        MissingShort,
        WeakShort,
        FirstMissing,
        NoProbeFirstStrongThenMissing,
        MissingMtFullFallback,
        MissingMtShortSegments,
        ConflictMtShortSegments,
        Bounded403Missing,
        Bounded403StrongGood,
    }

    let cases = [
        (Case::StrongGood, "strong_good", 1, true, b'A'),
        (Case::MtStrongGood, "mt_strong_good", 2, true, b'A'),
        (Case::FullGood206, "full_good_206", 1, true, b'A'),
        (Case::FullGood200, "full_good_200", 1, true, b'A'),
        (Case::StrongThenMissing, "strong_then_missing", 1, false, 0),
        (Case::StrongConflictMt, "strong_conflict_mt", 2, false, 0),
        (
            Case::StrongConflictMtRev,
            "strong_conflict_mt_rev",
            2,
            false,
            0,
        ),
        (
            Case::StrongMissingFirstMt,
            "strong_missing_first_mt",
            2,
            false,
            0,
        ),
        (
            Case::StrongMissingLastMt,
            "strong_missing_last_mt",
            2,
            false,
            0,
        ),
        (Case::MissingShort, "missing_short", 1, false, 0),
        (Case::WeakShort, "weak_short", 1, false, 0),
        (Case::FirstMissing, "first_missing", 1, false, 0),
        (
            Case::NoProbeFirstStrongThenMissing,
            "no_probe_first_strong_then_missing",
            1,
            false,
            0,
        ),
        (
            Case::MissingMtFullFallback,
            "missing_mt_full_fallback",
            2,
            true,
            b'B',
        ),
        (
            Case::MissingMtShortSegments,
            "missing_mt_short_segments",
            2,
            false,
            0,
        ),
        (
            Case::ConflictMtShortSegments,
            "conflict_mt_short_segments",
            2,
            false,
            0,
        ),
        (Case::Bounded403Missing, "bounded403_missing", 1, false, 0),
        (
            Case::Bounded403StrongGood,
            "bounded403_strong_good",
            1,
            true,
            b'A',
        ),
    ];

    for (case, name, mt, expect_ok, expect_byte) in cases {
        let dir = temp_dir(&format!("p0_r2_06_{name}"));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let reqs = Arc::new(Mutex::new(Vec::<String>::new()));
        let reqs_srv = reqs.clone();

        let srv = tokio::spawn(async move {
            const N: u64 = 16_384;
            const B4M: u64 = 4 * 1024 * 1024;
            const B4M_TOTAL: u64 = B4M + 137;
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let rs = reqs_srv.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    rs.lock().unwrap().push(range.clone());
                    let is_probe = range == "bytes=0-0";
                    match case {
                        Case::StrongGood => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, Some("\"A\"")).await;
                            } else if range == "bytes=0-" {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 4096],
                                    0,
                                    4095,
                                    N,
                                    Some("\"A\""),
                                )
                                .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 12_288],
                                    4096,
                                    N - 1,
                                    N,
                                    Some("\"A\""),
                                )
                                .await;
                            }
                        }
                        Case::MtStrongGood => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, Some("\"A\"")).await;
                            } else if range == "bytes=0-8191" {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 8192],
                                    0,
                                    8191,
                                    N,
                                    Some("\"A\""),
                                )
                                .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 8192],
                                    8192,
                                    N - 1,
                                    N,
                                    Some("\"A\""),
                                )
                                .await;
                            }
                        }
                        Case::FullGood206 => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, None).await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; N as usize],
                                    0,
                                    N - 1,
                                    N,
                                    None,
                                )
                                .await;
                            }
                        }
                        Case::FullGood200 => {
                            write_200_custom(&mut sock, &vec![b'A'; N as usize], None).await;
                        }
                        Case::StrongThenMissing => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, Some("\"A\"")).await;
                            } else if range == "bytes=0-" {
                                write_206_custom(&mut sock, &vec![b'B'; 4096], 0, 4095, N, None)
                                    .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 12_288],
                                    4096,
                                    N - 1,
                                    N,
                                    Some("\"A\""),
                                )
                                .await;
                            }
                        }
                        Case::StrongConflictMt => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, Some("\"A\"")).await;
                            } else if range == "bytes=0-8191" {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'B'; 8192],
                                    0,
                                    8191,
                                    N,
                                    Some("\"B\""),
                                )
                                .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 8192],
                                    8192,
                                    N - 1,
                                    N,
                                    Some("\"A\""),
                                )
                                .await;
                            }
                        }
                        Case::StrongConflictMtRev => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, Some("\"A\"")).await;
                            } else if range == "bytes=0-8191" {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 8192],
                                    0,
                                    8191,
                                    N,
                                    Some("\"A\""),
                                )
                                .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'B'; 8192],
                                    8192,
                                    N - 1,
                                    N,
                                    Some("\"B\""),
                                )
                                .await;
                            }
                        }
                        Case::StrongMissingFirstMt => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, Some("\"A\"")).await;
                            } else if range == "bytes=0-8191" {
                                write_206_custom(&mut sock, &vec![b'A'; 8192], 0, 8191, N, None)
                                    .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 8192],
                                    8192,
                                    N - 1,
                                    N,
                                    Some("\"A\""),
                                )
                                .await;
                            }
                        }
                        Case::StrongMissingLastMt => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, Some("\"A\"")).await;
                            } else if range == "bytes=0-8191" {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 8192],
                                    0,
                                    8191,
                                    N,
                                    Some("\"A\""),
                                )
                                .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 8192],
                                    8192,
                                    N - 1,
                                    N,
                                    None,
                                )
                                .await;
                            }
                        }
                        Case::MissingShort => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, None).await;
                            } else if range == "bytes=0-" {
                                write_206_custom(&mut sock, &vec![b'B'; 4096], 0, 4095, N, None)
                                    .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 12_288],
                                    4096,
                                    N - 1,
                                    N,
                                    None,
                                )
                                .await;
                            }
                        }
                        Case::WeakShort => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, Some("W/\"weak\""))
                                    .await;
                            } else if range == "bytes=0-" {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'B'; 4096],
                                    0,
                                    4095,
                                    N,
                                    Some("W/\"weak\""),
                                )
                                .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 12_288],
                                    4096,
                                    N - 1,
                                    N,
                                    Some("W/\"weak\""),
                                )
                                .await;
                            }
                        }
                        Case::FirstMissing => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, None).await;
                            } else if range == "bytes=0-" {
                                write_206_custom(&mut sock, &vec![b'B'; 4096], 0, 4095, N, None)
                                    .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 12_288],
                                    4096,
                                    N - 1,
                                    N,
                                    Some("\"A\""),
                                )
                                .await;
                            }
                        }
                        Case::NoProbeFirstStrongThenMissing => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, None).await;
                            } else if range == "bytes=0-" {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'B'; 4096],
                                    0,
                                    4095,
                                    N,
                                    Some("\"B\""),
                                )
                                .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 12_288],
                                    4096,
                                    N - 1,
                                    N,
                                    None,
                                )
                                .await;
                            }
                        }
                        Case::MissingMtFullFallback => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, None).await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'B'; N as usize],
                                    0,
                                    N - 1,
                                    N,
                                    None,
                                )
                                .await;
                            }
                        }
                        Case::MissingMtShortSegments => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, None).await;
                            } else if range == "bytes=0-" || range == "bytes=0-8191" {
                                write_206_custom(&mut sock, &vec![b'B'; 8192], 0, 8191, N, None)
                                    .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 8192],
                                    8192,
                                    N - 1,
                                    N,
                                    None,
                                )
                                .await;
                            }
                        }
                        Case::ConflictMtShortSegments => {
                            if is_probe {
                                write_206_custom(&mut sock, b"A", 0, 0, N, None).await;
                            } else if range == "bytes=0-" || range == "bytes=0-8191" {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'B'; 8192],
                                    0,
                                    8191,
                                    N,
                                    Some("\"B\""),
                                )
                                .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; 8192],
                                    8192,
                                    N - 1,
                                    N,
                                    Some("\"A\""),
                                )
                                .await;
                            }
                        }
                        Case::Bounded403Missing => {
                            if is_probe {
                                write_403(&mut sock).await;
                            } else if range == "bytes=0-4194303" {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'B'; B4M as usize],
                                    0,
                                    B4M - 1,
                                    B4M_TOTAL,
                                    None,
                                )
                                .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &[b'A'; 137],
                                    B4M,
                                    B4M_TOTAL - 1,
                                    B4M_TOTAL,
                                    None,
                                )
                                .await;
                            }
                        }
                        Case::Bounded403StrongGood => {
                            if is_probe {
                                write_403(&mut sock).await;
                            } else if range == "bytes=0-4194303" {
                                write_206_custom(
                                    &mut sock,
                                    &vec![b'A'; B4M as usize],
                                    0,
                                    B4M - 1,
                                    B4M_TOTAL,
                                    Some("\"A\""),
                                )
                                .await;
                            } else {
                                write_206_custom(
                                    &mut sock,
                                    &[b'A'; 137],
                                    B4M,
                                    B4M_TOTAL - 1,
                                    B4M_TOTAL,
                                    Some("\"A\""),
                                )
                                .await;
                            }
                        }
                    }
                });
            }
        });

        let engine = init_engine(&dir, 2, mt).await;
        let dst = dir.join("downloads").join("out.mp4");
        let url = format!("http://{addr}/asset");
        let res = engine
            .downloads
            .download_direct_urls(&[url], "BVR206", &dst, &TaskSignal::new())
            .await;
        let recorded = reqs.lock().unwrap().clone();

        if expect_ok {
            let expected_len = if matches!(case, Case::Bounded403StrongGood) {
                4 * 1024 * 1024 + 137
            } else {
                16_384
            };
            assert_eq!(
                res.as_ref().ok().copied(),
                Some(expected_len),
                "{name}: expected Ok({expected_len}), got {res:?}, reqs={recorded:?}"
            );
            let bytes = std::fs::read(&dst).unwrap();
            assert_eq!(bytes.len() as u64, expected_len, "{name}");
            assert!(
                bytes.iter().all(|&b| b == expect_byte),
                "{name}: mixed bytes detected!"
            );
            if matches!(case, Case::MissingMtFullFallback) {
                assert!(
                    !recorded.iter().any(|r| r == "bytes=0-8191"),
                    "{name}: probe without strong ETag must NOT split into multi-thread workers: {recorded:?}"
                );
            }
        } else {
            assert!(
                res.is_err(),
                "{name}: expected Err, got {res:?}, reqs={recorded:?}"
            );
            assert!(
                !dst.exists(),
                "{name}: failed transfer must NOT leave output file on disk"
            );
            if matches!(case, Case::FirstMissing) {
                assert!(
                    !recorded.iter().any(|r| r.starts_with("bytes=4096-")),
                    "{name}: must abort on unversioned first short 206 without requesting continuation: {recorded:?}"
                );
            }
        }
        println!("R2-06 {name} mt={mt} ok={} reqs={recorded:?}", res.is_ok());
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// =========================================================================
// R2-07 (P0): Final redirected URL digest binding & schema v3 isolation
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_r2_07_redirect_final_source_bound_and_v3_isolated() {
    const N: usize = 16_384;
    let data_a = Arc::new(vec![b'A'; N]);
    let data_b = Arc::new(vec![b'B'; N]);

    for change in [false, true] {
        let dir = temp_dir(&format!("p0_r2_07_xeng_{change}"));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let resumed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reqs = Arc::new(Mutex::new(Vec::<String>::new()));
        let (first_sent_tx, mut first_sent_rx) = tokio::sync::watch::channel(false);
        let (allow_rest_tx, allow_rest_rx) = tokio::sync::watch::channel(false);
        let res_srv = resumed.clone();
        let reqs_srv = reqs.clone();
        let da = data_a.clone();
        let db = data_b.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let is_resumed = res_srv.load(Ordering::SeqCst);
                let rs = reqs_srv.clone();
                let fst = first_sent_tx.clone();
                let mut ar = allow_rest_rx.clone();
                let da = da.clone();
                let db = db.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let path = parse_path(&raw);
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    let if_range = parse_header(&raw, "if-range").unwrap_or_default();
                    rs.lock()
                        .unwrap()
                        .push(format!("{is_resumed}:{path}:{range}:{if_range}"));
                    if path == "/asset" {
                        let target = if change && !is_resumed {
                            "/actual?k=B&sig=SECRET_TOKEN_XYZ"
                        } else {
                            "/actual?k=A&sig=SECRET_TOKEN_XYZ"
                        };
                        write_302(&mut sock, target).await;
                        return;
                    }
                    let body = if path.contains("k=B") { &db } else { &da };
                    if range == "bytes=0-0" {
                        write_206_custom(&mut sock, &body[..1], 0, 0, N as u64, Some("\"local\""))
                            .await;
                    } else if range == "bytes=0-" && !is_resumed {
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{N}\r\nContent-Length: {N}\r\nETag: \"local\"\r\nConnection: close\r\n\r\n",
                            N - 1
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&body[..4096]).await;
                        let _ = sock.flush().await;
                        let _ = fst.send(true);
                        let _ = ar.wait_for(|&v| v).await;
                    } else {
                        let (s, e_opt) = parse_range(&range).unwrap_or((0, None));
                        let e = e_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                        write_206_custom(
                            &mut sock,
                            &body[s as usize..=e as usize],
                            s,
                            e,
                            N as u64,
                            Some("\"local\""),
                        )
                        .await;
                    }
                });
            }
        });

        let asset_url = format!("http://{addr}/asset");
        let dst = dir.join("downloads").join("final.mp4");
        {
            let e1 = init_engine(&dir, 2, 1).await;
            let sig = TaskSignal::new();
            let sig_p = sig.clone();
            let watcher = tokio::spawn(async move {
                let _ =
                    tokio::time::timeout(Duration::from_secs(5), first_sent_rx.wait_for(|&v| v))
                        .await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                sig_p.pause();
                let _ = allow_rest_tx.send(true);
            });
            let r1 = e1
                .downloads
                .download_direct_urls(std::slice::from_ref(&asset_url), "BVRedirX", &dst, &sig)
                .await;
            let _ = watcher.await;
            assert!(
                matches!(r1, Err(BiliError::Paused)),
                "change={change}: {r1:?}"
            );
        }

        let manifests = find_manifests(&dir.join("downloads").join(".bili-work"));
        assert_eq!(manifests.len(), 1);
        let raw_manifest = std::fs::read_to_string(&manifests[0]).unwrap();
        let mj: serde_json::Value = serde_json::from_str(&raw_manifest).unwrap();
        assert_eq!(mj["schema_version"], 6);
        assert!(
            !raw_manifest.contains("SECRET_TOKEN_XYZ")
                && !raw_manifest.contains("/actual")
                && !raw_manifest.contains("?k=")
                && !raw_manifest.contains("http://")
                && !raw_manifest.contains("Cookie"),
            "manifest must NOT persist plaintext URL/query/token/Cookie: {raw_manifest}"
        );

        resumed.store(true, Ordering::SeqCst);
        let e2 = init_engine(&dir, 2, 1).await;
        let written = e2
            .downloads
            .download_direct_urls(
                std::slice::from_ref(&asset_url),
                "BVRedirX",
                &dst,
                &TaskSignal::new(),
            )
            .await
            .unwrap();
        assert_eq!(written, N as u64);
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            *data_a,
            "change={change}: output must be pure A"
        );
        let recorded = reqs.lock().unwrap().clone();
        println!("R2-07 xeng change={change} reqs={recorded:?}");
        let saw_resume_4096 = recorded
            .iter()
            .any(|r| r.starts_with("true:/asset:bytes=4096-:"));
        if change {
            assert!(
                !saw_resume_4096,
                "change=true must NOT send bytes=4096- across redirected targets: {recorded:?}"
            );
        } else {
            assert!(
                saw_resume_4096,
                "change=false control must resume from bytes=4096-: {recorded:?}"
            );
        }
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    for switch in [false, true] {
        let dir = temp_dir(&format!("p0_r2_07_single_{switch}"));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let da = data_a.clone();
        let db = data_b.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let da = da.clone();
                let db = db.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let path = parse_path(&raw);
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    if path == "/asset" {
                        let target = if switch && range == "bytes=0-" {
                            "/body?object=B"
                        } else {
                            "/body?object=A"
                        };
                        write_302(&mut sock, target).await;
                        return;
                    }
                    let body = if path.contains("object=B") { &db } else { &da };
                    if range == "bytes=0-0" {
                        write_206_custom(
                            &mut sock,
                            &body[..1],
                            0,
                            0,
                            N as u64,
                            Some("\"same-local-id\""),
                        )
                        .await;
                    } else if range == "bytes=0-" {
                        write_206_custom(
                            &mut sock,
                            &body[..4096],
                            0,
                            4095,
                            N as u64,
                            Some("\"same-local-id\""),
                        )
                        .await;
                    } else {
                        write_206_custom(
                            &mut sock,
                            &body[4096..],
                            4096,
                            N as u64 - 1,
                            N as u64,
                            Some("\"same-local-id\""),
                        )
                        .await;
                    }
                });
            }
        });
        let engine = init_engine(&dir, 2, 1).await;
        let dst = dir.join("downloads").join("single.mp4");
        let url = format!("http://{addr}/asset");
        let res = engine
            .downloads
            .download_direct_urls(&[url], "BVRedirS", &dst, &TaskSignal::new())
            .await;
        if switch {
            assert!(res.is_err(), "redirect_same_tag must fail: {res:?}");
            assert!(!dst.exists(), "redirect_same_tag must leave no output file");
        } else {
            assert_eq!(res.unwrap(), N as u64);
            assert_eq!(std::fs::read(&dst).unwrap(), *data_a);
        }
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3) Self-contained fixed-endpoint switch-v3.json replay
    {
        use sha2::{Digest, Sha256};
        const REQ_DIGEST: &str = "a0d81ae7902b72c86709ae6e7b69805420044062f390345f0bc5585b6133a7f1";
        const WS_ID: &str = "f144fc27-1ce0-4810-8243-3820299c0301";
        const TRANSFER_DIGEST: &str =
            "fca7b3924d71eeb3618f41dfcf3e9a959a92fb370252d5bed84f72d8824438f5";

        let dir = temp_dir("p0_r2_07_v3_replay");
        let dl_root = dir.join("downloads");
        let req_dir = dl_root.join(".bili-work").join("v1").join(REQ_DIGEST);
        let transfer_dir = req_dir.join(WS_ID).join(TRANSFER_DIGEST);
        std::fs::create_dir_all(&transfer_dir).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let asset_url = format!("http://{addr}/asset");
        let part_bytes = vec![b'B'; 4096];
        let part_sha = hex::encode(Sha256::digest(&part_bytes));
        let legacy_src_digest = {
            let mut h = Sha256::new();
            h.update(b"bili-v1\0");
            h.update((6u64).to_be_bytes());
            h.update(b"source");
            h.update((asset_url.len() as u64).to_be_bytes());
            h.update(asset_url.as_bytes());
            hex::encode(h.finalize())
        };
        let v3_json = format!(
            r#"{{
  "schema_version": 3,
  "request_digest": "{REQ_DIGEST}",
  "workspace_id": "{WS_ID}",
  "transfer_digest": "{TRANSFER_DIGEST}",
  "state": "paused",
  "identity": {{
    "av_id": "BVRedirect",
    "cid": 0,
    "page": 0,
    "real_qn": 0,
    "mode": "all",
    "stream_kind": "direct_helper",
    "track_id": null,
    "codec": null,
    "segment_index": 0,
    "total_segments": 1
  }},
  "source": {{
    "source_id_digest": "{legacy_src_digest}",
    "strong_etag": "\"local\"",
    "content_sha256": null,
    "total_bytes": 16384
  }},
  "layout_algo_version": 1,
  "transport_mode": "single",
  "segment_count": 1,
  "segments": [
    {{
      "index": 0,
      "start": 0,
      "end": 16383,
      "expected_len": 16384,
      "verified_len": 4096,
      "verified_sha256": "{part_sha}",
      "filename": "seg-0000.part"
    }}
  ]
}}"#
        );
        let old_manifest = transfer_dir.join("manifest.json");
        let old_part = transfer_dir.join("seg-0000.part");
        std::fs::write(&old_manifest, v3_json.as_bytes()).unwrap();
        std::fs::write(&old_part, &part_bytes).unwrap();

        let reqs = Arc::new(Mutex::new(Vec::<String>::new()));
        let rs = reqs.clone();
        let da = data_a.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let r = rs.clone();
                let da = da.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let path = parse_path(&raw);
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    r.lock().unwrap().push(format!("{path}:{range}"));
                    if path == "/asset" {
                        write_302(&mut sock, "/actual?k=A").await;
                        return;
                    }
                    let (s, e_opt) = parse_range(&range).unwrap_or((0, None));
                    let e = e_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                    write_206_custom(
                        &mut sock,
                        &da[s as usize..=e as usize],
                        s,
                        e,
                        N as u64,
                        Some("\"local\""),
                    )
                    .await;
                });
            }
        });

        let engine = init_engine(&dir, 2, 1).await;
        let dst = dl_root.join("final.mp4");
        let written = engine
            .downloads
            .download_direct_urls(&[asset_url], "BVRedirect", &dst, &TaskSignal::new())
            .await
            .unwrap();
        let recorded = reqs.lock().unwrap().clone();
        println!("R2-07 v3-replay reqs={recorded:?}");
        assert_eq!(written, N as u64);
        assert!(req_dir.join("owner.lock").is_file());
        assert!(
            !recorded.iter().any(|r| r.contains("bytes=4096-")),
            "v3 manifest must NOT be reused: {recorded:?}"
        );
        assert!(recorded.iter().any(|r| r.contains("bytes=0-")));
        assert_eq!(std::fs::read(&dst).unwrap(), *data_a);
        assert_eq!(std::fs::read_to_string(&old_manifest).unwrap(), v3_json);
        assert_eq!(std::fs::read(&old_part).unwrap(), part_bytes);
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// =========================================================================
// R2-08 (P1 blocking): Detached paused-cancel survives dropped caller Future
// =========================================================================
#[test]
fn p0_r2_08_paused_cancel_detached_under_dropped_caller_20_rounds() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (hold_tx, hold_rx) = tokio::sync::watch::channel(false);
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut hr = hold_rx.clone();
                tokio::spawn(async move {
                    let _ = read_http_request(&mut sock).await;
                    let _ = hr.wait_for(|&v| v).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nDONE",
                        )
                        .await;
                });
            }
        });
        let _ = hold_tx;

        for round in 1..=20 {
            let dir = temp_dir(&format!("p0_r2_08_r{round}"));
            let engine = init_engine(&dir, 4, 1).await;

            // (a) Single paused cancel dropped after Pending + dup cancel + immediate retry & dup enqueue
            let url1 = format!("http://{addr}/hold_single_{round}.jpg");
            let req1 = make_req(
                make_clip(&format!("cvR208S{round}"), 1, "SingleHold", &url1),
                80,
                DownloadMode::All,
            );
            let item1 = engine.enqueue_download(req1.clone()).await;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if engine
                        .list_tasks()
                        .await
                        .iter()
                        .any(|t| t.id == item1.id && t.status == TaskStatus::Downloading)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("single did not enter Downloading");
            assert!(
                tokio::time::timeout(Duration::from_secs(5), engine.pause_task(&item1.id))
                    .await
                    .unwrap_or_else(|_| panic!("round {round}: pause_task(item1) timed out"))
            );

            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let gate = tokio::task::spawn_blocking(move || {
                started_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            });
            started_rx.await.unwrap();

            let mut fut = Box::pin(engine.cancel_task(&item1.id));
            let poll = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(fut.as_mut(), cx))
            })
            .await;
            assert!(
                poll.is_pending(),
                "round {round}: single cancel should yield Pending"
            );
            assert!(
                !tokio::time::timeout(Duration::from_secs(5), engine.cancel_task(&item1.id))
                    .await
                    .unwrap_or_else(|_| panic!("round {round}: dup cancel_task(item1) timed out"))
            );
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), engine.cancel_all_tasks())
                    .await
                    .unwrap_or_else(|_| panic!(
                        "round {round}: dup cancel_all_tasks(single) timed out"
                    )),
                0
            );
            drop(fut);
            release_tx.send(()).unwrap();
            gate.await.unwrap();
            tokio::task::spawn_blocking(|| {}).await.unwrap();

            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if engine
                        .list_tasks()
                        .await
                        .iter()
                        .any(|t| t.id == item1.id && t.status == TaskStatus::Cancelled)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("round {round}: single dropped cancel stuck"));

            let dup = engine.enqueue_download(req1.clone()).await;
            assert_ne!(dup.status, TaskStatus::Failed, "round {round}: dup={dup:?}");
            assert!(
                tokio::time::timeout(Duration::from_secs(5), engine.cancel_task(&dup.id))
                    .await
                    .unwrap_or_else(|_| panic!("round {round}: cancel_task(dup) timed out"))
            );
            assert!(
                engine.resume_or_retry_task(&item1.id).await,
                "round {round}: retry after detached cancel must succeed"
            );
            assert!(
                tokio::time::timeout(Duration::from_secs(5), engine.cancel_task(&item1.id))
                    .await
                    .unwrap_or_else(|_| panic!(
                        "round {round}: cancel_task(item1 retry) timed out"
                    ))
            );
            engine.clear_finished_tasks().await;
            assert!(engine.list_tasks().await.is_empty());

            // (b) Bulk cancel_all_tasks on 3 paused tasks with dropped caller Future
            let mut ids = Vec::new();
            for k in 0..3 {
                let u = format!("http://{addr}/hold_bulk_{round}_{k}.jpg");
                let r = make_req(
                    make_clip(&format!("cvR208B{round}_{k}"), 1, &format!("Bulk{k}"), &u),
                    80,
                    DownloadMode::All,
                );
                let it = engine.enqueue_download(r).await;
                ids.push(it.id);
            }
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let list = engine.list_tasks().await;
                    if ids.iter().all(|id| {
                        list.iter()
                            .any(|t| &t.id == id && t.status == TaskStatus::Downloading)
                    }) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("bulk tasks did not enter Downloading");
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), engine.pause_all_tasks())
                    .await
                    .unwrap_or_else(|_| panic!("round {round}: pause_all_tasks timed out")),
                3
            );

            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let gate = tokio::task::spawn_blocking(move || {
                started_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            });
            started_rx.await.unwrap();

            let mut bulk_fut = Box::pin(engine.cancel_all_tasks());
            let poll_b = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(bulk_fut.as_mut(), cx))
            })
            .await;
            assert!(
                poll_b.is_pending(),
                "round {round}: bulk cancel should yield Pending"
            );
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), engine.cancel_all_tasks())
                    .await
                    .unwrap_or_else(|_| panic!(
                        "round {round}: dup cancel_all_tasks(bulk) timed out"
                    )),
                0
            );
            drop(bulk_fut);
            release_tx.send(()).unwrap();
            gate.await.unwrap();
            tokio::task::spawn_blocking(|| {}).await.unwrap();

            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let list = engine.list_tasks().await;
                    if ids.iter().all(|id| {
                        list.iter()
                            .any(|t| &t.id == id && t.status == TaskStatus::Cancelled)
                    }) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("round {round}: bulk dropped cancel stuck"));

            engine.clear_finished_tasks().await;
            assert!(
                engine.list_tasks().await.is_empty(),
                "round {round}: all 3 cancelled tasks must clear cleanly"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
        srv.abort();
    });
}

// =========================================================================
// R2-09 (P0): Strict response header parsing & polluted v4 isolation
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_r2_09_strict_response_headers_and_v4_isolated() {
    use sha2::{Digest, Sha256};

    // 1) All 12 Astra headers cases + single-line `Content-Encoding: identity, br`
    //    + conflicting Content-Length (206 & 200) + 416 duplicate Content-Range + 200 duplicate ETag.
    let cases: &[(&str, usize, bool)] = &[
        ("valid_comma", 1, true),
        ("valid_mt", 2, true),
        ("missing", 1, false),
        ("mismatch", 1, false),
        ("reversed", 1, false),
        ("single", 1, false),
        ("second", 1, false),
        ("two_workers", 2, false),
        ("bounded", 1, false),
        ("joined", 1, false),
        ("range", 1, false),
        ("encoding", 1, false),
        ("encoding_joined", 1, false),
        ("cl_conflict_206", 1, false),
        ("cl_conflict_206_comma", 1, false),
        ("cl_conflict_200", 1, false),
        ("etag_conflict_200", 1, false),
        ("dup_416_range", 1, false),
    ];

    for &(case, mt, expect_ok) in cases {
        let dir = temp_dir(&format!("p0_r2_09_{case}"));
        let out = dir.join("downloads");
        let dst = out.join("final.mp4");
        let engine = init_engine(&dir, 3, mt).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let r = read_http_request(&mut s).await;
                    let range = parse_header(&r, "range").unwrap_or_else(|| "bytes=0-".into());
                    let spec = range
                        .to_ascii_lowercase()
                        .strip_prefix("bytes=")
                        .unwrap_or("0-")
                        .to_string();
                    let (a, b) = spec.split_once('-').unwrap_or(("0", ""));
                    let start = a.parse::<usize>().unwrap_or(0);
                    let probe = spec == "0-0";
                    let chunk = case == "bounded";
                    let size = if chunk { 4_194_441 } else { 16_384 };

                    if chunk && b.is_empty() {
                        write_403(&mut s).await;
                        return;
                    }
                    if case == "dup_416_range" && !probe {
                        let resp = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */16384\r\nContent-Range: bytes */8192\r\nETag: \"A\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = s.write_all(resp.as_bytes()).await;
                        return;
                    }
                    if matches!(case, "cl_conflict_200" | "etag_conflict_200") && !probe {
                        let extra = if case == "cl_conflict_200" {
                            "Content-Length: 16384\r\nContent-Length: 8192\r\nETag: \"A\"\r\n"
                        } else {
                            "Content-Length: 16384\r\nETag: \"A\"\r\nETag: \"B\"\r\n"
                        };
                        let h = format!("HTTP/1.1 200 OK\r\n{extra}Connection: close\r\n\r\n");
                        let _ = s.write_all(h.as_bytes()).await;
                        let _ = s.write_all(&vec![b'B'; 16_384]).await;
                        return;
                    }

                    let mut end = b.parse::<usize>().unwrap_or(size - 1).min(size - 1);
                    if !probe && !chunk && mt == 1 && start == 0 {
                        end = 4095;
                    }
                    let other = !probe
                        && !case.starts_with("valid_")
                        && if case == "second" {
                            start > 0
                        } else {
                            start == 0
                        };
                    let extra_hdrs = match case {
                        "valid_comma" => "ETag: \"v,1\"\r\n",
                        "joined" => "ETag: \"A\", \"B\"\r\n",
                        "reversed" if other => "ETag: \"B\"\r\nETag: \"A\"\r\n",
                        "mismatch" if other => "ETag: \"B\"\r\n",
                        "missing" if other => "",
                        "range" if other => {
                            "ETag: \"A\"\r\nContent-Range: bytes 4096-8191/16384\r\n"
                        }
                        "encoding" if other => {
                            "ETag: \"A\"\r\nContent-Encoding: identity\r\nContent-Encoding: br\r\n"
                        }
                        "encoding_joined" if other => {
                            "ETag: \"A\"\r\nContent-Encoding: identity, br\r\n"
                        }
                        "cl_conflict_206" if other => "ETag: \"A\"\r\nContent-Length: 8192\r\n",
                        _ if other && !matches!(case, "cl_conflict_206_comma") => {
                            "ETag: \"A\"\r\nETag: \"B\"\r\n"
                        }
                        _ => "ETag: \"A\"\r\n",
                    };
                    let n = end - start + 1;
                    let cl_line = if case == "cl_conflict_206_comma" && other {
                        format!("Content-Length: {n}, 8192\r\n")
                    } else {
                        format!("Content-Length: {n}\r\n")
                    };
                    let byte = if other { b'B' } else { b'A' };
                    let h = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{size}\r\n{cl_line}{extra_hdrs}Connection: close\r\n\r\n"
                    );
                    let _ = s.write_all(h.as_bytes()).await;
                    let _ = s.write_all(&vec![byte; n]).await;
                });
            }
        });

        let url = format!("http://{addr}/asset");
        let res = engine
            .downloads
            .download_direct_urls(&[url], "BVR209", &dst, &TaskSignal::new())
            .await;
        if expect_ok {
            assert_eq!(res.as_ref().ok().copied(), Some(16_384), "{case}: {res:?}");
            let bytes = std::fs::read(&dst).unwrap();
            assert!(
                bytes.len() == 16_384 && bytes.iter().all(|&x| x == b'A'),
                "{case}: expected pure A"
            );
        } else {
            assert!(res.is_err(), "{case}: expected Err, got {res:?}");
            assert!(!dst.exists(), "{case}: failed transfer must leave no file");
        }
        println!("R2-09 {case} mt={mt} ok={}", res.is_ok());
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 2) Same-endpoint resumed `control` vs `switch` (conflicting ETag during pause)
    for change in [false, true] {
        let dir = temp_dir(&format!("p0_r2_09_resumed_{change}"));
        let out = dir.join("downloads");
        let dst = out.join("final.mp4");
        let e1 = init_engine(&dir, 3, 1).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/asset");
        let (resumed_tx, resumed_rx) = tokio::sync::watch::channel(false);
        let (sent_tx, mut sent_rx) = tokio::sync::watch::channel(false);
        let (allow_tx, allow_rx) = tokio::sync::watch::channel(false);
        let reqs = Arc::new(Mutex::new(Vec::<String>::new()));
        let reqs_srv = reqs.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let resumed = *resumed_rx.borrow();
                let st = sent_tx.clone();
                let mut ar = allow_rx.clone();
                let rs = reqs_srv.clone();
                tokio::spawn(async move {
                    let req = read_http_request(&mut s).await;
                    let path = parse_path(&req);
                    let range = parse_header(&req, "range").unwrap_or_else(|| "bytes=0-".into());
                    rs.lock().unwrap().push(format!("{resumed}:{path}:{range}"));
                    if path == "/asset" {
                        write_302(&mut s, "/actual?k=A").await;
                        return;
                    }
                    let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                    let end = end_opt.unwrap_or(16_383).min(16_383);
                    let n = end - start + 1;
                    let data = if change && !resumed && n > 1 {
                        b'B'
                    } else {
                        b'A'
                    };
                    let extra = if change && !resumed && n > 1 {
                        "ETag: \"alternate\"\r\n"
                    } else {
                        ""
                    };
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/16384\r\nContent-Length: {n}\r\nETag: \"local\"\r\n{extra}Connection: close\r\n\r\n"
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    if !resumed && n > 1 {
                        let _ = s.write_all(&vec![data; 4096]).await;
                        let _ = s.flush().await;
                        let _ = st.send(true);
                        let _ = ar.wait_for(|&v| v).await;
                    } else {
                        let _ = s.write_all(&vec![data; n as usize]).await;
                    }
                });
            }
        });

        let sig = TaskSignal::new();
        let sig_p = sig.clone();
        let watcher = tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(5), sent_rx.wait_for(|&v| v)).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            sig_p.pause();
            let _ = allow_tx.send(true);
        });
        let r1 = e1
            .downloads
            .download_direct_urls(std::slice::from_ref(&url), "BVRedirect", &dst, &sig)
            .await;
        let _ = watcher.await;
        assert!(!dst.exists());
        if change {
            assert!(
                r1.is_err() && !matches!(r1, Err(BiliError::Paused)),
                "conflicting ETag must fail immediately without saving paused v5 checkpoint: {r1:?}"
            );
            assert!(
                find_manifests(&out.join(".bili-work")).is_empty()
                    || find_manifests(&out.join(".bili-work")).iter().all(|p| {
                        let m: serde_json::Value =
                            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
                        m["segments"][0]["verified_len"].as_u64().unwrap_or(0) == 0
                    }),
                "must NOT persist polluted non-zero checkpoint"
            );
        } else {
            assert!(matches!(r1, Err(BiliError::Paused)), "{r1:?}");
            drop(e1);
            let _ = resumed_tx.send(true);
            let e2 = init_engine(&dir, 3, 1).await;
            let written = e2
                .downloads
                .download_direct_urls(&[url], "BVRedirect", &dst, &TaskSignal::new())
                .await
                .unwrap();
            assert_eq!(written, 16_384);
            let bytes = std::fs::read(&dst).unwrap();
            assert!(bytes.iter().all(|&b| b == b'A'));
            assert!(reqs
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.contains("true:/asset:bytes=4096-")));
        }
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3) Self-contained fixed-endpoint switch-v4.json + switch-v4.part replay:
    //    exact same <request_digest> for ("BVRedirect", "final.mp4") and same port;
    //    legacy schema_version=4 manifest must be rejected, preserved untouched, output pure A.
    {
        const REQ_DIGEST: &str = "a0d81ae7902b72c86709ae6e7b69805420044062f390345f0bc5585b6133a7f1";
        const WS_ID: &str = "e6c6c97a-18f4-46d5-9457-6a6c4bc3620d";
        const TRANSFER_DIGEST: &str =
            "fca7b3924d71eeb3618f41dfcf3e9a959a92fb370252d5bed84f72d8824438f5";
        const N: usize = 16_384;

        let dir = temp_dir("p0_r2_09_v4_replay");
        let dl_root = dir.join("downloads");
        let req_dir = dl_root.join(".bili-work").join("v1").join(REQ_DIGEST);
        let transfer_dir = req_dir.join(WS_ID).join(TRANSFER_DIGEST);
        std::fs::create_dir_all(&transfer_dir).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let asset_url = format!("http://{addr}/asset");
        let final_url = format!("http://{addr}/actual?k=A");
        let part_bytes = vec![b'B'; 4096];
        let part_sha = hex::encode(Sha256::digest(&part_bytes));
        let final_src_digest = {
            let mut h = Sha256::new();
            h.update(b"bili-v1\0");
            h.update((6u64).to_be_bytes());
            h.update(b"source");
            h.update((final_url.len() as u64).to_be_bytes());
            h.update(final_url.as_bytes());
            hex::encode(h.finalize())
        };
        let v4_json = format!(
            r#"{{
  "schema_version": 4,
  "request_digest": "{REQ_DIGEST}",
  "workspace_id": "{WS_ID}",
  "transfer_digest": "{TRANSFER_DIGEST}",
  "state": "paused",
  "identity": {{
    "av_id": "BVRedirect",
    "cid": 0,
    "page": 0,
    "real_qn": 0,
    "mode": "all",
    "stream_kind": "direct_helper",
    "track_id": null,
    "codec": null,
    "segment_index": 0,
    "total_segments": 1
  }},
  "source": {{
    "source_id_digest": "{final_src_digest}",
    "strong_etag": "\"local\"",
    "content_sha256": null,
    "total_bytes": 16384
  }},
  "layout_algo_version": 1,
  "transport_mode": "single",
  "segment_count": 1,
  "segments": [
    {{
      "index": 0,
      "start": 0,
      "end": 16383,
      "expected_len": 16384,
      "verified_len": 4096,
      "verified_sha256": "{part_sha}",
      "filename": "seg-0000.part"
    }}
  ]
}}"#
        );
        let old_manifest = transfer_dir.join("manifest.json");
        let old_part = transfer_dir.join("seg-0000.part");
        std::fs::write(&old_manifest, v4_json.as_bytes()).unwrap();
        std::fs::write(&old_part, &part_bytes).unwrap();

        let data_a = Arc::new(vec![b'A'; N]);
        let reqs = Arc::new(Mutex::new(Vec::<String>::new()));
        let rs = reqs.clone();
        let da = data_a.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let r = rs.clone();
                let da = da.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let path = parse_path(&raw);
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    r.lock().unwrap().push(format!("{path}:{range}"));
                    if path == "/asset" {
                        write_302(&mut sock, "/actual?k=A").await;
                        return;
                    }
                    let (s, e_opt) = parse_range(&range).unwrap_or((0, None));
                    let e = e_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                    write_206_custom(
                        &mut sock,
                        &da[s as usize..=e as usize],
                        s,
                        e,
                        N as u64,
                        Some("\"local\""),
                    )
                    .await;
                });
            }
        });

        let engine = init_engine(&dir, 2, 1).await;
        let dst = dl_root.join("final.mp4");
        let written = engine
            .downloads
            .download_direct_urls(&[asset_url], "BVRedirect", &dst, &TaskSignal::new())
            .await
            .unwrap();
        let recorded = reqs.lock().unwrap().clone();
        println!("R2-09 v4-replay reqs={recorded:?}");
        assert_eq!(written, N as u64);
        assert!(req_dir.join("owner.lock").is_file());
        assert!(
            !recorded.iter().any(|r| r.contains("bytes=4096-")),
            "polluted v4 manifest must NOT be reused: {recorded:?}"
        );
        assert!(recorded.iter().any(|r| r.contains("bytes=0-")));
        assert_eq!(std::fs::read(&dst).unwrap(), *data_a);
        assert_eq!(std::fs::read_to_string(&old_manifest).unwrap(), v4_json);
        assert_eq!(std::fs::read(&old_part).unwrap(), part_bytes);
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// =========================================================================
// R2-09 (P0, R2-05): media_http disables auto-decompress across all media paths & v5 isolation
// =========================================================================
fn compress_for_test(raw: &[u8], kind: &str) -> (Vec<u8>, &'static str) {
    use flate2::{
        write::{GzEncoder, ZlibEncoder},
        Compression,
    };
    use std::io::Write;
    match kind {
        "gzip" => {
            let mut z = GzEncoder::new(Vec::new(), Compression::default());
            z.write_all(raw).unwrap();
            (z.finish().unwrap(), "Content-Encoding: gzip\r\n")
        }
        "deflate" => {
            let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
            z.write_all(raw).unwrap();
            (z.finish().unwrap(), "Content-Encoding: deflate\r\n")
        }
        "gzip_br" => {
            let mut z = GzEncoder::new(Vec::new(), Compression::default());
            z.write_all(raw).unwrap();
            (
                z.finish().unwrap(),
                "Content-Encoding: gzip\r\nContent-Encoding: br\r\n",
            )
        }
        "br" => (raw.to_vec(), "Content-Encoding: br\r\n"),
        "identity" => (raw.to_vec(), ""),
        _ => unreachable!(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_r2_09_media_http_no_auto_decompress_and_v5_isolated() {
    use sha2::{Digest, Sha256};

    const N: u64 = 16_384;
    const B4M: u64 = 4 * 1024 * 1024;
    const B4M_TOTAL: u64 = B4M + 137;

    // 1) Extra matrix: identity & br controls + gzip / deflate / gzip_br on single first & second segment
    for kind in ["identity", "br", "gzip", "deflate", "gzip_br"] {
        for target in ["first", "second"] {
            if matches!(kind, "identity" | "br") && target == "second" {
                continue;
            }
            let dir = temp_dir(&format!("p0_r2_09_mh_{kind}_{target}"));
            let out = dir.join("downloads");
            let dst = out.join("final.mp4");
            let engine = init_engine(&dir, 3, 1).await;
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let r = read_http_request(&mut s).await;
                        let range = parse_header(&r, "range").unwrap_or_else(|| "bytes=0-".into());
                        let spec = range
                            .to_ascii_lowercase()
                            .strip_prefix("bytes=")
                            .unwrap_or("0-")
                            .to_string();
                        let (a, b) = spec.split_once('-').unwrap_or(("0", ""));
                        let start = a.parse::<u64>().unwrap_or(0);
                        let probe = spec == "0-0";
                        let end = if probe {
                            0
                        } else if start == 0 {
                            4095
                        } else {
                            b.parse::<u64>().unwrap_or(N - 1).min(N - 1)
                        };
                        let n = (end - start + 1) as usize;
                        let inject = !probe
                            && ((target == "first" && start == 0)
                                || (target == "second" && start > 0));
                        let (body, enc_hdr) = if inject && kind != "identity" {
                            compress_for_test(&vec![b'B'; n], kind)
                        } else {
                            (vec![b'A'; n], "")
                        };
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{N}\r\nContent-Length: {}\r\nETag: \"local\"\r\n{enc_hdr}Connection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(&body).await;
                    });
                }
            });
            let res = engine
                .downloads
                .download_direct_urls(
                    &[format!("http://{addr}/asset")],
                    "BVEnc05",
                    &dst,
                    &TaskSignal::new(),
                )
                .await;
            if kind == "identity" {
                assert_eq!(res.unwrap(), N);
                let data = std::fs::read(&dst).unwrap();
                assert!(data.len() as u64 == N && data.iter().all(|&x| x == b'A'));
            } else {
                assert!(
                    res.as_ref()
                        .is_err_and(|e| e.to_string().contains("Content-Encoding")),
                    "{kind}/{target}: expected Content-Encoding rejection, got {res:?}"
                );
                assert!(!dst.exists(), "{kind}/{target}: must not leave output file");
            }
            srv.abort();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // 2) Full-path matrix for gzip / deflate / gzip_br:
    //    probe_206, probe_200, single_200_replace, mt_worker0, mt_worker1, bounded403
    for kind in ["gzip", "deflate", "gzip_br"] {
        for path_kind in [
            "probe_206",
            "probe_200",
            "single_200_replace",
            "mt_worker0",
            "mt_worker1",
            "bounded403",
        ] {
            let mt = if path_kind.starts_with("mt_") { 2 } else { 1 };
            let dir = temp_dir(&format!("p0_r2_09_fp_{path_kind}_{kind}"));
            let out = dir.join("downloads");
            let dst = out.join("final.mp4");
            let engine = init_engine(&dir, 3, mt).await;
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let r = read_http_request(&mut s).await;
                        let range = parse_header(&r, "range").unwrap_or_default();
                        let probe = range == "bytes=0-0";
                        match path_kind {
                            "probe_206" => {
                                let (body, enc) = compress_for_test(b"B", kind);
                                let hdr = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/{N}\r\nContent-Length: {}\r\nETag: \"local\"\r\n{enc}Connection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = s.write_all(hdr.as_bytes()).await;
                                let _ = s.write_all(&body).await;
                            }
                            "probe_200" => {
                                let (body, enc) = compress_for_test(&vec![b'B'; N as usize], kind);
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"local\"\r\n{enc}Connection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = s.write_all(hdr.as_bytes()).await;
                                let _ = s.write_all(&body).await;
                            }
                            "single_200_replace" => {
                                if probe {
                                    write_206_custom(&mut s, b"A", 0, 0, N, Some("\"local\""))
                                        .await;
                                } else {
                                    let (body, enc) =
                                        compress_for_test(&vec![b'B'; N as usize], kind);
                                    let hdr = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"local\"\r\n{enc}Connection: close\r\n\r\n",
                                        body.len()
                                    );
                                    let _ = s.write_all(hdr.as_bytes()).await;
                                    let _ = s.write_all(&body).await;
                                }
                            }
                            "mt_worker0" | "mt_worker1" => {
                                if probe {
                                    write_206_custom(&mut s, b"A", 0, 0, N, Some("\"local\""))
                                        .await;
                                } else {
                                    let is_w0 = range == "bytes=0-8191";
                                    let inject = (path_kind == "mt_worker0" && is_w0)
                                        || (path_kind == "mt_worker1" && !is_w0);
                                    let (start, end) =
                                        if is_w0 { (0, 8191) } else { (8192, N - 1) };
                                    let (body, enc) = if inject {
                                        compress_for_test(&vec![b'B'; 8192], kind)
                                    } else {
                                        (vec![b'A'; 8192], "")
                                    };
                                    let hdr = format!(
                                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{N}\r\nContent-Length: {}\r\nETag: \"local\"\r\n{enc}Connection: close\r\n\r\n",
                                        body.len()
                                    );
                                    let _ = s.write_all(hdr.as_bytes()).await;
                                    let _ = s.write_all(&body).await;
                                }
                            }
                            "bounded403" => {
                                if probe || range == "bytes=0-" {
                                    write_403(&mut s).await;
                                } else if range == "bytes=0-4194303" {
                                    let (body, enc) = compress_for_test(&vec![b'B'; 4096], kind);
                                    let hdr = format!(
                                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{B4M_TOTAL}\r\nContent-Length: {}\r\nETag: \"local\"\r\n{enc}Connection: close\r\n\r\n",
                                        B4M - 1,
                                        body.len()
                                    );
                                    let _ = s.write_all(hdr.as_bytes()).await;
                                    let _ = s.write_all(&body).await;
                                } else {
                                    write_206_custom(
                                        &mut s,
                                        &[b'A'; 137],
                                        B4M,
                                        B4M_TOTAL - 1,
                                        B4M_TOTAL,
                                        Some("\"local\""),
                                    )
                                    .await;
                                }
                            }
                            _ => unreachable!(),
                        }
                    });
                }
            });
            let res = engine
                .downloads
                .download_direct_urls(
                    &[format!("http://{addr}/asset")],
                    "BVEncPath",
                    &dst,
                    &TaskSignal::new(),
                )
                .await;
            assert!(
                res.as_ref()
                    .is_err_and(|e| e.to_string().contains("Content-Encoding")),
                "{path_kind}/{kind}: expected Content-Encoding error, got {res:?}"
            );
            assert!(
                !dst.exists(),
                "{path_kind}/{kind}: must leave no output file"
            );
            srv.abort();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // 3) Backup mirror fallback: primary gzip rejected -> clean backup succeeds pure A;
    //    all-gzip mirrors fail safely with no output file.
    {
        let dir = temp_dir("p0_r2_09_mirror_fb");
        let out = dir.join("downloads");
        let dst = out.join("final.mp4");
        let engine = init_engine(&dir, 3, 1).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let r = read_http_request(&mut s).await;
                    let path = parse_path(&r);
                    let range = parse_header(&r, "range").unwrap_or_default();
                    let probe = range == "bytes=0-0";
                    if path.starts_with("/bad") {
                        if probe {
                            write_206_custom(&mut s, b"B", 0, 0, N, Some("\"bad\"")).await;
                        } else {
                            let (body, enc) = compress_for_test(&vec![b'B'; N as usize], "gzip");
                            let hdr = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{N}\r\nContent-Length: {}\r\nETag: \"bad\"\r\n{enc}Connection: close\r\n\r\n",
                                N - 1,
                                body.len()
                            );
                            let _ = s.write_all(hdr.as_bytes()).await;
                            let _ = s.write_all(&body).await;
                        }
                    } else if probe {
                        write_206_custom(&mut s, b"A", 0, 0, N, Some("\"good\"")).await;
                    } else {
                        write_206_custom(
                            &mut s,
                            &vec![b'A'; N as usize],
                            0,
                            N - 1,
                            N,
                            Some("\"good\""),
                        )
                        .await;
                    }
                });
            }
        });
        let bad1 = format!("http://{addr}/bad1");
        let bad2 = format!("http://{addr}/bad2");
        let good = format!("http://{addr}/good");
        let written = engine
            .downloads
            .download_direct_urls(
                &[bad1.clone(), good],
                "BVMirror05",
                &dst,
                &TaskSignal::new(),
            )
            .await
            .unwrap();
        assert_eq!(written, N);
        assert!(std::fs::read(&dst).unwrap().iter().all(|&b| b == b'A'));

        let dst2 = out.join("all_bad.mp4");
        let err_all = engine
            .downloads
            .download_direct_urls(&[bad1, bad2], "BVMirror05Bad", &dst2, &TaskSignal::new())
            .await;
        assert!(err_all.is_err());
        assert!(!dst2.exists());
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 4) Paused-resume matrix (mirrors Astra `paused.rs`):
    //    control (identity) pauses at 4096 & resumes pure A; switch (gzip) rejects early without polluted checkpoint.
    for change in [false, true] {
        let dir = temp_dir(&format!("p0_r2_09_paused05_{change}"));
        let out = dir.join("downloads");
        let dst = out.join("final.mp4");
        let e1 = init_engine(&dir, 3, 1).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/asset");
        let (resumed_tx, resumed_rx) = tokio::sync::watch::channel(false);
        let (sent_tx, mut sent_rx) = tokio::sync::watch::channel(false);
        let (allow_tx, allow_rx) = tokio::sync::watch::channel(false);
        let reqs = Arc::new(Mutex::new(Vec::<String>::new()));
        let reqs_srv = reqs.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let resumed = *resumed_rx.borrow();
                let st = sent_tx.clone();
                let mut ar = allow_rx.clone();
                let rs = reqs_srv.clone();
                tokio::spawn(async move {
                    let req = read_http_request(&mut s).await;
                    let path = parse_path(&req);
                    let range = parse_header(&req, "range").unwrap_or_else(|| "bytes=0-".into());
                    rs.lock().unwrap().push(format!("{resumed}:{path}:{range}"));
                    if path == "/asset" {
                        write_302(&mut s, "/actual?k=A").await;
                        return;
                    }
                    let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                    let end = end_opt.unwrap_or(N - 1).min(N - 1);
                    let n = (end - start + 1) as usize;
                    if change && !resumed && n > 1 {
                        let (gz, enc) = compress_for_test(&vec![b'B'; n], "gzip");
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{N}\r\nContent-Length: {}\r\nETag: \"local\"\r\n{enc}Connection: close\r\n\r\n",
                            gz.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(&gz).await;
                        return;
                    }
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{N}\r\nContent-Length: {n}\r\nETag: \"local\"\r\nConnection: close\r\n\r\n"
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    if !resumed && n > 1 {
                        let _ = s.write_all(&vec![b'A'; 4096]).await;
                        let _ = s.flush().await;
                        let _ = st.send(true);
                        let _ = ar.wait_for(|&v| v).await;
                    } else {
                        let _ = s.write_all(&vec![b'A'; n]).await;
                    }
                });
            }
        });
        let sig = TaskSignal::new();
        let sig_p = sig.clone();
        let watcher = tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(5), sent_rx.wait_for(|&v| v)).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            sig_p.pause();
            let _ = allow_tx.send(true);
        });
        let r1 = e1
            .downloads
            .download_direct_urls(std::slice::from_ref(&url), "BVRedirect", &dst, &sig)
            .await;
        let _ = watcher.await;
        assert!(!dst.exists());
        if change {
            assert!(
                r1.as_ref()
                    .is_err_and(|e| e.to_string().contains("Content-Encoding")),
                "gzip must be rejected before saving paused checkpoint: {r1:?}"
            );
            assert!(find_manifests(&out.join(".bili-work")).iter().all(|p| {
                let m: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
                m["segments"][0]["verified_len"].as_u64().unwrap_or(0) == 0
            }));
        } else {
            assert!(matches!(r1, Err(BiliError::Paused)), "{r1:?}");
            drop(e1);
            let _ = resumed_tx.send(true);
            let e2 = init_engine(&dir, 3, 1).await;
            let written = e2
                .downloads
                .download_direct_urls(&[url], "BVRedirect", &dst, &TaskSignal::new())
                .await
                .unwrap();
            assert_eq!(written, N);
            assert!(std::fs::read(&dst).unwrap().iter().all(|&b| b == b'A'));
            assert!(reqs
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.contains("true:/asset:bytes=4096-")));
        }
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 5) Self-contained switch-v5.json (and switch-v4.json) isolation replay on fixed endpoint
    for schema_ver in [4u32, 5u32] {
        const REQ_DIGEST: &str = "a0d81ae7902b72c86709ae6e7b69805420044062f390345f0bc5585b6133a7f1";
        const WS_ID: &str = "14cce831-a8c8-416f-8c44-bdaf8f8a2432";
        const TRANSFER_DIGEST: &str =
            "fca7b3924d71eeb3618f41dfcf3e9a959a92fb370252d5bed84f72d8824438f5";
        let dir = temp_dir(&format!("p0_r2_09_v{schema_ver}_iso"));
        let dl_root = dir.join("downloads");
        let req_dir = dl_root.join(".bili-work").join("v1").join(REQ_DIGEST);
        let transfer_dir = req_dir.join(WS_ID).join(TRANSFER_DIGEST);
        std::fs::create_dir_all(&transfer_dir).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let asset_url = format!("http://{addr}/asset");
        let final_url = format!("http://{addr}/actual?k=A");
        let part_bytes = vec![b'B'; 4096];
        let part_sha = hex::encode(Sha256::digest(&part_bytes));
        let final_src_digest = {
            let mut h = Sha256::new();
            h.update(b"bili-v1\0");
            h.update((6u64).to_be_bytes());
            h.update(b"source");
            h.update((final_url.len() as u64).to_be_bytes());
            h.update(final_url.as_bytes());
            hex::encode(h.finalize())
        };
        let manifest_json = format!(
            r#"{{
  "schema_version": {schema_ver},
  "request_digest": "{REQ_DIGEST}",
  "workspace_id": "{WS_ID}",
  "transfer_digest": "{TRANSFER_DIGEST}",
  "state": "paused",
  "identity": {{
    "av_id": "BVRedirect",
    "cid": 0,
    "page": 0,
    "real_qn": 0,
    "mode": "all",
    "stream_kind": "direct_helper",
    "track_id": null,
    "codec": null,
    "segment_index": 0,
    "total_segments": 1
  }},
  "source": {{
    "source_id_digest": "{final_src_digest}",
    "strong_etag": "\"local\"",
    "content_sha256": null,
    "total_bytes": 16384
  }},
  "layout_algo_version": 1,
  "transport_mode": "single",
  "segment_count": 1,
  "segments": [
    {{
      "index": 0,
      "start": 0,
      "end": 16383,
      "expected_len": 16384,
      "verified_len": 4096,
      "verified_sha256": "{part_sha}",
      "filename": "seg-0000.part"
    }}
  ]
}}"#
        );
        let old_m = transfer_dir.join("manifest.json");
        let old_p = transfer_dir.join("seg-0000.part");
        std::fs::write(&old_m, manifest_json.as_bytes()).unwrap();
        std::fs::write(&old_p, &part_bytes).unwrap();

        let data_a = Arc::new(vec![b'A'; N as usize]);
        let reqs = Arc::new(Mutex::new(Vec::<String>::new()));
        let rs = reqs.clone();
        let da = data_a.clone();
        let srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let r = rs.clone();
                let da = da.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let path = parse_path(&raw);
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    r.lock().unwrap().push(format!("{path}:{range}"));
                    if path == "/asset" {
                        write_302(&mut sock, "/actual?k=A").await;
                        return;
                    }
                    let (s, e_opt) = parse_range(&range).unwrap_or((0, None));
                    let e = e_opt.unwrap_or(N - 1).min(N - 1);
                    write_206_custom(
                        &mut sock,
                        &da[s as usize..=e as usize],
                        s,
                        e,
                        N,
                        Some("\"local\""),
                    )
                    .await;
                });
            }
        });
        let engine = init_engine(&dir, 2, 1).await;
        let dst = dl_root.join("final.mp4");
        let written = engine
            .downloads
            .download_direct_urls(&[asset_url], "BVRedirect", &dst, &TaskSignal::new())
            .await
            .unwrap();
        let recorded = reqs.lock().unwrap().clone();
        assert_eq!(written, N);
        assert!(req_dir.join("owner.lock").is_file());
        assert!(!recorded.iter().any(|r| r.contains("bytes=4096-")));
        assert_eq!(std::fs::read(&dst).unwrap(), *data_a);
        assert_eq!(std::fs::read_to_string(&old_m).unwrap(), manifest_json);
        assert_eq!(std::fs::read(&old_p).unwrap(), part_bytes);
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
