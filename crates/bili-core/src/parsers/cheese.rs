use crate::client::BiliClient;
use crate::convert::av_to_bv;
use crate::error::{BiliError, Result};
use crate::model::{ClipInfo, DownloadFormat, DownloadMode, ResolvedMedia, VideoInfo};
use crate::parsers::video::{
    check_api_code, default_quality_options, normalize_cover_url,
    parse_playurl_payload_with_meta_and_policy, resolve_subtitle,
};
use crate::platform::StreamPolicy;
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;

pub fn extract_cheese_ss(input: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"/cheese/play/ss([0-9]+)").unwrap())
        .captures(input)
        .map(|c| c[1].to_string())
}

pub fn extract_cheese_ep(input: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"/cheese/play/ep([0-9]+)").unwrap())
        .captures(input)
        .map(|c| c[1].to_string())
}

/// Parse synthetic clip av_id `season<ss>_<ep>_<av>` used by Cheese clips.
pub fn parse_cheese_clip_id(av_id: &str) -> Option<(String, String, String)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^season([0-9]+)_([0-9]+)_([0-9]+)$").unwrap())
        .captures(av_id)
        .map(|c| (c[1].to_string(), c[2].to_string(), c[3].to_string()))
}

pub async fn parse_cheese_ep(client: &BiliClient, ep_id: &str, page: u32) -> Result<VideoInfo> {
    let url = format!("https://api.bilibili.com/pugv/view/web/season?ep_id={ep_id}");
    let referer = format!("https://www.bilibili.com/cheese/play/ep{ep_id}");
    let json = client.get_json(&url, &referer).await?;
    check_api_code(&json)?;
    let ss_id = json
        .pointer("/data/season_id")
        .and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(ToString::to_string))
        })
        .ok_or_else(|| BiliError::Other(format!("Missing season_id for cheese ep{ep_id}")))?;
    let mut info = parse_cheese_ss(client, &ss_id, page).await?;
    info.parser_name = "CheeseEPParser".to_string();
    Ok(info)
}

pub async fn parse_cheese_ss(client: &BiliClient, ss_id: &str, page: u32) -> Result<VideoInfo> {
    let referer = format!("https://www.bilibili.com/cheese/play/ss{ss_id}");
    let season_url = format!("https://api.bilibili.com/pugv/view/web/season?season_id={ss_id}");
    let season_json = client.get_json(&season_url, &referer).await?;
    check_api_code(&season_json)?;

    let data = season_json
        .get("data")
        .ok_or_else(|| BiliError::Other(format!("Missing cheese season data for ss{ss_id}")))?;
    let title = data
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("B站课程")
        .to_string();
    let brief = data
        .get("subtitle")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let cover = normalize_cover_url(data.get("cover").and_then(Value::as_str).unwrap_or(""));
    let author = data
        .pointer("/up_info/uname")
        .and_then(Value::as_str)
        .unwrap_or("课程讲师")
        .to_string();
    let author_id = data
        .pointer("/up_info/mid")
        .and_then(Value::as_u64)
        .map(|n| n.to_string())
        .unwrap_or_default();

    let ps = client.config_snapshot().await.page_size.clamp(1, 20);
    let ep_url = format!(
        "https://api.bilibili.com/pugv/view/web/ep/list?season_id={ss_id}&pn={page}&ps={ps}"
    );
    let ep_json = client.get_json(&ep_url, &referer).await?;
    check_api_code(&ep_json)?;

    let items = ep_json
        .pointer("/data/items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = ep_json
        .pointer("/data/page/total")
        .and_then(Value::as_u64)
        .unwrap_or(items.len() as u64);

    let qualities = default_quality_options();
    let mut clips = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let ep_id = item.get("id").and_then(Value::as_u64).unwrap_or(0);
        let aid = item.get("aid").and_then(Value::as_u64).unwrap_or(0);
        let cid = item.get("cid").and_then(Value::as_u64).unwrap_or(0);
        if cid == 0 {
            continue;
        }
        let ep_title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("课程小节")
            .to_string();

        clips.push(ClipInfo {
            av_id: format!("season{ss_id}_{ep_id}_{aid}"),
            cid,
            av_title: title.clone(),
            title: ep_title,
            page: 1,
            remark: ((page - 1) * ps as u32) + idx as u32 + 1,
            pic_preview: cover.clone(),
            up_name: author.clone(),
            up_id: author_id.clone(),
            list_name: Some(title.clone()),
            list_owner_name: Some(author.clone()),
            list_owner_id: Some(author_id.clone()),
            fav_time_ms: None,
            ctime_ms: item
                .get("release_date")
                .and_then(Value::as_i64)
                .map(|s| s * 1000),
            duration_sec: item.get("duration").and_then(Value::as_u64),
            available_qualities: qualities.clone(),
            links: BTreeMap::new(),
        });
    }

    let has_more = (page as u64 * ps as u64) < total;
    Ok(VideoInfo {
        video_id: format!("cheese_ss{ss_id}"),
        parser_name: "CheeseSSParser".to_string(),
        video_name: title,
        brief,
        author,
        author_id,
        video_preview: cover,
        page,
        has_more,
        clips,
    })
}

pub async fn resolve_cheese_stream(
    client: &BiliClient,
    clip: &ClipInfo,
    qn: u32,
    format: DownloadFormat,
    mode: DownloadMode,
) -> Result<ResolvedMedia> {
    resolve_cheese_stream_with_meta(client, clip, qn, format, mode)
        .await
        .map(|r| r.media)
}

pub(crate) async fn resolve_cheese_stream_with_meta(
    client: &BiliClient,
    clip: &ClipInfo,
    qn: u32,
    format: DownloadFormat,
    mode: DownloadMode,
) -> Result<crate::parsers::ResolvedMediaWithMeta> {
    resolve_cheese_stream_with_meta_and_policy(
        client,
        clip,
        qn,
        format,
        mode,
        &StreamPolicy::desktop_default(),
    )
    .await
}

pub(crate) async fn resolve_cheese_stream_with_meta_and_policy(
    client: &BiliClient,
    clip: &ClipInfo,
    qn: u32,
    format: DownloadFormat,
    mode: DownloadMode,
    policy: &StreamPolicy,
) -> Result<crate::parsers::ResolvedMediaWithMeta> {
    let (ss_id, ep_id, aid_str) = parse_cheese_clip_id(&clip.av_id)
        .ok_or_else(|| BiliError::InvalidId(clip.av_id.clone()))?;

    if qn == 801 {
        return Ok(crate::parsers::ResolvedMediaWithMeta::plain(
            ResolvedMedia::Danmaku {
                url: format!("https://api.bilibili.com/x/v1/dm/list.so?oid={}", clip.cid),
            },
        ));
    }
    if qn == 800 {
        let aid: u64 = aid_str.parse().unwrap_or(0);
        let bvid = av_to_bv(aid);
        return resolve_subtitle(client, &bvid, clip.cid)
            .await
            .map(crate::parsers::ResolvedMediaWithMeta::plain);
    }

    let fnval = match format {
        DownloadFormat::Dash => "4048",
        DownloadFormat::Flv => "2",
        DownloadFormat::Mp4 => "1",
    };
    let referer = format!("https://www.bilibili.com/cheese/play/ss{ss_id}");
    let url = format!(
        "https://api.bilibili.com/pugv/player/web/playurl?avid={aid_str}&cid={}&bvid=&qn={qn}&type=&otype=json&ep_id={ep_id}&fourk=1&fnver=0&fnval={fnval}",
        clip.cid
    );
    let json = client.get_json(&url, &referer).await?;
    check_api_code(&json)?;
    let play_obj = json
        .get("data")
        .ok_or_else(|| BiliError::Other("Missing data in cheese playurl".into()))?;
    let cfg = client.config_snapshot().await;
    parse_playurl_payload_with_meta_and_policy(
        play_obj,
        qn,
        mode,
        &cfg,
        &clip.av_id,
        clip.cid,
        policy,
    )
}
