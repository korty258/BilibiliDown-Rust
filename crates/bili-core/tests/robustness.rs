use bili_core::downloader::TaskSignal;
use bili_core::error::BiliError;
use bili_core::notifier::send_webhook;
use bili_core::BiliEngine;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

fn temp_test_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}_{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Read HTTP request headers from a local mock connection and extract the `Range` header if present.
async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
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

fn parse_range_header(req: &str) -> Option<(u64, Option<u64>)> {
    for line in req.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("range") {
                let spec = v.trim().strip_prefix("bytes=")?;
                let (s, e) = spec.split_once('-')?;
                let start = s.trim().parse::<u64>().ok()?;
                let end = if e.trim().is_empty() {
                    None
                } else {
                    Some(e.trim().parse::<u64>().ok()?)
                };
                return Some((start, end));
            }
        }
    }
    None
}

#[tokio::test]
async fn multi_thread_range_download_reassembles_exact_bytes() {
    let payload: Arc<Vec<u8>> = Arc::new((0..65_536u32).map(|i| ((i * 31) % 251) as u8).collect());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server_payload = payload.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let data = server_payload.clone();
            tokio::spawn(async move {
                let req = read_http_request(&mut sock).await;
                let total = data.len() as u64;
                if let Some((start, end_opt)) = parse_range_header(&req) {
                    let end = end_opt.unwrap_or(total - 1).min(total - 1);
                    let slice = &data[start as usize..=end as usize];
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(slice).await;
                } else {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&data).await;
                }
            });
        }
    });

    let dir = temp_test_dir("bili_mt_ok");
    let engine = BiliEngine::init(&dir).await.unwrap();
    let mut cfg = engine.get_config().await;
    cfg.multi_thread_count = 4;
    cfg.multi_thread_min_file_size_mb = 0; // force multi-thread on 64 KiB payload
    engine.update_config(cfg).await.unwrap();

    let dst = dir.join("video.mp4");
    let url = format!("http://{addr}/stream.m4s");
    let signal = TaskSignal::new();
    let written = engine
        .downloads
        .download_direct_urls(&[url], "BV1Test", &dst, &signal)
        .await
        .unwrap();

    assert_eq!(written, payload.len() as u64);
    assert_eq!(std::fs::read(&dst).unwrap(), *payload);
    assert!(!dir.join("video.mp4.part").exists());

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rejects_200_ok_when_segment_worker_expects_206() {
    let payload: Arc<Vec<u8>> = Arc::new(vec![b'A'; 32_768]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server_payload = payload.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let data = server_payload.clone();
            tokio::spawn(async move {
                let req = read_http_request(&mut sock).await;
                let total = data.len() as u64;
                if let Some((0, Some(0))) = parse_range_header(&req) {
                    // Lie on probe: claim 206 support
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/{total}\r\nContent-Length: 1\r\nETag: \"rob-v1\"\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&data[..1]).await;
                } else {
                    // Return full 200 OK instead of 206 on subsequent range calls
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&data).await;
                }
            });
        }
    });

    let dir = temp_test_dir("bili_mt_bad200");
    let engine = BiliEngine::init(&dir).await.unwrap();
    let mut cfg = engine.get_config().await;
    cfg.multi_thread_count = 4;
    cfg.multi_thread_min_file_size_mb = 0;
    engine.update_config(cfg).await.unwrap();

    let dst = dir.join("bad200.mp4");
    let url = format!("http://{addr}/stream.m4s");
    let signal = TaskSignal::new();
    let res = engine
        .downloads
        .download_direct_urls(&[url], "BV1Test", &dst, &signal)
        .await;

    assert!(res.is_err(), "expected segment worker to reject 200 OK");
    assert!(
        !dst.exists(),
        "corrupted output file must never be promoted to final destination"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn falls_back_to_bounded_chunked_range_on_akamai_403() {
    let payload: Arc<Vec<u8>> = Arc::new((0..40_000u32).map(|i| (i % 256) as u8).collect());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server_payload = payload.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let data = server_payload.clone();
            tokio::spawn(async move {
                let req = read_http_request(&mut sock).await;
                let total = data.len() as u64;
                match parse_range_header(&req) {
                    // Reject open-ended Range: bytes=0- with 403 (like Akamai CDN)
                    Some((_, None)) => {
                        let _ = sock
                            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                    // Accept bounded Range: bytes=start-end
                    Some((start, Some(req_end))) => {
                        let end = req_end.min(total - 1);
                        let slice = &data[start as usize..=end as usize];
                        let header = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            slice.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                    }
                    None => {
                        let _ = sock
                            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                }
            });
        }
    });

    let dir = temp_test_dir("bili_akamai_403");
    let engine = BiliEngine::init(&dir).await.unwrap();
    let mut cfg = engine.get_config().await;
    cfg.multi_thread_count = 1; // exercise single -> 403 -> chunked range fallback
    engine.update_config(cfg).await.unwrap();

    let dst = dir.join("akamai.mp4");
    let url = format!("http://{addr}/akamai.m4s");
    let signal = TaskSignal::new();
    let written = engine
        .downloads
        .download_direct_urls(&[url], "BV1Akamai", &dst, &signal)
        .await
        .unwrap();

    assert_eq!(written, payload.len() as u64);
    assert_eq!(std::fs::read(&dst).unwrap(), *payload);

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cancelling_multithread_download_cleans_all_segment_part_files() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let req = read_http_request(&mut sock).await;
                let total: u64 = 100_000;
                if let Some((0, Some(0))) = parse_range_header(&req) {
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/{total}\r\nContent-Length: 1\r\nETag: \"rob-v1\"\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(b"x").await;
                } else if let Some((start, Some(end))) = parse_range_header(&req) {
                    let len = end - start + 1;
                    let header = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {len}\r\nETag: \"rob-v1\"\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    // Trickle bytes slowly so cancellation hits mid-stream
                    for _ in 0..20 {
                        if sock.write_all(&[b'z'; 128]).await.is_err() {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            });
        }
    });

    let dir = temp_test_dir("bili_cancel_clean");
    let engine = BiliEngine::init(&dir).await.unwrap();
    let mut cfg = engine.get_config().await;
    cfg.multi_thread_count = 4;
    cfg.multi_thread_min_file_size_mb = 0;
    engine.update_config(cfg).await.unwrap();

    let dst = dir.join("cancelled.mp4");
    let url = format!("http://{addr}/slow.m4s");
    let signal = TaskSignal::new();
    let cancel_trigger = signal.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        cancel_trigger.cancel();
    });

    let res = engine
        .downloads
        .download_direct_urls(&[url], "BV1Cancel", &dst, &signal)
        .await;
    assert!(matches!(res, Err(BiliError::Cancelled)));

    let leftover_parts: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.to_string_lossy().ends_with(".part"))
        .collect();
    assert!(
        leftover_parts.is_empty(),
        "expected all .part files cleaned up, found: {leftover_parts:?}"
    );
    assert!(!dst.exists());

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn get_json_handles_multibyte_chinese_html_without_panic() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let _ = read_http_request(&mut sock).await;
            // Construct HTML where byte index 200 lands strictly inside a 3-byte UTF-8 Chinese char
            let html = format!(
                "<html><body>{}</body></html>",
                "中文风控页面提示".repeat(20)
            );
            let resp = format!(
                "HTTP/1.1 412 Precondition Failed\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                html.len(),
                html
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let dir = temp_test_dir("bili_utf8_preview");
    std::fs::write(
        dir.join("fingerprint.config"),
        "i-wanna-go-back=-1; buvid3=TEST-BUVID3-OFFLINE; buvid4=TEST-BUVID4-OFFLINE; b_lsid=TEST_0; _uuid=00000000-0000-0000-0000-000000000000infoc",
    )
    .unwrap();
    let engine = BiliEngine::init(&dir).await.unwrap();
    let url = format!("http://{addr}/blocked");
    let err = engine
        .client
        .get_json(&url, "https://www.bilibili.com/")
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("412"), "expected HTTP status in error: {msg}");
    assert!(
        msg.contains("中文风控页面提示"),
        "expected Chinese preview: {msg}"
    );

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn webhook_checks_platform_business_error_codes_on_http_200() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        for body in [
            r#"{"errcode":310000,"errmsg":"keywords not in content"}"#,
            r#"{"code":19021,"msg":"sign match fail"}"#,
            r#"{"errcode":0,"errmsg":"ok"}"#,
        ] {
            if let Ok((mut sock, _)) = listener.accept().await {
                let _ = read_http_request(&mut sock).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        }
    });

    let http = reqwest::Client::new();
    let url = format!("http://{addr}/webhook");
    let err1 = send_webhook(&http, &url, "t", "m").await.unwrap_err();
    assert!(err1.to_string().contains("310000"));

    let err2 = send_webhook(&http, &url, "t", "m").await.unwrap_err();
    assert!(err2.to_string().contains("19021"));

    send_webhook(&http, &url, "t", "m").await.unwrap();

    server.abort();
}

#[tokio::test]
async fn invalid_proxy_rejected_before_saving_config() {
    let dir = temp_test_dir("bili_invalid_proxy");
    let engine = BiliEngine::init(&dir).await.unwrap();
    let mut bad = engine.get_config().await;
    bad.proxy_url = Some("not a valid://proxy url".to_string());
    let res = engine.update_config(bad).await;
    assert!(res.is_err());

    // Original config remains intact
    let cur = engine.get_config().await;
    assert!(cur.proxy_url.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn bulk_queue_pause_restart_and_cancel_all() {
    use bili_core::model::{ClipInfo, DownloadMode, DownloadRequest, TaskStatus};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let allow_finish = Arc::new(AtomicBool::new(false));
    let release_notify = Arc::new(Notify::new());

    let allow_srv = allow_finish.clone();
    let notify_srv = release_notify.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let allow = allow_srv.clone();
            let notify = notify_srv.clone();
            tokio::spawn(async move {
                let _ = read_http_request(&mut sock).await;
                if !allow.load(Ordering::SeqCst) {
                    notify.notified().await;
                }
                let body = b"mock-image-bytes";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(body).await;
            });
        }
    });

    let dir = temp_test_dir("bili_bulk_queue");
    let engine = BiliEngine::init(&dir).await.unwrap();
    let mut cfg = engine.get_config().await;
    cfg.save_path = dir.join("downloads").to_string_lossy().to_string();
    cfg.max_concurrent_downloads = 1;
    cfg.max_fail_retry = 0;
    cfg.use_repo = false;
    cfg.save_to_repo = false;
    engine.update_config(cfg).await.unwrap();

    let url = format!("http://{addr}/item.jpg");
    let modes = [
        DownloadMode::All,
        DownloadMode::VideoOnly,
        DownloadMode::AudioOnly,
    ];
    for (idx, mode) in modes.iter().enumerate() {
        let mut links = BTreeMap::new();
        links.insert(0, url.clone());
        let clip = ClipInfo {
            av_id: format!("opus{}", idx + 1),
            cid: (idx + 1) as u64,
            av_title: format!("BulkTask{}", idx + 1),
            title: format!("Part{}", idx + 1),
            page: 1,
            remark: (idx + 1) as u32,
            pic_preview: url.clone(),
            up_name: "Tester".into(),
            up_id: "1".into(),
            list_name: None,
            list_owner_name: None,
            list_owner_id: None,
            fav_time_ms: None,
            ctime_ms: None,
            duration_sec: None,
            available_qualities: vec![],
            links,
        };
        engine
            .enqueue_download(DownloadRequest {
                clip,
                qn: 80,
                format: None,
                mode: Some(*mode),
                download_danmaku: false,
                download_subtitle: false,
                download_cover: false,
            })
            .await;
    }

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // 1. Pause all 3 active/queued tasks
    assert_eq!(engine.pause_all_tasks().await, 3);
    assert_eq!(engine.pause_all_tasks().await, 0);
    let paused_snaps = engine.list_tasks().await;
    assert_eq!(paused_snaps.len(), 3);
    assert!(paused_snaps.iter().all(|t| t.status == TaskStatus::Paused));
    assert_eq!(paused_snaps[0].mode, DownloadMode::All);
    assert_eq!(paused_snaps[1].mode, DownloadMode::VideoOnly);
    assert_eq!(paused_snaps[2].mode, DownloadMode::AudioOnly);

    // 2. Restart all 3 paused tasks; stale paused runs must not overwrite new run states
    assert_eq!(engine.resume_or_retry_all_tasks().await, 3);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let active_snaps = engine.list_tasks().await;
    assert!(active_snaps.iter().all(|t| matches!(
        t.status,
        TaskStatus::Queued | TaskStatus::Resolving | TaskStatus::Downloading
    )));

    // 3. Cancel all 3 tasks
    assert_eq!(engine.cancel_all_tasks().await, 3);
    assert_eq!(engine.cancel_all_tasks().await, 0);
    let cancelled_snaps = engine.list_tasks().await;
    assert!(cancelled_snaps
        .iter()
        .all(|t| t.status == TaskStatus::Cancelled));

    // 4. Open server gate and restart all 3 cancelled tasks to completion
    allow_finish.store(true, Ordering::SeqCst);
    release_notify.notify_waiters();
    assert_eq!(engine.resume_or_retry_all_tasks().await, 3);

    for _ in 0..40 {
        let snaps = engine.list_tasks().await;
        if snaps.iter().all(|t| t.status == TaskStatus::Completed) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let final_snaps = engine.list_tasks().await;
    assert!(
        final_snaps
            .iter()
            .all(|t| t.status == TaskStatus::Completed),
        "expected all tasks completed, got: {:?}",
        final_snaps
            .iter()
            .map(|t| (t.status, t.error.clone()))
            .collect::<Vec<_>>()
    );
    // Completed tasks must not be restarted by resume_or_retry_all_tasks
    assert_eq!(engine.resume_or_retry_all_tasks().await, 0);

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dash_playurl_respects_video_only_and_audio_only_modes() {
    use bili_core::config::AppConfig;
    use bili_core::model::{DownloadMode, ResolvedMedia};
    use bili_core::parsers::video::parse_playurl_payload;
    use serde_json::json;

    let payload = json!({
        "quality": 80,
        "dash": {
            "video": [
                { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/v80.m4s" }
            ],
            "audio": [
                { "id": 30280, "baseUrl": "https://cdn.example/a30280.m4s" }
            ]
        }
    });
    let cfg = AppConfig::default();

    let all = parse_playurl_payload(&payload, 80, DownloadMode::All, &cfg, "BV1Test", 1).unwrap();
    match all {
        ResolvedMedia::Dash {
            video_urls,
            audio_urls,
            ..
        } => {
            assert_eq!(video_urls, vec!["https://cdn.example/v80.m4s"]);
            assert_eq!(audio_urls, vec!["https://cdn.example/a30280.m4s"]);
        }
        other => panic!("expected Dash, got {other:?}"),
    }

    let video_only =
        parse_playurl_payload(&payload, 80, DownloadMode::VideoOnly, &cfg, "BV1Test", 1).unwrap();
    match video_only {
        ResolvedMedia::Dash {
            video_urls,
            audio_urls,
            ..
        } => {
            assert_eq!(video_urls, vec!["https://cdn.example/v80.m4s"]);
            assert!(audio_urls.is_empty());
        }
        other => panic!("expected Dash, got {other:?}"),
    }

    let audio_only =
        parse_playurl_payload(&payload, 80, DownloadMode::AudioOnly, &cfg, "BV1Test", 1).unwrap();
    match audio_only {
        ResolvedMedia::Dash {
            video_urls,
            audio_urls,
            ..
        } => {
            assert!(video_urls.is_empty());
            assert_eq!(audio_urls, vec!["https://cdn.example/a30280.m4s"]);
        }
        other => panic!("expected Dash, got {other:?}"),
    }
}

#[tokio::test]
async fn allows_redownload_after_local_file_is_deleted() {
    use bili_core::model::{ClipInfo, DownloadRequest, TaskStatus};
    use std::collections::BTreeMap;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let _ = read_http_request(&mut sock).await;
                let body = b"fresh-file-payload";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(body).await;
            });
        }
    });

    let dir = temp_test_dir("bili_redownload_deleted");
    let engine = BiliEngine::init(&dir).await.unwrap();
    let mut cfg = engine.get_config().await;
    cfg.save_path = dir.join("downloads").to_string_lossy().to_string();
    cfg.use_repo = true;
    cfg.save_to_repo = true;
    engine.update_config(cfg).await.unwrap();

    let url = format!("http://{addr}/cover.jpg");
    let mut links = BTreeMap::new();
    links.insert(0, url.clone());
    let clip = ClipInfo {
        av_id: "opus9988".into(),
        cid: 9988,
        av_title: "RedownloadTest".into(),
        title: "P1".into(),
        page: 1,
        remark: 1,
        pic_preview: url,
        up_name: "Tester".into(),
        up_id: "1".into(),
        list_name: None,
        list_owner_name: None,
        list_owner_id: None,
        fav_time_ms: None,
        ctime_ms: None,
        duration_sec: None,
        available_qualities: vec![],
        links,
    };
    let req = DownloadRequest {
        clip,
        qn: 80,
        format: None,
        mode: None,
        download_danmaku: false,
        download_subtitle: false,
        download_cover: false,
    };

    // 1. Initial download succeeds and writes to disk + repo
    let first = engine.download_and_wait(req.clone()).await.unwrap();
    assert_eq!(first.status, TaskStatus::Completed);
    let out_path = PathBuf::from(first.output_path.clone().unwrap());
    assert!(out_path.is_file());

    // 2. Re-downloading while file still exists skips cleanly and returns the existing path
    let second = engine.download_and_wait(req.clone()).await.unwrap();
    assert_eq!(second.status, TaskStatus::Skipped);
    assert_eq!(second.output_path, first.output_path);

    // 3. Delete the local file -> re-downloading succeeds instead of being blocked by repo cache
    std::fs::remove_file(&out_path).unwrap();
    assert!(!out_path.exists());
    let third = engine.download_and_wait(req).await.unwrap();
    assert_eq!(third.status, TaskStatus::Completed);
    assert!(PathBuf::from(third.output_path.unwrap()).is_file());

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
