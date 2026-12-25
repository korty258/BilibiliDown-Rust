use crate::client::BiliClient;
use crate::error::{BiliError, Result};
use crate::model::{ClipInfo, VideoInfo};
use crate::parsers::video::{check_api_code, default_quality_options, normalize_cover_url};
use futures_util::stream::{self, StreamExt};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;

pub fn extract_favlist_id(input: &str) -> Option<String> {
    static FAV_URL_RE: OnceLock<Regex> = OnceLock::new();
    static ML_RE: OnceLock<Regex> = OnceLock::new();

    if let Some(c) = FAV_URL_RE
        .get_or_init(|| Regex::new(r"space\.bilibili\.com/[0-9]+/favlist\?.*fid=([0-9]+)").unwrap())
        .captures(input)
    {
        return Some(c[1].to_string());
    }
    if let Some(c) = ML_RE
        .get_or_init(|| Regex::new(r"\bml([0-9]+)\b").unwrap())
        .captures(input)
    {
        return Some(c[1].to_string());
    }
    None
}

pub fn extract_space_uid(input: &str) -> Option<String> {
    if input.contains("favlist") {
        return None;
    }
    static SPACE_RE: OnceLock<Regex> = OnceLock::new();
    SPACE_RE
        .get_or_init(|| Regex::new(r"space\.bilibili\.com/([0-9]+)").unwrap())
        .captures(input)
        .map(|c| c[1].to_string())
}

pub async fn parse_favlist(client: &BiliClient, fav_id: &str, page: u32) -> Result<VideoInfo> {
    let ps = client.config_snapshot().await.page_size.clamp(1, 20);
    let url = format!(
        "https://api.bilibili.com/x/v3/fav/resource/list?media_id={fav_id}&pn={page}&ps={ps}&platform=web"
    );
    let referer = format!("https://www.bilibili.com/medialist/detail/ml{fav_id}?type=2");
    let json = client.get_json(&url, &referer).await?;
    check_api_code(&json)?;

    let data = json
        .get("data")
        .ok_or_else(|| BiliError::Other("Missing data in favlist response".into()))?;
    let info = data.get("info").cloned().unwrap_or(Value::Null);
    let list_title = info
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("收藏夹")
        .to_string();
    let owner_name = info
        .pointer("/upper/name")
        .and_then(Value::as_str)
        .unwrap_or("UP主")
        .to_string();
    let owner_id = info
        .pointer("/upper/mid")
        .and_then(Value::as_u64)
        .map(|v| v.to_string())
        .unwrap_or_default();
    let cover = normalize_cover_url(info.get("cover").and_then(Value::as_str).unwrap_or(""));
    let has_more = data
        .get("has_more")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let medias = data
        .get("medias")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let qualities = default_quality_options();
    // Filter valid items and reuse `ugc.first_cid` directly when provided by Bilibili.
    let mut pending: Vec<(usize, String, u64, &Value)> = Vec::new();
    for (idx, media) in medias.iter().enumerate() {
        // attr != 0 indicates deleted / invalid video in Bilibili favlists
        if media.get("attr").and_then(Value::as_i64).unwrap_or(0) != 0 {
            continue;
        }
        let bvid = media.get("bvid").and_then(Value::as_str).unwrap_or("");
        if bvid.is_empty() {
            continue;
        }
        let embedded_cid = media
            .pointer("/ugc/first_cid")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        pending.push((idx, bvid.to_string(), embedded_cid, media));
    }

    // Resolve any missing cids with bounded concurrency (max 4 concurrent requests)
    let cid_jobs: Vec<(usize, String, u64)> = pending
        .iter()
        .enumerate()
        .map(|(pos, (_, bvid, embedded_cid, _))| (pos, bvid.clone(), *embedded_cid))
        .collect();
    let resolved_cids: Vec<(usize, u64)> = stream::iter(cid_jobs)
        .map(|(pos, bvid, embedded_cid)| {
            let client = client.clone();
            async move {
                let cid = if embedded_cid > 0 {
                    embedded_cid
                } else {
                    resolve_first_cid(&client, &bvid).await.unwrap_or(0)
                };
                (pos, cid)
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;

    let mut cid_by_pos = vec![0u64; pending.len()];
    for (pos, cid) in resolved_cids {
        cid_by_pos[pos] = cid;
    }

    let mut clips = Vec::new();
    for (pos, (idx, bvid, _, media)) in pending.into_iter().enumerate() {
        let cid = cid_by_pos[pos];
        if cid == 0 {
            continue;
        }
        let title = media
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&bvid)
            .to_string();
        let up_name = media
            .pointer("/upper/name")
            .and_then(Value::as_str)
            .unwrap_or(&owner_name)
            .to_string();
        let up_id = media
            .pointer("/upper/mid")
            .and_then(Value::as_u64)
            .map(|v| v.to_string())
            .unwrap_or_else(|| owner_id.clone());
        let item_cover =
            normalize_cover_url(media.get("cover").and_then(Value::as_str).unwrap_or(&cover));
        let fav_time_ms = media
            .get("fav_time")
            .and_then(Value::as_i64)
            .map(|s| s * 1000);
        let ctime_ms = media.get("ctime").and_then(Value::as_i64).map(|s| s * 1000);
        let duration_sec = media.get("duration").and_then(Value::as_u64);

        clips.push(ClipInfo {
            av_id: bvid,
            cid,
            av_title: title.clone(),
            title,
            page: 1,
            remark: page
                .saturating_sub(1)
                .saturating_mul(ps as u32)
                .saturating_add(idx as u32)
                .saturating_add(1),
            pic_preview: item_cover,
            up_name,
            up_id,
            list_name: Some(list_title.clone()),
            list_owner_name: Some(owner_name.clone()),
            list_owner_id: Some(owner_id.clone()),
            fav_time_ms,
            ctime_ms,
            duration_sec,
            available_qualities: qualities.clone(),
            links: BTreeMap::new(),
        });
    }

    Ok(VideoInfo {
        video_id: format!("ml{fav_id}"),
        parser_name: "MLParser".to_string(),
        video_name: list_title,
        brief: format!("{owner_name} 的收藏夹 (第 {page} 页)"),
        author: owner_name,
        author_id: owner_id,
        video_preview: cover,
        page,
        has_more,
        clips,
    })
}

pub async fn parse_up_space(client: &BiliClient, uid: &str, page: u32) -> Result<VideoInfo> {
    let ps = client.config_snapshot().await.page_size.clamp(1, 20);
    let referer = format!("https://space.bilibili.com/{uid}/video");
    let json = client
        .get_wbi_json(
            "https://api.bilibili.com/x/space/wbi/arc/search",
            &[
                ("mid".into(), uid.to_string()),
                ("ps".into(), ps.to_string()),
                ("tid".into(), "0".into()),
                ("pn".into(), page.to_string()),
                ("keyword".into(), String::new()),
                ("order".into(), "pubdate".into()),
                ("platform".into(), "web".into()),
            ],
            true,
            &referer,
        )
        .await?;
    check_api_code(&json)?;

    let vlist = json
        .pointer("/data/list/vlist")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total_count = json
        .pointer("/data/page/count")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let author = vlist
        .first()
        .and_then(|v| v.get("author"))
        .and_then(Value::as_str)
        .unwrap_or("UP主")
        .to_string();
    let cover = vlist
        .first()
        .and_then(|v| v.get("pic"))
        .and_then(Value::as_str)
        .map(normalize_cover_url)
        .unwrap_or_default();

    let qualities = default_quality_options();
    let pending: Vec<(usize, String, &Value)> = vlist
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
    let resolved_cids: Vec<(usize, u64)> = stream::iter(cid_jobs)
        .map(|(pos, bvid)| {
            let client = client.clone();
            async move {
                let cid = resolve_first_cid(&client, &bvid).await.unwrap_or(0);
                (pos, cid)
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;

    let mut cid_by_pos = vec![0u64; pending.len()];
    for (pos, cid) in resolved_cids {
        cid_by_pos[pos] = cid;
    }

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
            .get("created")
            .and_then(Value::as_i64)
            .map(|s| s * 1000);

        clips.push(ClipInfo {
            av_id: bvid,
            cid,
            av_title: title.clone(),
            title,
            page: 1,
            remark: page
                .saturating_sub(1)
                .saturating_mul(ps as u32)
                .saturating_add(idx as u32)
                .saturating_add(1),
            pic_preview: pic,
            up_name: author.clone(),
            up_id: uid.to_string(),
            list_name: Some(format!("{author}的投稿")),
            list_owner_name: Some(author.clone()),
            list_owner_id: Some(uid.to_string()),
            fav_time_ms: None,
            ctime_ms,
            duration_sec: None,
            available_qualities: qualities.clone(),
            links: BTreeMap::new(),
        });
    }

    let has_more = (u64::from(page)).saturating_mul(ps as u64) < total_count;
    Ok(VideoInfo {
        video_id: format!("uid{uid}"),
        parser_name: "URL4UPAllParser".to_string(),
        video_name: format!("{author} 的视频列表"),
        brief: format!("共 {total_count} 个投稿 · 第 {page} 页"),
        author,
        author_id: uid.to_string(),
        video_preview: cover,
        page,
        has_more,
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
