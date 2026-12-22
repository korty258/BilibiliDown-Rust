use crate::client::BiliClient;
use crate::error::{BiliError, Result};
use crate::model::{ClipInfo, QualityOption, ResolvedMedia, VideoInfo, VideoQuality};
use crate::parsers::video::{check_api_code, normalize_cover_url};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;

pub fn extract_au_id(input: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bau([0-9]+)\b").unwrap())
        .captures(input)
        .map(|c| c[1].to_string())
}

pub fn extract_am_id(input: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bam([0-9]+)\b").unwrap())
        .captures(input)
        .map(|c| c[1].to_string())
}

pub async fn parse_audio_menu(client: &BiliClient, am_num: &str, page: u32) -> Result<VideoInfo> {
    let referer = format!("https://www.bilibili.com/audio/am{am_num}");
    let info_url =
        format!("https://www.bilibili.com/audio/music-service-c/web/menu/info?sid={am_num}");
    let info_json = client.get_json(&info_url, &referer).await?;
    check_api_code(&info_json)?;
    let meta = info_json
        .get("data")
        .ok_or_else(|| BiliError::Other(format!("Missing menu info for am{am_num}")))?;

    let title = meta
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("音频歌单")
        .to_string();
    let brief = meta
        .get("intro")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let author = meta
        .get("uname")
        .and_then(Value::as_str)
        .unwrap_or("UP主")
        .to_string();
    let author_id = meta
        .get("uid")
        .and_then(Value::as_u64)
        .map(|n| n.to_string())
        .unwrap_or_default();
    let cover = normalize_cover_url(meta.get("cover").and_then(Value::as_str).unwrap_or(""));

    let ps = client.config_snapshot().await.page_size.clamp(1, 20);
    let list_url = format!(
        "https://www.bilibili.com/audio/music-service-c/web/song/of-menu?sid={am_num}&pn={page}&ps={ps}"
    );
    let list_json = client.get_json(&list_url, &referer).await?;
    check_api_code(&list_json)?;
    let songs = list_json
        .pointer("/data/data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = list_json
        .pointer("/data/totalSize")
        .and_then(Value::as_u64)
        .unwrap_or(songs.len() as u64);

    let qualities: Vec<QualityOption> = [3u32, 2, 1, 0]
        .into_iter()
        .map(|qn| QualityOption {
            qn,
            label: VideoQuality::description(qn).to_string(),
            requirement: VideoQuality::requirement(qn),
            available_now: None,
        })
        .collect();

    let mut clips = Vec::with_capacity(songs.len());
    for (idx, song) in songs.iter().enumerate() {
        let au_num = song.get("id").and_then(Value::as_u64).unwrap_or(0);
        if au_num == 0 {
            continue;
        }
        let song_title = song
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("音频")
            .to_string();
        clips.push(ClipInfo {
            av_id: format!("au{au_num}"),
            cid: au_num,
            av_title: song_title.clone(),
            title: song_title,
            page: 1,
            remark: ((page - 1) * ps as u32) + idx as u32 + 1,
            pic_preview: normalize_cover_url(
                song.get("cover").and_then(Value::as_str).unwrap_or(&cover),
            ),
            up_name: song
                .get("uname")
                .and_then(Value::as_str)
                .unwrap_or(&author)
                .to_string(),
            up_id: song
                .get("uid")
                .and_then(Value::as_u64)
                .map(|n| n.to_string())
                .unwrap_or_else(|| author_id.clone()),
            list_name: Some(title.clone()),
            list_owner_name: Some(author.clone()),
            list_owner_id: Some(author_id.clone()),
            fav_time_ms: None,
            ctime_ms: song
                .get("passtime")
                .and_then(Value::as_i64)
                .map(|s| s * 1000),
            duration_sec: song.get("duration").and_then(Value::as_u64),
            available_qualities: qualities.clone(),
            links: BTreeMap::new(),
        });
    }

    let has_more = (page as u64 * ps as u64) < total;
    Ok(VideoInfo {
        video_id: format!("am{am_num}"),
        parser_name: "AudioAmParser".to_string(),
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

pub async fn parse_audio(client: &BiliClient, au_num: &str) -> Result<VideoInfo> {
    let url = format!("https://www.bilibili.com/audio/music-service-c/web/song/info?sid={au_num}");
    let json = client
        .get_json(&url, "https://www.bilibili.com/audio/home/")
        .await?;
    check_api_code(&json)?;
    let data = json
        .get("data")
        .ok_or_else(|| BiliError::Other(format!("Missing data for au{au_num}")))?;

    let title = data
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Bilibili Audio")
        .to_string();
    let brief = data
        .get("intro")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let author = data
        .get("author")
        .and_then(Value::as_str)
        .unwrap_or("UP主")
        .to_string();
    let author_id = data
        .get("uid")
        .and_then(Value::as_u64)
        .map(|v| v.to_string())
        .unwrap_or_default();
    let cover = normalize_cover_url(data.get("cover").and_then(Value::as_str).unwrap_or(""));
    let ctime_ms = data
        .get("passtime")
        .and_then(Value::as_i64)
        .map(|s| s * 1000);
    let cid: u64 = au_num.parse().unwrap_or(0);

    let qualities = [3u32, 2, 1, 0]
        .into_iter()
        .map(|qn| QualityOption {
            qn,
            label: VideoQuality::description(qn).to_string(),
            requirement: VideoQuality::requirement(qn),
            available_now: None,
        })
        .collect();

    let clip = ClipInfo {
        av_id: format!("au{au_num}"),
        cid,
        av_title: title.clone(),
        title: title.clone(),
        page: 1,
        remark: 1,
        pic_preview: cover.clone(),
        up_name: author.clone(),
        up_id: author_id.clone(),
        list_name: None,
        list_owner_name: None,
        list_owner_id: None,
        fav_time_ms: None,
        ctime_ms,
        duration_sec: data.get("duration").and_then(Value::as_u64),
        available_qualities: qualities,
        links: BTreeMap::new(),
    };

    Ok(VideoInfo {
        video_id: format!("au{au_num}"),
        parser_name: "AudioAuParser".to_string(),
        video_name: title,
        brief,
        author,
        author_id,
        video_preview: cover,
        page: 1,
        has_more: false,
        clips: vec![clip],
    })
}

pub async fn resolve_audio_stream(
    client: &BiliClient,
    au_id: &str,
    qn: u32,
) -> Result<ResolvedMedia> {
    resolve_audio_stream_with_meta(client, au_id, qn)
        .await
        .map(|r| r.media)
}

pub(crate) async fn resolve_audio_stream_with_meta(
    client: &BiliClient,
    au_id: &str,
    qn: u32,
) -> Result<crate::parsers::ResolvedMediaWithMeta> {
    let au_num = au_id.trim_start_matches("au");
    let url = format!(
        "https://www.bilibili.com/audio/music-service-c/url?songid={au_num}&privilege=2&quality={qn}&mid=&platform=web"
    );
    let json = client
        .get_json(&url, &format!("https://www.bilibili.com/audio/{au_id}"))
        .await?;
    check_api_code(&json)?;
    let data = json
        .get("data")
        .ok_or_else(|| BiliError::Other("Missing audio stream data".into()))?;
    let real_qn = data
        .get("type")
        .and_then(Value::as_u64)
        .unwrap_or(qn as u64) as u32;
    let cdn = data
        .pointer("/cdns/0")
        .and_then(Value::as_str)
        .ok_or_else(|| BiliError::Other("Empty audio CDN list".into()))?
        .to_string();
    let ext = if real_qn == 3 || cdn.contains(".flac") {
        ".flac".to_string()
    } else {
        ".m4a".to_string()
    };

    Ok(crate::parsers::ResolvedMediaWithMeta {
        media: ResolvedMedia::Audio {
            url: cdn,
            extension: ext.clone(),
            real_qn,
        },
        video_meta: crate::parsers::StreamTrackMeta::default(),
        audio_meta: crate::parsers::StreamTrackMeta {
            track_id: Some(real_qn.to_string()),
            codec: Some(ext.trim_start_matches('.').to_string()),
        },
    })
}
