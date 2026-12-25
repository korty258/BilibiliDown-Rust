use crate::config::AppConfig;
use crate::convert::bv_to_av;
use crate::model::ClipInfo;
use chrono::{DateTime, Local, TimeZone};
use regex::Regex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

fn token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"avId|numAvId|pAv\d?|pDisplay\d?|qn|avTitle|clipTitle|UpName|UpId|listName|listOwnerName|listOwnerId|favTime|cTime|\((?P<if0>[:!])(?P<cond0>[^ ]+) (?P<fmt0>[^)]*)\)|\[(?P<if1>[:!])(?P<cond1>[^ ]+) (?P<fmt1>[^\]]*)\]",
        )
        .expect("valid naming regex")
    })
}

fn sanitize_segment(s: &str) -> String {
    s.replace(['/', '\\'], "_")
}

fn sanitize_filename_chars(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '|' | ':' | '*' | '?' | '<' | '>' | '"' | '$') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn sanitize_path_component(seg: &str) -> String {
    let cleaned = sanitize_filename_chars(seg);
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    let truncated: String = trimmed.chars().take(180).collect();
    let final_str = truncated.trim().trim_end_matches(['.', ' ']);
    if final_str.is_empty() {
        return "_".to_string();
    }
    if is_windows_reserved_name(final_str) {
        format!("_{final_str}")
    } else {
        final_str.to_string()
    }
}

fn format_padded_number(raw: &str, expect_len_str: &str) -> String {
    if expect_len_str.is_empty() {
        return raw.to_string();
    }
    if let Ok(expect_len) = expect_len_str.parse::<usize>() {
        if expect_len > raw.len() {
            return format!("{}{}", "0".repeat(expect_len - raw.len()), raw);
        }
    }
    raw.to_string()
}

fn format_timestamp_ms(ms: i64, fmt: &str) -> Option<String> {
    if ms <= 0 {
        return None;
    }
    let dt: DateTime<Local> = Local.timestamp_millis_opt(ms).single()?;
    Some(dt.format(fmt).to_string())
}

/// Build the relative formatted path (without file extension) for a clip,
/// faithfully matching Java `CmdUtil.genFormatedName`.
pub fn format_clip_name(clip: &ClipInfo, real_qn: u32, config: &AppConfig) -> String {
    let mut params: HashMap<&str, String> = HashMap::new();
    params.insert("avId", clip.av_id.clone());
    params.insert("pAv", clip.page.to_string());
    params.insert("pDisplay", clip.remark.to_string());
    params.insert("qn", real_qn.to_string());

    let av_title = sanitize_segment(&clip.av_title);
    let clip_title = sanitize_segment(&clip.title);
    params.insert("avTitle", av_title.clone());
    if !(config.clip_title_allow_null && av_title == clip_title) && !clip_title.is_empty() {
        params.insert("clipTitle", clip_title);
    }

    if let Some(ref v) = clip.list_name {
        if !v.is_empty() {
            params.insert("listName", sanitize_segment(v));
        }
    }
    if let Some(ref v) = clip.list_owner_name {
        if !v.is_empty() {
            params.insert("listOwnerName", sanitize_segment(v));
        }
    }
    if let Some(ref v) = clip.list_owner_id {
        if !v.is_empty() {
            params.insert("listOwnerId", v.clone());
        }
    }
    params.insert("UpName", sanitize_segment(&clip.up_name));
    params.insert("UpId", clip.up_id.clone());

    if let Some(ms) = clip.fav_time_ms {
        if let Some(formatted) = format_timestamp_ms(ms, &config.fav_time_format) {
            params.insert("favTime", formatted);
        }
    }
    if let Some(ms) = clip.ctime_ms {
        if let Some(formatted) = format_timestamp_ms(ms, &config.ctime_format) {
            params.insert("cTime", formatted);
        }
    }

    render_template(&params, &config.name_format)
}

fn render_template(params: &HashMap<&str, String>, template: &str) -> String {
    let re = token_regex();
    let mut out = String::with_capacity(template.len() * 2);
    let mut last = 0usize;

    for caps in re.captures_iter(template) {
        let m = caps.get(0).unwrap();
        out.push_str(&template[last..m.start()]);

        if let Some((op, cond, sub_fmt)) = caps
            .name("if0")
            .map(|o| {
                (
                    o.as_str(),
                    caps.name("cond0").unwrap().as_str(),
                    caps.name("fmt0").unwrap().as_str(),
                )
            })
            .or_else(|| {
                caps.name("if1").map(|o| {
                    (
                        o.as_str(),
                        caps.name("cond1").unwrap().as_str(),
                        caps.name("fmt1").unwrap().as_str(),
                    )
                })
            })
        {
            let present = params.contains_key(cond);
            if (op == ":" && present) || (op == "!" && !present) {
                out.push_str(&render_template(params, sub_fmt));
            }
        } else {
            let token = m.as_str();
            if let Some(len_str) = token.strip_prefix("pAv") {
                let raw = params.get("pAv").map(String::as_str).unwrap_or("1");
                out.push('p');
                out.push_str(&format_padded_number(raw, len_str));
            } else if let Some(len_str) = token.strip_prefix("pDisplay") {
                let raw = params.get("pDisplay").map(String::as_str).unwrap_or("1");
                out.push_str("pn");
                out.push_str(&format_padded_number(raw, len_str));
            } else if token == "numAvId" {
                let av_num = params
                    .get("avId")
                    .and_then(|bv| bv_to_av(bv).ok())
                    .unwrap_or(0);
                out.push_str(&av_num.to_string());
            } else {
                out.push_str(params.get(token).map(String::as_str).unwrap_or("null"));
            }
        }

        last = m.end();
    }

    out.push_str(&template[last..]);
    sanitize_filename_chars(&out)
}

/// Extract the sanitized base directory and file stem from a formatted relative path.
pub(crate) fn resolve_base_and_stem(save_dir: &Path, formatted_rel: &str) -> (PathBuf, String) {
    let mut base = save_dir.to_path_buf();
    let segments: Vec<&str> = formatted_rel
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .collect();

    if segments.is_empty() {
        return (base, "video".to_string());
    }

    for dir_seg in &segments[..segments.len() - 1] {
        base.push(sanitize_path_component(dir_seg));
    }
    let stem = sanitize_path_component(segments.last().unwrap());
    (base, stem)
}

/// Validate and normalize a file extension so it can never traverse directories.
/// Rejects `/`, `\`, `..`, `\0`, and control characters.
pub(crate) fn validate_extension(ext: &str) -> crate::error::Result<String> {
    if ext.contains('/')
        || ext.contains('\\')
        || ext.contains("..")
        || ext.contains('\0')
        || ext.chars().any(char::is_control)
    {
        return Err(crate::error::BiliError::Config(format!(
            "非法的文件扩展名（包含路径穿越或控制字符）: {ext:?}"
        )));
    }
    if ext.is_empty() || ext.starts_with('.') {
        Ok(ext.to_string())
    } else {
        Ok(format!(".{ext}"))
    }
}

/// Generate the `attempt`-th candidate destination path after strictly validating `extension_with_dot`:
/// - `0`: base name (`<stem><ext>`)
/// - `1..=99`: numbered (`<stem>(01)<ext>` .. `<stem>(99)<ext>`)
/// - `100`: millisecond timestamp suffix
/// - `>=101`: UUID v4 suffix
pub(crate) fn try_candidate_output_path(
    base: &Path,
    stem: &str,
    extension_with_dot: &str,
    attempt: usize,
) -> crate::error::Result<PathBuf> {
    let ext = validate_extension(extension_with_dot)?;
    Ok(candidate_output_path_unchecked(base, stem, &ext, attempt))
}

/// Generate the `attempt`-th candidate destination path.
/// Unsafe extensions are stripped to an empty string so callers can never escape `base`.
pub(crate) fn candidate_output_path(
    base: &Path,
    stem: &str,
    extension_with_dot: &str,
    attempt: usize,
) -> PathBuf {
    let safe_ext = validate_extension(extension_with_dot).unwrap_or_default();
    candidate_output_path_unchecked(base, stem, &safe_ext, attempt)
}

fn candidate_output_path_unchecked(
    base: &Path,
    stem: &str,
    extension_with_dot: &str,
    attempt: usize,
) -> PathBuf {
    match attempt {
        0 => base.join(format!("{stem}{extension_with_dot}")),
        1..=99 => base.join(format!("{stem}({attempt:02}){extension_with_dot}")),
        100 => base.join(format!(
            "{stem}_{}{extension_with_dot}",
            chrono::Utc::now().timestamp_millis()
        )),
        _ => base.join(format!(
            "{stem}_{}{extension_with_dot}",
            uuid::Uuid::new_v4()
        )),
    }
}

/// Resolve a full destination path under `save_dir`, deduplicating with `(01)` if requested.
pub fn resolve_output_path(
    save_dir: &Path,
    formatted_rel: &str,
    extension_with_dot: &str,
    auto_number: bool,
) -> PathBuf {
    let (base, stem) = resolve_base_and_stem(save_dir, formatted_rel);
    let candidate = candidate_output_path(&base, &stem, extension_with_dot, 0);

    if !auto_number || !candidate.exists() {
        return candidate;
    }

    for attempt in 1..=100 {
        let numbered = candidate_output_path(&base, &stem, extension_with_dot, attempt);
        if !numbered.exists() {
            return numbered;
        }
    }
    candidate_output_path(&base, &stem, extension_with_dot, 101)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sample_clip() -> ClipInfo {
        ClipInfo {
            av_id: "BV1Yx411w777".to_string(),
            cid: 12345,
            av_title: "Rust: Async/Await?".to_string(),
            title: "Part 1".to_string(),
            page: 3,
            remark: 1,
            pic_preview: String::new(),
            up_name: "Alice/Bob".to_string(),
            up_id: "42".to_string(),
            list_name: Some("MyFav".to_string()),
            list_owner_name: Some("Owner".to_string()),
            list_owner_id: Some("99".to_string()),
            fav_time_ms: None,
            ctime_ms: None,
            duration_sec: Some(120),
            available_qualities: vec![],
            links: BTreeMap::new(),
        }
    }

    #[test]
    fn renders_conditionals_padding_and_sanitization() {
        let cfg = AppConfig {
            name_format: "UpName/(:listName listName/)avTitle-pAv3-pDisplay2-clipTitle-qn(numAvId)"
                .to_string(),
            ..Default::default()
        };
        let name = format_clip_name(&sample_clip(), 80, &cfg);
        assert_eq!(
            name,
            "Alice_Bob/MyFav/Rust_ Async_Await_-p003-pn01-Part 1-80(250000)"
        );
    }

    #[test]
    fn omits_conditional_block_when_missing() {
        let cfg = AppConfig {
            name_format: "(:listName listName/)avTitle-(!listName solo-)pAv2-qn".to_string(),
            ..Default::default()
        };
        let mut clip = sample_clip();
        clip.list_name = None;
        let name = format_clip_name(&clip, 64, &cfg);
        assert_eq!(name, "Rust_ Async_Await_-solo-p03-64");
    }

    #[test]
    fn sanitizes_control_chars_trailing_dots_reserved_names_and_length() {
        let tmp = std::env::temp_dir().join(format!("bili_naming_test_{}", uuid::Uuid::new_v4()));
        let out_reserved = resolve_output_path(&tmp, "CON/aux. ", ".mp4", true);
        let comps: Vec<String> = out_reserved
            .strip_prefix(&tmp)
            .unwrap()
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .collect();
        assert_eq!(comps, vec!["_CON", "_aux.mp4"]);

        let ctrl_and_dots = resolve_output_path(&tmp, "hello\x00world\x1f...", ".mp4", true);
        assert_eq!(
            ctrl_and_dots.file_name().unwrap().to_string_lossy(),
            "hello_world_.mp4"
        );

        let long_cjk = "测".repeat(220);
        let out_long = resolve_output_path(&tmp, &long_cjk, ".mp4", true);
        let stem = out_long.file_stem().unwrap().to_string_lossy();
        assert_eq!(stem.chars().count(), 180);
    }
}
