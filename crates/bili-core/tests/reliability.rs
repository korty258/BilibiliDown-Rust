mod support;

use bili_core::downloader::TaskSignal;
use bili_core::error::BiliError;
use bili_core::model::{ClipInfo, DownloadFormat, DownloadMode, DownloadRequest, TaskStatus};
use bili_core::BiliEngine;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::{
    parse_header, parse_path, parse_range, read_http_request, seed_synthetic_fingerprint,
    spawn_range_server, synthetic_bytes, temp_dir, write_206,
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

fn find_manifest_dirs(save_root: &Path) -> Vec<PathBuf> {
    walk_files(&save_root.join(".bili-work"))
        .into_iter()
        .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("manifest.json"))
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect()
}

// =========================================================================
// Q01: Concurrent queue lock-order / deadlock freedom (20 rounds x >= 100 ops)
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_q01_concurrent_queue_ops_no_deadlock_20_rounds() {
    let dir = temp_dir("p0_q01");
    let data = Arc::new(synthetic_bytes(16_384, 1));
    let (srv, _rec, srv_handle) = spawn_range_server(data, Some("\"q01\"")).await;
    let engine = init_engine(&dir, 4, 2).await;

    for round in 0..20 {
        let url = format!("{srv}/r{round}.jpg");
        let mut handles = Vec::new();
        for w in 0..6 {
            let e = engine.clone();
            let u = url.clone();
            handles.push(tokio::spawn(async move {
                for i in 0..20 {
                    match (w + i) % 6 {
                        0 => {
                            let id = format!("opus_q01_{round}_{w}_{i}");
                            e.enqueue_download(make_req(
                                make_clip(&id, (i + 1) as u64, &id, &u),
                                80,
                                DownloadMode::All,
                            ))
                            .await;
                        }
                        1 => {
                            let snaps = e.list_tasks().await;
                            let mut seen = HashSet::new();
                            for s in &snaps {
                                assert!(
                                    seen.insert(s.id.clone()),
                                    "duplicate task id in list_tasks"
                                );
                            }
                        }
                        2 => {
                            e.downloads.clear_finished().await;
                        }
                        3 => {
                            let _ = e.pause_all_tasks().await;
                        }
                        4 => {
                            let _ = e.resume_or_retry_all_tasks().await;
                        }
                        _ => {
                            let _ = e.cancel_all_tasks().await;
                        }
                    }
                }
            }));
        }

        let res = tokio::time::timeout(Duration::from_secs(15), async {
            for h in handles {
                h.await.unwrap();
            }
        })
        .await;
        assert!(res.is_ok(), "Q01 deadlock/timeout in round {round}");
        // NEON-R1-03: Tasks that legitimately entered Committing before cancel_all cannot be
        // cancelled mid-commit; wait with a bounded timeout for them to settle, then clear.
        let _ = engine.cancel_all_tasks().await;
        engine.downloads.clear_finished().await;
        let settled = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let _ = engine.cancel_all_tasks().await;
                engine.downloads.clear_finished().await;
                let left = engine.list_tasks().await;
                if left.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        if settled.is_err() {
            let left = engine.list_tasks().await;
            panic!("Q01 leftover task after bounded wait in round {round}: {left:?}");
        }
    }

    println!("Q01 summary: worker_threads=4 rounds=20 ops_per_round=120 failures=0 timeouts=0");
    srv_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// Q04: Concurrent resume_or_retry_task vs resume_or_retry_all_tasks (20 rounds)
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_q04_concurrent_single_and_bulk_resume_exactly_once_20_rounds() {
    let dir = temp_dir("p0_q04");
    let data = Arc::new(synthetic_bytes(32_768, 4));

    for round in 0..20 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (entered_slow_tx, mut entered_slow_rx) = tokio::sync::watch::channel(false);
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let hit_after_release = Arc::new(AtomicUsize::new(0));
        let har_srv = hit_after_release.clone();
        let d_srv = data.clone();
        let expected_path = format!("/q04_{round}.jpg");
        let ep_srv = expected_path.clone();
        let srv_handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let es = entered_slow_tx.clone();
                let rel = release_rx.clone();
                let har = har_srv.clone();
                let d = d_srv.clone();
                let ep = ep_srv.clone();
                tokio::spawn(async move {
                    let req = read_http_request(&mut sock).await;
                    let path = parse_path(&req);
                    let total = d.len() as u64;
                    let is_target = path == ep;
                    let released = *rel.borrow();
                    if let Some((start, end_opt)) =
                        parse_range(&parse_header(&req, "range").unwrap_or_default())
                    {
                        let end = end_opt.unwrap_or(total - 1).min(total - 1);
                        if !released && end > start {
                            if is_target {
                                let _ = es.send(true);
                            }
                            let header = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: \"q04\"\r\nConnection: close\r\n\r\n",
                                end - start + 1
                            );
                            let _ = sock.write_all(header.as_bytes()).await;
                            for chunk in d[start as usize..=end as usize].chunks(256) {
                                if sock.write_all(chunk).await.is_err() {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                            return;
                        }
                        if released && end > start && is_target {
                            har.fetch_add(1, Ordering::SeqCst);
                        }
                        write_206(&mut sock, &d, start, end, total, Some("\"q04\"")).await;
                    } else {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: \"q04\"\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        if !released {
                            if is_target {
                                let _ = es.send(true);
                            }
                            for chunk in d.chunks(256) {
                                if sock.write_all(chunk).await.is_err() {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                        } else {
                            if is_target {
                                har.fetch_add(1, Ordering::SeqCst);
                            }
                            let _ = sock.write_all(&d).await;
                        }
                    }
                });
            }
        });

        let engine = init_engine(&dir.join(format!("r{round}")), 2, 1).await;
        let url = format!("http://{addr}{expected_path}");
        let t = engine
            .enqueue_download(make_req(
                make_clip(&format!("opus_q04_{round}"), round + 1, "Q04", &url),
                80,
                DownloadMode::All,
            ))
            .await;

        // R2-04: Wait until the server has ACTUALLY entered the slow response branch
        // before calling pause_task and releasing!
        tokio::time::timeout(Duration::from_secs(5), entered_slow_rx.wait_for(|&v| v))
            .await
            .unwrap_or_else(|_| panic!("round {round}: server never entered slow branch"))
            .unwrap();
        assert!(engine.pause_task(&t.id).await);
        let _ = release_tx.send(true);

        let e1 = engine.clone();
        let e2 = engine.clone();
        let e3 = engine.clone();
        let e4 = engine.clone();
        let id1 = t.id.clone();
        let id2 = t.id.clone();
        let id3 = t.id.clone();
        let f1 = tokio::spawn(async move { usize::from(e1.resume_or_retry_task(&id1).await) });
        let f2 = tokio::spawn(async move { usize::from(e2.resume_or_retry_task(&id2).await) });
        let f3 = tokio::spawn(async move { usize::from(e3.resume_or_retry_task(&id3).await) });
        let f4 = tokio::spawn(async move { e4.resume_or_retry_all_tasks().await });
        let total_accepted =
            f1.await.unwrap() + f2.await.unwrap() + f3.await.unwrap() + f4.await.unwrap();
        assert_eq!(
            total_accepted, 1,
            "round {round}: exactly one resume among 3 single + 1 bulk must win"
        );

        let mut done = false;
        for _ in 0..200 {
            if engine
                .list_tasks()
                .await
                .iter()
                .any(|x| x.id == t.id && x.status == TaskStatus::Completed)
            {
                done = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(done, "round {round}: task must complete");
        assert_eq!(
            hit_after_release.load(Ordering::SeqCst),
            1,
            "round {round}: exactly one executor"
        );
        srv_handle.abort();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// B01: 4-thread staggered pause & resume reuses verified non-zero offsets
// =========================================================================
#[tokio::test]
async fn p0_b01_multithread_pause_resume_reuses_verified_offsets() {
    let dir = temp_dir("p0_b01");
    let data = Arc::new(synthetic_bytes(131_072, 10)); // 128 KiB -> 4 x 32 KiB
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let phase = Arc::new(AtomicUsize::new(0)); // 0 = slow/staggered, 1 = fast resume
    let resume_starts = Arc::new(Mutex::new(Vec::<u64>::new()));

    let p_srv = phase.clone();
    let rs_srv = resume_starts.clone();
    let d_srv = data.clone();
    let srv_handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let p = p_srv.clone();
            let rs = rs_srv.clone();
            let d = d_srv.clone();
            tokio::spawn(async move {
                let req = read_http_request(&mut sock).await;
                let total = d.len() as u64;
                if let Some((start, end_opt)) =
                    parse_range(&parse_header(&req, "range").unwrap_or_default())
                {
                    let end = end_opt.unwrap_or(total - 1).min(total - 1);
                    if p.load(Ordering::SeqCst) == 0 && end > start {
                        let h = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: \"b01-v1\"\r\nConnection: close\r\n\r\n",
                            end - start + 1
                        );
                        let _ = sock.write_all(h.as_bytes()).await;
                        // Write fast on first half, trickle slowly so pause captures verified progress!
                        let slice = &d[start as usize..=end as usize];
                        let split = (slice.len() / 2).max(1);
                        let _ = sock.write_all(&slice[..split]).await;
                        for chunk in slice[split..].chunks(128) {
                            if sock.write_all(chunk).await.is_err() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(30)).await;
                        }
                        return;
                    }
                    if p.load(Ordering::SeqCst) == 1 && !(start == 0 && end == 0) {
                        rs.lock().unwrap().push(start);
                    }
                    write_206(&mut sock, &d, start, end, total, Some("\"b01-v1\"")).await;
                }
            });
        }
    });

    let engine = init_engine(&dir, 2, 4).await;
    let dst = dir.join("downloads").join("b01.mp4");
    let url = format!("http://{addr}/video.m4s");

    let sig1 = TaskSignal::new();
    let sig1_p = sig1.clone();
    let dl_dir = dir.join("downloads");
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let has_written = find_manifest_dirs(&dl_dir).iter().any(|md| {
                std::fs::read_dir(md)
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|e| {
                        e.file_name().to_string_lossy().starts_with("seg-")
                            && e.metadata().map(|m| m.len() > 0).unwrap_or(false)
                    })
            });
            if has_written || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        sig1_p.pause();
    });
    let r1 = engine
        .downloads
        .download_direct_urls(std::slice::from_ref(&url), "BV1B01", &dst, &sig1)
        .await;
    assert!(matches!(r1, Err(BiliError::Paused)));

    // Verify manifest exists and records non-zero verified progress
    let mdirs = find_manifest_dirs(&dir.join("downloads"));
    assert_eq!(mdirs.len(), 1);
    let m_raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(mdirs[0].join("manifest.json")).unwrap())
            .unwrap();
    let saved_segs: Vec<(u64, u64)> = m_raw["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["start"].as_u64().unwrap(),
                s["verified_len"].as_u64().unwrap(),
            )
        })
        .collect();
    let saved_total: u64 = saved_segs.iter().map(|(_, v)| *v).sum();
    assert!(
        saved_total > 0 && saved_segs.iter().any(|(_, v)| *v > 0),
        "expected non-zero verified checkpoint bytes, segs={saved_segs:?}"
    );

    phase.store(1, Ordering::SeqCst);
    let written = engine
        .downloads
        .download_direct_urls(&[url], "BV1B01", &dst, &TaskSignal::new())
        .await
        .unwrap();
    assert_eq!(written, data.len() as u64);
    assert_eq!(std::fs::read(&dst).unwrap(), *data);

    let starts = resume_starts.lock().unwrap().clone();
    for (seg_start, vlen) in &saved_segs {
        if *vlen > 0 {
            let expected_start = seg_start + vlen;
            assert!(
                starts.contains(&expected_start),
                "B01 must resume from exact verified offset {expected_start} (seg_start={seg_start}, verified_len={vlen}), got starts={starts:?}"
            );
        }
    }

    srv_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// B02: Thread layout changes (4->2, 2->4, multi->single, single->multi)
// =========================================================================
#[tokio::test]
async fn p0_b02_thread_layout_changes_invalidate_and_stay_byte_exact() {
    let dir = temp_dir("p0_b02");
    let data = Arc::new(synthetic_bytes(100_000, 12));
    let phase = Arc::new(AtomicUsize::new(0));
    let pass2_starts = Arc::new(Mutex::new(Vec::<u64>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ps = phase.clone();
    let p2s = pass2_starts.clone();
    let d_srv = data.clone();
    let srv_handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let p = ps.clone();
            let p2 = p2s.clone();
            let d = d_srv.clone();
            tokio::spawn(async move {
                let req = read_http_request(&mut sock).await;
                let total = d.len() as u64;
                if let Some((start, end_opt)) =
                    parse_range(&parse_header(&req, "range").unwrap_or_default())
                {
                    let end = end_opt.unwrap_or(total - 1).min(total - 1);
                    if start == 0 && end_opt == Some(0) {
                        write_206(&mut sock, &d, 0, 0, total, Some("\"b02\"")).await;
                        return;
                    }
                    if p.load(Ordering::SeqCst) == 0 {
                        // Emit legal short 4096-byte 206 span then pause slowly so real non-zero checkpoint persists
                        let short_end = (start + 4095).min(end);
                        write_206(&mut sock, &d, start, short_end, total, Some("\"b02\"")).await;
                        tokio::time::sleep(Duration::from_millis(80)).await;
                    } else {
                        p2.lock().unwrap().push(start);
                        write_206(&mut sock, &d, start, end, total, Some("\"b02\"")).await;
                    }
                }
            });
        }
    });

    for (idx, (first_t, second_t)) in [(4usize, 2usize), (2, 4), (4, 1), (1, 4)]
        .iter()
        .enumerate()
    {
        phase.store(0, Ordering::SeqCst);
        pass2_starts.lock().unwrap().clear();
        let case_dir = dir.join(format!("c{idx}"));
        let engine = init_engine(&case_dir, 2, *first_t).await;
        let dst = case_dir.join("downloads").join("layout.mp4");
        let url = format!("http://{addr}/layout_{idx}.m4s");

        // Build a REAL non-zero paused checkpoint under first_t
        let sig = TaskSignal::new();
        let sig_p = sig.clone();
        let mroot = case_dir.join("downloads");
        let watcher = tokio::spawn(async move {
            for _ in 0..200 {
                if let Some(md) = find_manifest_dirs(&mroot).into_iter().next() {
                    if let Ok(txt) = std::fs::read_to_string(md.join("manifest.json")) {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                            let done: u64 = v["segments"]
                                .as_array()
                                .map(|a| a.iter().filter_map(|s| s["verified_len"].as_u64()).sum())
                                .unwrap_or(0);
                            if done > 0 {
                                break;
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            sig_p.pause();
        });
        let r1 = engine
            .downloads
            .download_direct_urls(std::slice::from_ref(&url), "BV1B02", &dst, &sig)
            .await;
        let _ = watcher.await;
        assert!(
            matches!(r1, Err(BiliError::Paused)),
            "pair ({first_t}->{second_t}): got {r1:?}"
        );
        let old_mdirs = find_manifest_dirs(&case_dir.join("downloads"));
        assert_eq!(old_mdirs.len(), 1);
        let old_manifest_path = old_mdirs[0].join("manifest.json");
        let old_m: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&old_manifest_path).unwrap()).unwrap();
        let old_done: u64 = old_m["segments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["verified_len"].as_u64().unwrap())
            .sum();
        assert!(
            old_done > 0,
            "pair ({first_t}->{second_t}): expected non-zero old checkpoint"
        );

        // Switch thread count and resume -> old layout MUST be invalidated & preserved, new layout starts from 0!
        phase.store(1, Ordering::SeqCst);
        let mut cfg = engine.get_config().await;
        cfg.multi_thread_count = *second_t;
        engine.update_config(cfg).await.unwrap();

        let written = engine
            .downloads
            .download_direct_urls(&[url], "BV1B02", &dst, &TaskSignal::new())
            .await
            .unwrap();
        assert_eq!(written, data.len() as u64);
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            *data,
            "pair ({first_t}->{second_t}) mismatch"
        );
        assert!(
            old_manifest_path.is_file(),
            "old layout manifest must be preserved"
        );
        let starts = pass2_starts.lock().unwrap().clone();
        assert!(
            starts.contains(&0),
            "pair ({first_t}->{second_t}): new layout must start from offset 0, got {starts:?}"
        );
        if *second_t > 1 {
            let seg_size = (data.len() as u64).div_ceil(*second_t as u64);
            assert!(
                starts.contains(&seg_size),
                "pair ({first_t}->{second_t}): expected new boundary {seg_size}, got {starts:?}"
            );
        }
    }

    srv_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// B03: Equal-length A->B ETag change & length change never mix old bytes
// =========================================================================
#[tokio::test]
async fn p0_b03_equal_length_version_change_and_length_change() {
    let dir = temp_dir("p0_b03");
    let data_a = Arc::new(synthetic_bytes(65_536, 1));
    let data_b = Arc::new(synthetic_bytes(65_536, 2)); // exact same length, totally different bytes!
    let data_c = Arc::new(synthetic_bytes(49_152, 3)); // different length

    let mode = Arc::new(AtomicUsize::new(0)); // 0=A slow, 1=B equal-len, 2=C diff-len
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let m_srv = mode.clone();
    let da = data_a.clone();
    let db = data_b.clone();
    let dc = data_c.clone();
    let srv_handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let m = m_srv.clone();
            let da = da.clone();
            let db = db.clone();
            let dc = dc.clone();
            tokio::spawn(async move {
                let req = read_http_request(&mut sock).await;
                let (d, etag, slow) = match m.load(Ordering::SeqCst) {
                    0 => (&da, "\"ver-A\"", true),
                    1 => (&db, "\"ver-B\"", false),
                    _ => (&dc, "\"ver-C\"", false),
                };
                let total = d.len() as u64;
                if let Some((start, end_opt)) =
                    parse_range(&parse_header(&req, "range").unwrap_or_default())
                {
                    let end = end_opt.unwrap_or(total - 1).min(total - 1);
                    if slow && end > start {
                        let h = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                            end - start + 1
                        );
                        let _ = sock.write_all(h.as_bytes()).await;
                        let slice = &d[start as usize..=end as usize];
                        let _ = sock.write_all(&slice[..1024.min(slice.len())]).await;
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        return;
                    }
                    write_206(&mut sock, d, start, end, total, Some(etag)).await;
                }
            });
        }
    });

    let engine = init_engine(&dir, 2, 4).await;
    let dst = dir.join("downloads").join("version.mp4");
    let url = format!("http://{addr}/media.m4s");

    let sig = TaskSignal::new();
    let sig_p = sig.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        sig_p.pause();
    });
    assert!(matches!(
        engine
            .downloads
            .download_direct_urls(std::slice::from_ref(&url), "BV1B03", &dst, &sig)
            .await,
        Err(BiliError::Paused)
    ));

    // Switch to equal-length B with new ETag -> output MUST be pure B!
    mode.store(1, Ordering::SeqCst);
    let wb = engine
        .downloads
        .download_direct_urls(
            std::slice::from_ref(&url),
            "BV1B03",
            &dst,
            &TaskSignal::new(),
        )
        .await
        .unwrap();
    assert_eq!(wb, data_b.len() as u64);
    assert_eq!(std::fs::read(&dst).unwrap(), *data_b);

    // Switch to different-length C on the EXACT SAME key & target -> must NOT reuse B!
    std::fs::remove_file(&dst).unwrap();
    mode.store(2, Ordering::SeqCst);
    let wc = engine
        .downloads
        .download_direct_urls(&[url], "BV1B03", &dst, &TaskSignal::new())
        .await
        .unwrap();
    assert_eq!(wc, data_c.len() as u64);
    assert_eq!(std::fs::read(&dst).unwrap(), *data_c);

    srv_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// B04: Corrupt / unknown schema / legacy scattered .part never blindly reused
// =========================================================================
#[tokio::test]
async fn p0_b04_invalid_manifest_and_legacy_part_never_reused_or_deleted() {
    let dir = temp_dir("p0_b04");
    let data = Arc::new(synthetic_bytes(32_768, 14));
    let phase = Arc::new(AtomicUsize::new(0));
    let pass2_starts = Arc::new(Mutex::new(Vec::<u64>::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ps = phase.clone();
    let p2s = pass2_starts.clone();
    let d_srv = data.clone();
    let srv_handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let p = ps.clone();
            let p2 = p2s.clone();
            let d = d_srv.clone();
            tokio::spawn(async move {
                let req = read_http_request(&mut sock).await;
                let total = d.len() as u64;
                if let Some((start, end_opt)) =
                    parse_range(&parse_header(&req, "range").unwrap_or_default())
                {
                    let end = end_opt.unwrap_or(total - 1).min(total - 1);
                    if start == 0 && end_opt == Some(0) {
                        write_206(&mut sock, &d, 0, 0, total, Some("\"b04\"")).await;
                        return;
                    }
                    if p.load(Ordering::SeqCst) == 0 {
                        let se = (start + 4095).min(end);
                        write_206(&mut sock, &d, start, se, total, Some("\"b04\"")).await;
                        tokio::time::sleep(Duration::from_millis(80)).await;
                    } else {
                        p2.lock().unwrap().push(start);
                        write_206(&mut sock, &d, start, end, total, Some("\"b04\"")).await;
                    }
                }
            });
        }
    });

    // Test all 5 invalid manifest states inside REAL request_digest directories!
    for case in ["missing", "truncated", "unknown_schema", "gap", "overlap"] {
        let cdir = dir.join(case);
        let engine = init_engine(&cdir, 2, 2).await;
        let dl_root = cdir.join("downloads");
        let dst = dl_root.join("b04.mp4");
        let url = format!("http://{addr}/b04_{case}.m4s");

        // Plant legacy scattered .part file -> must NOT be reused AND must NOT be deleted!
        let legacy = dl_root.join("b04.mp4.part");
        std::fs::write(&legacy, b"LEGACY-UNKNOWN-DATA").unwrap();

        // Pass 1: create REAL paused workspace + manifest
        phase.store(0, Ordering::SeqCst);
        let sig = TaskSignal::new();
        let sp = sig.clone();
        let mr = dl_root.clone();
        let w = tokio::spawn(async move {
            for _ in 0..200 {
                if !find_manifest_dirs(&mr).is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            sp.pause();
        });
        let r1 = engine
            .downloads
            .download_direct_urls(std::slice::from_ref(&url), "BV1B04", &dst, &sig)
            .await;
        let _ = w.await;
        assert!(matches!(r1, Err(BiliError::Paused)), "case {case}: {r1:?}");
        let mdir = find_manifest_dirs(&dl_root).into_iter().next().unwrap();
        let mpath = mdir.join("manifest.json");
        let mut mjson: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&mpath).unwrap()).unwrap();
        match case {
            "missing" => {
                std::fs::remove_file(&mpath).unwrap();
            }
            "truncated" => {
                std::fs::write(&mpath, r#"{"schema_version":3,"trunc"#).unwrap();
            }
            "unknown_schema" => {
                mjson["schema_version"] = serde_json::json!(999);
                std::fs::write(&mpath, serde_json::to_vec_pretty(&mjson).unwrap()).unwrap();
            }
            "gap" => {
                mjson["segments"][1]["start"] =
                    serde_json::json!(mjson["segments"][1]["start"].as_u64().unwrap() + 16);
                std::fs::write(&mpath, serde_json::to_vec_pretty(&mjson).unwrap()).unwrap();
            }
            "overlap" => {
                mjson["segments"][1]["start"] =
                    serde_json::json!(mjson["segments"][1]["start"].as_u64().unwrap() - 16);
                std::fs::write(&mpath, serde_json::to_vec_pretty(&mjson).unwrap()).unwrap();
            }
            _ => unreachable!(),
        }
        let saved_before = if case != "missing" {
            Some(std::fs::read(&mpath).unwrap())
        } else {
            None
        };

        phase.store(1, Ordering::SeqCst);
        pass2_starts.lock().unwrap().clear();
        let written = engine
            .downloads
            .download_direct_urls(&[url], "BV1B04", &dst, &TaskSignal::new())
            .await
            .unwrap();
        assert_eq!(written, data.len() as u64, "case {case}");
        assert_eq!(std::fs::read(&dst).unwrap(), *data, "case {case}");
        assert_eq!(std::fs::read(&legacy).unwrap(), b"LEGACY-UNKNOWN-DATA");
        if let Some(prev) = saved_before {
            assert_eq!(
                std::fs::read(&mpath).unwrap(),
                prev,
                "case {case}: invalid manifest must be preserved untouched"
            );
        }
        assert!(
            pass2_starts.lock().unwrap().contains(&0),
            "case {case}: must restart from offset 0"
        );
    }

    srv_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// B05: Oversized / missing / tampered / trailing-byte segments safely rebuilt
// =========================================================================
#[tokio::test]
async fn p0_b05_tampered_and_oversized_segments_rebuilt_byte_exact() {
    let dir = temp_dir("p0_b05");
    let data = Arc::new(synthetic_bytes(65_536, 15));
    let engine = init_engine(&dir, 2, 4).await;
    let dst = dir.join("downloads").join("b05.mp4");

    // Use the EXACT SAME server & port for Pass 1 and Pass 2 so source_id_digest matches!
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let saddr = listener.local_addr().unwrap();
    let phase = Arc::new(AtomicUsize::new(0));
    let pass2_starts = Arc::new(Mutex::new(Vec::<u64>::new()));
    let sd = data.clone();
    let ps = phase.clone();
    let p2s = pass2_starts.clone();
    let srv_handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let d = sd.clone();
            let p = ps.clone();
            let p2 = p2s.clone();
            tokio::spawn(async move {
                let req = read_http_request(&mut sock).await;
                let total = d.len() as u64;
                if let Some((start, end_opt)) =
                    parse_range(&parse_header(&req, "range").unwrap_or_default())
                {
                    let end = end_opt.unwrap_or(total - 1).min(total - 1);
                    if start == 0 && end_opt == Some(0) {
                        write_206(&mut sock, &d, 0, 0, total, Some("\"b05\"")).await;
                        return;
                    }
                    if p.load(Ordering::SeqCst) == 0 {
                        // Emit legal 4096-byte span per segment then pause slowly so ALL 4 segments persist verified_len=4096
                        let se = (start + 4095).min(end);
                        write_206(&mut sock, &d, start, se, total, Some("\"b05\"")).await;
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        return;
                    }
                    p2.lock().unwrap().push(start);
                    write_206(&mut sock, &d, start, end, total, Some("\"b05\"")).await;
                }
            });
        }
    });

    let url = format!("http://{saddr}/b05.m4s");
    let sig = TaskSignal::new();
    let sig_p = sig.clone();
    let mr = dir.join("downloads");
    let w = tokio::spawn(async move {
        for _ in 0..200 {
            if let Some(md) = find_manifest_dirs(&mr).into_iter().next() {
                if let Ok(txt) = std::fs::read_to_string(md.join("manifest.json")) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                        let all_pos = v["segments"].as_array().is_some_and(|a| {
                            a.len() == 4
                                && a.iter()
                                    .all(|s| s["verified_len"].as_u64().unwrap_or(0) > 0)
                        });
                        if all_pos {
                            break;
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        sig_p.pause();
    });
    let r1 = engine
        .downloads
        .download_direct_urls(std::slice::from_ref(&url), "BV1B05", &dst, &sig)
        .await;
    let _ = w.await;
    assert!(matches!(r1, Err(BiliError::Paused)), "b05 pass1: {r1:?}");

    let mdirs = find_manifest_dirs(&dir.join("downloads"));
    assert_eq!(mdirs.len(), 1);
    let mdir = &mdirs[0];
    let mjson: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(mdir.join("manifest.json")).unwrap())
            .unwrap();
    let seg3_start = mjson["segments"][3]["start"].as_u64().unwrap();
    let seg3_vlen = mjson["segments"][3]["verified_len"].as_u64().unwrap();
    assert!(seg3_vlen > 0);
    // seg 0: oversized garbage
    std::fs::write(mdir.join("seg-0000.part"), vec![0xAAu8; 20_000]).unwrap();
    // seg 1: delete
    std::fs::remove_file(mdir.join("seg-0001.part")).unwrap();
    // seg 2: equal-length tampered byte
    let p2 = mdir.join("seg-0002.part");
    let mut b2 = std::fs::read(&p2).unwrap();
    b2[0] ^= 0xFF;
    std::fs::write(&p2, b2).unwrap();
    // seg 3: extra unverified trailing bytes (valid prefix MUST be truncated & reused!)
    let p3 = mdir.join("seg-0003.part");
    let mut b3 = std::fs::read(&p3).unwrap();
    b3.extend_from_slice(b"TRAILING-GARBAGE");
    std::fs::write(&p3, b3).unwrap();

    phase.store(1, Ordering::SeqCst);
    let written = engine
        .downloads
        .download_direct_urls(&[url], "BV1B05", &dst, &TaskSignal::new())
        .await
        .unwrap();
    assert_eq!(written, data.len() as u64);
    assert_eq!(std::fs::read(&dst).unwrap(), *data);
    let starts = pass2_starts.lock().unwrap().clone();
    assert!(starts.contains(&0), "seg 0 must rebuild from 0: {starts:?}");
    assert!(
        starts.contains(&16_384),
        "seg 1 must rebuild from 16384: {starts:?}"
    );
    assert!(
        starts.contains(&32_768),
        "seg 2 must rebuild from 32768: {starts:?}"
    );
    assert!(
        starts.contains(&(seg3_start + seg3_vlen)),
        "seg 3 must truncate trailing garbage & resume from {}: {starts:?}",
        seg3_start + seg3_vlen
    );

    srv_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// B06: Malformed 206 responses rejected; legal short 206 succeeds
// =========================================================================
#[tokio::test]
async fn p0_b06_strict_206_protocol_validation_and_short_range_ok() {
    let dir = temp_dir("p0_b06");
    let data = Arc::new(synthetic_bytes(32_768, 16));

    // Cases 0..5 must FAIL; case 6 (legal short 206) must SUCCEED
    for case in 0..=6u8 {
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
                    let req = read_http_request(&mut sock).await;
                    let total = d.len() as u64;
                    let Some((start, end_opt)) =
                        parse_range(&parse_header(&req, "range").unwrap_or_default())
                    else {
                        return;
                    };
                    if start == 0 && end_opt == Some(0) {
                        write_206(&mut sock, &d, 0, 0, total, Some("\"b06\"")).await;
                        return;
                    }
                    let end = end_opt.unwrap_or(total - 1).min(total - 1);
                    let slice = &d[start as usize..=end as usize];
                    match case {
                        0 => {
                            // 200 OK instead of 206 (with valid ETag so only status code differs)
                            let h = format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: \"b06\"\r\nConnection: close\r\n\r\n");
                            let _ = sock.write_all(h.as_bytes()).await;
                            let _ = sock.write_all(&d).await;
                        }
                        1 => {
                            // Missing Content-Range
                            let h = format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nETag: \"b06\"\r\nConnection: close\r\n\r\n", slice.len());
                            let _ = sock.write_all(h.as_bytes()).await;
                            let _ = sock.write_all(slice).await;
                        }
                        2 => {
                            // Wrong start
                            let wrong_s = start.saturating_add(1).min(end);
                            let h = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {wrong_s}-{end}/{total}\r\nContent-Length: {}\r\nETag: \"b06\"\r\nConnection: close\r\n\r\n", end - wrong_s + 1);
                            let _ = sock.write_all(h.as_bytes()).await;
                            let _ = sock.write_all(&d[wrong_s as usize..=end as usize]).await;
                        }
                        3 => {
                            // End exceeds requested
                            let bad_e = (end + 1).min(total - 1);
                            let h = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{bad_e}/{total}\r\nContent-Length: {}\r\nETag: \"b06\"\r\nConnection: close\r\n\r\n", bad_e - start + 1);
                            let _ = sock.write_all(h.as_bytes()).await;
                            let _ = sock.write_all(&d[start as usize..=bad_e as usize]).await;
                        }
                        4 => {
                            // Truncated body
                            let h = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: \"b06\"\r\nConnection: close\r\n\r\n", slice.len());
                            let _ = sock.write_all(h.as_bytes()).await;
                            let _ = sock.write_all(&slice[..slice.len() / 2]).await;
                        }
                        5 => {
                            // Mismatched total
                            let h = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nETag: \"b06\"\r\nConnection: close\r\n\r\n", total + 99, slice.len());
                            let _ = sock.write_all(h.as_bytes()).await;
                            let _ = sock.write_all(slice).await;
                        }
                        _ => {
                            // Legal short 206: cap each response to 4096 bytes
                            let short_end = (start + 4095).min(end);
                            write_206(&mut sock, &d, start, short_end, total, Some("\"b06\""))
                                .await;
                        }
                    }
                });
            }
        });

        let cdir = dir.join(format!("c{case}"));
        let engine = init_engine(&cdir, 2, 4).await;
        let dst = cdir.join("downloads").join("b06.mp4");
        let res = engine
            .downloads
            .download_direct_urls(
                &[format!("http://{addr}/f.m4s")],
                "BV1B06",
                &dst,
                &TaskSignal::new(),
            )
            .await;

        if case < 6 {
            assert!(res.is_err(), "case {case} must fail");
            assert!(!dst.exists(), "case {case} must not commit output");
        } else {
            assert_eq!(res.unwrap(), data.len() as u64);
            assert_eq!(std::fs::read(&dst).unwrap(), *data);
        }
        srv.abort();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// B07: Single-stream 200 never appends; strict HTTP 416 handling
// =========================================================================
#[tokio::test]
async fn p0_b07_single_stream_200_no_append_and_strict_416() {
    use tokio::io::AsyncReadExt;

    let dir = temp_dir("p0_b07");
    let seed_data = Arc::new(synthetic_bytes(16_384, 17));
    let replacement_data = Arc::new(synthetic_bytes(16_384, 99));
    assert_ne!(
        &seed_data[..4096],
        &replacement_data[..4096],
        "seed prefix and 200 replacement must differ to prove no append/reuse"
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mode = Arc::new(AtomicUsize::new(0)); // 0=controlled 206 pause seed, 1=200 OK on nonzero resume, 2=bad 416
    let mode0_body_count = Arc::new(AtomicUsize::new(0));
    let hit_416 = Arc::new(AtomicUsize::new(0));
    let mode1_body_reqs: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let srv_errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let (release_mode0_tx, release_mode0_rx) = tokio::sync::watch::channel(false);
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

    let m_srv = mode.clone();
    let seed_srv = seed_data.clone();
    let rep_srv = replacement_data.clone();
    let m0_cnt_srv = mode0_body_count.clone();
    let h416_srv = hit_416.clone();
    let m1_reqs_srv = mode1_body_reqs.clone();
    let errs_srv = srv_errors.clone();

    let srv = tokio::spawn(async move {
        let mut conns = tokio::task::JoinSet::new();
        loop {
            let mut sock = tokio::select! {
                biased;
                _ = shutdown_rx.wait_for(|&v| v) => break,
                accepted = listener.accept() => {
                    let Ok((sock, _)) = accepted else {
                        break;
                    };
                    sock
                }
            };
            let m = m_srv.clone();
            let seed = seed_srv.clone();
            let rep = rep_srv.clone();
            let m0_cnt = m0_cnt_srv.clone();
            let h416 = h416_srv.clone();
            let m1_reqs = m1_reqs_srv.clone();
            let errs = errs_srv.clone();
            let mut rel_rx = release_mode0_rx.clone();
            conns.spawn(async move {
                let req = read_http_request(&mut sock).await;
                let total = seed.len() as u64;
                let range_hdr = parse_header(&req, "range").unwrap_or_default();
                let if_range_hdr = parse_header(&req, "if-range").unwrap_or_default();
                if let Some((0, Some(0))) = parse_range(&range_hdr) {
                    write_206(&mut sock, &seed, 0, 0, total, Some("\"b07\"")).await;
                    return;
                }
                match m.load(Ordering::SeqCst) {
                    0 => {
                        let seq = m0_cnt.fetch_add(1, Ordering::SeqCst);
                        if seq > 0 {
                            errs.lock().unwrap().push(format!(
                                "unexpected extra mode0 body request #{seq}: range='{range_hdr}'"
                            ));
                            return;
                        }
                        if range_hdr != "bytes=0-" {
                            errs.lock().unwrap().push(format!(
                                "unexpected mode0 initial body range: '{range_hdr}'"
                            ));
                            return;
                        }
                        // Declare the full 0-16383/16384 range, flush only the first 4096 bytes,
                        // and keep the socket open until paused/closed so no premature second request fires.
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{total}\r\nContent-Length: {total}\r\nETag: \"b07\"\r\nConnection: close\r\n\r\n",
                            total - 1
                        );
                        if let Err(e) = sock.write_all(hdr.as_bytes()).await {
                            errs.lock()
                                .unwrap()
                                .push(format!("mode0 header write failed: {e}"));
                            return;
                        }
                        if let Err(e) = sock.write_all(&seed[..4096]).await {
                            errs.lock()
                                .unwrap()
                                .push(format!("mode0 prefix write failed: {e}"));
                            return;
                        }
                        let _ = sock.flush().await;
                        let mut drain = [0u8; 16];
                        let _ = tokio::time::timeout(Duration::from_secs(5), async {
                            tokio::select! {
                                _ = rel_rx.wait_for(|&v| v) => {}
                                _ = sock.read(&mut drain) => {}
                            }
                        })
                        .await;
                    }
                    1 => {
                        m1_reqs
                            .lock()
                            .unwrap()
                            .push((range_hdr.clone(), if_range_hdr.clone()));
                        if range_hdr != "bytes=4096-" {
                            errs.lock().unwrap().push(format!(
                                "mode1 expected Range 'bytes=4096-', got '{range_hdr}'"
                            ));
                        }
                        if if_range_hdr != "\"b07\"" {
                            errs.lock().unwrap().push(format!(
                                "mode1 expected If-Range '\"b07\"', got '{if_range_hdr}'"
                            ));
                        }
                        // Return full 200 OK even when Range was sent from non-zero cursor -> must restart cleanly, never append!
                        let h = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: \"b07\"\r\nConnection: close\r\n\r\n"
                        );
                        if let Err(e) = sock.write_all(h.as_bytes()).await {
                            errs.lock()
                                .unwrap()
                                .push(format!("mode1 header write failed: {e}"));
                            return;
                        }
                        if let Err(e) = sock.write_all(&rep).await {
                            errs.lock()
                                .unwrap()
                                .push(format!("mode1 body write failed: {e}"));
                        }
                    }
                    _ => {
                        // Bogus 416 claiming total=50000 when local has 0/partial bytes -> MUST reject!
                        let h = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */50000\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        if let Err(e) = sock.write_all(h.as_bytes()).await {
                            errs.lock()
                                .unwrap()
                                .push(format!("mode2 416 write failed: {e}"));
                            return;
                        }
                        if let Err(e) = sock.flush().await {
                            errs.lock()
                                .unwrap()
                                .push(format!("mode2 416 flush failed: {e}"));
                            return;
                        }
                        h416.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(join_res) = conns.join_next().await {
                if let Err(join_err) = join_res {
                    panic!("mock server connection task failed or panicked: {join_err}");
                }
            }
        })
        .await
        .expect("timed out waiting for mock server connection tasks to finish");
    });

    let engine = init_engine(&dir, 2, 1).await;
    let dst_200 = dir.join("downloads").join("b07_200.mp4");
    let url = format!("http://{addr}/f.m4s");

    // 1) Controlled pause seed: wait (bounded) for actual .part file to reach 4096 bytes, then pause.
    let sig = TaskSignal::new();
    let sp = sig.clone();
    let mr = dir.join("downloads");
    let w = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let ready = find_manifest_dirs(&mr).into_iter().any(|md| {
                    std::fs::metadata(md.join("seg-0000.part"))
                        .map(|meta| meta.len() == 4096)
                        .unwrap_or(false)
                });
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed out waiting for actual 4096-byte .part before pause");
        sp.pause();
    });
    let r1 = engine
        .downloads
        .download_direct_urls(std::slice::from_ref(&url), "BV1B07A", &dst_200, &sig)
        .await;
    let _ = release_mode0_tx.send(true);
    w.await.unwrap();
    assert!(
        srv_errors.lock().unwrap().is_empty(),
        "server errors during mode0: {:?}",
        *srv_errors.lock().unwrap()
    );
    assert!(matches!(r1, Err(BiliError::Paused)), "b07 seed: {r1:?}");
    assert!(!dst_200.exists(), "paused seed must not publish final file");

    let mdirs = find_manifest_dirs(&dir.join("downloads"));
    assert_eq!(
        mdirs.len(),
        1,
        "expected exactly 1 manifest dir after pause"
    );
    let manifest_txt = std::fs::read_to_string(mdirs[0].join("manifest.json")).unwrap();
    let manifest_json: serde_json::Value = serde_json::from_str(&manifest_txt).unwrap();
    assert_eq!(
        manifest_json["segments"][0]["verified_len"].as_u64(),
        Some(4096),
        "manifest verified_len must be 4096: {manifest_txt}"
    );
    let part_len = std::fs::metadata(mdirs[0].join("seg-0000.part"))
        .unwrap()
        .len();
    assert_eq!(part_len, 4096, "actual .part length must be 4096");

    // 2) Non-zero resume encounters full 200 OK -> must send Range: bytes=4096- and replace cleanly without appending.
    mode.store(1, Ordering::SeqCst);
    let written = engine
        .downloads
        .download_direct_urls(
            std::slice::from_ref(&url),
            "BV1B07A",
            &dst_200,
            &TaskSignal::new(),
        )
        .await
        .unwrap();
    assert!(
        srv_errors.lock().unwrap().is_empty(),
        "server errors during mode1: {:?}",
        *srv_errors.lock().unwrap()
    );
    let m1_reqs = mode1_body_reqs.lock().unwrap().clone();
    assert_eq!(
        m1_reqs,
        vec![("bytes=4096-".to_string(), "\"b07\"".to_string())],
        "mode1 must issue exactly one non-zero resume body request with bytes=4096- and If-Range"
    );
    assert_eq!(written, replacement_data.len() as u64);
    assert!(dst_200.exists());
    assert_eq!(
        std::fs::read(&dst_200).unwrap(),
        *replacement_data,
        "200 replacement must match full response byte-for-byte with no appended prefix"
    );

    // 3) Independent untrusted 416 must hit 416, fail, and leave no target file.
    mode.store(2, Ordering::SeqCst);
    let dst_416 = dir.join("downloads").join("b07_416.mp4");
    let r_416 = engine
        .downloads
        .download_direct_urls(&[url], "BV1B07B", &dst_416, &TaskSignal::new())
        .await;
    let _ = release_mode0_tx.send(true);
    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(5), srv)
        .await
        .expect("timed out waiting for mock server task to shut down")
        .expect("mock server task failed or panicked");

    assert!(
        srv_errors.lock().unwrap().is_empty(),
        "server errors during mode2/shutdown: {:?}",
        *srv_errors.lock().unwrap()
    );
    assert!(
        matches!(
            r_416,
            Err(BiliError::Other(ref msg))
                if msg.contains("HTTP 416 Range Not Satisfiable could not be verified")
        ),
        "expected explicit untrusted 416 rejection, got {r_416:?}"
    );
    assert!(
        hit_416.load(Ordering::SeqCst) >= 1,
        "independent 416 scenario must actually hit 416 endpoint"
    );
    assert!(!dst_416.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// B08: Open Range 403 -> bounded 4 MiB chunk fallback & cross-CDN switch
// =========================================================================
#[tokio::test]
async fn p0_b08_akamai_403_chunked_fallback_and_backup_cdn_clean_switch() {
    let dir = temp_dir("p0_b08");
    let data_a = Arc::new(vec![b'A'; 50_000]);
    let data_b = Arc::new(vec![b'B'; 50_000]);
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
                let req = read_http_request(&mut sock).await;
                let path = parse_path(&req);
                let total = db.len() as u64;
                let range = parse_header(&req, "range").as_deref().and_then(parse_range);
                match path.as_str() {
                    "/primary.m4s" => {
                        // Primary sends partial A bytes then disconnects mid-transfer!
                        if let Some((0, Some(0))) = range {
                            write_206(&mut sock, &da, 0, 0, total, Some("\"primary-v1\"")).await;
                        } else {
                            let h = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{total}\r\nContent-Length: {total}\r\nETag: \"primary-v1\"\r\nConnection: close\r\n\r\n",
                                total - 1
                            );
                            let _ = sock.write_all(h.as_bytes()).await;
                            let _ = sock.write_all(&da[..8192]).await;
                            // Drop abruptly without completing!
                        }
                    }
                    "/backup.m4s" => match range {
                        Some((_, None)) | None => {
                            let _ = sock.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        }
                        Some((s, Some(e))) => {
                            let end = e.min(total - 1);
                            write_206(&mut sock, &db, s, end, total, Some("\"backup-v2\"")).await;
                        }
                    },
                    _ => {}
                }
            });
        }
    });

    let engine = init_engine(&dir, 2, 1).await;
    let dst = dir.join("downloads").join("b08.mp4");
    let written = engine
        .downloads
        .download_direct_urls(
            &[
                format!("http://{addr}/primary.m4s"),
                format!("http://{addr}/backup.m4s"),
            ],
            "BV1B08",
            &dst,
            &TaskSignal::new(),
        )
        .await
        .unwrap();
    assert_eq!(written, data_b.len() as u64);
    assert_eq!(std::fs::read(&dst).unwrap(), *data_b);

    srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// F01: 20 concurrent duplicate submissions (use_repo on & off, 20 rounds)
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_f01_duplicate_requests_single_owner_20_rounds() {
    let dir = temp_dir("p0_f01");
    let data = Arc::new(synthetic_bytes(8_192, 19));

    for round in 0..20 {
        let use_repo = round % 2 == 0;
        let hit_count = Arc::new(AtomicUsize::new(0));
        let (entered_tx, mut entered_rx) = tokio::sync::watch::channel(false);
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hc = hit_count.clone();
        let ds = data.clone();
        let srv_handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hc = hc.clone();
                let d = ds.clone();
                let etx = entered_tx.clone();
                let mut rrx = release_rx.clone();
                tokio::spawn(async move {
                    let _ = read_http_request(&mut sock).await;
                    hc.fetch_add(1, Ordering::SeqCst);
                    let _ = etx.send(true);
                    let _ = rrx.wait_for(|&v| v).await;
                    let h = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"f01\"\r\nConnection: close\r\n\r\n",
                        d.len()
                    );
                    let _ = sock.write_all(h.as_bytes()).await;
                    let _ = sock.write_all(&d).await;
                });
            }
        });

        let rdir = dir.join(format!("r{round}"));
        let engine = init_engine(&rdir, 8, 1).await;
        let mut cfg = engine.get_config().await;
        cfg.use_repo = use_repo;
        cfg.save_to_repo = use_repo;
        engine.update_config(cfg).await.unwrap();

        let url = format!("http://{addr}/dup_{round}.jpg");
        let clip = make_clip(
            &format!("opus_f01_{round}"),
            1,
            &format!("Dup{round}"),
            &url,
        );
        // Submit holder first and wait until it is actively blocked on the server!
        let e0 = engine.clone();
        let req0 = make_req(clip.clone(), 80, DownloadMode::All);
        let h0 = tokio::spawn(async move { e0.download_and_wait(req0).await });
        tokio::time::timeout(Duration::from_secs(5), entered_rx.wait_for(|&v| v))
            .await
            .unwrap()
            .unwrap();

        // Submit 19 duplicates while holder is blocked -> ALL 19 MUST fail with "相同任务"!
        let mut futs = Vec::new();
        for _ in 0..19 {
            let e = engine.clone();
            let req = make_req(clip.clone(), 80, DownloadMode::All);
            futs.push(tokio::spawn(async move { e.download_and_wait(req).await }));
        }
        let mut conflict_count = 0usize;
        for f in futs {
            let err = f
                .await
                .unwrap()
                .expect_err("duplicate must fail with conflict");
            assert!(
                err.to_string().contains("相同任务"),
                "round {round}: expected '相同任务', got: {err}"
            );
            conflict_count += 1;
        }
        assert_eq!(conflict_count, 19);
        let _ = release_tx.send(true);
        let winner = h0.await.unwrap().unwrap();
        assert_eq!(winner.status, TaskStatus::Completed);
        assert_eq!(
            hit_count.load(Ordering::SeqCst),
            1,
            "round {round}: exactly 1 actual writer"
        );

        // Distinct TaskIds retained for every submission
        let snaps = engine.list_tasks().await;
        assert_eq!(snaps.len(), 20);
        let unique_ids: HashSet<_> = snaps.iter().map(|s| s.id.clone()).collect();
        assert_eq!(unique_ids.len(), 20);

        // Re-submit after completion: verify repo dedup rule (use_repo=true -> Skipped, false -> Completed auto-numbered)
        let again = engine
            .download_and_wait(make_req(clip, 80, DownloadMode::All))
            .await
            .unwrap();
        if use_repo {
            assert_eq!(
                again.status,
                TaskStatus::Skipped,
                "round {round}: use_repo=true must skip"
            );
        } else {
            assert_eq!(
                again.status,
                TaskStatus::Completed,
                "round {round}: use_repo=false must complete"
            );
        }
        srv_handle.abort();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// F04 & F05: Real cross-process lock contention & crash recovery (20 rounds)
// =========================================================================
#[tokio::test]
async fn p0_f04_f05_cross_process_lock_helper() {
    let Ok(role) = std::env::var("BILI_P0_CHILD_ROLE") else {
        return; // Only runs when spawned by parent test below
    };
    let dir = PathBuf::from(std::env::var("BILI_P0_TEST_DIR").unwrap());
    let url = std::env::var("BILI_P0_TEST_URL").unwrap();
    let av_id = std::env::var("BILI_P0_AV_ID").unwrap();
    let dst = PathBuf::from(std::env::var("BILI_P0_DST").unwrap());
    let engine = init_engine(&dir, 2, 2).await;
    if role == "hold_and_sleep" {
        let marker = dir.join("child_started");
        let _ = std::fs::write(marker, b"1");
        let sig = TaskSignal::new();
        let _ = engine
            .downloads
            .download_direct_urls(&[url], &av_id, &dst, &sig)
            .await;
    } else if role == "contend_once" {
        let res = engine
            .downloads
            .download_direct_urls(&[url], &av_id, &dst, &TaskSignal::new())
            .await;
        match res {
            Ok(_) => std::process::exit(0),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(42);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_f04_cross_process_exclusion_and_f05_crash_recovery() {
    let dir = temp_dir("p0_f04_f05");
    let data = Arc::new(synthetic_bytes(65_536, 24));
    let data_alt = Arc::new(vec![b'Z'; 65_536]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let slow_mode = Arc::new(AtomicBool::new(true));
    let restart_starts = Arc::new(Mutex::new(Vec::<u64>::new()));
    let race_barrier = Arc::new(tokio::sync::Barrier::new(2));
    let sm_srv = slow_mode.clone();
    let d_srv = data.clone();
    let da_srv = data_alt.clone();
    let rs_srv = restart_starts.clone();
    let rb_srv = race_barrier.clone();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let sm = sm_srv.clone();
            let d = d_srv.clone();
            let da = da_srv.clone();
            let rs = rs_srv.clone();
            let rb = rb_srv.clone();
            tokio::spawn(async move {
                let req = read_http_request(&mut sock).await;
                let path = parse_path(&req);
                let total = d.len() as u64;
                if let Some((start, end_opt)) =
                    parse_range(&parse_header(&req, "range").unwrap_or_default())
                {
                    let end = end_opt.unwrap_or(total - 1).min(total - 1);
                    if path == "/race_a.m4s" || path == "/race_b.m4s" {
                        let buf = if path == "/race_a.m4s" { &d } else { &da };
                        let tag = if path == "/race_a.m4s" {
                            "\"ra\""
                        } else {
                            "\"rb\""
                        };
                        if start == 0 && end_opt == Some(0) {
                            let _ = tokio::time::timeout(Duration::from_secs(5), rb.wait()).await;
                        }
                        write_206(&mut sock, buf, start, end, total, Some(tag)).await;
                        return;
                    }
                    if start == 0 && end_opt == Some(0) {
                        write_206(&mut sock, &d, 0, 0, total, Some("\"f04\"")).await;
                        return;
                    }
                    if sm.load(Ordering::SeqCst) {
                        // First span per segment persists verified_len=4096; hold subsequent spans
                        // so Child 1 reliably keeps owner.lock until the parent kills it!
                        if start == 0 || start == 32_768 {
                            let se = (start + 4095).min(end);
                            write_206(&mut sock, &d, start, se, total, Some("\"f04\"")).await;
                        } else {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                        return;
                    }
                    rs.lock().unwrap().push(start);
                    write_206(&mut sock, &d, start, end, total, Some("\"f04\"")).await;
                }
            });
        }
    });

    let exe = std::env::current_exe().unwrap();
    let url = format!("http://{addr}/f04.m4s");

    for round in 0..20 {
        slow_mode.store(true, Ordering::SeqCst);
        restart_starts.lock().unwrap().clear();
        let rdir = dir.join(format!("r{round}"));
        std::fs::create_dir_all(rdir.join("downloads")).unwrap();
        let dst = rdir.join("downloads").join("shared.mp4");

        // Spawn Child 1 to hold `owner.lock`
        let mut child1 = Command::new(&exe)
            .args([
                "--exact",
                "p0_f04_f05_cross_process_lock_helper",
                "--nocapture",
            ])
            .env("BILI_P0_CHILD_ROLE", "hold_and_sleep")
            .env("BILI_P0_TEST_DIR", &rdir)
            .env("BILI_P0_TEST_URL", &url)
            .env("BILI_P0_AV_ID", "BV1Cross")
            .env("BILI_P0_DST", &dst)
            .spawn()
            .unwrap();

        // Wait until Child 1 acquires `owner.lock` AND persists non-zero verified_len > 0!
        let dl_root = rdir.join("downloads");
        let mut saved_nonzero = 0u64;
        for _ in 0..300 {
            if let Some(md) = find_manifest_dirs(&dl_root).into_iter().next() {
                if let Ok(txt) = std::fs::read_to_string(md.join("manifest.json")) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                        let done: u64 = v["segments"]
                            .as_array()
                            .map(|a| a.iter().filter_map(|s| s["verified_len"].as_u64()).sum())
                            .unwrap_or(0);
                        if done > 0 {
                            saved_nonzero = done;
                            break;
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            saved_nonzero > 0,
            "round {round}: child1 never persisted verified_len > 0 before kill"
        );

        // F04: Spawn Child 2 targeting SAME key while Child 1 holds OS lock -> MUST fail with exit 42!
        let out2 = Command::new(&exe)
            .args([
                "--exact",
                "p0_f04_f05_cross_process_lock_helper",
                "--nocapture",
            ])
            .env("BILI_P0_CHILD_ROLE", "contend_once")
            .env("BILI_P0_TEST_DIR", &rdir)
            .env("BILI_P0_TEST_URL", &url)
            .env("BILI_P0_AV_ID", "BV1Cross")
            .env("BILI_P0_DST", &dst)
            .output()
            .unwrap();
        assert_eq!(
            out2.status.code(),
            Some(42),
            "round {round}: second process must be blocked by owner.lock"
        );

        // F05: Force-kill Child 1 (leaving owner.lock + verified non-zero checkpoint behind)
        let _ = child1.kill();
        let _ = child1.wait();

        // Switch server to fast mode; a fresh engine must reacquire owner.lock, REUSE verified prefix & finish exact bytes!
        slow_mode.store(false, Ordering::SeqCst);
        let engine = init_engine(&rdir, 2, 2).await;
        let written = engine
            .downloads
            .download_direct_urls(
                std::slice::from_ref(&url),
                "BV1Cross",
                &dst,
                &TaskSignal::new(),
            )
            .await
            .unwrap();
        assert_eq!(written, data.len() as u64);
        assert_eq!(std::fs::read(&dst).unwrap(), *data);
        let rstarts = restart_starts.lock().unwrap().clone();
        assert!(
            rstarts.iter().any(|&s| s > 0 && s != 32_768),
            "round {round}: F05 restart must reuse verified non-zero prefix, got {rstarts:?}"
        );

        // F04 (different logical key, same EMPTY target filename): real dual-process synchronized race!
        let empty_dst = rdir.join("downloads").join("empty_race.mp4");
        let url_a = format!("http://{addr}/race_a.m4s");
        let url_b = format!("http://{addr}/race_b.m4s");
        let proc_a = Command::new(&exe)
            .args([
                "--exact",
                "p0_f04_f05_cross_process_lock_helper",
                "--nocapture",
            ])
            .env("BILI_P0_CHILD_ROLE", "contend_once")
            .env("BILI_P0_TEST_DIR", &rdir)
            .env("BILI_P0_TEST_URL", &url_a)
            .env("BILI_P0_AV_ID", "BV1RaceA")
            .env("BILI_P0_DST", &empty_dst)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let proc_b = Command::new(&exe)
            .args([
                "--exact",
                "p0_f04_f05_cross_process_lock_helper",
                "--nocapture",
            ])
            .env("BILI_P0_CHILD_ROLE", "contend_once")
            .env("BILI_P0_TEST_DIR", &rdir)
            .env("BILI_P0_TEST_URL", &url_b)
            .env("BILI_P0_AV_ID", "BV1RaceB")
            .env("BILI_P0_DST", &empty_dst)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let out_a = proc_a.wait_with_output().unwrap();
        let out_b = proc_b.wait_with_output().unwrap();
        let wins = usize::from(out_a.status.success()) + usize::from(out_b.status.success());
        assert_eq!(
            wins, 1,
            "round {round}: exactly one process must win empty_race.mp4"
        );
        let loser_stderr = if out_a.status.success() {
            String::from_utf8_lossy(&out_b.stderr).to_string()
        } else {
            String::from_utf8_lossy(&out_a.stderr).to_string()
        };
        assert!(
            loser_stderr.contains("已存在"),
            "round {round}: loser must fail with '已存在', got: {loser_stderr}"
        );
        let winner_bytes = std::fs::read(&empty_dst).unwrap();
        if out_a.status.success() {
            assert_eq!(winner_bytes, *data);
        } else {
            assert_eq!(winner_bytes, *data_alt);
        }
    }

    srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// =========================================================================
// F06: Pause -> settle -> cancel -> cleans owned workspace; sibling untouched (20 rounds)
// =========================================================================
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0_f06_paused_cancel_cleans_owned_only_and_restarts_clean_20_rounds() {
    let dir = temp_dir("p0_f06");
    let data = Arc::new(synthetic_bytes(65_536, 26));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let fast_mode = Arc::new(AtomicBool::new(false));
    let fm_srv = fast_mode.clone();
    let d_srv = data.clone();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let d = d_srv.clone();
            let fm = fm_srv.clone();
            tokio::spawn(async move {
                let req = read_http_request(&mut sock).await;
                let total = d.len() as u64;
                if let Some((start, end_opt)) =
                    parse_range(&parse_header(&req, "range").unwrap_or_default())
                {
                    let end = end_opt.unwrap_or(total - 1).min(total - 1);
                    if fm.load(Ordering::SeqCst) {
                        write_206(&mut sock, &d, start, end, total, Some("\"f06\"")).await;
                        return;
                    }
                    let h = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: \"f06\"\r\nConnection: close\r\n\r\n",
                        end - start + 1
                    );
                    let _ = sock.write_all(h.as_bytes()).await;
                    for chunk in d[start as usize..=end as usize].chunks(256) {
                        if sock.write_all(chunk).await.is_err() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(15)).await;
                    }
                } else {
                    let h = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: \"f06\"\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(h.as_bytes()).await;
                    if fm.load(Ordering::SeqCst) {
                        let _ = sock.write_all(&d).await;
                        return;
                    }
                    for chunk in d.chunks(256) {
                        if sock.write_all(chunk).await.is_err() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(15)).await;
                    }
                }
            });
        }
    });

    let engine = init_engine(&dir, 4, 4).await;
    // Plant sibling task's sentinel file under another request digest directory
    let sibling_dir = dir
        .join("downloads")
        .join(".bili-work")
        .join("v1")
        .join("sibling_request_sentinel");
    std::fs::create_dir_all(&sibling_dir).unwrap();
    let sentinel = sibling_dir.join("keep.part");
    std::fs::write(&sentinel, b"SIBLING-UNTOUCHED").unwrap();

    for round in 0..20 {
        let url = format!("http://{addr}/f06_{round}.jpg");
        let clip = make_clip(&format!("opus_f06_{round}"), round + 1, "F06", &url);
        let t = engine
            .enqueue_download(make_req(clip, 80, DownloadMode::All))
            .await;

        for _ in 0..200 {
            if engine
                .list_tasks()
                .await
                .iter()
                .any(|x| x.id == t.id && x.status == TaskStatus::Downloading)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(engine.pause_task(&t.id).await);
        assert!(engine.cancel_task(&t.id).await);

        // No manifest/part/staging files may remain outside sibling_request_sentinel!
        let leftover: Vec<PathBuf> = walk_files(&dir.join("downloads").join(".bili-work"))
            .into_iter()
            .filter(|p| {
                !p.starts_with(&sibling_dir)
                    && p.file_name().and_then(|n| n.to_str()) != Some("owner.lock")
            })
            .collect();
        assert!(
            leftover.is_empty(),
            "round {round}: leftover owned workspace files: {leftover:?}"
        );
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"SIBLING-UNTOUCHED");

        // Immediate restart after cancel must succeed and download cleanly from offset 0!
        fast_mode.store(true, Ordering::SeqCst);
        assert!(engine.resume_or_retry_task(&t.id).await);
        let mut restarted_ok = false;
        for _ in 0..500 {
            if let Some(s) = engine.list_tasks().await.into_iter().find(|x| x.id == t.id) {
                if s.status == TaskStatus::Completed {
                    assert_eq!(std::fs::read(s.output_path.unwrap()).unwrap(), *data);
                    restarted_ok = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            restarted_ok,
            "round {round}: restarted task must complete cleanly"
        );
        fast_mode.store(false, Ordering::SeqCst);
        engine.downloads.clear_finished().await;

        // Also verify real multi-thread workspace (manifest.json + seg-*.part) pause -> resume -> cancel cleanup!
        let mt_dst = dir.join("downloads").join(format!("f06_mt_{round}.mp4"));
        let mt_url = format!("http://{addr}/f06_mt_{round}.m4s");
        let sig_p = TaskSignal::new();
        let sig_p_t = sig_p.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            sig_p_t.pause();
        });
        assert!(matches!(
            engine
                .downloads
                .download_direct_urls(
                    std::slice::from_ref(&mt_url),
                    &format!("BV1F06_{round}"),
                    &mt_dst,
                    &sig_p
                )
                .await,
            Err(BiliError::Paused)
        ));
        assert!(
            !find_manifest_dirs(&dir.join("downloads")).is_empty(),
            "round {round}: paused multithread download must have manifest.json"
        );
        let sig_c = TaskSignal::new();
        let sig_c_t = sig_c.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            sig_c_t.cancel();
        });
        assert!(matches!(
            engine
                .downloads
                .download_direct_urls(&[mt_url], &format!("BV1F06_{round}"), &mt_dst, &sig_c)
                .await,
            Err(BiliError::Cancelled)
        ));
        let leftover_mt: Vec<PathBuf> = walk_files(&dir.join("downloads").join(".bili-work"))
            .into_iter()
            .filter(|p| {
                !p.starts_with(&sibling_dir)
                    && p.file_name().and_then(|n| n.to_str()) != Some("owner.lock")
            })
            .collect();
        assert!(
            leftover_mt.is_empty(),
            "round {round}: leftover multithread workspace files after cancel: {leftover_mt:?}"
        );
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"SIBLING-UNTOUCHED");
    }

    srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
