mod support;

use bili_core::client::{parse_cookie_str, BiliClient};
use bili_core::config::AppConfig;
use bili_core::danmuku::{danmaku_to_ass, parse_danmaku_xml, DanmakuItem};
use bili_core::error::{BiliError, Result};
use bili_core::ffmpeg::resolve_ffmpeg_path;
use bili_core::history::{DownloadHistory, MAX_HISTORY_ENTRIES};
use bili_core::model::{
    ClipInfo, DownloadFormat, DownloadMode, DownloadRequest, ResolvedMedia, TaskStatus,
};
use bili_core::notifier::{build_webhook_client, send_webhook, validate_webhook_url};
use bili_core::parsers::bangumi::{extract_ep_id, extract_md_id, extract_ss_id};
use bili_core::parsers::video::{parse_playurl_payload_with_policy, sanitize_subtitle_lang};
use bili_core::platform::{
    BoxFuture, DesktopPlatform, DownloadPlatform, PublishRequest, PublishedOutput, StreamPolicy,
};
use bili_core::repo::DownloadRepo;
use bili_core::BiliEngine;
use reqwest::header::COOKIE;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use support::{
    parse_header, parse_path, parse_range, read_http_request, seed_synthetic_fingerprint,
    synthetic_bytes, temp_dir, write_206,
};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::RwLock;

#[test]
fn p0_subtitle_lang_strict_whitelist() {
    assert_eq!(sanitize_subtitle_lang("zh-CN"), "zh-CN");
    assert_eq!(sanitize_subtitle_lang("en_US"), "en_US");
    assert_eq!(sanitize_subtitle_lang("ai-zh"), "ai-zh");
    assert_eq!(sanitize_subtitle_lang(""), "und");
    assert_eq!(sanitize_subtitle_lang("../evil"), "und");
    assert_eq!(sanitize_subtitle_lang("zh\\..\\evil"), "und");
    assert_eq!(sanitize_subtitle_lang("zh.srt"), "und");
    assert_eq!(sanitize_subtitle_lang("zh\0en"), "und");
    assert_eq!(sanitize_subtitle_lang("zh CN"), "und");
    assert_eq!(sanitize_subtitle_lang(&"a".repeat(33)), "und");
}

#[test]
fn p0_config_validation_enforces_boundaries_and_redacts_proxy() {
    let valid = AppConfig::default();
    assert!(valid.validate().is_ok());

    for bad_suffix in ["mp3", ".", ".m-p3", ".123456789", "../.mp4", ""] {
        let cfg = AppConfig {
            suffix_for_audio_only: bad_suffix.to_string(),
            ..AppConfig::default()
        };
        assert!(
            cfg.validate().is_err(),
            "suffix '{bad_suffix}' must be rejected"
        );
    }

    for good_suffix in [".m4a", ".mp3", ".flac", ".opus", ".a1"] {
        let cfg = AppConfig {
            suffix_for_audio_only: good_suffix.to_string(),
            ..AppConfig::default()
        };
        assert!(
            cfg.validate().is_ok(),
            "suffix '{good_suffix}' must be accepted"
        );
    }

    let zero_conc = AppConfig {
        max_concurrent_downloads: 0,
        ..AppConfig::default()
    };
    assert!(zero_conc.validate().is_err());

    let zero_page = AppConfig {
        page_size: 0,
        ..AppConfig::default()
    };
    assert!(zero_page.validate().is_err());

    let empty_save = AppConfig {
        save_path: "   ".to_string(),
        ..AppConfig::default()
    };
    assert!(empty_save.validate().is_err());

    let bad_proxy = AppConfig {
        proxy_url: Some("://user:supersecret@127.0.0.1:8080".to_string()),
        ..AppConfig::default()
    };
    let err = bad_proxy.validate().unwrap_err().to_string();
    assert!(
        !err.contains("supersecret"),
        "proxy validation error leaked password: {err}"
    );
}

#[tokio::test]
async fn p0_desktop_platform_rejects_traversal_extension_and_sidecar_stem() {
    let dir = temp_dir("bili_ext_traversal");
    let base = dir.join("out");
    std::fs::create_dir_all(&base).unwrap();
    let staging = dir.join("stage.tmp");
    std::fs::write(&staging, b"DATA").unwrap();
    let platform = DesktopPlatform;

    for bad_ext in ["../.mp4", "/evil.mp4", "a\\b.mp4", "..mp4", "a\0b.mp4"] {
        let err = platform
            .publish_output(
                PublishRequest {
                    staging_path: staging.clone(),
                    target_base_dir: base.clone(),
                    stem: "clip".to_string(),
                    extension: bad_ext.to_string(),
                    auto_number_when_exists: true,
                    is_sidecar: false,
                },
                bili_core::downloader::TaskSignal::new(),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("非法的文件扩展名"),
            "expected invalid extension error for '{bad_ext}', got: {err}"
        );
    }

    for bad_stem in ["../clip", "sub/clip", "sub\\clip", "..", "clip\0x"] {
        let err = platform
            .publish_output(
                PublishRequest {
                    staging_path: staging.clone(),
                    target_base_dir: base.clone(),
                    stem: bad_stem.to_string(),
                    extension: ".ass".to_string(),
                    auto_number_when_exists: false,
                    is_sidecar: true,
                },
                bili_core::downloader::TaskSignal::new(),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("非法的附属文件主名"),
            "expected invalid sidecar stem error for '{bad_stem}', got: {err}"
        );
    }
}

#[tokio::test]
async fn p0_cookie_domain_isolation_and_public_text_strips_cookies() {
    let dir = temp_dir("bili_cookie_iso");
    seed_synthetic_fingerprint(&dir);
    let cfg = AppConfig {
        config_dir: dir.to_string_lossy().to_string(),
        save_path: dir.join("dl").to_string_lossy().to_string(),
        ..AppConfig::default()
    };
    let client = BiliClient::new(Arc::new(RwLock::new(cfg.clone())), &cfg).unwrap();
    client
        .set_cookie_string("Cookie: SESSDATA=secret_sess; bili_jct=secret_csrf", None)
        .await
        .unwrap();

    // Verify Cookie: header prefix stripping
    let parsed = parse_cookie_str("  cookie: SESSDATA=abc; bili_jct=xyz ");
    assert_eq!(parsed.get("SESSDATA").map(String::as_str), Some("abc"));
    assert_eq!(parsed.get("bili_jct").map(String::as_str), Some("xyz"));

    // Only https://*.bilibili.com or https://bilibili.com receives Cookie
    let api_hdrs = client
        .build_api_headers_for_url(
            "https://api.bilibili.com/x/web-interface/nav",
            "https://www.bilibili.com/",
        )
        .await;
    assert!(api_hdrs
        .get(COOKIE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.contains("SESSDATA=secret_sess")));

    for blocked_url in [
        "http://api.bilibili.com/x/web-interface/nav",
        "https://evil.example/steal",
        "https://bilibili.com.evil.example/steal",
        "https://aisubtitle.hdslb.com/bfs/subtitle/foo.json",
        "http://127.0.0.1:8080/local",
    ] {
        let hdrs = client
            .build_api_headers_for_url(blocked_url, "https://www.bilibili.com/")
            .await;
        assert!(
            hdrs.get(COOKIE).is_none(),
            "Cookie MUST NOT be sent to {blocked_url}"
        );
    }

    // get_public_text against local mock server must not send Cookie
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let saw_cookie = Arc::new(AtomicBool::new(false));
    let saw_cookie_srv = saw_cookie.clone();
    let srv = tokio::spawn(async move {
        if let Ok((mut s, _)) = listener.accept().await {
            let req = read_http_request(&mut s).await;
            if parse_header(&req, "cookie").is_some() {
                saw_cookie_srv.store(true, Ordering::SeqCst);
            }
            let body = br#"{"body":[{"from":0.0,"to":1.0,"content":"ok"}]}"#;
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(hdr.as_bytes()).await;
            let _ = s.write_all(body).await;
        }
    });
    let text = client
        .get_public_text(
            &format!("http://{addr}/sub.json"),
            "https://www.bilibili.com/",
        )
        .await
        .unwrap();
    assert!(text.contains("\"ok\""));
    assert!(!saw_cookie.load(Ordering::SeqCst));
    srv.abort();
}

#[test]
fn p1_bangumi_extractors_enforce_boundaries() {
    assert_eq!(
        extract_ss_id("https://www.bilibili.com/bangumi/play/ss12345"),
        Some("12345".into())
    );
    assert_eq!(
        extract_ep_id("https://www.bilibili.com/bangumi/play/ep67890?from=search"),
        Some("67890".into())
    );
    assert_eq!(
        extract_md_id("https://www.bilibili.com/bangumi/media/md28229233"),
        Some("28229233".into())
    );
    assert_eq!(extract_ss_id("ss12345"), Some("12345".into()));
    assert_eq!(extract_ep_id("ep67890"), Some("67890".into()));
    assert_eq!(extract_md_id("md28229233"), Some("28229233".into()));

    // Must NOT hijack unrelated paths or BV IDs
    assert!(extract_ss_id("https://www.bilibili.com/cheese/play/ss1234").is_none());
    assert!(extract_ep_id("https://www.bilibili.com/cheese/play/ep5678").is_none());
    assert!(extract_ep_id("https://example.com/path-ep99").is_none());
    assert!(extract_ss_id("https://example.com/class123").is_none());
    assert!(extract_ss_id("BV1xxss123xx").is_none());
    assert!(extract_ep_id("https://www.bilibili.com/video/BV1Yx411w777?vd_source=ep123").is_none());
}

#[tokio::test]
async fn p1_repo_and_history_do_not_pollute_memory_on_write_failure() {
    let dir = temp_dir("bili_persist_fail");
    // Create a directory where the file is expected so persistence fails reliably.
    let bad_repo_path = dir.join("repo_is_dir");
    std::fs::create_dir_all(&bad_repo_path).unwrap();
    let repo = DownloadRepo::open(dir.join("ok_repo.config"), false).unwrap();
    assert!(repo.insert_and_save("BV1Yx411w777-80-p1").unwrap());
    assert_eq!(repo.count(), 1);
    // Test clear/remove with non-writable path by opening a separate file path turned directory
    let repo_dir_path = dir.join("repo_target");
    std::fs::write(&repo_dir_path, "BV1Yx411w777-80-p1\n").unwrap();
    let repo2 = DownloadRepo::open(&repo_dir_path, false).unwrap();
    std::fs::remove_file(&repo_dir_path).unwrap();
    std::fs::create_dir_all(&repo_dir_path).unwrap();
    assert!(repo2.insert_and_save("BV1New0000001-80-p1").is_err());
    assert!(!repo2.contains("BV1New0000001-80-p1"));
    assert_eq!(repo2.count(), 1);
    assert!(repo2.clear().is_err());
    assert_eq!(repo2.count(), 1);

    let hist_path = dir.join("history_target");
    let hist = DownloadHistory::open(&hist_path).unwrap();
    hist.record("BV1Yx411w777", 1, 1, "t", "p", "u", 80, "/tmp/x.mp4", 100)
        .unwrap();
    let first_id = hist.list(None)[0].id.clone();
    std::fs::remove_file(&hist_path).unwrap();
    std::fs::create_dir_all(&hist_path).unwrap();
    assert!(hist
        .record(
            "BV1New0000002",
            2,
            1,
            "t2",
            "p2",
            "u2",
            80,
            "/tmp/y.mp4",
            200,
        )
        .is_err());
    assert_eq!(hist.count(), 1);
    assert!(hist.remove(&first_id).is_err());
    assert_eq!(hist.count(), 1);
    assert!(hist.clear().is_err());
    assert_eq!(hist.count(), 1);
    let _ = bad_repo_path;
}

#[tokio::test]
async fn p1_update_config_preserves_repo_records_when_path_and_mode_unchanged() {
    let dir = temp_dir("bili_cfg_repo_keep");
    let cfg_dir = dir.join("cfg");
    let dl_dir = dir.join("dl");
    seed_synthetic_fingerprint(&cfg_dir);
    let engine = BiliEngine::init_with_defaults(&cfg_dir, Some(&dl_dir))
        .await
        .unwrap();
    engine
        .repo
        .read()
        .await
        .insert_and_save("BV1KeepMe0001-80-p1")
        .unwrap();
    assert_eq!(engine.repo_count().await, 1);

    let mut next_cfg = engine.get_config().await;
    next_cfg.max_concurrent_downloads = 5;
    next_cfg.theme = "dark".to_string();
    engine.update_config(next_cfg).await.unwrap();
    assert_eq!(engine.repo_count().await, 1);
    assert!(engine.repo.read().await.contains("BV1KeepMe0001-80-p1"));
}

#[test]
fn p1_resolve_ffmpeg_does_not_scan_cwd_ancestors() {
    // Even with a fake binary in a parent directory, resolve_ffmpeg_path must ignore CWD ancestors.
    let dir = temp_dir("bili_ffmpeg_no_cwd_scan");
    let fake_bin = if cfg!(windows) {
        dir.join("ffmpeg.exe")
    } else {
        dir.join("ffmpeg")
    };
    std::fs::write(&fake_bin, b"not-a-real-ffmpeg").unwrap();
    let child_dir = dir.join("nested");
    std::fs::create_dir_all(&child_dir).unwrap();
    let prev_cwd = std::env::current_dir().unwrap();
    std::env::set_current_dir(&child_dir).unwrap();
    let resolved = resolve_ffmpeg_path("ffmpeg");
    std::env::set_current_dir(&prev_cwd).unwrap();
    assert_ne!(
        resolved, fake_bin,
        "resolve_ffmpeg_path must not hijack binary from CWD parent directory"
    );
}

#[tokio::test]
async fn p1_committing_phase_error_settles_failed_not_paused() {
    struct FailingPublishPlatform {
        calls: AtomicUsize,
    }
    impl DownloadPlatform for FailingPublishPlatform {
        fn mux_video_audio(
            &self,
            _ffmpeg_path: String,
            _video_path: PathBuf,
            _audio_path: PathBuf,
            _output_path: PathBuf,
            _signal: bili_core::downloader::TaskSignal,
            _on_drop_guard: Box<dyn Send + 'static>,
        ) -> BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn remux_single(
            &self,
            _ffmpeg_path: String,
            _input_path: PathBuf,
            _output_path: PathBuf,
            _audio_only: bool,
            _signal: bili_core::downloader::TaskSignal,
            _on_drop_guard: Box<dyn Send + 'static>,
        ) -> BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn concat_segments(
            &self,
            _ffmpeg_path: String,
            _segment_paths: Vec<PathBuf>,
            _output_path: PathBuf,
            _signal: bili_core::downloader::TaskSignal,
            _on_drop_guard: Box<dyn Send + 'static>,
        ) -> BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn publish_output(
            &self,
            _req: PublishRequest,
            _signal: bili_core::downloader::TaskSignal,
        ) -> BoxFuture<'static, Result<PublishedOutput>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Err(BiliError::Other(
                    "timeout while committing final output".into(),
                ))
            })
        }
        fn output_exists(
            &self,
            _output_path: String,
            _content_uri: Option<String>,
        ) -> BoxFuture<'static, bool> {
            Box::pin(async { false })
        }
    }

    let dir = temp_dir("bili_committing_fail");
    let cfg_dir = dir.join("cfg");
    let dl_dir = dir.join("dl");
    seed_synthetic_fingerprint(&cfg_dir);
    std::fs::create_dir_all(&dl_dir).unwrap();

    // Serve a small cover image so the download reaches Committing without external network.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let body = synthetic_bytes(128, 7);
        while let Ok((mut s, _)) = listener.accept().await {
            let _ = read_http_request(&mut s).await;
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(hdr.as_bytes()).await;
            let _ = s.write_all(&body).await;
        }
    });

    let cfg = AppConfig {
        config_dir: cfg_dir.to_string_lossy().to_string(),
        save_path: dl_dir.to_string_lossy().to_string(),
        max_fail_retry: 2,
        ..AppConfig::default()
    };
    cfg.save().unwrap();
    let platform = Arc::new(FailingPublishPlatform {
        calls: AtomicUsize::new(0),
    });
    let engine = BiliEngine::init_with_platform(cfg_dir, Some(dl_dir), platform.clone())
        .await
        .unwrap();
    let mut links = BTreeMap::new();
    links.insert(0u32, format!("http://{addr}/cover.jpg"));
    let req = DownloadRequest {
        clip: ClipInfo {
            av_id: "cv12345".into(),
            cid: 1,
            av_title: "t".into(),
            title: "p1".into(),
            page: 1,
            remark: 1,
            pic_preview: format!("http://{addr}/cover.jpg"),
            up_name: "u".into(),
            up_id: "1".into(),
            list_name: None,
            list_owner_name: None,
            list_owner_id: None,
            fav_time_ms: None,
            ctime_ms: None,
            duration_sec: None,
            available_qualities: vec![],
            links,
        },
        qn: 0,
        format: Some(DownloadFormat::Dash),
        mode: Some(DownloadMode::All),
        download_danmaku: false,
        download_subtitle: false,
        download_cover: false,
    };

    let err = engine.download_and_wait(req).await.unwrap_err();
    assert!(
        err.to_string().contains("timeout while committing"),
        "original committing error must be preserved, got: {err}"
    );
    assert_eq!(platform.calls.load(Ordering::SeqCst), 1);
    let tasks = engine.list_tasks().await;
    assert_eq!(tasks[0].status, TaskStatus::Failed);
    srv.abort();
}

#[tokio::test]
async fn p1_probe_403_preserves_and_resumes_chunked_4m_manifest() {
    let total = 6 * 1024 * 1024; // 6 MiB -> two 4 MiB chunks
    let data = Arc::new(synthetic_bytes(total, 11));
    let requested_starts = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let fail_second_chunk = Arc::new(AtomicBool::new(true));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let data_srv = data.clone();
    let starts_srv = requested_starts.clone();
    let fail_srv = fail_second_chunk.clone();
    let srv = tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let req = read_http_request(&mut s).await;
            let _path = parse_path(&req);
            let range = parse_header(&req, "range").and_then(|r| parse_range(&r));
            match range {
                Some((0, Some(0))) => {
                    // Simulate Akamai/PCDN rejecting 0-0 probe with 403.
                    let _ = s
                        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
                Some((start, Some(end))) => {
                    starts_srv.lock().unwrap().push(start);
                    if start > 0 && fail_srv.swap(false, Ordering::SeqCst) {
                        let _ = s
                            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    } else {
                        let clamped_end = end.min((data_srv.len() - 1) as u64);
                        write_206(
                            &mut s,
                            &data_srv,
                            start,
                            clamped_end,
                            data_srv.len() as u64,
                            Some("\"etag-chunked-403\""),
                        )
                        .await;
                    }
                }
                _ => {
                    let _ = s
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
            }
        }
    });

    let dir = temp_dir("bili_probe_403_resume");
    let cfg_dir = dir.join("cfg");
    let dl_dir = dir.join("dl");
    seed_synthetic_fingerprint(&cfg_dir);
    std::fs::create_dir_all(&dl_dir).unwrap();
    let engine = BiliEngine::init_with_defaults(&cfg_dir, Some(&dl_dir))
        .await
        .unwrap();
    let dst = dl_dir.join("akamai.bin");
    let url = format!("http://{addr}/akamai.bin");

    // Attempt 1: chunk 0 succeeds (4 MiB persisted), chunk 1 fails with 503.
    let first_err = engine
        .downloads
        .download_direct_urls(
            std::slice::from_ref(&url),
            "BV1Akamai403",
            &dst,
            &bili_core::downloader::TaskSignal::new(),
        )
        .await;
    assert!(first_err.is_err());

    // Attempt 2: probe 0-0 still gets 403, MUST resume directly from 4 MiB without re-requesting offset 0!
    requested_starts.lock().unwrap().clear();
    let written = engine
        .downloads
        .download_direct_urls(
            &[url],
            "BV1Akamai403",
            &dst,
            &bili_core::downloader::TaskSignal::new(),
        )
        .await
        .unwrap();
    assert_eq!(written, total as u64);
    assert_eq!(std::fs::read(&dst).unwrap(), *data);
    let starts = requested_starts.lock().unwrap().clone();
    assert_eq!(
        starts,
        vec![4 * 1024 * 1024],
        "must resume at 4 MiB instead of restarting at offset 0: {starts:?}"
    );
    srv.abort();
}

#[test]
fn p2_danmuku_escapes_ass_decodes_entities_handles_multiline_and_nan() {
    let xml = concat!(
        r#"<i>"#,
        r#"<d p="NaN,1,25,16777215,1700000000,0,a,1">bad-nan</d>"#,
        r#"<d p="inf,1,25,16777215,1700000000,0,a,2">bad-inf</d>"#,
        "<d p=\"1.5,1,25,16777215,1700000000,0,a,3\">line1\nline2 {\\b1}\\N&#65;&#x42;&amp;lt;</d>",
        r#"</i>"#,
    );
    let items = parse_danmaku_xml(xml);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].content, "line1 line2 {\\b1}\\NAB&lt;");

    let ass = danmaku_to_ass(&items, 1920, 1080);
    assert!(
        !ass.contains("{\\b1}"),
        "ASS override injection must be escaped: {ass}"
    );
    assert!(
        !ass.contains("\\N"),
        "ASS line break escape must be sanitized: {ass}"
    );
    assert!(ass.contains("AB&lt;"));
    assert_eq!(DanmakuItem::format_ass_time(f64::NAN), "0:00:00.00");
}

#[test]
fn p2_desktop_dash_selector_never_upgrades_above_requested_quality() {
    let cfg = AppConfig {
        video_codec_priority: vec![12, 7],
        ..AppConfig::default()
    };
    let policy = StreamPolicy::desktop_default();
    let payload = json!({
        "quality": 64,
        "dash": {
            "video": [
                { "id": 120, "codecid": 12, "baseUrl": "https://cdn.example/4k.m4s" },
                { "id": 32, "codecid": 7, "baseUrl": "https://cdn.example/360-avc.m4s" },
                { "id": 32, "codecid": 12, "baseUrl": "https://cdn.example/360-hevc.m4s" }
            ]
        }
    });
    match parse_playurl_payload_with_policy(
        &payload,
        64,
        DownloadMode::VideoOnly,
        &cfg,
        "BV1Desk",
        1,
        &policy,
    )
    .unwrap()
    {
        ResolvedMedia::Dash {
            video_urls,
            real_qn,
            ..
        } => {
            assert_eq!(real_qn, 32);
            assert_eq!(video_urls, vec!["https://cdn.example/360-hevc.m4s"]);
        }
        other => panic!("expected Dash, got {other:?}"),
    }

    // Only higher quality available -> error instead of silent upgrade
    let only_higher = json!({
        "quality": 32,
        "dash": {
            "video": [
                { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/1080.m4s" }
            ]
        }
    });
    assert!(parse_playurl_payload_with_policy(
        &only_higher,
        32,
        DownloadMode::VideoOnly,
        &cfg,
        "BV1Desk",
        1,
        &policy,
    )
    .is_err());
}

#[tokio::test]
async fn p2_webhook_ssrf_validation_and_strict_client_delivery() {
    for bad in [
        "file:///etc/passwd",
        "ftp://example.com/hook",
        "http://169.254.169.254/latest/meta-data/",
        "http://[fe80::1]/hook",
        "http://[::ffff:169.254.169.254]/latest",
        "https://metadata.google.internal/computeMetadata/v1/",
        "http://0.0.0.0:8080/hook",
    ] {
        assert!(
            validate_webhook_url(bad).is_err(),
            "webhook URL '{bad}' must be rejected"
        );
    }
    assert!(validate_webhook_url("https://oapi.dingtalk.com/robot/send?access_token=t").is_ok());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        if let Ok((mut s, _)) = listener.accept().await {
            let _ = read_http_request(&mut s).await;
            let body = br#"{"errcode":0,"errmsg":"ok"}"#;
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(hdr.as_bytes()).await;
            let _ = s.write_all(body).await;
        }
    });
    let client = build_webhook_client(None).unwrap();
    send_webhook(&client, &format!("http://{addr}/hook"), "title", "msg")
        .await
        .unwrap();
    srv.abort();
}

#[test]
fn p2_history_capacity_constant_matches_truncation() {
    assert_eq!(MAX_HISTORY_ENTRIES, 2000);
}

#[tokio::test]
async fn p0_single_and_chunked_resume_rollback_succeeds_without_access_denied() {
    use bili_core::downloader::TaskSignal;

    // 1) Single-stream: probe 200/206 -> short 206 (persists checkpoint at offset 16) ->
    //    resumed 206 drops mid-body -> MUST roll back cleanly (no Windows AccessDenied) ->
    //    second call resumes from offset 16 and finishes with exact bytes.
    let payload = synthetic_bytes(64, 1);
    let payload_srv = payload.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let phase = Arc::new(AtomicUsize::new(0));
    let phase_srv = phase.clone();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let req = read_http_request(&mut sock).await;
            let range = parse_range(&req);
            let step = phase_srv.fetch_add(1, Ordering::SeqCst);
            if range == Some((0, Some(0))) {
                write_206(
                    &mut sock,
                    &payload_srv[..1],
                    0,
                    0,
                    payload_srv.len() as u64,
                    Some("\"e1\""),
                )
                .await;
            } else if step == 1 {
                // Return short legal 206 [0..16) so checkpoint persists at 16
                write_206(
                    &mut sock,
                    &payload_srv[..16],
                    0,
                    15,
                    payload_srv.len() as u64,
                    Some("\"e1\""),
                )
                .await;
            } else if step == 2 {
                // Send partial bytes then abruptly close socket (triggers stream read/truncation rollback at offset 16)
                let hdr = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 16-63/64\r\nContent-Length: 48\r\nETag: \"e1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&payload_srv[16..24]).await;
                let _ = sock.shutdown().await;
            } else {
                // Resume cleanly from offset 16
                let start = range.map(|r| r.0).unwrap_or(0) as usize;
                let end = payload_srv.len() - 1;
                write_206(
                    &mut sock,
                    &payload_srv[start..],
                    start as u64,
                    end as u64,
                    payload_srv.len() as u64,
                    Some("\"e1\""),
                )
                .await;
            }
        }
    });

    let dir = temp_dir("p0_single_rollback");
    seed_synthetic_fingerprint(&dir);
    let cfg = AppConfig {
        config_dir: dir.to_string_lossy().to_string(),
        save_path: dir.join("out").to_string_lossy().to_string(),
        multi_thread_min_file_size_mb: 100,
        ..AppConfig::default()
    };
    cfg.save().unwrap();
    let engine = BiliEngine::init(&dir).await.unwrap();
    let dst = dir.join("out").join("single.bin");
    let url = format!("http://{addr}/single.bin");
    let signal = TaskSignal::default();

    let err1 = engine
        .downloads
        .download_direct_urls(std::slice::from_ref(&url), "BV1SingleRb", &dst, &signal)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        !err1.to_ascii_lowercase().contains("access is denied")
            && !err1.to_ascii_lowercase().contains("accessdenied")
            && !err1.contains("拒绝访问"),
        "single-stream rollback hit AccessDenied: {err1}"
    );
    let written = engine
        .downloads
        .download_direct_urls(&[url], "BV1SingleRb", &dst, &signal)
        .await
        .unwrap();
    assert_eq!(written, payload.len() as u64);
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    srv.abort();

    // 2) Bounded 4 MiB chunked fallback: probe 403 -> chunked 206 writes offset 16 ->
    //    next 206 drops mid-body -> rollback at offset 16 (no AccessDenied) -> retry succeeds!
    let c_payload = synthetic_bytes(64, 2);
    let c_srv_data = c_payload.clone();
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let c_phase = Arc::new(AtomicUsize::new(0));
    let c_phase_srv = c_phase.clone();
    let srv2 = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener2.accept().await else {
                break;
            };
            let req = read_http_request(&mut sock).await;
            let range = parse_range(&req);
            if range == Some((0, Some(0))) {
                let resp =
                    "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
                continue;
            }
            let step = c_phase_srv.fetch_add(1, Ordering::SeqCst);
            if step == 0 {
                // First chunked 206 covers [0..16) -> persists checkpoint at 16
                write_206(
                    &mut sock,
                    &c_srv_data[..16],
                    0,
                    15,
                    c_srv_data.len() as u64,
                    Some("\"c1\""),
                )
                .await;
            } else if step == 1 {
                // Truncated 206 at offset 16 -> triggers rollback at offset 16
                let hdr = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 16-63/64\r\nContent-Length: 48\r\nETag: \"c1\"\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&c_srv_data[16..24]).await;
                let _ = sock.shutdown().await;
            } else {
                let start = range.map(|r| r.0).unwrap_or(0) as usize;
                write_206(
                    &mut sock,
                    &c_srv_data[start..],
                    start as u64,
                    (c_srv_data.len() - 1) as u64,
                    c_srv_data.len() as u64,
                    Some("\"c1\""),
                )
                .await;
            }
        }
    });

    let dst2 = dir.join("out").join("chunked.bin");
    let url2 = format!("http://{addr2}/chunked.bin");
    let err2 = engine
        .downloads
        .download_direct_urls(std::slice::from_ref(&url2), "BV1ChunkRb", &dst2, &signal)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        !err2.to_ascii_lowercase().contains("access is denied")
            && !err2.to_ascii_lowercase().contains("accessdenied")
            && !err2.contains("拒绝访问"),
        "chunked rollback hit AccessDenied: {err2}"
    );
    let written2 = engine
        .downloads
        .download_direct_urls(&[url2], "BV1ChunkRb", &dst2, &signal)
        .await
        .unwrap();
    assert_eq!(written2, c_payload.len() as u64);
    assert_eq!(std::fs::read(&dst2).unwrap(), c_payload);
    srv2.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn p0_direct_download_blocks_cleanup_without_starving_enqueue() {
    use bili_core::downloader::TaskSignal;

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let mut entered_tx = Some(entered_tx);
        let mut release_rx = Some(release_rx);
        let body = b"DIRECT_DATA";
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let req = read_http_request(&mut s).await;
            if parse_range(&req) == Some((0, Some(0))) {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(hdr.as_bytes()).await;
                let _ = s.write_all(body).await;
                continue;
            }
            if let Some(tx) = entered_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_rx.take() {
                let _ = rx.await;
            }
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(hdr.as_bytes()).await;
            let _ = s.write_all(body).await;
        }
    });

    let dir = temp_dir("p0_direct_no_starve");
    seed_synthetic_fingerprint(&dir);
    let save_root = dir.join("out");
    std::fs::create_dir_all(&save_root).unwrap();
    let cfg = AppConfig {
        config_dir: dir.to_string_lossy().to_string(),
        save_path: save_root.to_string_lossy().to_string(),
        ..AppConfig::default()
    };
    cfg.save().unwrap();
    let engine = BiliEngine::init(&dir).await.unwrap();

    let url = format!("http://{addr}/direct.bin");
    let dst = save_root.join("direct.bin");
    let dl_engine = engine.clone();
    let dl_task = tokio::spawn(async move {
        dl_engine
            .downloads
            .download_direct_urls(&[url], "BV1DirectNoStarve", &dst, &TaskSignal::default())
            .await
    });

    // Wait until direct download is actively holding its network request open.
    tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
        .await
        .unwrap()
        .unwrap();

    // Cleanup on the same save root MUST fail fast immediately.
    let cleanup_res = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        engine.run_exclusive_save_root_cleanup(&save_root, |_| 42usize),
    )
    .await
    .expect("cleanup must not block on direct download");
    assert!(cleanup_res.is_err());

    // Enqueue on the same save root MUST proceed immediately (no read_owned starvation!).
    let clip = ClipInfo {
        av_id: "BV1Starve".into(),
        cid: 1,
        av_title: "t".into(),
        title: "t".into(),
        page: 1,
        remark: 1,
        pic_preview: String::new(),
        up_name: "u".into(),
        up_id: "1".into(),
        list_name: None,
        list_owner_name: None,
        list_owner_id: None,
        fav_time_ms: None,
        ctime_ms: None,
        duration_sec: None,
        available_qualities: Vec::new(),
        links: BTreeMap::new(),
    };
    let snap = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        engine.enqueue_download(DownloadRequest {
            clip,
            qn: 80,
            mode: Some(DownloadMode::All),
            format: Some(DownloadFormat::Dash),
            download_danmaku: false,
            download_subtitle: false,
            download_cover: false,
        }),
    )
    .await
    .expect("enqueue must not be starved by active direct download");
    engine.pause_task(&snap.id).await;
    engine.cancel_task(&snap.id).await;

    // Release direct download and verify cleanup succeeds once it drops.
    let _ = release_tx.send(());
    dl_task.await.unwrap().unwrap();
    let cleaned = engine
        .run_exclusive_save_root_cleanup(&save_root, |_| 99usize)
        .await
        .unwrap();
    assert_eq!(cleaned, 99);
    srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn p1_webhook_ssrf_extended_config_validate_body_cap_and_redaction() {
    for bad in [
        "http://[fd00:ec2::254]/latest/meta-data/",
        "http://100.100.100.200/latest/meta-data/",
        "http://100.64.0.1/hook",
        "http://metadata.tencentyun.com/latest/meta-data/",
        "http://instance-data/latest/meta-data/",
        "http://[::169.254.169.254]/latest/meta-data/",
        "http://[::100.100.100.200]/latest/meta-data/",
    ] {
        assert!(
            validate_webhook_url(bad).is_err(),
            "webhook URL '{bad}' must be rejected"
        );
    }

    // Config validation checks webhook when push_enabled is true
    let bad_cfg = AppConfig {
        push_enabled: true,
        push_webhook_url: Some("http://100.100.100.200/hook".into()),
        ..AppConfig::default()
    };
    assert!(bad_cfg.validate().is_err());

    let disabled_cfg = AppConfig {
        push_enabled: false,
        push_webhook_url: Some("http://100.100.100.200/hook".into()),
        ..AppConfig::default()
    };
    assert!(disabled_cfg.validate().is_ok());

    // Response body > 64 KiB rejected
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        if let Ok((mut s, _)) = listener.accept().await {
            let _ = read_http_request(&mut s).await;
            let body = vec![b'A'; 128 * 1024];
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(hdr.as_bytes()).await;
            let _ = s.write_all(&body).await;
        }
        // Second connection: return HTTP 500 to test error redaction
        if let Ok((mut s, _)) = listener.accept().await {
            let _ = read_http_request(&mut s).await;
            let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });

    let client = build_webhook_client(None).unwrap();
    let big_err = send_webhook(&client, &format!("http://{addr}/big"), "t", "m")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        big_err.contains("65536") || big_err.contains("too large"),
        "expected 64 KiB limit error, got: {big_err}"
    );

    let secret_err = send_webhook(
        &client,
        &format!("http://{addr}/hook?access_token=SUPERSECRETTOKEN"),
        "t",
        "m",
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        !secret_err.contains("SUPERSECRETTOKEN"),
        "webhook error leaked access_token: {secret_err}"
    );
    srv.abort();
}

#[tokio::test]
async fn p1_update_config_serializes_concurrent_repo_reloads() {
    let dir = temp_dir("p1_update_cfg_serial");
    let cfg = AppConfig {
        config_dir: dir.to_string_lossy().to_string(),
        save_path: dir.join("out").to_string_lossy().to_string(),
        ..AppConfig::default()
    };
    cfg.save().unwrap();
    let engine = BiliEngine::init(&dir).await.unwrap();

    let mut handles = Vec::new();
    for i in 0..8usize {
        let eng = engine.clone();
        handles.push(tokio::spawn(async move {
            let mut next = eng.get_config().await;
            next.max_concurrent_downloads = (i % 4) + 1;
            next.repo_definition_strict_mode = i % 2 == 1;
            eng.update_config(next).await.unwrap();
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let final_cfg = engine.get_config().await;
    assert!((1..=4).contains(&final_cfg.max_concurrent_downloads));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn p2_desktop_platform_rejects_traversal_stem_for_non_sidecar() {
    let dir = temp_dir("p2_stem_non_sidecar");
    let base = dir.join("out");
    std::fs::create_dir_all(&base).unwrap();
    let staging = dir.join("stage.tmp");
    std::fs::write(&staging, b"DATA").unwrap();
    let platform = DesktopPlatform;

    for bad_stem in ["../evil", "a/b", "a\\b", "..", ".", ""] {
        let res = platform
            .publish_output(
                PublishRequest {
                    staging_path: staging.clone(),
                    target_base_dir: base.clone(),
                    stem: bad_stem.to_string(),
                    extension: ".mp4".to_string(),
                    auto_number_when_exists: true,
                    is_sidecar: false,
                },
                bili_core::downloader::TaskSignal::default(),
            )
            .await;
        assert!(
            res.is_err(),
            "non-sidecar stem '{bad_stem}' must be rejected"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn p3_ffmpeg_concat_rejects_control_chars_in_segment_path() {
    let dir = temp_dir("p3_concat_ctrl");
    let bad_seg = PathBuf::from("foo\nfile '/etc/passwd'");
    let out = dir.join("out.flv");
    let err = bili_core::ffmpeg::concat_segments("ffmpeg", &[bad_seg], &out)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("control character"),
        "expected control character rejection, got: {err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
