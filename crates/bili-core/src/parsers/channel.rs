use crate::client::BiliClient;
use crate::error::{BiliError, Result};
use crate::model::{ClipInfo, VideoInfo};
use crate::parsers::video::{check_api_code, default_quality_options, normalize_cover_url};
use futures_util::stream::{self, StreamExt};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// Match UP 主合集 URL:
/// - `https://space.bilibili.com/<uid>/channel/collectiondetail?sid=<sid>`
/// - `https://space.bilibili.com/<uid>/lists/<sid>?type=season`
pub fn extract_collection_ids(input: &str) -> Option<(String, String)> {
    static RE_OLD: OnceLock<Regex> = OnceLock::new();
    static RE_NEW: OnceLock<Regex> = OnceLock::new();
    static RE_BARE: OnceLock<Regex> = OnceLock::new();

    if let Some(c) = RE_OLD
        .get_or_init(|| {
            Regex::new(r"space\.bilibili\.com/([0-9]+)/channel/collectiondetail\?.*sid=([0-9]+)")
                .unwrap()
        })
        .captures(input)
    {
        return Some((c[1].to_string(), c[2].to_string()));
    }
    if let Some(c) = RE_NEW
        .get_or_init(|| {
            Regex::new(r"space\.bilibili\.com/([0-9]+)/lists/([0-9]+)\?.*type=season").unwrap()
        })
        .captures(input)
    {
        return Some((c[1].to_string(), c[2].to_string()));
    }
    if !input.contains("type=series") {
        if let Some(c) = RE_BARE
            .get_or_init(|| Regex::new(r"space\.bilibili\.com/([0-9]+)/lists/([0-9]+)").unwrap())
            .captures(input)
        {
            return Some((c[1].to_string(), c[2].to_string()));
        }
    }
    None
}

/// Match UP 主系列 URL:
/// - `https://space.bilibili.com/<uid>/channel/seriesdetail?sid=<sid>`
/// - `https://space.bilibili.com/<uid>/lists/<sid>?type=series`
pub fn extract_series_ids(input: &str) -> Option<(String, String)> {
    static RE_OLD: OnceLock<Regex> = OnceLock::new();
    static RE_NEW: OnceLock<Regex> = OnceLock::new();

    if let Some(c) = RE_OLD
        .get_or_init(|| {
            Regex::new(r"space\.bilibili\.com/([0-9]+)/channel/seriesdetail\?.*sid=([0-9]+)")
                .unwrap()
        })
        .captures(input)
    {
        return Some((c[1].to_string(), c[2].to_string()));
    }
    if let Some(c) = RE_NEW
        .get_or_init(|| {
            Regex::new(r"space\.bilibili\.com/([0-9]+)/lists/([0-9]+)\?.*type=series").unwrap()
        })
        .captures(input)
    {
        return Some((c[1].to_string(), c[2].to_string()));
    }
    None
}

pub fn is_watch_later(input: &str) -> bool {
    let lower = input.to_lowercase();
    lower.contains("bilibili.com/watchlater") || lower == "watchlater" || lower == "稍后再看"
}

pub async fn parse_channel_collection(
    client: &BiliClient,
    uid: &str,
    sid: &str,
    page: u32,
) -> Result<VideoInfo> {
    let ps = client.config_snapshot().await.page_size.clamp(1, 30);
    let url = format!(
        "https://api.bilibili.com/x/polymer/web-space/seasons_archives_list?mid={uid}&season_id={sid}&sort_reverse=false&page_num={page}&page_size={ps}"
    );
    let referer = format!("https://space.bilibili.com/{uid}/lists/{sid}?type=season");
    let json = client.get_json(&url, &referer).await?;
    check_api_code(&json)?;

    let data = json
        .get("data")
        .ok_or_else(|| BiliError::Other("Missing collection data".into()))?;
    let meta = data.get("meta").cloned().unwrap_or(Value::Null);
    let name = meta
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("UP主合集")
        .to_string();
    let brief = meta
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let cover = normalize_cover_url(meta.get("cover").and_then(Value::as_str).unwrap_or(""));
    let total = data
        .pointer("/page/total")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let archives = data
        .get("archives")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let qualities = default_quality_options();
    let mut author = format!("UID {uid}");

    // Resolve UP author name AND first video cid from /view independently so we avoid a
    // redundant /pagelist request and keep the author name even if a later clip fails.
    let mut prefetched_first_cid: Option<(String, u64)> = None;
    if let Some(first_bvid) = archives
        .iter()
        .filter_map(|item| item.get("bvid").and_then(Value::as_str))
        .find(|s| !s.is_empty())
    {
        if let Ok(detail) = client
            .get_json(
                &format!("https://api.bilibili.com/x/web-interface/view?bvid={first_bvid}"),
                &referer,
            )
            .await
        {
            if let Some(up) = detail.pointer("/data/owner/name").and_then(Value::as_str) {
                author = up.to_string();
            }
            let cid = detail
                .pointer("/data/cid")
                .and_then(Value::as_u64)
                .or_else(|| detail.pointer("/data/pages/0/cid").and_then(Value::as_u64))
                .unwrap_or(0);
            if cid > 0 {
                prefetched_first_cid = Some((first_bvid.to_string(), cid));
            }
        }
    }

    let pending: Vec<(usize, String, &Value)> = archives
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let bvid = item.get("bvid").and_then(Value::as_str).unwrap_or("");
            if bvid.is_empty() {
                None
            } else {
                Some((idx, bvid.to_string(), item))
            }
        })
        .collect();

    let mut cid_by_pos = vec![0u64; pending.len()];
    let mut cid_jobs: Vec<(usize, String)> = Vec::new();
    for (pos, (_, bvid, _)) in pending.iter().enumerate() {
        if let Some((ref first_bv, first_cid)) = prefetched_first_cid {
            if bvid == first_bv {
                cid_by_pos[pos] = first_cid;
                continue;
            }
        }
        cid_jobs.push((pos, bvid.clone()));
    }
    let resolved_cids: Vec<(usize, Result<u64>)> = stream::iter(cid_jobs)
        .map(|(pos, bvid)| {
            let client = client.clone();
            async move {
                let cid_res = resolve_first_cid(&client, &bvid).await;
                (pos, cid_res)
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;

    let mut first_cid_err: Option<BiliError> = None;
    for (pos, cid_res) in resolved_cids {
        match cid_res {
            Ok(cid) => cid_by_pos[pos] = cid,
            Err(e) => {
                if first_cid_err.is_none() {
                    first_cid_err = Some(e);
                }
            }
        }
    }

    let pending_len = pending.len();
    let base_offset = page.saturating_sub(1).saturating_mul(ps as u32);
    let mut clips = Vec::new();
    for (pos, (idx, bvid, item)) in pending.into_iter().enumerate() {
        let cid = cid_by_pos[pos];
        if cid == 0 {
            continue;
        }
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&bvid)
            .to_string();
        let pic = normalize_cover_url(item.get("pic").and_then(Value::as_str).unwrap_or(&cover));
        let ctime_ms = item
            .get("pubdate")
            .and_then(Value::as_i64)
            .map(|s| s.saturating_mul(1000));
        let duration_sec = item.get("duration").and_then(Value::as_u64);

        clips.push(ClipInfo {
            av_id: bvid,
            cid,
            av_title: title.clone(),
            title,
            page: 1,
            remark: base_offset.saturating_add(idx as u32).saturating_add(1),
            pic_preview: pic,
            up_name: author.clone(),
            up_id: uid.to_string(),
            list_name: Some(name.clone()),
            list_owner_name: Some(author.clone()),
            list_owner_id: Some(uid.to_string()),
            fav_time_ms: None,
            ctime_ms,
            duration_sec,
            available_qualities: qualities.clone(),
            links: BTreeMap::new(),
        });
    }
    if pending_len > 0 && clips.is_empty() {
        if let Some(err) = first_cid_err {
            return Err(err);
        }
    }

    let has_more = (u64::from(page)).saturating_mul(ps as u64) < total;
    Ok(VideoInfo {
        video_id: format!("collection_{uid}_{sid}"),
        parser_name: "ChannelCollectionParser".to_string(),
        video_name: name,
        brief,
        author,
        author_id: uid.to_string(),
        video_preview: cover,
        page,
        has_more,
        clips,
    })
}

pub async fn parse_channel_series(
    client: &BiliClient,
    uid: &str,
    sid: &str,
    page: u32,
) -> Result<VideoInfo> {
    let ps = client.config_snapshot().await.page_size.clamp(1, 20);
    let referer = format!("https://space.bilibili.com/{uid}/channel/seriesdetail?sid={sid}");

    let meta_url = format!("https://api.bilibili.com/x/series/series?series_id={sid}");
    let meta_json = client.get_json(&meta_url, &referer).await?;
    check_api_code(&meta_json)?;
    let meta = meta_json
        .pointer("/data/meta")
        .cloned()
        .unwrap_or(Value::Null);
    let name = meta
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("UP主系列")
        .to_string();
    let brief = meta
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let list_url = format!(
        "https://api.bilibili.com/x/series/archives?mid={uid}&series_id={sid}&only_normal=true&sort=desc&pn={page}&ps={ps}"
    );
    let list_json = client.get_json(&list_url, &referer).await?;
    check_api_code(&list_json)?;

    let archives = list_json
        .pointer("/data/archives")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = list_json
        .pointer("/data/page/total")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let cover = archives
        .first()
        .and_then(|v| v.get("pic"))
        .and_then(Value::as_str)
        .map(normalize_cover_url)
        .unwrap_or_default();
    let author = format!("UID {uid}");
    let qualities = default_quality_options();
    let pending: Vec<(usize, String, &Value)> = archives
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let bvid = item.get("bvid").and_then(Value::as_str).unwrap_or("");
            if bvid.is_empty() {
                None
            } else {
                Some((idx, bvid.to_string(), item))
            }
        })
        .collect();

    let cid_jobs: Vec<(usize, String)> = pending
        .iter()
        .enumerate()
        .map(|(pos, (_, bvid, _))| (pos, bvid.clone()))
        .collect();
    let resolved_cids: Vec<(usize, Result<u64>)> = stream::iter(cid_jobs)
        .map(|(pos, bvid)| {
            let client = client.clone();
            async move {
                let cid_res = resolve_first_cid(&client, &bvid).await;
                (pos, cid_res)
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;

    let mut cid_by_pos = vec![0u64; pending.len()];
    let mut first_cid_err: Option<BiliError> = None;
    for (pos, cid_res) in resolved_cids {
        match cid_res {
            Ok(cid) => cid_by_pos[pos] = cid,
            Err(e) => {
                if first_cid_err.is_none() {
                    first_cid_err = Some(e);
                }
            }
        }
    }

    let pending_len = pending.len();
    let base_offset = page.saturating_sub(1).saturating_mul(ps as u32);
    let mut clips = Vec::new();
    for (pos, (idx, bvid, item)) in pending.into_iter().enumerate() {
        let cid = cid_by_pos[pos];
        if cid == 0 {
            continue;
        }
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&bvid)
            .to_string();
        let pic = normalize_cover_url(item.get("pic").and_then(Value::as_str).unwrap_or(&cover));
        let ctime_ms = item
            .get("pubdate")
            .and_then(Value::as_i64)
            .map(|s| s.saturating_mul(1000));

        clips.push(ClipInfo {
            av_id: bvid,
            cid,
            av_title: title.clone(),
            title,
            page: 1,
            remark: base_offset.saturating_add(idx as u32).saturating_add(1),
            pic_preview: pic,
            up_name: author.clone(),
            up_id: uid.to_string(),
            list_name: Some(name.clone()),
            list_owner_name: Some(author.clone()),
            list_owner_id: Some(uid.to_string()),
            fav_time_ms: None,
            ctime_ms,
            duration_sec: item.get("duration").and_then(Value::as_u64),
            available_qualities: qualities.clone(),
            links: BTreeMap::new(),
        });
    }
    if pending_len > 0 && clips.is_empty() {
        if let Some(err) = first_cid_err {
            return Err(err);
        }
    }

    let has_more = (u64::from(page)).saturating_mul(ps as u64) < total;
    Ok(VideoInfo {
        video_id: format!("series_{uid}_{sid}"),
        parser_name: "ChannelSeriesParser".to_string(),
        video_name: name,
        brief,
        author,
        author_id: uid.to_string(),
        video_preview: cover,
        page,
        has_more,
        clips,
    })
}

pub async fn parse_watch_later(client: &BiliClient) -> Result<VideoInfo> {
    if !client.has_login_cookie().await {
        return Err(BiliError::Auth(
            "解析「稍后再看」需要先登录 B 站账号".into(),
        ));
    }
    let url = "https://api.bilibili.com/x/v2/history/toview/web?jsonp=jsonp";
    let json = client
        .get_json(url, "https://www.bilibili.com/watchlater/#/list")
        .await?;
    check_api_code(&json)?;

    let list = json
        .pointer("/data/list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let cover = list
        .first()
        .and_then(|v| v.get("pic"))
        .and_then(Value::as_str)
        .map(normalize_cover_url)
        .unwrap_or_default();

    let qualities = default_quality_options();
    let mut clips = Vec::new();
    for (idx, item) in list.iter().enumerate() {
        let bvid = item.get("bvid").and_then(Value::as_str).unwrap_or("");
        if bvid.is_empty() {
            continue;
        }
        let av_title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(bvid)
            .to_string();
        let up_name = item
            .pointer("/owner/name")
            .and_then(Value::as_str)
            .unwrap_or("UP主")
            .to_string();
        let up_id = item
            .pointer("/owner/mid")
            .and_then(Value::as_u64)
            .map(|n| n.to_string())
            .unwrap_or_default();
        let pic = normalize_cover_url(item.get("pic").and_then(Value::as_str).unwrap_or(&cover));
        let ctime_ms = item.get("ctime").and_then(Value::as_i64).map(|s| s * 1000);

        if let Some(pages) = item.get("pages").and_then(Value::as_array) {
            for p in pages {
                let cid = p.get("cid").and_then(Value::as_u64).unwrap_or(0);
                if cid == 0 {
                    continue;
                }
                let page_num = p.get("page").and_then(Value::as_u64).unwrap_or(1) as u32;
                let part = p
                    .get("part")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&av_title)
                    .to_string();
                clips.push(ClipInfo {
                    av_id: bvid.to_string(),
                    cid,
                    av_title: av_title.clone(),
                    title: part,
                    page: page_num,
                    remark: (idx + 1) as u32,
                    pic_preview: pic.clone(),
                    up_name: up_name.clone(),
                    up_id: up_id.clone(),
                    list_name: Some("稍后再看".to_string()),
                    list_owner_name: Some("我".to_string()),
                    list_owner_id: None,
                    fav_time_ms: None,
                    ctime_ms,
                    duration_sec: p.get("duration").and_then(Value::as_u64),
                    available_qualities: qualities.clone(),
                    links: BTreeMap::new(),
                });
            }
        } else if let Some(cid) = item.get("cid").and_then(Value::as_u64) {
            clips.push(ClipInfo {
                av_id: bvid.to_string(),
                cid,
                av_title: av_title.clone(),
                title: av_title,
                page: 1,
                remark: (idx + 1) as u32,
                pic_preview: pic,
                up_name,
                up_id,
                list_name: Some("稍后再看".to_string()),
                list_owner_name: Some("我".to_string()),
                list_owner_id: None,
                fav_time_ms: None,
                ctime_ms,
                duration_sec: item.get("duration").and_then(Value::as_u64),
                available_qualities: qualities.clone(),
                links: BTreeMap::new(),
            });
        }
    }

    Ok(VideoInfo {
        video_id: "WatchLater".to_string(),
        parser_name: "WatchLaterParser".to_string(),
        video_name: "稍后再看".to_string(),
        brief: format!("共 {} 个待看分P", clips.len()),
        author: "我的账号".to_string(),
        author_id: "me".to_string(),
        video_preview: cover,
        page: 1,
        has_more: false,
        clips,
    })
}

async fn resolve_first_cid(client: &BiliClient, bvid: &str) -> Result<u64> {
    let url = format!("https://api.bilibili.com/x/player/pagelist?bvid={bvid}&jsonp=jsonp");
    let referer = format!("https://www.bilibili.com/video/{bvid}");
    let json = client.get_json(&url, &referer).await?;
    Ok(json
        .pointer("/data/0/cid")
        .and_then(Value::as_u64)
        .unwrap_or(0))
}
