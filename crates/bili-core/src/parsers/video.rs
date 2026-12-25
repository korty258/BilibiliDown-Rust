use crate::client::BiliClient;
use crate::convert::{av_str_to_bv, bv_to_av};
use crate::error::{BiliError, Result};
use crate::model::{
    ClipInfo, DownloadFormat, DownloadMode, QualityOption, ResolvedMedia, VideoInfo, VideoQuality,
};
use crate::platform::StreamPolicy;
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;

const DEFAULT_QUALITIES: [u32; 8] = [120, 116, 112, 80, 74, 64, 32, 16];

pub fn extract_bv_or_av(input: &str) -> Result<Option<String>> {
    static BV_RE: OnceLock<Regex> = OnceLock::new();
    static AV_RE: OnceLock<Regex> = OnceLock::new();

    if let Some(m) = BV_RE
        .get_or_init(|| Regex::new(r"BV1[0-9A-Za-z]{9}").unwrap())
        .find(input)
    {
        return Ok(Some(m.as_str().to_string()));
    }
    if let Some(m) = AV_RE
        .get_or_init(|| Regex::new(r"(?i)\bav([0-9]+)\b").unwrap())
        .captures(input)
    {
        let bv = av_str_to_bv(&m[1])?;
        return Ok(Some(bv));
    }
    Ok(None)
}

pub fn default_quality_options() -> Vec<QualityOption> {
    DEFAULT_QUALITIES
        .iter()
        .map(|&qn| QualityOption {
            qn,
            label: VideoQuality::description(qn).to_string(),
            requirement: VideoQuality::requirement(qn),
            available_now: None,
        })
        .collect()
}

pub async fn fetch_av_detail(client: &BiliClient, bv_id: &str) -> Result<VideoInfo> {
    let referer = format!("https://www.bilibili.com/video/{bv_id}");

    // 1. Fetch pagelist
    let pagelist_url =
        format!("https://api.bilibili.com/x/player/pagelist?bvid={bv_id}&jsonp=jsonp");
    let pagelist_json = client.get_json(&pagelist_url, &referer).await?;
    check_api_code(&pagelist_json)?;
    let pages = pagelist_json
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| BiliError::Other(format!("Missing pagelist data for {bv_id}")))?;

    // 2. Fetch WBI view detail (fallback to /x/web-interface/view if needed)
    let detail_json = match client
        .get_wbi_json(
            "https://api.bilibili.com/x/web-interface/wbi/view/detail",
            &[
                ("bvid".into(), bv_id.to_string()),
                ("platform".into(), "web".into()),
                ("page_no".into(), "1".into()),
                ("p".into(), "1".into()),
                ("need_operation_card".into(), "1".into()),
                ("web_rm_repeat".into(), "1".into()),
                ("need_elec".into(), "1".into()),
            ],
            true,
            &referer,
        )
        .await
    {
        Ok(val) if val.get("code").and_then(Value::as_i64) == Some(0) => val,
        _ => {
            let fallback_url =
                format!("https://api.bilibili.com/x/web-interface/view?bvid={bv_id}");
            client.get_json(&fallback_url, &referer).await?
        }
    };

    let view = detail_json
        .pointer("/data/View")
        .or_else(|| detail_json.get("data"))
        .ok_or_else(|| BiliError::Other(format!("Missing View object for {bv_id}")))?;

    let video_name = view
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(bv_id)
        .to_string();
    let brief = view
        .get("desc")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let author = view
        .pointer("/owner/name")
        .and_then(Value::as_str)
        .unwrap_or("Unknown")
        .to_string();
    let author_id = view
        .pointer("/owner/mid")
        .and_then(Value::as_u64)
        .map(|v| v.to_string())
        .unwrap_or_default();
    let video_preview = normalize_cover_url(view.get("pic").and_then(Value::as_str).unwrap_or(""));
    let ctime_ms = view.get("ctime").and_then(Value::as_i64).map(|s| s * 1000);
    let videos_cnt = view
        .get("videos")
        .and_then(Value::as_u64)
        .unwrap_or(pages.len() as u64);

    // Interactive video detection: videos > 1 while pagelist only returns root node
    if videos_cnt > 1 && pages.len() == 1 {
        if let Some(root_cid) = pages[0].get("cid").and_then(Value::as_u64) {
            if let Ok(story_clips) = fetch_interactive_clips(
                client,
                InteractiveVideoMeta {
                    bv_id,
                    root_cid,
                    av_title: &video_name,
                    preview: &video_preview,
                    author: &author,
                    author_id: &author_id,
                    ctime_ms,
                },
            )
            .await
            {
                if !story_clips.is_empty() {
                    return Ok(VideoInfo {
                        video_id: bv_id.to_string(),
                        parser_name: "InteractiveBVParser".to_string(),
                        video_name,
                        brief,
                        author,
                        author_id,
                        video_preview,
                        page: 1,
                        has_more: false,
                        clips: story_clips,
                    });
                }
            }
        }
    }

    // Query available qualities once for small multi-part videos
    let shared_qualities = if pages.len() <= 5 {
        if let Some(first_cid) = pages
            .first()
            .and_then(|p| p.get("cid"))
            .and_then(Value::as_u64)
        {
            fetch_accept_qualities(client, bv_id, first_cid)
                .await
                .unwrap_or_else(|_| default_quality_options())
        } else {
            default_quality_options()
        }
    } else {
        default_quality_options()
    };

    let mut clips = Vec::with_capacity(pages.len());
    for (idx, p) in pages.iter().enumerate() {
        let cid = p.get("cid").and_then(Value::as_u64).unwrap_or(0);
        let page_num = p
            .get("page")
            .and_then(Value::as_u64)
            .unwrap_or((idx + 1) as u64) as u32;
        let part_title = p
            .get("part")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&video_name)
            .to_string();
        let duration_sec = p.get("duration").and_then(Value::as_u64);

        clips.push(ClipInfo {
            av_id: bv_id.to_string(),
            cid,
            av_title: video_name.clone(),
            title: part_title,
            page: page_num,
            remark: (idx + 1) as u32,
            pic_preview: video_preview.clone(),
            up_name: author.clone(),
            up_id: author_id.clone(),
            list_name: None,
            list_owner_name: None,
            list_owner_id: None,
            fav_time_ms: None,
            ctime_ms,
            duration_sec,
            available_qualities: shared_qualities.clone(),
            links: BTreeMap::new(),
        });
    }

    Ok(VideoInfo {
        video_id: bv_id.to_string(),
        parser_name: "BVParser".to_string(),
        video_name,
        brief,
        author,
        author_id,
        video_preview,
        page: 1,
        has_more: false,
        clips,
    })
}

pub async fn fetch_accept_qualities(
    client: &BiliClient,
    bv_id: &str,
    cid: u64,
) -> Result<Vec<QualityOption>> {
    let referer = format!("https://www.bilibili.com/video/{bv_id}");
    let try_look = if client.has_login_cookie().await {
        ""
    } else {
        "&try_look=1"
    };
    let url = format!(
        "https://api.bilibili.com/x/player/playurl?cid={cid}&bvid={bv_id}&qn=127&type=&otype=json&fnver=0&fnval=4048&fourk=1{try_look}"
    );
    let json = client.get_json(&url, &referer).await?;
    let data = if json.get("code").and_then(Value::as_i64) == Some(0) {
        json.get("data").cloned()
    } else {
        let aid = bv_to_av(bv_id)?;
        let pgc_url = format!(
            "https://api.bilibili.com/pgc/player/web/playurl?fnval=4048&fnver=0&fourk=1&otype=json&avid={aid}&cid={cid}&qn=127"
        );
        let pgc_json = client.get_json(&pgc_url, &referer).await?;
        pgc_json.get("result").cloned()
    };

    let Some(obj) = data else {
        return Ok(default_quality_options());
    };
    let Some(arr) = obj.get("accept_quality").and_then(Value::as_array) else {
        return Ok(default_quality_options());
    };

    // Inspect the actual playable stream IDs returned for this session
    let mut playable_ids = std::collections::HashSet::new();
    if let Some(videos) = obj.pointer("/dash/video").and_then(Value::as_array) {
        for v in videos {
            if let Some(id) = v.get("id").and_then(Value::as_u64) {
                playable_ids.insert(id as u32);
            }
        }
    }
    let has_dash_probe = !playable_ids.is_empty();
    let returned_max_qn = obj.get("quality").and_then(Value::as_u64).map(|q| q as u32);

    let desc_arr = obj.get("accept_description").and_then(Value::as_array);
    let mut out = Vec::with_capacity(arr.len());
    for (idx, qn_val) in arr.iter().enumerate() {
        if let Some(qn) = qn_val.as_u64() {
            let qn = qn as u32;
            let label = desc_arr
                .and_then(|d| d.get(idx))
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| VideoQuality::description(qn).to_string());
            let available_now = if has_dash_probe {
                Some(playable_ids.contains(&qn))
            } else {
                returned_max_qn.map(|max_q| qn <= max_q)
            };
            out.push(QualityOption {
                qn,
                label,
                requirement: VideoQuality::requirement(qn),
                available_now,
            });
        }
    }
    if out.is_empty() {
        Ok(default_quality_options())
    } else {
        Ok(out)
    }
}

pub async fn resolve_subtitle(client: &BiliClient, bv_id: &str, cid: u64) -> Result<ResolvedMedia> {
    let referer = format!("https://www.bilibili.com/video/{bv_id}");
    let cfg = client.config_snapshot().await;
    let json = client
        .get_wbi_json(
            "https://api.bilibili.com/x/player/wbi/v2",
            &[
                ("bvid".into(), bv_id.to_string()),
                ("cid".into(), cid.to_string()),
                ("isGaiaAvoided".into(), "false".into()),
            ],
            true,
            &referer,
        )
        .await?;

    let subs = json
        .pointer("/data/subtitle/subtitles")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| {
            BiliError::NoSubtitle(format!(
                "No CC subtitles found for {bv_id} (cid={cid}); login may be required"
            ))
        })?;

    let chosen = subs
        .iter()
        .find(|s| s.get("lan").and_then(Value::as_str) == Some(cfg.cc_lang.as_str()))
        .unwrap_or(&subs[0]);

    let raw_url = chosen
        .get("subtitle_url")
        .and_then(Value::as_str)
        .ok_or_else(|| BiliError::NoSubtitle("Empty subtitle_url".into()))?;
    let lang = chosen
        .get("lan")
        .and_then(Value::as_str)
        .unwrap_or("zh-CN")
        .to_string();
    let url = if raw_url.starts_with("//") {
        format!("https:{raw_url}")
    } else {
        raw_url.to_string()
    };

    Ok(ResolvedMedia::Subtitle { url, lang })
}

pub async fn resolve_video_stream(
    client: &BiliClient,
    bv_id: &str,
    cid: u64,
    qn: u32,
    format: DownloadFormat,
    mode: DownloadMode,
) -> Result<ResolvedMedia> {
    resolve_video_stream_with_meta(client, bv_id, cid, qn, format, mode)
        .await
        .map(|r| r.media)
}

pub(crate) async fn resolve_video_stream_with_meta(
    client: &BiliClient,
    bv_id: &str,
    cid: u64,
    qn: u32,
    format: DownloadFormat,
    mode: DownloadMode,
) -> Result<crate::parsers::ResolvedMediaWithMeta> {
    resolve_video_stream_with_meta_and_policy(
        client,
        bv_id,
        cid,
        qn,
        format,
        mode,
        &StreamPolicy::desktop_default(),
    )
    .await
}

pub(crate) async fn resolve_video_stream_with_meta_and_policy(
    client: &BiliClient,
    bv_id: &str,
    cid: u64,
    qn: u32,
    format: DownloadFormat,
    mode: DownloadMode,
    policy: &StreamPolicy,
) -> Result<crate::parsers::ResolvedMediaWithMeta> {
    let referer = format!("https://www.bilibili.com/video/{bv_id}");
    let fnval = match format {
        DownloadFormat::Dash => "4048",
        DownloadFormat::Flv => "2",
        DownloadFormat::Mp4 => "1",
    };

    let mut params = vec![
        ("cid".into(), cid.to_string()),
        ("bvid".into(), bv_id.to_string()),
        ("qn".into(), qn.to_string()),
        ("otype".into(), "json".into()),
        ("fnver".into(), "0".into()),
        ("fnval".into(), fnval.to_string()),
        ("fourk".into(), "1".into()),
    ];
    if !client.has_login_cookie().await {
        params.push(("try_look".into(), "1".into()));
    }

    let json = client
        .get_wbi_json(
            "https://api.bilibili.com/x/player/wbi/playurl",
            &params,
            true,
            &referer,
        )
        .await?;

    let play_obj = if json.get("code").and_then(Value::as_i64) == Some(0)
        && json.get("data").is_some()
    {
        json["data"].clone()
    } else {
        // Fallback to PGC endpoint for Bangumi / Cinema videos
        let aid = bv_to_av(bv_id)?;
        let pgc_url = format!(
            "https://api.bilibili.com/pgc/player/web/playurl?fnver=0&fourk=1&otype=json&avid={aid}&cid={cid}&qn={qn}&fnval={fnval}"
        );
        let pgc = client.get_json(&pgc_url, &referer).await?;
        check_api_code(&pgc)?;
        pgc.get("result")
            .cloned()
            .ok_or_else(|| BiliError::Other("Missing result object in PGC playurl".into()))?
    };

    let cfg = client.config_snapshot().await;
    parse_playurl_payload_with_meta_and_policy(&play_obj, qn, mode, &cfg, bv_id, cid, policy)
}

/// Shared DASH + durl stream selector used by both regular video and Cheese parsers.
pub fn parse_playurl_payload(
    play_obj: &Value,
    qn: u32,
    mode: DownloadMode,
    cfg: &crate::config::AppConfig,
    bv_id: &str,
    cid: u64,
) -> Result<ResolvedMedia> {
    parse_playurl_payload_with_meta(play_obj, qn, mode, cfg, bv_id, cid).map(|r| r.media)
}

/// Public DASH + durl selector with an explicit platform stream policy.
pub fn parse_playurl_payload_with_policy(
    play_obj: &Value,
    qn: u32,
    mode: DownloadMode,
    cfg: &crate::config::AppConfig,
    bv_id: &str,
    cid: u64,
    policy: &StreamPolicy,
) -> Result<ResolvedMedia> {
    parse_playurl_payload_with_meta_and_policy(play_obj, qn, mode, cfg, bv_id, cid, policy)
        .map(|r| r.media)
}

pub(crate) fn parse_playurl_payload_with_meta(
    play_obj: &Value,
    qn: u32,
    mode: DownloadMode,
    cfg: &crate::config::AppConfig,
    bv_id: &str,
    cid: u64,
) -> Result<crate::parsers::ResolvedMediaWithMeta> {
    parse_playurl_payload_with_meta_and_policy(
        play_obj,
        qn,
        mode,
        cfg,
        bv_id,
        cid,
        &StreamPolicy::desktop_default(),
    )
}

pub(crate) fn parse_playurl_payload_with_meta_and_policy(
    play_obj: &Value,
    qn: u32,
    mode: DownloadMode,
    cfg: &crate::config::AppConfig,
    bv_id: &str,
    cid: u64,
    policy: &StreamPolicy,
) -> Result<crate::parsers::ResolvedMediaWithMeta> {
    let mut real_qn = play_obj
        .get("quality")
        .and_then(Value::as_u64)
        .unwrap_or(qn as u64) as u32;

    // Parse DASH streams when available and requested
    if let Some(dash) = play_obj.get("dash") {
        let mut video_urls = Vec::new();
        let mut audio_urls = Vec::new();
        let mut video_meta = crate::parsers::StreamTrackMeta::default();
        let mut audio_meta = crate::parsers::StreamTrackMeta::default();

        if mode != DownloadMode::AudioOnly {
            if let Some(videos) = dash.get("video").and_then(Value::as_array) {
                if !videos.is_empty() {
                    if real_qn != qn {
                        if let Some(first_qn) = videos[0].get("id").and_then(Value::as_u64) {
                            let first_qn = first_qn as u32;
                            if real_qn < first_qn {
                                real_qn = first_qn.min(qn);
                            }
                        }
                    }

                    let preferred_codecs: Vec<u32> = policy
                        .preferred_video_codecs
                        .clone()
                        .unwrap_or_else(|| cfg.video_codec_priority.clone());
                    let use_legacy_selection = policy.preferred_video_codecs.is_none()
                        && policy.disallowed_video_codecs.is_empty();

                    let selected = if use_legacy_selection {
                        let mut matching: Vec<&Value> = videos
                            .iter()
                            .filter(|v| v.get("id").and_then(Value::as_u64) == Some(real_qn as u64))
                            .collect();
                        if matching.is_empty() {
                            matching.push(&videos[0]);
                            real_qn = videos[0]
                                .get("id")
                                .and_then(Value::as_u64)
                                .unwrap_or(real_qn as u64)
                                as u32;
                        }
                        select_by_codec(&matching, &preferred_codecs)
                    } else {
                        let allowed: Vec<&Value> = videos
                            .iter()
                            .filter(|v| {
                                !is_video_codec_disallowed(v, &policy.disallowed_video_codecs)
                            })
                            .collect();
                        if allowed.is_empty() {
                            return Err(BiliError::Other(format!(
                                "No compatible video codec available for {bv_id} cid={cid}: all DASH video streams use disallowed codecs {:?}",
                                policy.disallowed_video_codecs
                            )));
                        }
                        // Never silently upgrade above the user's requested quality ceiling.
                        let ceiling_qn = if qn > 0 { qn } else { u32::MAX };
                        if real_qn > ceiling_qn {
                            real_qn = ceiling_qn;
                        }
                        let mut matching: Vec<&Value> = allowed
                            .iter()
                            .copied()
                            .filter(|v| v.get("id").and_then(Value::as_u64) == Some(real_qn as u64))
                            .collect();
                        if matching.is_empty() {
                            // Current quality is missing or only has disallowed codecs:
                            // downgrade to the highest compatible quality at or below the ceiling.
                            let best_qn = allowed
                                .iter()
                                .filter_map(|v| {
                                    v.get("id").and_then(Value::as_u64).map(|id| id as u32)
                                })
                                .filter(|id| *id <= ceiling_qn)
                                .max()
                                .ok_or_else(|| {
                                    let best_higher = allowed
                                        .iter()
                                        .filter_map(|v| {
                                            v.get("id").and_then(Value::as_u64).map(|id| id as u32)
                                        })
                                        .max()
                                        .unwrap_or(real_qn);
                                    BiliError::Other(format!(
                                        "所选画质 ({qn}) 及以下暂无兼容编码流，可用更高画质为 {best_higher}，请手动调整清晰度后重试"
                                    ))
                                })?;
                            real_qn = best_qn;
                            matching = allowed
                                .iter()
                                .copied()
                                .filter(|v| {
                                    v.get("id").and_then(Value::as_u64) == Some(best_qn as u64)
                                })
                                .collect();
                        }
                        select_by_codec(&matching, &preferred_codecs)
                    };
                    video_urls = extract_stream_urls(selected);
                    video_meta = extract_track_meta(selected);
                }
            }
        }

        if mode != DownloadMode::VideoOnly {
            let mut all_audios: Vec<&Value> = Vec::new();
            let mut raw_audio_present = false;
            if let Some(audios) = dash.get("audio").and_then(Value::as_array) {
                if !audios.is_empty() {
                    raw_audio_present = true;
                }
                all_audios.extend(audios.iter());
            }
            if let Some(dolby_audios) = dash.pointer("/dolby/audio").and_then(Value::as_array) {
                if !dolby_audios.is_empty() {
                    raw_audio_present = true;
                }
                all_audios.extend(dolby_audios.iter());
            }
            if let Some(flac_audio) = dash.pointer("/flac/audio") {
                if flac_audio.is_object() {
                    raw_audio_present = true;
                    all_audios.push(flac_audio);
                }
            }
            let has_video_track = !video_urls.is_empty();
            if raw_audio_present && has_video_track && !policy.disallowed_mux_audio_ids.is_empty() {
                all_audios
                    .retain(|item| !is_audio_id_disallowed(item, &policy.disallowed_mux_audio_ids));
            }
            if !all_audios.is_empty() {
                let preferred_audio: Vec<i32> = policy
                    .preferred_audio_ids
                    .clone()
                    .unwrap_or_else(|| cfg.audio_quality_priority.clone());
                let selected_audio = select_by_audio_id(&all_audios, &preferred_audio);
                audio_urls = extract_stream_urls(selected_audio);
                audio_meta = extract_track_meta(selected_audio);
            } else if mode == DownloadMode::All && has_video_track && raw_audio_present {
                // Bilibili DASH audio tracks are shared across all video qualities, so if every
                // source audio track was rejected by the platform mux policy there is no
                // compatible (video quality, audio track) combination to fall back to.
                return Err(BiliError::Other(
                    "当前视频仅提供当前平台原生封装不支持的音轨格式（如杜比/FLAC），已中止以避免生成无声视频；如需纯画面请切换为「仅视频」模式".into(),
                ));
            }
        }

        if !video_urls.is_empty() || !audio_urls.is_empty() {
            return Ok(crate::parsers::ResolvedMediaWithMeta {
                media: ResolvedMedia::Dash {
                    video_urls,
                    audio_urls,
                    real_qn,
                },
                video_meta,
                audio_meta,
            });
        }
    }

    // Fallback to durl (FLV or progressive MP4)
    if let Some(durl) = play_obj.get("durl").and_then(Value::as_array) {
        let urls: Vec<String> = durl
            .iter()
            .filter_map(|item| {
                item.get("url")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .collect();
        if !urls.is_empty() {
            let ext = if urls[0].contains(".flv") {
                ".flv".to_string()
            } else {
                ".mp4".to_string()
            };
            return Ok(crate::parsers::ResolvedMediaWithMeta {
                media: ResolvedMedia::Direct {
                    urls,
                    extension: ext.clone(),
                    real_qn,
                },
                video_meta: crate::parsers::StreamTrackMeta {
                    track_id: Some(real_qn.to_string()),
                    codec: Some(ext.trim_start_matches('.').to_string()),
                },
                audio_meta: crate::parsers::StreamTrackMeta::default(),
            });
        }
    }

    Err(BiliError::Other(format!(
        "No downloadable DASH or durl streams returned for {bv_id} cid={cid}"
    )))
}

fn extract_track_meta(stream: &Value) -> crate::parsers::StreamTrackMeta {
    let track_id = stream.get("id").and_then(|v| {
        v.as_u64()
            .map(|n| n.to_string())
            .or_else(|| v.as_i64().map(|n| n.to_string()))
            .or_else(|| v.as_str().map(ToString::to_string))
    });
    let codec = stream
        .get("codecid")
        .and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(ToString::to_string))
        })
        .or_else(|| {
            stream
                .get("codecs")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        });
    crate::parsers::StreamTrackMeta { track_id, codec }
}

struct InteractiveVideoMeta<'a> {
    bv_id: &'a str,
    root_cid: u64,
    av_title: &'a str,
    preview: &'a str,
    author: &'a str,
    author_id: &'a str,
    ctime_ms: Option<i64>,
}

async fn fetch_interactive_clips(
    client: &BiliClient,
    meta: InteractiveVideoMeta<'_>,
) -> Result<Vec<ClipInfo>> {
    let InteractiveVideoMeta {
        bv_id,
        root_cid,
        av_title,
        preview,
        author,
        author_id,
        ctime_ms,
    } = meta;
    let aid = bv_to_av(bv_id)?;
    let referer = format!("https://www.bilibili.com/video/{bv_id}");
    let v2 = client
        .get_wbi_json(
            "https://api.bilibili.com/x/player/wbi/v2",
            &[
                ("aid".into(), aid.to_string()),
                ("cid".into(), root_cid.to_string()),
                ("isGaiaAvoided".into(), "false".into()),
            ],
            true,
            &referer,
        )
        .await?;
    let graph_version = v2
        .pointer("/data/interaction/graph_version")
        .and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(ToString::to_string))
        })
        .ok_or_else(|| BiliError::Other("Not an interactive video".into()))?;

    let mut visited_cids = std::collections::HashSet::new();
    let mut queue = std::collections::VecDeque::new();
    let mut nodes: Vec<(u64, String)> = Vec::new();
    queue.push_back((String::new(), root_cid, "起始".to_string()));

    // Bounded BFS (max 64 nodes to prevent infinite loops or rate limiting)
    while let Some((edge_id, cid, label)) = queue.pop_front() {
        if nodes.len() >= 64 {
            break;
        }
        if visited_cids.insert(cid) {
            nodes.push((cid, label));
        }
        let edge_url = format!(
            "https://api.bilibili.com/x/stein/edgeinfo_v2?bvid={bv_id}&edge_id={edge_id}&graph_version={graph_version}&platform=pc&portal=0&screen=0"
        );
        let Ok(edge_json) = client.get_json(&edge_url, &referer).await else {
            continue;
        };
        if let Some(questions) = edge_json
            .pointer("/data/edges/questions")
            .and_then(Value::as_array)
        {
            if let Some(choices) = questions
                .first()
                .and_then(|q| q.get("choices"))
                .and_then(Value::as_array)
            {
                for choice in choices {
                    let next_cid = choice.get("cid").and_then(Value::as_u64).unwrap_or(0);
                    let next_edge = choice
                        .get("id")
                        .and_then(Value::as_u64)
                        .map(|n| n.to_string())
                        .unwrap_or_default();
                    let opt = choice
                        .get("option")
                        .and_then(Value::as_str)
                        .unwrap_or("分支")
                        .to_string();
                    if next_cid > 0 && !visited_cids.contains(&next_cid) {
                        queue.push_back((next_edge, next_cid, opt));
                    }
                }
            }
        }
    }

    let qualities = default_quality_options();
    let clips = nodes
        .into_iter()
        .enumerate()
        .map(|(idx, (cid, opt))| ClipInfo {
            av_id: bv_id.to_string(),
            cid,
            av_title: av_title.to_string(),
            title: format!("{}-{}", idx + 1, opt),
            page: (idx + 1) as u32,
            remark: (idx + 1) as u32,
            pic_preview: preview.to_string(),
            up_name: author.to_string(),
            up_id: author_id.to_string(),
            list_name: None,
            list_owner_name: None,
            list_owner_id: None,
            fav_time_ms: None,
            ctime_ms,
            duration_sec: None,
            available_qualities: qualities.clone(),
            links: BTreeMap::new(),
        })
        .collect();
    Ok(clips)
}

fn select_by_codec<'a>(candidates: &[&'a Value], priorities: &[u32]) -> &'a Value {
    for &codec_id in priorities {
        if let Some(v) = candidates
            .iter()
            .find(|item| item.get("codecid").and_then(Value::as_u64) == Some(codec_id as u64))
        {
            return v;
        }
    }
    candidates[0]
}

fn is_video_codec_disallowed(stream: &Value, disallowed: &[u32]) -> bool {
    if disallowed.is_empty() {
        return false;
    }
    stream
        .get("codecid")
        .and_then(Value::as_u64)
        .map(|codec| disallowed.contains(&(codec as u32)))
        .unwrap_or(false)
}

fn is_audio_id_disallowed(stream: &Value, disallowed: &[i32]) -> bool {
    if disallowed.is_empty() {
        return false;
    }
    stream
        .get("id")
        .and_then(Value::as_i64)
        .map(|id| disallowed.contains(&(id as i32)))
        .unwrap_or(false)
}

fn select_by_audio_id<'a>(candidates: &[&'a Value], priorities: &[i32]) -> &'a Value {
    for &prio in priorities {
        if prio == -1 {
            return candidates[0];
        }
        if let Some(v) = candidates
            .iter()
            .find(|item| item.get("id").and_then(Value::as_i64) == Some(prio as i64))
        {
            return v;
        }
    }
    candidates[0]
}

fn extract_stream_urls(stream: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    if let Some(base) = stream
        .get("base_url")
        .or_else(|| stream.get("baseUrl"))
        .and_then(Value::as_str)
    {
        if !base.is_empty() {
            urls.push(base.to_string());
        }
    }
    if let Some(backups) = stream
        .get("backup_url")
        .or_else(|| stream.get("backupUrl"))
        .and_then(Value::as_array)
    {
        for item in backups {
            if let Some(u) = item.as_str() {
                if !u.is_empty() && !urls.iter().any(|existing| existing == u) {
                    urls.push(u.to_string());
                }
            }
        }
    }
    // Prefer Bilibili mirror nodes (accept open Range) over Akamai edge nodes (require bounded Range)
    urls.sort_by_key(|u| {
        if u.contains("akamaized.net") {
            1u8
        } else {
            0u8
        }
    });
    urls
}

pub fn normalize_cover_url(raw: &str) -> String {
    if raw.starts_with("//") {
        format!("https:{raw}")
    } else if raw.starts_with("http://") {
        raw.replacen("http://", "https://", 1)
    } else {
        raw.to_string()
    }
}

pub fn check_api_code(json: &Value) -> Result<()> {
    let code = json.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        let message = json
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Bilibili API returned an error")
            .to_string();
        return Err(BiliError::Api { code, message });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use serde_json::json;

    #[test]
    fn extracts_bv_and_av_from_urls() {
        assert_eq!(
            extract_bv_or_av("https://www.bilibili.com/video/BV1Yx411w777?p=2").unwrap(),
            Some("BV1Yx411w777".to_string())
        );
        assert_eq!(
            extract_bv_or_av("https://www.bilibili.com/video/av250000").unwrap(),
            Some("BV1Yx411w777".to_string())
        );
    }

    #[test]
    fn android_policy_prefers_avc_or_hevc_over_av1_at_same_quality() {
        let cfg = AppConfig::default();
        let policy = StreamPolicy::android_media_muxer();

        let payload = json!({
            "quality": 80,
            "dash": {
                "video": [
                    { "id": 80, "codecid": 13, "baseUrl": "https://cdn.example/av1.m4s" },
                    { "id": 80, "codecid": 12, "baseUrl": "https://cdn.example/hevc.m4s" },
                    { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/avc.m4s" }
                ]
            }
        });
        match parse_playurl_payload_with_policy(
            &payload,
            80,
            DownloadMode::VideoOnly,
            &cfg,
            "BV1Test",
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
                assert_eq!(video_urls, vec!["https://cdn.example/avc.m4s"]);
                assert_eq!(real_qn, 80);
            }
            other => panic!("expected Dash, got {other:?}"),
        }

        // Without AVC, HEVC is preferred over AV1 at the same quality.
        let payload_hevc = json!({
            "quality": 80,
            "dash": {
                "video": [
                    { "id": 80, "codecid": 13, "baseUrl": "https://cdn.example/av1.m4s" },
                    { "id": 80, "codecid": 12, "baseUrl": "https://cdn.example/hevc.m4s" }
                ]
            }
        });
        match parse_playurl_payload_with_policy(
            &payload_hevc,
            80,
            DownloadMode::VideoOnly,
            &cfg,
            "BV1Test",
            1,
            &policy,
        )
        .unwrap()
        {
            ResolvedMedia::Dash { video_urls, .. } => {
                assert_eq!(video_urls, vec!["https://cdn.example/hevc.m4s"]);
            }
            other => panic!("expected Dash, got {other:?}"),
        }
    }

    #[test]
    fn android_policy_downgrades_from_av1_only_quality_to_compatible_quality() {
        let cfg = AppConfig::default();
        let policy = StreamPolicy::android_media_muxer();
        let payload = json!({
            "quality": 120,
            "dash": {
                "video": [
                    { "id": 120, "codecid": 13, "baseUrl": "https://cdn.example/av1-4k.m4s" },
                    { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/avc-1080.m4s" },
                    { "id": 64, "codecid": 12, "baseUrl": "https://cdn.example/hevc-720.m4s" }
                ]
            }
        });
        match parse_playurl_payload_with_policy(
            &payload,
            120,
            DownloadMode::VideoOnly,
            &cfg,
            "BV1Test",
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
                assert_eq!(real_qn, 80, "must downgrade to highest compatible quality");
                assert_eq!(video_urls, vec!["https://cdn.example/avc-1080.m4s"]);
            }
            other => panic!("expected Dash, got {other:?}"),
        }

        // All streams disallowed -> clear error instead of selecting AV1.
        let only_av1 = json!({
            "quality": 120,
            "dash": {
                "video": [
                    { "id": 120, "codecid": 13, "baseUrl": "https://cdn.example/av1-4k.m4s" }
                ]
            }
        });
        let err = parse_playurl_payload_with_policy(
            &only_av1,
            120,
            DownloadMode::VideoOnly,
            &cfg,
            "BV1Test",
            1,
            &policy,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("No compatible video codec"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn android_policy_skips_flac_and_dolby_when_muxing_video() {
        let cfg = AppConfig::default();
        let policy = StreamPolicy::android_media_muxer();
        let payload = json!({
            "quality": 80,
            "dash": {
                "video": [
                    { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/v80.m4s" }
                ],
                "audio": [
                    { "id": 30250, "baseUrl": "https://cdn.example/dolby.m4s" },
                    { "id": 30216, "baseUrl": "https://cdn.example/aac64.m4s" },
                    { "id": 30280, "baseUrl": "https://cdn.example/aac320.m4s" }
                ],
                "flac": {
                    "audio": { "id": 30251, "baseUrl": "https://cdn.example/flac.m4s" }
                }
            }
        });
        match parse_playurl_payload_with_policy(
            &payload,
            80,
            DownloadMode::All,
            &cfg,
            "BV1Test",
            1,
            &policy,
        )
        .unwrap()
        {
            ResolvedMedia::Dash { audio_urls, .. } => {
                assert_eq!(audio_urls, vec!["https://cdn.example/aac320.m4s"]);
            }
            other => panic!("expected Dash, got {other:?}"),
        }

        // Pure audio fallback may still use FLAC/Dolby when no AAC is available.
        let flac_only = json!({
            "quality": 80,
            "dash": {
                "audio": [
                    { "id": 30251, "baseUrl": "https://cdn.example/flac.m4s" }
                ],
                "flac": {
                    "audio": { "id": 30251, "baseUrl": "https://cdn.example/flac.m4s" }
                }
            }
        });
        match parse_playurl_payload_with_policy(
            &flac_only,
            80,
            DownloadMode::AudioOnly,
            &cfg,
            "BV1Test",
            1,
            &policy,
        )
        .unwrap()
        {
            ResolvedMedia::Dash { audio_urls, .. } => {
                assert_eq!(audio_urls, vec!["https://cdn.example/flac.m4s"]);
            }
            other => panic!("expected Dash, got {other:?}"),
        }
    }

    #[test]
    fn android_all_mode_rejects_dolby_only_audio_instead_of_silent_video() {
        let cfg = AppConfig::default();
        let policy = StreamPolicy::android_media_muxer();
        let dolby_in_audio = json!({
            "quality": 80,
            "dash": {
                "video": [
                    { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/v80.m4s" }
                ],
                "audio": [
                    { "id": 30250, "baseUrl": "https://cdn.example/dolby.m4s" }
                ]
            }
        });
        let err = parse_playurl_payload_with_policy(
            &dolby_in_audio,
            80,
            DownloadMode::All,
            &cfg,
            "BV1Test",
            1,
            &policy,
        )
        .expect_err("All mode must not return a silent video for a dolby-only source");
        let msg = err.to_string();
        assert!(
            msg.contains("避免生成无声视频") && msg.contains("仅视频"),
            "unexpected error: {msg}"
        );

        let dolby_section_only = json!({
            "quality": 80,
            "dash": {
                "video": [
                    { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/v80.m4s" }
                ],
                "dolby": {
                    "audio": [
                        { "id": 30250, "baseUrl": "https://cdn.example/dolby.m4s" }
                    ]
                }
            }
        });
        let err = parse_playurl_payload_with_policy(
            &dolby_section_only,
            80,
            DownloadMode::All,
            &cfg,
            "BV1Test",
            1,
            &policy,
        )
        .expect_err("All mode must reject dolby audio from dash.dolby.audio");
        assert!(
            err.to_string().contains("避免生成无声视频"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn android_all_mode_rejects_flac_only_audio_instead_of_silent_video() {
        let cfg = AppConfig::default();
        let policy = StreamPolicy::android_media_muxer();
        let flac_only = json!({
            "quality": 80,
            "dash": {
                "video": [
                    { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/v80.m4s" }
                ],
                "audio": [
                    { "id": 30251, "baseUrl": "https://cdn.example/flac.m4s" }
                ],
                "flac": {
                    "audio": { "id": 30251, "baseUrl": "https://cdn.example/flac.m4s" }
                }
            }
        });
        let err = parse_playurl_payload_with_policy(
            &flac_only,
            80,
            DownloadMode::All,
            &cfg,
            "BV1Test",
            1,
            &policy,
        )
        .expect_err("All mode must not return a silent video for a flac-only source");
        assert!(
            err.to_string().contains("避免生成无声视频"),
            "unexpected error: {err}"
        );

        let flac_section_only = json!({
            "quality": 80,
            "dash": {
                "video": [
                    { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/v80.m4s" }
                ],
                "flac": {
                    "audio": { "id": 30251, "baseUrl": "https://cdn.example/flac.m4s" }
                }
            }
        });
        let err = parse_playurl_payload_with_policy(
            &flac_section_only,
            80,
            DownloadMode::All,
            &cfg,
            "BV1Test",
            1,
            &policy,
        )
        .expect_err("All mode must reject flac audio from dash.flac.audio");
        assert!(
            err.to_string().contains("避免生成无声视频"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn android_all_mode_selects_aac_when_mixed_with_dolby() {
        let cfg = AppConfig::default();
        let policy = StreamPolicy::android_media_muxer();
        let payload = json!({
            "quality": 80,
            "dash": {
                "video": [
                    { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/v80.m4s" }
                ],
                "audio": [
                    { "id": 30250, "baseUrl": "https://cdn.example/dolby.m4s" },
                    { "id": 30216, "baseUrl": "https://cdn.example/aac64.m4s" },
                    { "id": 30280, "baseUrl": "https://cdn.example/aac320.m4s" }
                ]
            }
        });
        match parse_playurl_payload_with_policy(
            &payload,
            80,
            DownloadMode::All,
            &cfg,
            "BV1Test",
            1,
            &policy,
        )
        .unwrap()
        {
            ResolvedMedia::Dash {
                video_urls,
                audio_urls,
                ..
            } => {
                assert_eq!(video_urls, vec!["https://cdn.example/v80.m4s"]);
                assert_eq!(audio_urls, vec!["https://cdn.example/aac320.m4s"]);
            }
            other => panic!("expected Dash, got {other:?}"),
        }
    }

    #[test]
    fn all_mode_allows_true_silent_source() {
        let cfg = AppConfig::default();
        let policy = StreamPolicy::android_media_muxer();
        let no_audio_field = json!({
            "quality": 80,
            "dash": {
                "video": [
                    { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/v80.m4s" }
                ]
            }
        });
        let empty_audio = json!({
            "quality": 80,
            "dash": {
                "video": [
                    { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/v80.m4s" }
                ],
                "audio": []
            }
        });
        for payload in [no_audio_field, empty_audio] {
            match parse_playurl_payload_with_policy(
                &payload,
                80,
                DownloadMode::All,
                &cfg,
                "BV1Test",
                1,
                &policy,
            )
            .unwrap()
            {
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
        }
    }

    #[test]
    fn video_only_allows_dolby_only_source() {
        let cfg = AppConfig::default();
        let policy = StreamPolicy::android_media_muxer();
        let payload = json!({
            "quality": 80,
            "dash": {
                "video": [
                    { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/v80.m4s" }
                ],
                "audio": [
                    { "id": 30250, "baseUrl": "https://cdn.example/dolby.m4s" }
                ]
            }
        });
        match parse_playurl_payload_with_policy(
            &payload,
            80,
            DownloadMode::VideoOnly,
            &cfg,
            "BV1Test",
            1,
            &policy,
        )
        .unwrap()
        {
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
    }

    #[test]
    fn android_policy_downgrade_never_exceeds_requested_quality() {
        let cfg = AppConfig::default();
        let policy = StreamPolicy::android_media_muxer();
        let payload = json!({
            "quality": 64,
            "dash": {
                "video": [
                    { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/avc-80.m4s" },
                    { "id": 64, "codecid": 13, "baseUrl": "https://cdn.example/av1-64.m4s" },
                    { "id": 32, "codecid": 7, "baseUrl": "https://cdn.example/avc-32.m4s" }
                ]
            }
        });
        match parse_playurl_payload_with_policy(
            &payload,
            64,
            DownloadMode::VideoOnly,
            &cfg,
            "BV1Test",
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
                assert_eq!(
                    real_qn, 32,
                    "must downgrade at or below the requested ceiling"
                );
                assert_eq!(video_urls, vec!["https://cdn.example/avc-32.m4s"]);
            }
            other => panic!("expected Dash, got {other:?}"),
        }
    }

    #[test]
    fn android_policy_errors_when_only_higher_compatible_quality_exists() {
        let cfg = AppConfig::default();
        let policy = StreamPolicy::android_media_muxer();
        let payload = json!({
            "quality": 32,
            "dash": {
                "video": [
                    { "id": 32, "codecid": 13, "baseUrl": "https://cdn.example/av1-32.m4s" },
                    { "id": 80, "codecid": 7, "baseUrl": "https://cdn.example/avc-80.m4s" }
                ]
            }
        });
        let err = parse_playurl_payload_with_policy(
            &payload,
            32,
            DownloadMode::VideoOnly,
            &cfg,
            "BV1Test",
            1,
            &policy,
        )
        .expect_err("must not silently upgrade to a higher quality");
        let msg = err.to_string();
        assert!(
            msg.contains("所选画质 (32) 及以下暂无兼容编码流")
                && msg.contains("可用更高画质为 80")
                && msg.contains("请手动调整清晰度后重试"),
            "unexpected error: {msg}"
        );
    }
}
