pub mod audio;
pub mod bangumi;
pub mod channel;
pub mod cheese;
pub mod collection;
pub mod picture;
pub mod video;

use crate::client::BiliClient;
use crate::error::{BiliError, Result};
use crate::model::{ClipInfo, DownloadFormat, DownloadMode, ResolvedMedia, VideoInfo};
use crate::platform::StreamPolicy;
use regex::Regex;
use std::sync::OnceLock;

/// Detect input type and parse into a structured `VideoInfo` with clips and available qualities.
pub async fn parse_input(client: &BiliClient, raw_input: &str, page: u32) -> Result<VideoInfo> {
    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return Err(BiliError::UnsupportedInput("Input cannot be empty".into()));
    }

    // 1. Expand b23.tv short URLs first so downstream matchers see the canonical URL.
    let expanded = if is_b23_url(trimmed) {
        client.resolve_redirect(trimmed).await?
    } else {
        trimmed.to_string()
    };

    let page = page.max(1);

    // 2. Priority dispatch across all supported Bilibili input types.
    if let Some(ss_id) = cheese::extract_cheese_ss(&expanded) {
        return cheese::parse_cheese_ss(client, &ss_id, page).await;
    }
    if let Some(ep_id) = cheese::extract_cheese_ep(&expanded) {
        return cheese::parse_cheese_ep(client, &ep_id, page).await;
    }
    if channel::is_watch_later(&expanded) {
        return channel::parse_watch_later(client).await;
    }
    if let Some((uid, sid)) = channel::extract_collection_ids(&expanded) {
        return channel::parse_channel_collection(client, &uid, &sid, page).await;
    }
    if let Some((uid, sid)) = channel::extract_series_ids(&expanded) {
        return channel::parse_channel_series(client, &uid, &sid, page).await;
    }
    if let Some(fav_id) = collection::extract_favlist_id(&expanded) {
        return collection::parse_favlist(client, &fav_id, page).await;
    }
    if let Some(opus_id) = picture::extract_opus_id(&expanded) {
        return picture::parse_opus(client, &opus_id).await;
    }
    if let Some(cv_id) = picture::extract_cv_id(&expanded) {
        return picture::parse_cv(client, &cv_id).await;
    }
    if let Some(uid) = collection::extract_space_uid(&expanded) {
        return collection::parse_up_space(client, &uid, page).await;
    }
    if let Some(ss_id) = bangumi::extract_ss_id(&expanded) {
        return bangumi::parse_season(client, &ss_id).await;
    }
    if let Some(ep_id) = bangumi::extract_ep_id(&expanded) {
        return bangumi::parse_episode(client, &ep_id).await;
    }
    if let Some(md_id) = bangumi::extract_md_id(&expanded) {
        return bangumi::parse_media(client, &md_id).await;
    }
    if let Some(am_id) = audio::extract_am_id(&expanded) {
        return audio::parse_audio_menu(client, &am_id, page).await;
    }
    if let Some(au_id) = audio::extract_au_id(&expanded) {
        return audio::parse_audio(client, &au_id).await;
    }
    if let Some(bv_id) = video::extract_bv_or_av(&expanded)? {
        return video::fetch_av_detail(client, &bv_id).await;
    }

    Err(BiliError::UnsupportedInput(format!(
        "Unrecognized Bilibili URL or ID: {trimmed}"
    )))
}

/// Private metadata describing the exact selected media track identity for resume verification.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StreamTrackMeta {
    pub track_id: Option<String>,
    pub codec: Option<String>,
}

/// Private wrapper pairing the public `ResolvedMedia` with selected stream identity metadata.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedMediaWithMeta {
    pub media: ResolvedMedia,
    pub video_meta: StreamTrackMeta,
    pub audio_meta: StreamTrackMeta,
}

impl ResolvedMediaWithMeta {
    pub(crate) fn plain(media: ResolvedMedia) -> Self {
        Self {
            media,
            video_meta: StreamTrackMeta::default(),
            audio_meta: StreamTrackMeta::default(),
        }
    }
}

/// Resolve concrete downloadable stream URLs for a clip at the requested quality.
pub async fn resolve_media(
    client: &BiliClient,
    clip: &ClipInfo,
    qn: u32,
    format: DownloadFormat,
    mode: DownloadMode,
) -> Result<ResolvedMedia> {
    resolve_media_with_meta(client, clip, qn, format, mode)
        .await
        .map(|r| r.media)
}

/// Internal resolver returning both `ResolvedMedia` and selected track/codec identity.
pub(crate) async fn resolve_media_with_meta(
    client: &BiliClient,
    clip: &ClipInfo,
    qn: u32,
    format: DownloadFormat,
    mode: DownloadMode,
) -> Result<ResolvedMediaWithMeta> {
    resolve_media_with_meta_and_policy(
        client,
        clip,
        qn,
        format,
        mode,
        &StreamPolicy::desktop_default(),
    )
    .await
}

/// Resolve media while applying a platform-specific stream selection policy.
pub(crate) async fn resolve_media_with_meta_and_policy(
    client: &BiliClient,
    clip: &ClipInfo,
    qn: u32,
    format: DownloadFormat,
    mode: DownloadMode,
    policy: &StreamPolicy,
) -> Result<ResolvedMediaWithMeta> {
    if clip.av_id.starts_with("cv") || clip.av_id.starts_with("opus") {
        let url = clip
            .links
            .get(&0)
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| clip.pic_preview.clone());
        return Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Cover { url }));
    }
    if clip.av_id.starts_with("season") {
        return cheese::resolve_cheese_stream_with_meta_and_policy(
            client, clip, qn, format, mode, policy,
        )
        .await;
    }
    if qn == 801 {
        return Ok(ResolvedMediaWithMeta::plain(ResolvedMedia::Danmaku {
            url: format!("https://api.bilibili.com/x/v1/dm/list.so?oid={}", clip.cid),
        }));
    }
    if qn == 800 {
        return video::resolve_subtitle(client, &clip.av_id, clip.cid)
            .await
            .map(ResolvedMediaWithMeta::plain);
    }
    if clip.av_id.starts_with("au") {
        return audio::resolve_audio_stream_with_meta(client, &clip.av_id, qn.min(3)).await;
    }
    video::resolve_video_stream_with_meta_and_policy(
        client,
        &clip.av_id,
        clip.cid,
        qn,
        format,
        mode,
        policy,
    )
    .await
}

/// Public resolver variant that applies a platform stream selection policy.
pub async fn resolve_media_with_policy(
    client: &BiliClient,
    clip: &ClipInfo,
    qn: u32,
    format: DownloadFormat,
    mode: DownloadMode,
    policy: &StreamPolicy,
) -> Result<ResolvedMedia> {
    resolve_media_with_meta_and_policy(client, clip, qn, format, mode, policy)
        .await
        .map(|r| r.media)
}

fn is_b23_url(input: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"https?://b23\.tv/\S+").unwrap())
        .is_match(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_b23_short_links() {
        assert!(is_b23_url("https://b23.tv/abc123"));
        assert!(!is_b23_url("https://www.bilibili.com/video/BV1Yx411w777"));
    }

    #[test]
    fn matches_phase2_parser_url_patterns() {
        assert_eq!(
            cheese::extract_cheese_ss("https://www.bilibili.com/cheese/play/ss1234"),
            Some("1234".into())
        );
        assert_eq!(
            cheese::extract_cheese_ep("https://www.bilibili.com/cheese/play/ep5678"),
            Some("5678".into())
        );
        assert_eq!(
            channel::extract_collection_ids(
                "https://space.bilibili.com/593987248/channel/collectiondetail?sid=508765"
            ),
            Some(("593987248".into(), "508765".into()))
        );
        assert_eq!(
            channel::extract_series_ids(
                "https://space.bilibili.com/378034/lists/918669?type=series"
            ),
            Some(("378034".into(), "918669".into()))
        );
        assert!(channel::is_watch_later(
            "https://www.bilibili.com/watchlater/#/list"
        ));
        assert_eq!(
            picture::extract_opus_id("https://www.bilibili.com/opus/953619104940425225"),
            Some("953619104940425225".into())
        );
        assert_eq!(
            picture::extract_cv_id("https://www.bilibili.com/read/cv23435927/?from=readlist"),
            Some("23435927".into())
        );
        assert_eq!(
            audio::extract_am_id("https://www.bilibili.com/audio/am33012874"),
            Some("33012874".into())
        );
    }
}
