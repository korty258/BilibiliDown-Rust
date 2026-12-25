use crate::client::BiliClient;
use crate::error::{BiliError, Result};
use crate::model::{ClipInfo, QualityOption, VideoInfo};
use crate::parsers::video::normalize_cover_url;
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;

pub fn extract_opus_id(input: &str) -> Option<String> {
    static RE_OPUS: OnceLock<Regex> = OnceLock::new();
    static RE_T: OnceLock<Regex> = OnceLock::new();

    if let Some(c) = RE_OPUS
        .get_or_init(|| Regex::new(r"\.bilibili\.com/opus/([0-9]+)").unwrap())
        .captures(input)
    {
        return Some(c[1].to_string());
    }
    if let Some(c) = RE_T
        .get_or_init(|| Regex::new(r"t\.bilibili\.com/([0-9]+)").unwrap())
        .captures(input)
    {
        return Some(c[1].to_string());
    }
    None
}

pub fn extract_cv_id(input: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:\.bilibili\.com/read/(?:mobile\?id=|cv)|\bcv)([0-9]+)").unwrap()
    })
    .captures(input)
    .map(|c| c[1].to_string())
}

pub async fn parse_opus(client: &BiliClient, opus_id: &str) -> Result<VideoInfo> {
    let url = format!("https://www.bilibili.com/opus/{opus_id}");
    parse_initial_state_pictures(client, &url, &format!("opus{opus_id}"), "OpusPictureParser").await
}

pub async fn parse_cv(client: &BiliClient, cv_id: &str) -> Result<VideoInfo> {
    let url = format!("https://www.bilibili.com/read/cv{cv_id}");
    parse_initial_state_pictures(client, &url, &format!("cv{cv_id}"), "CVPictureParser").await
}

fn extract_initial_state_json(html: &str, page_url: &str) -> Result<Value> {
    let marker = "window.__INITIAL_STATE__=";
    let start = html.find(marker).ok_or_else(|| {
        BiliError::Other(format!("Could not locate __INITIAL_STATE__ on {page_url}"))
    })? + marker.len();
    let rest = html[start..].trim_start();
    let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
    stream
        .next()
        .transpose()?
        .ok_or_else(|| BiliError::Other("Could not parse __INITIAL_STATE__ JSON object".into()))
}

async fn parse_initial_state_pictures(
    client: &BiliClient,
    page_url: &str,
    id_str: &str,
    parser_name: &str,
) -> Result<VideoInfo> {
    let html = client
        .get_text(page_url, "https://www.bilibili.com/")
        .await?;
    let state = extract_initial_state_json(&html, page_url)?;

    // Handle opus redirecting to cv article
    if let Some(cvid) = state
        .get("cvid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if !id_str.starts_with("cv") {
            return Box::pin(parse_cv(client, cvid)).await;
        }
    }

    let detail = state.get("detail").ok_or_else(|| {
        BiliError::Other(format!("Missing detail in __INITIAL_STATE__ for {id_str}"))
    })?;
    let modules = detail
        .get("modules")
        .and_then(Value::as_array)
        .ok_or_else(|| BiliError::Other("Missing modules array in opus/cv".into()))?;

    let mut author = "UP主".to_string();
    let mut author_id = String::new();
    let mut ctime_ms = None;
    let mut title = String::new();
    let mut brief = String::new();
    let mut pic_urls: Vec<String> = Vec::new();

    for module in modules {
        let mtype = module
            .get("module_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        match mtype {
            "MODULE_TYPE_AUTHOR" => {
                if let Some(a) = module.get("module_author") {
                    if let Some(n) = a.get("name").and_then(Value::as_str) {
                        author = n.to_string();
                    }
                    if let Some(mid) = a.get("mid").and_then(Value::as_u64) {
                        author_id = mid.to_string();
                    }
                    ctime_ms = a.get("pub_ts").and_then(Value::as_i64).map(|s| s * 1000);
                }
            }
            "MODULE_TYPE_TITLE" => {
                if let Some(t) = module.pointer("/module_title/text").and_then(Value::as_str) {
                    title = t.to_string();
                }
            }
            "MODULE_TYPE_TOP" => {
                if let Some(pics) = module
                    .pointer("/module_top/display/album/pics")
                    .and_then(Value::as_array)
                {
                    for p in pics {
                        if let Some(u) = p.get("url").and_then(Value::as_str) {
                            pic_urls.push(normalize_cover_url(u));
                        }
                    }
                }
            }
            "MODULE_TYPE_CONTENT" => {
                if let Some(paras) = module
                    .pointer("/module_content/paragraphs")
                    .and_then(Value::as_array)
                {
                    for para in paras {
                        let ptype = para.get("para_type").and_then(Value::as_i64).unwrap_or(0);
                        if ptype == 1 && brief.is_empty() {
                            if let Some(nodes) =
                                para.pointer("/text/nodes").and_then(Value::as_array)
                            {
                                for node in nodes {
                                    if let Some(words) =
                                        node.pointer("/word/words").and_then(Value::as_str)
                                    {
                                        let trimmed = words.trim();
                                        if !trimmed.is_empty() {
                                            brief = trimmed.to_string();
                                            break;
                                        }
                                    }
                                }
                            }
                        } else if ptype == 2 {
                            if let Some(pics) = para.pointer("/pic/pics").and_then(Value::as_array)
                            {
                                for p in pics {
                                    if let Some(u) = p.get("url").and_then(Value::as_str) {
                                        pic_urls.push(normalize_cover_url(u));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if title.is_empty() {
        title = if !brief.is_empty() {
            brief.chars().take(24).collect()
        } else {
            id_str.to_string()
        };
    }

    let preview = pic_urls.first().cloned().unwrap_or_default();
    let pic_quality = vec![QualityOption {
        qn: 0,
        label: "原图".to_string(),
        requirement: crate::model::QualityRequirement::Guest,
        available_now: Some(true),
    }];

    let mut clips = Vec::with_capacity(pic_urls.len());
    for (idx, url) in pic_urls.into_iter().enumerate() {
        let mut links = BTreeMap::new();
        links.insert(0u32, url.clone());
        clips.push(ClipInfo {
            av_id: id_str.to_string(),
            cid: (idx + 1) as u64,
            av_title: title.clone(),
            title: format!("图片 {}", idx + 1),
            page: (idx + 1) as u32,
            remark: (idx + 1) as u32,
            pic_preview: url,
            up_name: author.clone(),
            up_id: author_id.clone(),
            list_name: None,
            list_owner_name: None,
            list_owner_id: None,
            fav_time_ms: None,
            ctime_ms,
            duration_sec: None,
            available_qualities: pic_quality.clone(),
            links,
        });
    }

    Ok(VideoInfo {
        video_id: id_str.to_string(),
        parser_name: parser_name.to_string(),
        video_name: title,
        brief,
        author,
        author_id,
        video_preview: preview,
        page: 1,
        has_more: false,
        clips,
    })
}
