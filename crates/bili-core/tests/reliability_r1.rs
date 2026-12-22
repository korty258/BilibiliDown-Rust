mod support;

use bili_core::downloader::TaskSignal;
use bili_core::error::BiliError;
use bili_core::model::{ClipInfo, DownloadFormat, DownloadMode, DownloadRequest, TaskStatus};
use bili_core::repo::DownloadRepo;
use bili_core::BiliEngine;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::{
    parse_header, parse_path, parse_range, read_http_request, seed_synthetic_fingerprint, temp_dir,
    write_206,
};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::Notify;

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

fn has_nonempty_part(root: &Path) -> bool {
    walk_files(root).iter().any(|p| {
        p.extension().is_some_and(|e| e == "part")
            && std::fs::metadata(p).is_ok_and(|m| m.len() > 0)
    })
}

fn find_first_nonempty_part(root: &Path) -> Option<PathBuf> {
    walk_files(root).into_iter().find(|p| {
        p.extension().is_some_and(|e| e == "part")
            && std::fs::metadata(p).is_ok_and(|m| m.len() > 0)
    })
}

fn find_manifests(root: &Path) -> Vec<PathBuf> {
    walk_files(root)
        .into_iter()
        .filter(|p| p.file_name().is_some_and(|n| n == "manifest.json"))
        .collect()
}

// =========================================================================
// A01: Single-stream cross-version splicing & query-string identity checks
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_a01_single_stream_blocks_206_etag_swap_and_query_change() {
    const N: usize = 16_384;
    let data_a = Arc::new(vec![b'A'; N]);
    let data_b = Arc::new(vec![b'B'; N]);

    for case in ["ok_control", "etag_swap_on_206", "query_changed_same_etag"] {
        let dir = temp_dir(&format!("p0_a01_{case}"));
        let pass = Arc::new(AtomicUsize::new(1));
        let reqs = Arc::new(Mutex::new(Vec::<String>::new()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let p_srv = pass.clone();
        let r_srv = reqs.clone();
        let da = data_a.clone();
        let db = data_b.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let p = p_srv.clone();
                let r = r_srv.clone();
                let da = da.clone();
                let db = db.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let path = parse_path(&raw);
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    let if_range = parse_header(&raw, "if-range").unwrap_or_else(|| "-".into());
                    r.lock().unwrap().push(format!("{path}:{range}:{if_range}"));

                    let cur_pass = p.load(Ordering::SeqCst);
                    let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                    let end = end_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                    let is_probe = start == 0 && end_opt == Some(0);

                    if is_probe {
                        let (body, etag) = if case == "query_changed_same_etag" && cur_pass == 2 {
                            (&db, "\"A\"")
                        } else {
                            (&da, "\"A\"")
                        };
                        write_206(&mut sock, body, 0, 0, N as u64, Some(etag)).await;
                        return;
                    }

                    if cur_pass == 1 {
                        // Send first 4096 bytes of A and hold open until paused.
                        let h = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{N}\r\nContent-Length: {N}\r\nETag: \"A\"\r\nConnection: close\r\n\r\n",
                            N - 1
                        );
                        let _ = sock.write_all(h.as_bytes()).await;
                        let _ = sock.write_all(&da[..4096]).await;
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        return;
                    }

                    match case {
                        "ok_control" => {
                            write_206(&mut sock, &da, start, end, N as u64, Some("\"A\"")).await;
                        }
                        "etag_swap_on_206" => {
                            // Probe advertised ETag "A", actual 206 returns ETag "B" + bytes B!
                            write_206(&mut sock, &db, start, end, N as u64, Some("\"B\"")).await;
                        }
                        _ => {
                            // /media?resource=2 with same local ETag "A" returning B!
                            write_206(&mut sock, &db, start, end, N as u64, Some("\"A\"")).await;
                        }
                    }
                });
            }
        });

        let engine = init_engine(&dir, 2, 1).await;
        let dst = dir.join("downloads").join("file.mp4");
        let url1 = if case == "query_changed_same_etag" {
            format!("http://{addr}/media?resource=1")
        } else {
            format!("http://{addr}/media")
        };
        let url2 = if case == "query_changed_same_etag" {
            format!("http://{addr}/media?resource=2")
        } else {
            format!("http://{addr}/media")
        };

        // Pass 1: receive 4096 bytes of A then pause.
        let sig1 = TaskSignal::new();
        let sig1_p = sig1.clone();
        let work_root = dir.join("downloads").join(".bili-work");
        let watcher = tokio::spawn(async move {
            for _ in 0..500 {
                if let Some(p) = find_first_nonempty_part(&work_root) {
                    if std::fs::metadata(p).is_ok_and(|m| m.len() >= 4096) {
                        sig1_p.pause();
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        let r1 = tokio::time::timeout(
            Duration::from_secs(10),
            engine
                .downloads
                .download_direct_urls(&[url1], "BV1A01", &dst, &sig1),
        )
        .await
        .expect("pass1 timeout");
        let _ = watcher.await;
        assert!(matches!(r1, Err(BiliError::Paused)), "{case}: pass1={r1:?}");

        // Pass 2: resume / switch source.
        reqs.lock().unwrap().clear();
        pass.store(2, Ordering::SeqCst);
        let r2 = tokio::time::timeout(
            Duration::from_secs(10),
            engine
                .downloads
                .download_direct_urls(&[url2], "BV1A01", &dst, &TaskSignal::new()),
        )
        .await
        .expect("pass2 timeout");

        let recorded = reqs.lock().unwrap().clone();
        match case {
            "ok_control" => {
                assert_eq!(r2.unwrap(), N as u64, "ok_control must succeed");
                assert!(
                    recorded.iter().any(|l| l.contains("bytes=4096-")),
                    "ok_control must resume from 4096, got {recorded:?}"
                );
                assert_eq!(std::fs::read(&dst).unwrap(), *data_a);
            }
            "etag_swap_on_206" => {
                // Must either fail with no output OR deliver pure B (never A+B!).
                match r2 {
                    Ok(n) => {
                        let out = std::fs::read(&dst).unwrap();
                        assert_eq!(n, N as u64);
                        assert_eq!(out, *data_b, "etag_swap_on_206 produced mixed A+B bytes!");
                    }
                    Err(_) => {
                        assert!(!dst.exists(), "failed etag_swap must not commit output");
                    }
                }
            }
            _ => {
                // Query changed from resource=1 to resource=2: MUST NOT resume from 4096!
                assert!(
                    !recorded.iter().any(|l| l.contains("bytes=4096-")),
                    "query change must not reuse resource=1 prefix, got {recorded:?}"
                );
                assert_eq!(r2.unwrap(), N as u64);
                assert_eq!(
                    std::fs::read(&dst).unwrap(),
                    *data_b,
                    "query_changed_same_etag mixed resource=1 and resource=2!"
                );
            }
        }

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// =========================================================================
// A02: Strict HTTP 200/206/416/302/Content-Encoding integrity validation
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_a02_http_status_416_short200_302_and_encoding_rejected() {
    const N: usize = 16_384;
    let data_a = Arc::new(vec![b'A'; N]);

    for case in [
        "n416_mismatch",
        "etag416_conflict",
        "changed416_full",
        "full416_trusted_ok",
        "short200",
        "moved_body_302",
        "moved_probe_302",
        "encoding_br",
    ] {
        let dir = temp_dir(&format!("p0_a02_{case}"));
        let pass = Arc::new(AtomicUsize::new(1));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let p_srv = pass.clone();
        let da = data_a.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let p = p_srv.clone();
                let da = da.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                    let is_probe = start == 0 && end_opt == Some(0);
                    let cur_pass = p.load(Ordering::SeqCst);

                    if is_probe {
                        if case == "moved_probe_302" {
                            let _ = sock
                                .write_all(b"HTTP/1.1 302 Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                            return;
                        }
                        write_206(&mut sock, &da, 0, 0, N as u64, Some("\"A\"")).await;
                        return;
                    }

                    if cur_pass == 1
                        && matches!(
                            case,
                            "n416_mismatch"
                                | "etag416_conflict"
                                | "changed416_full"
                                | "full416_trusted_ok"
                        )
                    {
                        let send_len = if matches!(case, "changed416_full" | "full416_trusted_ok") {
                            N
                        } else {
                            4096
                        };
                        let h = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{N}\r\nTransfer-Encoding: chunked\r\nETag: \"A\"\r\nConnection: close\r\n\r\n{:x}\r\n",
                            N - 1,
                            send_len
                        );
                        let _ = sock.write_all(h.as_bytes()).await;
                        let _ = sock.write_all(&da[..send_len]).await;
                        let _ = sock.write_all(b"\r\n").await;
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        return;
                    }

                    match case {
                        "n416_mismatch" => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */4096\r\nETag: \"A\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                        "etag416_conflict" => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */4096\r\nETag: \"B\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                        "changed416_full" => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */16384\r\nETag: \"B\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                        "full416_trusted_ok" => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */16384\r\nETag: \"A\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                        "short200" => {
                            let h = "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nETag: \"A\"\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(h.as_bytes()).await;
                            let _ = sock.write_all(&da[..4096]).await;
                        }
                        "moved_body_302" => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 302 Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot media")
                                .await;
                        }
                        "encoding_br" => {
                            let body = b"fake-brotli-compressed-bytes";
                            let h = format!(
                                "HTTP/1.1 200 OK\r\nContent-Encoding: br\r\nContent-Length: {}\r\nETag: \"A\"\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = sock.write_all(h.as_bytes()).await;
                            let _ = sock.write_all(body).await;
                        }
                        _ => {}
                    }
                });
            }
        });

        let engine = init_engine(&dir, 2, 1).await;
        let dst = dir.join("downloads").join("file.mp4");
        let url = format!("http://{addr}/media");

        let two_pass = matches!(
            case,
            "n416_mismatch" | "etag416_conflict" | "changed416_full" | "full416_trusted_ok"
        );
        if two_pass {
            let need_len = if matches!(case, "changed416_full" | "full416_trusted_ok") {
                N as u64
            } else {
                4096
            };
            let sig1 = TaskSignal::new();
            let sig1_p = sig1.clone();
            let work_root = dir.join("downloads").join(".bili-work");
            let watcher = tokio::spawn(async move {
                for _ in 0..500 {
                    if let Some(p) = find_first_nonempty_part(&work_root) {
                        if std::fs::metadata(p).is_ok_and(|m| m.len() >= need_len) {
                            sig1_p.pause();
                            return;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            });
            let r1 = tokio::time::timeout(
                Duration::from_secs(10),
                engine.downloads.download_direct_urls(
                    std::slice::from_ref(&url),
                    "BV1A02",
                    &dst,
                    &sig1,
                ),
            )
            .await
            .expect("pass1 timeout");
            let _ = watcher.await;
            assert!(matches!(r1, Err(BiliError::Paused)), "{case}: pass1={r1:?}");
            pass.store(2, Ordering::SeqCst);
        }

        let res = tokio::time::timeout(
            Duration::from_secs(10),
            engine
                .downloads
                .download_direct_urls(&[url], "BV1A02", &dst, &TaskSignal::new()),
        )
        .await
        .expect("timeout");

        if case == "full416_trusted_ok" {
            assert_eq!(res.unwrap(), N as u64, "full416_trusted_ok must succeed");
            assert_eq!(std::fs::read(&dst).unwrap(), *data_a);
        } else {
            assert!(res.is_err(), "{case} must fail, got {res:?}");
            assert!(!dst.exists(), "{case} must never promote output file");
        }

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// =========================================================================
// A03: Overrun response must NOT poison checkpoint for subsequent retry
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_a03_overrun_segment_does_not_poison_next_retry() {
    const N: usize = 16_384;
    let data_x = Arc::new(vec![b'X'; N]);
    let data_a = Arc::new(vec![b'A'; N]);
    let pass = Arc::new(AtomicUsize::new(1));
    let pass2_reqs = Arc::new(Mutex::new(Vec::<String>::new()));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let p_srv = pass.clone();
    let r2_srv = pass2_reqs.clone();
    let dx = data_x.clone();
    let da = data_a.clone();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let p = p_srv.clone();
            let r2 = r2_srv.clone();
            let dx = dx.clone();
            let da = da.clone();
            tokio::spawn(async move {
                let raw = read_http_request(&mut sock).await;
                let range = parse_header(&raw, "range").unwrap_or_default();
                let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                let end = end_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                let is_probe = start == 0 && end_opt == Some(0);
                let cur_pass = p.load(Ordering::SeqCst);

                if cur_pass == 2 {
                    r2.lock().unwrap().push(range.clone());
                }

                if is_probe {
                    write_206(&mut sock, &da, 0, 0, N as u64, Some("\"A\"")).await;
                    return;
                }

                if cur_pass == 1 && start == 0 {
                    // Send full 8192 bytes of X, then after 100ms send 1 extra forbidden byte!
                    let h = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{N}\r\nTransfer-Encoding: chunked\r\nETag: \"A\"\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(h.as_bytes()).await;
                    let chunk_len = end - start + 1;
                    let sz = format!("{chunk_len:x}\r\n");
                    let _ = sock.write_all(sz.as_bytes()).await;
                    let _ = sock.write_all(&dx[start as usize..=end as usize]).await;
                    let _ = sock.write_all(b"\r\n").await;
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let _ = sock.write_all(b"1\r\n!\r\n0\r\n\r\n").await;
                    return;
                }

                write_206(&mut sock, &da, start, end, N as u64, Some("\"A\"")).await;
            });
        }
    });

    let dir = temp_dir("p0_a03");
    let engine = init_engine(&dir, 2, 2).await;
    let dst = dir.join("downloads").join("file.mp4");
    let url = format!("http://{addr}/media");

    let r1 = tokio::time::timeout(
        Duration::from_secs(10),
        engine.downloads.download_direct_urls(
            std::slice::from_ref(&url),
            "BV1A03",
            &dst,
            &TaskSignal::new(),
        ),
    )
    .await
    .expect("pass1 timeout");
    assert!(r1.is_err(), "pass1 must reject overrun 206 response");
    assert!(!dst.exists());

    // Pass 2: SAME key, SAME dir, SAME target -> MUST re-fetch segment 0 and deliver 100% pure A!
    pass.store(2, Ordering::SeqCst);
    let r2 = tokio::time::timeout(
        Duration::from_secs(10),
        engine
            .downloads
            .download_direct_urls(&[url], "BV1A03", &dst, &TaskSignal::new()),
    )
    .await
    .expect("pass2 timeout")
    .unwrap();
    assert_eq!(r2, N as u64);
    assert_eq!(
        std::fs::read(&dst).unwrap(),
        *data_a,
        "pass2 inherited poisoned X bytes from overrun pass1!"
    );
    let reqs2 = pass2_reqs.lock().unwrap().clone();
    assert!(
        reqs2.iter().any(|r| r.contains("0-8191")),
        "pass2 must re-fetch poisoned segment 0, got {reqs2:?}"
    );

    srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// A04: Queued pause/cancel race (2x1500 rounds) + dedup stop arbitration
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_a04_queued_pause_cancel_and_dedup_arbitration() {
    for dedup_action in ["pause", "cancel"] {
        let dir = temp_dir(&format!("p0_a04_{dedup_action}"));
        let engine = init_engine(&dir, 1, 1).await;
        {
            let mut cfg = engine.config.write().await;
            cfg.use_repo = true;
            cfg.save_to_repo = false;
        }
        let old = dir.join("existing.jpg");
        std::fs::write(&old, b"olddata").unwrap();
        engine
            .history
            .read()
            .await
            .record("cv901", 1, 1, "x", "x", "u", 80, old.to_str().unwrap(), 7)
            .unwrap();
        engine
            .repo
            .read()
            .await
            .insert_and_save(&DownloadRepo::make_record("cv901", 80, 1))
            .unwrap();

        // Hold history write lock so `holder` occupies the single concurrency permit!
        let barrier = engine.history.write().await;
        let holder = engine
            .enqueue_download(make_req(
                make_clip("cv901", 1, "holder", "http://127.0.0.1:9/test.jpg"),
                80,
                DownloadMode::All,
            ))
            .await;

        // Wait until holder is actively waiting on dedup check (holds lock file).
        let out_dir = dir.join("downloads");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let locked = walk_files(&out_dir).iter().any(|p| {
                    p.file_name().is_some_and(|n| n == "owner.lock")
                        && std::fs::OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(p)
                            .is_ok_and(|f| f.try_lock().is_err())
                });
                if locked {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("holder failed to acquire owner.lock");

        // D1 check: 19 duplicates fail immediately with conflict message.
        let mut dups = Vec::new();
        for _ in 0..19 {
            let e = engine.clone();
            let req = make_req(
                make_clip("cv901", 1, "holder", "http://127.0.0.1:9/test.jpg"),
                80,
                DownloadMode::All,
            );
            dups.push(tokio::spawn(async move { e.enqueue_download(req).await }));
        }
        for d in dups {
            let snap = d.await.unwrap();
            assert_eq!(snap.status, TaskStatus::Failed);
            assert!(snap.error.as_deref().unwrap_or("").contains("相同任务"));
        }
        engine.clear_finished_tasks().await;

        // 1500 rounds of interleaved pause vs cancel on queued task.
        let mut both_accepted = 0usize;
        let mut lost_cancel = 0usize;
        for i in 0..1500 {
            let item = engine
                .enqueue_download(make_req(
                    make_clip("cv902", 2, "item", "http://127.0.0.1:9/test.jpg"),
                    80,
                    DownloadMode::All,
                ))
                .await;
            tokio::time::sleep(Duration::from_micros(50)).await;
            let (pa, ca) = tokio::join!(biased;
                engine.pause_task(&item.id),
                async {
                    for _ in 0..(i % 300) {
                        std::hint::spin_loop();
                    }
                    engine.cancel_task(&item.id).await
                }
            );
            let snap = engine
                .list_tasks()
                .await
                .into_iter()
                .find(|s| s.id == item.id)
                .unwrap();
            if pa && ca {
                both_accepted += 1;
            }
            if ca && snap.status != TaskStatus::Cancelled {
                lost_cancel += 1;
            }
            engine.clear_finished_tasks().await;
        }
        println!(
            "A04 batch={dedup_action}: total=1500 both_accepted={both_accepted} lost_cancel={lost_cancel}"
        );
        assert!(
            both_accepted > 0,
            "batch {dedup_action}: expected non-empty dual-accepted samples"
        );
        assert_eq!(
            lost_cancel, 0,
            "batch {dedup_action}: both_accepted={both_accepted}/1500, lost_cancel={lost_cancel}"
        );

        // Dedup stop arbitration: issue stop while history lock blocks dedup, then release lock.
        let ctl = async {
            if dedup_action == "pause" {
                engine.pause_task(&holder.id).await
            } else {
                engine.cancel_task(&holder.id).await
            }
        };
        let release = async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            drop(barrier);
        };
        let (accepted, _) = tokio::join!(biased; ctl, release);
        assert!(accepted, "dedup stop {dedup_action} must be accepted");
        let final_holder = engine
            .list_tasks()
            .await
            .into_iter()
            .find(|s| s.id == holder.id)
            .unwrap();
        let expected = if dedup_action == "pause" {
            TaskStatus::Paused
        } else {
            TaskStatus::Cancelled
        };
        println!(
            "A04 dedup={dedup_action}: accepted={accepted} final={:?}",
            final_holder.status
        );
        assert_eq!(
            final_holder.status, expected,
            "dedup {dedup_action} was overwritten by {:?}",
            final_holder.status
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

// =========================================================================
// A05: Reject zero-byte main output (cover HTTP 200 Content-Length: 0)
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_a05_zero_byte_main_output_rejected() {
    let dir = temp_dir("p0_a05");
    let mode = Arc::new(AtomicUsize::new(0)); // 0=empty, 1=nonempty
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let m_srv = mode.clone();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let m = m_srv.clone();
            tokio::spawn(async move {
                let _ = read_http_request(&mut sock).await;
                if m.load(Ordering::SeqCst) == 0 {
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                } else {
                    let body = b"VALID-COVER-BYTES";
                    let h = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(h.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                }
            });
        }
    });

    let engine = init_engine(&dir, 2, 1).await;
    let url = format!("http://{addr}/cover.jpg");

    // 1) Empty 200 OK MUST fail, produce no file, and record no history entry.
    let res_empty = engine
        .downloads
        .download_and_wait(make_req(
            make_clip("cv1001", 1, "EmptyCover", &url),
            0,
            DownloadMode::All,
        ))
        .await;
    assert!(
        res_empty.is_err(),
        "zero-byte cover must fail, got {res_empty:?}"
    );
    let files: Vec<_> = walk_files(&dir.join("downloads"))
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "jpg"))
        .collect();
    assert!(
        files.is_empty(),
        "empty cover must not be installed: {files:?}"
    );
    assert!(engine.history.read().await.list(None).is_empty());

    // 2) Pre-existing same-name file must remain intact.
    {
        let mut cfg = engine.config.write().await;
        cfg.name_format = "FixedCover".into();
        cfg.auto_number_when_exists = false;
    }
    let pre = dir.join("downloads").join("FixedCover.jpg");
    std::fs::write(&pre, b"KEEP-ME").unwrap();
    let res_pre = engine
        .downloads
        .download_and_wait(make_req(
            make_clip("cv1002", 2, "FixedCover", &url),
            0,
            DownloadMode::All,
        ))
        .await;
    assert!(res_pre.is_err());
    assert_eq!(std::fs::read(&pre).unwrap(), b"KEEP-ME");

    // 3) Non-empty control succeeds (use distinct template so pre-existing FixedCover.jpg stays protected).
    {
        let mut cfg = engine.config.write().await;
        cfg.name_format = "OkCover".into();
        cfg.auto_number_when_exists = true;
    }
    mode.store(1, Ordering::SeqCst);
    let ok = engine
        .downloads
        .download_and_wait(make_req(
            make_clip("cv1003", 3, "OkCover", &url),
            0,
            DownloadMode::All,
        ))
        .await
        .unwrap();
    assert_eq!(ok.status, TaskStatus::Completed);
    let out = PathBuf::from(ok.output_path.unwrap());
    assert_eq!(std::fs::read(&out).unwrap(), b"VALID-COVER-BYTES");
    assert_eq!(std::fs::read(&pre).unwrap(), b"KEEP-ME");

    srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// A06: 403 bounded 4 MiB chunked resume & legal short 206 single-stream
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_a06_chunked_403_resume_and_single_stream_short_206() {
    // 1) Legal short 206 on single stream (4096 bytes per response out of 16384).
    {
        const N: usize = 16_384;
        let data: Arc<Vec<u8>> = Arc::new((0..N).map(|i| ((i * 29 + 7) % 251) as u8).collect());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let d_srv = data.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let d = d_srv.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                    let is_probe = start == 0 && end_opt == Some(0);
                    if is_probe {
                        write_206(&mut sock, &d, 0, 0, N as u64, Some("\"s206\"")).await;
                    } else {
                        let end = (start + 4095).min(N as u64 - 1);
                        write_206(&mut sock, &d, start, end, N as u64, Some("\"s206\"")).await;
                    }
                });
            }
        });
        let dir = temp_dir("p0_a06_short206");
        let engine = init_engine(&dir, 2, 1).await;
        let dst = dir.join("downloads").join("short206.mp4");
        let written = engine
            .downloads
            .download_direct_urls(
                &[format!("http://{addr}/media")],
                "BV1A06S",
                &dst,
                &TaskSignal::new(),
            )
            .await
            .unwrap();
        assert_eq!(written, N as u64);
        assert_eq!(std::fs::read(&dst).unwrap(), *data);
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 2) Open Range 403 -> bounded 4 MiB chunked resume from verified 2565-byte prefix!
    {
        const N: usize = 4 * 1024 * 1024 + 137; // 4,194,441 bytes
        let data: Arc<Vec<u8>> =
            Arc::new((0..N).map(|i| ((i * 11 + (i >> 15)) % 253) as u8).collect());
        let pass = Arc::new(AtomicUsize::new(1));
        let pass2_reqs = Arc::new(Mutex::new(Vec::<String>::new()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let p_srv = pass.clone();
        let r2_srv = pass2_reqs.clone();
        let d_srv = data.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let p = p_srv.clone();
                let r2 = r2_srv.clone();
                let d = d_srv.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                    let is_probe = start == 0 && end_opt == Some(0);
                    let cur_pass = p.load(Ordering::SeqCst);
                    if cur_pass == 2 {
                        r2.lock().unwrap().push(range.clone());
                    }
                    if !is_probe && end_opt.is_none() {
                        // Akamai-style 403 on open-ended Range!
                        let _ = sock
                            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                    let end = end_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                    if !is_probe && cur_pass == 1 {
                        let h = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{N}\r\nContent-Length: {}\r\nETag: \"stable\"\r\nConnection: close\r\n\r\n",
                            end - start + 1
                        );
                        let _ = sock.write_all(h.as_bytes()).await;
                        let _ = sock
                            .write_all(&d[start as usize..start as usize + 2565])
                            .await;
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        return;
                    }
                    write_206(&mut sock, &d, start, end, N as u64, Some("\"stable\"")).await;
                });
            }
        });

        let dir = temp_dir("p0_a06_chunked");
        let engine = init_engine(&dir, 2, 1).await;
        let dst = dir.join("downloads").join("chunked.mp4");
        let url = format!("http://{addr}/media");

        let sig1 = TaskSignal::new();
        let sig1_p = sig1.clone();
        let work_root = dir.join("downloads").join(".bili-work");
        let watcher = tokio::spawn(async move {
            for _ in 0..500 {
                if let Some(p) = find_first_nonempty_part(&work_root) {
                    if std::fs::metadata(p).is_ok_and(|m| m.len() >= 2565) {
                        sig1_p.pause();
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        let r1 = tokio::time::timeout(
            Duration::from_secs(10),
            engine.downloads.download_direct_urls(
                std::slice::from_ref(&url),
                "BV1A06C",
                &dst,
                &sig1,
            ),
        )
        .await
        .expect("pass1 timeout");
        let _ = watcher.await;
        assert!(matches!(r1, Err(BiliError::Paused)), "pass1={r1:?}");
        assert!(
            !find_manifests(&dir.join("downloads")).is_empty(),
            "chunked 403 pause must persist manifest.json"
        );

        pass.store(2, Ordering::SeqCst);
        let r2 = tokio::time::timeout(
            Duration::from_secs(10),
            engine
                .downloads
                .download_direct_urls(&[url], "BV1A06C", &dst, &TaskSignal::new()),
        )
        .await
        .expect("pass2 timeout")
        .unwrap();
        assert_eq!(r2, N as u64);
        assert_eq!(std::fs::read(&dst).unwrap(), *data);
        let reqs = pass2_reqs.lock().unwrap().clone();
        assert!(
            reqs.iter().any(|r| r.starts_with("bytes=2565-")),
            "chunked 403 resume must continue from verified 2565 prefix, got {reqs:?}"
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// =========================================================================
// A07: Cleanup failure must NOT be silently reported as Cancelled (Windows)
// =========================================================================
#[cfg(target_os = "windows")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_a07_windows_cleanup_failure_reports_error_and_recovers_after_release() {
    use std::os::windows::fs::OpenOptionsExt;

    const N: usize = 16_384;
    let data = Arc::new(vec![b'A'; N]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let d_srv = data.clone();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let d = d_srv.clone();
            tokio::spawn(async move {
                let raw = read_http_request(&mut sock).await;
                let range = parse_header(&raw, "range").unwrap_or_default();
                let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                let is_probe = start == 0 && end_opt == Some(0);
                if is_probe {
                    write_206(&mut sock, &d, 0, 0, N as u64, Some("\"A\"")).await;
                } else {
                    let h = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{N}\r\nContent-Length: {N}\r\nETag: \"A\"\r\nConnection: close\r\n\r\n",
                        N - 1
                    );
                    let _ = sock.write_all(h.as_bytes()).await;
                    let _ = sock.write_all(&d[..4096]).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            });
        }
    });

    let dir = temp_dir("p0_a07");
    let engine = init_engine(&dir, 2, 1).await;
    let dst = dir.join("downloads").join("file.mp4");
    let url = format!("http://{addr}/media");
    let sig = TaskSignal::new();
    let sig_c = sig.clone();
    let dl = engine.downloads.clone();
    let dst_t = dst.clone();
    let task = tokio::spawn(async move {
        dl.download_direct_urls(&[url], "BV1A07", &dst_t, &sig_c)
            .await
    });

    let work_root = dir.join("downloads").join(".bili-work");
    let part = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(p) = find_first_nonempty_part(&work_root) {
                if std::fs::metadata(&p).is_ok_and(|m| m.len() >= 4096) {
                    break p;
                }
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("part file did not appear");

    // Hold file with READ|WRITE share (no DELETE share = 3) so remove_dir_all fails!
    let guard = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&part)
        .unwrap();
    sig.cancel();
    let res = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancel task timeout")
        .unwrap();

    assert!(
        !matches!(res, Err(BiliError::Cancelled)),
        "cleanup failure must NOT be silently swallowed as Cancelled, got {res:?}"
    );
    let err_str = res.unwrap_err().to_string();
    assert!(
        err_str.contains("清理"),
        "expected explicit cleanup failure message, got: {err_str}"
    );
    assert!(part.exists());
    assert!(!dst.exists());

    // NEON-R1-04: manifest.json must already be invalidated even while locked `.part` remains!
    assert!(
        find_manifests(&work_root).is_empty(),
        "manifest.json must be removed before remove_dir_all fails on locked part"
    );
    // After releasing the handle, workspace removal succeeds with no lingering lock handle.
    drop(guard);
    std::fs::remove_dir_all(&work_root)
        .expect("work_root should be removable after releasing guard");
    let _ = std::fs::remove_dir_all(&dir);
    srv.abort();
}

// =========================================================================
// A03 (legacy): Pre-fix schema_version=1 poisoned manifest is NOT reused or deleted
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_a03_legacy_v1_polluted_manifest_not_reused_or_deleted() {
    use sha2::{Digest, Sha256};

    const N: usize = 16_384;
    let data_a = Arc::new(vec![b'A'; N]);
    let data_x = vec![b'X'; 8192];
    let x_hash = hex::encode(Sha256::digest(&data_x));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let pass = Arc::new(AtomicUsize::new(1));
    let pass2_reqs = Arc::new(Mutex::new(Vec::<String>::new()));
    let p_srv = pass.clone();
    let r2_srv = pass2_reqs.clone();
    let da = data_a.clone();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let p = p_srv.clone();
            let r2 = r2_srv.clone();
            let da = da.clone();
            tokio::spawn(async move {
                let raw = read_http_request(&mut sock).await;
                let range = parse_header(&raw, "range").unwrap_or_default();
                let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                let end = end_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                let is_probe = start == 0 && end_opt == Some(0);
                if p.load(Ordering::SeqCst) == 2 {
                    r2.lock().unwrap().push(range.clone());
                }
                if is_probe {
                    write_206(&mut sock, &da, 0, 0, N as u64, Some("\"A\"")).await;
                    return;
                }
                if p.load(Ordering::SeqCst) == 1 {
                    let h = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{N}\r\nContent-Length: {}\r\nETag: \"A\"\r\nConnection: close\r\n\r\n",
                        end - start + 1
                    );
                    let _ = sock.write_all(h.as_bytes()).await;
                    let _ = sock
                        .write_all(&da[start as usize..(start as usize + 512).min(N)])
                        .await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    return;
                }
                write_206(&mut sock, &da, start, end, N as u64, Some("\"A\"")).await;
            });
        }
    });

    let dir = temp_dir("p0_a03_v1");
    let engine = init_engine(&dir, 2, 2).await;
    let dst = dir.join("downloads").join("file.mp4");
    let url = format!("http://{addr}/media");

    // Create real workspace layout on pass 1 via pause, then downgrade manifest.json to schema_version=1
    // with poisoned X bytes and matching local SHA-256!
    let sig1 = TaskSignal::new();
    let sig1_p = sig1.clone();
    let work_root = dir.join("downloads").join(".bili-work");
    let watcher = tokio::spawn(async move {
        for _ in 0..500 {
            if has_nonempty_part(&work_root) {
                sig1_p.pause();
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    let r1 = engine
        .downloads
        .download_direct_urls(std::slice::from_ref(&url), "BV1A03V1", &dst, &sig1)
        .await;
    let _ = watcher.await;
    assert!(matches!(r1, Err(BiliError::Paused)));

    let manifests = find_manifests(&dir.join("downloads"));
    assert_eq!(manifests.len(), 1);
    let legacy_manifest_path = manifests[0].clone();
    let mut m_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&legacy_manifest_path).unwrap()).unwrap();
    assert_eq!(
        m_json["schema_version"], 6,
        "new code must emit schema_version 6"
    );
    m_json["schema_version"] = serde_json::json!(1);
    m_json["segments"][0]["verified_len"] = serde_json::json!(8192);
    m_json["segments"][0]["verified_sha256"] = serde_json::json!(x_hash);
    std::fs::write(
        &legacy_manifest_path,
        serde_json::to_vec_pretty(&m_json).unwrap(),
    )
    .unwrap();
    std::fs::write(
        legacy_manifest_path.parent().unwrap().join("seg-0000.part"),
        &data_x,
    )
    .unwrap();

    // Pass 2: fixed code MUST ignore v1 manifest, preserve it untouched on disk, and download pure A!
    pass.store(2, Ordering::SeqCst);
    let written = engine
        .downloads
        .download_direct_urls(&[url], "BV1A03V1", &dst, &TaskSignal::new())
        .await
        .unwrap();
    assert_eq!(written, N as u64);
    assert_eq!(std::fs::read(&dst).unwrap(), *data_a);
    assert!(
        legacy_manifest_path.exists(),
        "legacy v1 manifest must be preserved on disk, not deleted"
    );
    let reqs2 = pass2_reqs.lock().unwrap().clone();
    assert!(
        reqs2.iter().any(|r| r.contains("0-8191")),
        "must re-fetch segment 0 instead of trusting v1 manifest, got {reqs2:?}"
    );

    srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// A02/A06: Weak/missing ETag never resumes; chunked 403 boundary & cross-CDN switch
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_a01_weak_or_missing_etag_never_reuses_and_a06_chunked_416_matrix() {
    const N: usize = 16_384;
    let data_a = Arc::new(vec![b'A'; N]);
    let data_b = Arc::new(vec![b'B'; N]);

    // 1) Weak ETag W/"A" -> pass 2 must restart from bytes=0-, never reusing 4096 bytes.
    {
        let pass = Arc::new(AtomicUsize::new(1));
        let pass2_reqs = Arc::new(Mutex::new(Vec::<String>::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let p_srv = pass.clone();
        let r2_srv = pass2_reqs.clone();
        let da = data_a.clone();
        let db = data_b.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let p = p_srv.clone();
                let r2 = r2_srv.clone();
                let da = da.clone();
                let db = db.clone();
                tokio::spawn(async move {
                    let raw = read_http_request(&mut sock).await;
                    let range = parse_header(&raw, "range").unwrap_or_default();
                    let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                    let end = end_opt.unwrap_or(N as u64 - 1).min(N as u64 - 1);
                    let is_probe = start == 0 && end_opt == Some(0);
                    let cur = p.load(Ordering::SeqCst);
                    if cur == 2 {
                        r2.lock().unwrap().push(range.clone());
                    }
                    let body = if cur == 1 { &da } else { &db };
                    if is_probe {
                        write_206(&mut sock, body, 0, 0, N as u64, Some("W/\"weak\"")).await;
                    } else if cur == 1 {
                        let h = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{N}\r\nContent-Length: {N}\r\nETag: W/\"weak\"\r\nConnection: close\r\n\r\n",
                            N - 1
                        );
                        let _ = sock.write_all(h.as_bytes()).await;
                        let _ = sock.write_all(&da[..4096]).await;
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    } else {
                        write_206(&mut sock, body, start, end, N as u64, Some("W/\"weak\"")).await;
                    }
                });
            }
        });
        let dir = temp_dir("p0_a01_weak");
        let engine = init_engine(&dir, 2, 1).await;
        let dst = dir.join("downloads").join("weak.mp4");
        let url = format!("http://{addr}/media");
        let sig = TaskSignal::new();
        let sig_p = sig.clone();
        let wr = dir.join("downloads").join(".bili-work");
        let w = tokio::spawn(async move {
            for _ in 0..500 {
                if has_nonempty_part(&wr) {
                    sig_p.pause();
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        let _ = engine
            .downloads
            .download_direct_urls(std::slice::from_ref(&url), "BV1Weak", &dst, &sig)
            .await;
        let _ = w.await;
        pass.store(2, Ordering::SeqCst);
        let written = engine
            .downloads
            .download_direct_urls(&[url], "BV1Weak", &dst, &TaskSignal::new())
            .await
            .unwrap();
        assert_eq!(written, N as u64);
        assert_eq!(std::fs::read(&dst).unwrap(), *data_b);
        assert!(
            !pass2_reqs
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.starts_with("bytes=4096-")),
            "weak ETag must never reuse partial bytes"
        );
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 2) Chunked 403 fallback receiving bogus 416 (bytes */4096) & ETag-conflicting 416 -> rejected!
    {
        for case in ["chunked_short416", "chunked_etag416", "chunked_brotli200"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let da = data_a.clone();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    let da = da.clone();
                    tokio::spawn(async move {
                        let raw = read_http_request(&mut sock).await;
                        let range = parse_header(&raw, "range").unwrap_or_default();
                        let (start, end_opt) = parse_range(&range).unwrap_or((0, None));
                        let is_probe = start == 0 && end_opt == Some(0);
                        if is_probe {
                            write_206(&mut sock, &da, 0, 0, N as u64, Some("\"A\"")).await;
                        } else if end_opt.is_none() {
                            let _ = sock
                                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        } else if case == "chunked_short416" {
                            let _ = sock
                                .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */4096\r\nETag: \"A\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        } else if case == "chunked_etag416" {
                            let _ = sock
                                .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */16384\r\nETag: \"B\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        } else {
                            let body = b"brotli-body";
                            let h = format!(
                                "HTTP/1.1 200 OK\r\nContent-Encoding: br\r\nContent-Length: {}\r\nETag: \"A\"\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = sock.write_all(h.as_bytes()).await;
                            let _ = sock.write_all(body).await;
                        }
                    });
                }
            });
            let dir = temp_dir(&format!("p0_{case}"));
            let engine = init_engine(&dir, 2, 1).await;
            let dst = dir.join("downloads").join("c.mp4");
            let res = engine
                .downloads
                .download_direct_urls(
                    &[format!("http://{addr}/media")],
                    "BV1C416",
                    &dst,
                    &TaskSignal::new(),
                )
                .await;
            assert!(res.is_err(), "{case} must fail, got {res:?}");
            assert!(!dst.exists(), "{case} must not commit output");
            srv.abort();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

// Unused helper guard if compiled on non-windows
#[allow(dead_code)]
fn _keep_notify_imported() {
    let _ = Notify::new();
    let _ = AtomicBool::new(false);
}
