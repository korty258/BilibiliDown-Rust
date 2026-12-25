use crate::client::BiliClient;
use crate::error::{BiliError, Result};
use crate::model::{ClipInfo, VideoInfo};
use crate::parsers::video::{
    check_api_code, default_quality_options, fetch_av_detail, normalize_cover_url,
};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;

pub fn extract_ss_id(input: &str) -> Option<String> {
    if input.contains("/cheese/play/") {
        return None;
    }
    static PATH_RE: OnceLock<Regex> = OnceLock::new();
    static BARE_RE: OnceLock<Regex> = OnceLock::new();
    if let Some(c) = PATH_RE
        .get_or_init(|| Regex::new(r"(?i)/bangumi/(?:play|media)/ss([0-9]+)(?:$|[/ ?#&])").unwrap())
        .captures(input)
    {
        return Some(c[1].to_string());
    }
    BARE_RE
        .get_or_init(|| Regex::new(r"(?i)(?:^|\s)ss([0-9]+)(?:$|\s)").unwrap())
        .captures(input)
        .map(|c| c[1].to_string())
}

pub fn extract_ep_id(input: &str) -> Option<String> {
    if input.contains("/cheese/play/") {
        return None;
    }
    static PATH_RE: OnceLock<Regex> = OnceLock::new();
    static BARE_RE: OnceLock<Regex> = OnceLock::new();
    if let Some(c) = PATH_RE
        .get_or_init(|| Regex::new(r"(?i)/bangumi/(?:play|media)/ep([0-9]+)(?:$|[/ ?#&])").unwrap())
        .captures(input)
    {
        return Some(c[1].to_string());
    }
    BARE_RE
        .get_or_init(|| Regex::new(r"(?i)(?:^|\s)ep([0-9]+)(?:$|\s)").unwrap())
        .captures(input)
        .map(|c| c[1].to_string())
}

pub fn extract_md_id(input: &str) -> Option<String> {
    static PATH_RE: OnceLock<Regex> = OnceLock::new();
    static BARE_RE: OnceLock<Regex> = OnceLock::new();
    if let Some(c) = PATH_RE
        .get_or_init(|| Regex::new(r"(?i)/bangumi/(?:play|media)/md([0-9]+)(?:$|[/ ?#&])").unwrap())
        .captures(input)
    {
        return Some(c[1].to_string());
    }
    BARE_RE
        .get_or_init(|| Regex::new(r"(?i)(?:^|\s)md([0-9]+)(?:$|\s)").unwrap())
        .captures(input)
        .map(|c| c[1].to_string())
}

pub async fn parse_season(client: &BiliClient, ss_num: &str) -> Result<VideoInfo> {
    let url = format!("https://api.bilibili.com/pgc/view/web/season?season_id={ss_num}");
    let json = client.get_json(&url, "https://www.bilibili.com/").await?;
    check_api_code(&json)?;
    let result = json
        .get("result")
        .ok_or_else(|| BiliError::Other(format!("Missing season result for ss{ss_num}")))?;

    let season_title = result
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("番剧")
        .to_string();
    let brief = result
        .get("evaluate")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let cover = normalize_cover_url(result.get("cover").and_then(Value::as_str).unwrap_or(""));

    let episodes = result
        .get("episodes")
        .and_then(Value::as_array)
        .ok_or_else(|| BiliError::Other("Season has no episodes".into()))?;

    let qualities = default_quality_options();
    let mut clips = Vec::with_capacity(episodes.len());
    let mut prev_bvid = String::new();
    let mut prev_page = 1u32;

    for (idx, ep) in episodes.iter().enumerate() {
        let bvid = ep
            .get("bvid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let cid = ep.get("cid").and_then(Value::as_u64).unwrap_or(0);
        if bvid.is_empty() || cid == 0 {
            continue;
        }
        let page = if idx > 0 && bvid == prev_bvid {
            prev_page + 1
        } else {
            1
        };
        prev_bvid = bvid.clone();
        prev_page = page;

        let ep_title = ep
            .get("long_title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| ep.get("title").and_then(Value::as_str))
            .unwrap_or("正片")
            .to_string();
        let ep_cover =
            normalize_cover_url(ep.get("cover").and_then(Value::as_str).unwrap_or(&cover));

        clips.push(ClipInfo {
            av_id: bvid,
            cid,
            av_title: season_title.clone(),
            title: ep_title,
            page,
            remark: (idx + 1) as u32,
            pic_preview: ep_cover,
            up_name: season_title.clone(),
            up_id: format!("ss{ss_num}"),
            list_name: Some(season_title.clone()),
            list_owner_name: Some("番剧".to_string()),
            list_owner_id: Some(format!("ss{ss_num}")),
            fav_time_ms: None,
            ctime_ms: None,
            duration_sec: ep
                .get("duration")
                .and_then(Value::as_u64)
                .map(|ms| ms / 1000),
            available_qualities: qualities.clone(),
            links: BTreeMap::new(),
        });
    }

    Ok(VideoInfo {
        video_id: format!("ss{ss_num}"),
        parser_name: "SSParser".to_string(),
        video_name: season_title,
        brief,
        author: "番剧".to_string(),
        author_id: format!("ss{ss_num}"),
        video_preview: cover,
        page: 1,
        has_more: false,
        clips,
    })
}

pub async fn parse_episode(client: &BiliClient, ep_num: &str) -> Result<VideoInfo> {
    let url = format!("https://api.bilibili.com/pgc/view/web/season?ep_id={ep_num}");
    let json = client.get_json(&url, "https://www.bilibili.com/").await?;
    check_api_code(&json)?;
    let episodes = json
        .pointer("/result/episodes")
        .and_then(Value::as_array)
        .ok_or_else(|| BiliError::Other(format!("No episodes found for ep{ep_num}")))?;

    for ep in episodes {
        let id_str = ep.get("id").and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(ToString::to_string))
        });
        if id_str.as_deref() == Some(ep_num) {
            if let Some(bvid) = ep.get("bvid").and_then(Value::as_str) {
                let mut info = fetch_av_detail(client, bvid).await?;
                info.parser_name = "EPParser".to_string();
                return Ok(info);
            }
        }
    }
    Err(BiliError::Other(format!(
        "Episode ep{ep_num} not found in season payload"
    )))
}

pub async fn parse_media(client: &BiliClient, md_num: &str) -> Result<VideoInfo> {
    let url = format!("https://api.bilibili.com/pgc/review/user?media_id={md_num}");
    let json = client.get_json(&url, "https://www.bilibili.com/").await?;
    check_api_code(&json)?;
    let ss_id = json
        .pointer("/result/media/season_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| BiliError::Other(format!("Missing season_id for md{md_num}")))?;
    let mut info = parse_season(client, &ss_id.to_string()).await?;
    info.parser_name = "MdParser".to_string();
    Ok(info)
}
