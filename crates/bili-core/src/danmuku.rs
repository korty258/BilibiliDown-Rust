use crate::error::Result;
use regex::Regex;
use serde::Deserialize;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct DanmakuItem {
    pub time_sec: f64,
    pub mode: u8,           // 0=scroll, 1=bottom, 2=top
    pub font_size_type: u8, // 0..=6
    pub color: u32,
    pub content: String,
}

impl DanmakuItem {
    pub fn font_type_str(font_size_type: u8) -> &'static str {
        match font_size_type {
            0 => "UltraSmall",
            1 => "VerySmall",
            2 => "Small",
            3 => "Normal",
            4 => "Big",
            5 => "VeryBig",
            6 => "UltraBig",
            _ => "Normal",
        }
    }

    pub fn font_size(font_size_type: u8) -> i32 {
        match font_size_type {
            0 => 24,
            1 => 32,
            2 => 36,
            3 => 55,
            4 => 72,
            5 => 90,
            6 => 128,
            _ => 50,
        }
    }

    pub fn format_ass_time(time_sec: f64) -> String {
        let safe = if time_sec.is_finite() {
            time_sec.max(0.0)
        } else {
            0.0
        };
        let total_cs = (safe * 100.0).floor() as u64;
        let cs = total_cs % 100;
        let total_secs = total_cs / 100;
        let secs = total_secs % 60;
        let total_mins = total_secs / 60;
        let mins = total_mins % 60;
        let hours = total_mins / 60;
        format!("{hours}:{mins:02}:{secs:02}.{cs:02}")
    }

    /// Convert decimal RGB color to ASS `BBGGRR` hex string.
    pub fn ass_color_bgr(rgb: u32) -> String {
        let r = (rgb >> 16) & 0xFF;
        let g = (rgb >> 8) & 0xFF;
        let b = rgb & 0xFF;
        format!("{b:02X}{g:02X}{r:02X}")
    }
}

fn danmaku_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?s)<d p="([^,]*),([^,]*),([^,]*),([^,]*),([^,]*),([^,]*),([^,]*),([^,]*)(?:,[0-9]*)?">(.*?)</d>"#,
        )
        .expect("valid danmaku regex")
    })
}

fn unescape_xml(s: &str) -> String {
    static ENTITY_RE: OnceLock<Regex> = OnceLock::new();
    let decoded = ENTITY_RE
        .get_or_init(|| Regex::new(r"&(#x[0-9A-Fa-f]+|#[0-9]+|lt|gt|quot|apos|amp);").unwrap())
        .replace_all(s, |caps: &regex::Captures<'_>| match &caps[1] {
            "lt" => "<".to_string(),
            "gt" => ">".to_string(),
            "quot" => "\"".to_string(),
            "apos" => "'".to_string(),
            "amp" => "&".to_string(),
            num => {
                let code_opt = if let Some(hex_str) =
                    num.strip_prefix("#x").or_else(|| num.strip_prefix("#X"))
                {
                    u32::from_str_radix(hex_str, 16).ok()
                } else if let Some(dec_str) = num.strip_prefix('#') {
                    dec_str.parse::<u32>().ok()
                } else {
                    None
                };
                code_opt
                    .and_then(char::from_u32)
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| caps[0].to_string())
            }
        });
    decoded.replace(['\r', '\n'], " ")
}

fn escape_ass_text(s: &str) -> String {
    s.replace("\\N", " ")
        .replace("\\n", " ")
        .replace("\\h", " ")
        .replace(['\r', '\n'], " ")
        .replace('{', "｛")
        .replace('}', "｝")
}

/// Parse Bilibili XML danmaku content into sorted `DanmakuItem` records.
pub fn parse_danmaku_xml(xml: &str) -> Vec<DanmakuItem> {
    let re = danmaku_regex();
    let mut items = Vec::new();

    for caps in re.captures_iter(xml) {
        let Ok(time_sec) = caps[1].parse::<f64>() else {
            continue;
        };
        if !time_sec.is_finite() {
            continue;
        }
        let Ok(raw_type) = caps[2].parse::<i32>() else {
            continue;
        };
        let mode = if (1..=3).contains(&raw_type) {
            0
        } else if (4..=8).contains(&raw_type) {
            (raw_type - 3) as u8
        } else {
            continue;
        };

        let Ok(raw_font) = caps[3].parse::<i32>() else {
            continue;
        };
        let font_size_type = match raw_font {
            ..=12 => 0,
            13..=16 => 1,
            17..=18 => 2,
            19..=25 => 3,
            26..=36 => 4,
            37..=45 => 5,
            46..=64 => 6,
            _ => continue,
        };

        let color = caps[4].parse::<u32>().unwrap_or(0xFFFFFF);
        let content = unescape_xml(&caps[9]);
        items.push(DanmakuItem {
            time_sec,
            mode,
            font_size_type,
            color,
            content,
        });
    }

    items.sort_by(|a, b| a.time_sec.total_cmp(&b.time_sec));
    items
}

/// Render parsed danmaku items into an ASS subtitle string (1920x1080 default).
pub fn danmaku_to_ass(items: &[DanmakuItem], width: i32, height: i32) -> String {
    let mut out = String::with_capacity(items.len() * 96 + 1024);
    out.push_str("[Script Info]\r\n");
    out.push_str("Title: Bilibili弹幕转ASS字幕\r\n");
    out.push_str("Original Script: BilibiliDown Rust\r\n");
    out.push_str("ScriptType: v4.00+\r\n");
    out.push_str("Collisions: Normal\r\n");
    out.push_str(&format!("PlayResX: {width}\r\n"));
    out.push_str(&format!("PlayResY: {height}\r\n"));
    out.push_str(&format!("Aspect Ratio: {width}:{height}\r\n"));
    out.push_str("YCbCr Matrix: TV.601\r\n");
    out.push_str("[V4+ Styles]\r\n");
    out.push_str("Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\r\n");

    for i in 0..=6 {
        out.push_str(&format!(
            "Style: {},Microsoft YaHei UI,{},&H66FFFFFF,&H66FFFFFF,&H66000000,&H66000000,0,0,0,0,100,100,0,0,1,1,1,2,20,20,2,0\r\n",
            DanmakuItem::font_type_str(i),
            DanmakuItem::font_size(i)
        ));
    }

    out.push_str("[Events]\r\n");
    out.push_str(
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n",
    );

    let height64 = i64::from(height.max(1));
    let width64 = i64::from(width.max(1));
    let normal_size = i64::from(DanmakuItem::font_size(3));
    let max_size = i64::from(DanmakuItem::font_size(6));
    let mut normal_y: i64 = 0;
    let mut top_y: i64 = 0;
    let mut bottom_y: i64 = height64.saturating_sub(max_size).max(0);

    for item in items {
        if !item.time_sec.is_finite() {
            continue;
        }
        let style = DanmakuItem::font_type_str(item.font_size_type);
        let color = DanmakuItem::ass_color_bgr(item.color);
        let start = DanmakuItem::format_ass_time(item.time_sec);
        let safe_content = escape_ass_text(&item.content);

        match item.mode {
            0 => {
                let end = DanmakuItem::format_ass_time(item.time_sec + 10.0);
                let char_count = i64::try_from(safe_content.chars().count()).unwrap_or(i64::MAX);
                let font_sz = i64::from(DanmakuItem::font_size(item.font_size_type));
                let end_x = font_sz
                    .saturating_mul(char_count)
                    .saturating_mul(2)
                    .saturating_neg();
                out.push_str(&format!(
                    "Dialogue: 2,{start},{end},{style},,0000,0000,0000,,{{\\move({width64}, {normal_y}, {end_x}, {normal_y})\\c&H{color}&}}{safe_content}\r\n"
                ));
                normal_y = normal_y.saturating_add(normal_size);
                if normal_y >= height64.saturating_sub(max_size) {
                    normal_y = 0;
                }
            }
            1 => {
                let end = DanmakuItem::format_ass_time(item.time_sec + 5.0);
                let center_x = width64 / 2;
                out.push_str(&format!(
                    "Dialogue: 2,{start},{end},{style},,0000,0000,0000,,{{\\an8\\pos({center_x}, {bottom_y})\\c&H{color}&}}{safe_content}\r\n"
                ));
                bottom_y = bottom_y.saturating_sub(normal_size);
                if bottom_y <= height64 / 2 {
                    bottom_y = height64.saturating_sub(max_size).max(0);
                }
            }
            2 => {
                let end = DanmakuItem::format_ass_time(item.time_sec + 5.0);
                let center_x = width64 / 2;
                out.push_str(&format!(
                    "Dialogue: 2,{start},{end},{style},,0000,0000,0000,,{{\\an8\\pos({center_x}, {top_y})\\c&H{color}&}}{safe_content}\r\n"
                ));
                top_y = top_y.saturating_add(normal_size);
                if top_y >= height64 / 2 {
                    top_y = 0;
                }
            }
            _ => {}
        }
    }
    out
}

/// Convert a Bilibili XML danmaku string directly to an ASS file (with UTF-8 BOM for media players).
pub fn write_danmaku_ass_file(
    xml: &str,
    ass_path: &Path,
    width: i32,
    height: i32,
) -> Result<usize> {
    let items = parse_danmaku_xml(xml);
    let ass = danmaku_to_ass(&items, width, height);
    if let Some(parent) = ass_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut file = File::create(ass_path)?;
    file.write_all(&[0xEF, 0xBB, 0xBF])?;
    file.write_all(ass.as_bytes())?;
    Ok(items.len())
}

#[derive(Debug, Deserialize)]
struct BiliSubtitleDoc {
    body: Vec<BiliSubtitleLine>,
}

#[derive(Debug, Deserialize)]
struct BiliSubtitleLine {
    from: f64,
    to: f64,
    content: String,
}

fn format_srt_time(seconds: f64) -> String {
    let safe = if seconds.is_finite() {
        seconds.max(0.0)
    } else {
        0.0
    };
    let total_ms = (safe * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_secs = total_ms / 1000;
    let secs = total_secs % 60;
    let total_mins = total_secs / 60;
    let mins = total_mins % 60;
    let hours = total_mins / 60;
    format!("{hours:02}:{mins:02}:{secs:02},{ms:03}")
}

/// Convert Bilibili CC JSON subtitle into standard SRT format.
pub fn subtitle_json_to_srt(json_str: &str) -> Result<String> {
    let doc: BiliSubtitleDoc = serde_json::from_str(json_str)?;
    let mut out = String::new();
    for (idx, line) in doc.body.iter().enumerate() {
        out.push_str(&format!(
            "{}\r\n{} --> {}\r\n{}\r\n\r\n",
            idx + 1,
            format_srt_time(line.from),
            format_srt_time(line.to),
            line.content
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_danmaku_xml_to_ass() {
        let xml = r#"<i><d p="12.50,1,25,16777215,1700000000,0,abc,1">Hello &amp; Rust</d><d p="2.0,5,25,16711680,1700000000,0,abc,2">Top!</d></i>"#;
        let items = parse_danmaku_xml(xml);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].content, "Top!");
        assert_eq!(items[1].content, "Hello & Rust");

        let ass = danmaku_to_ass(&items, 1920, 1080);
        assert!(ass.contains("[Script Info]"));
        assert!(ass.contains("Hello & Rust"));
        assert!(ass.contains("\\c&H0000FF&")); // RGB FF0000 -> ASS BGR 0000FF
    }

    #[test]
    fn unescapes_xml_single_pass() {
        assert_eq!(unescape_xml("a &lt; b &gt; c"), "a < b > c");
        assert_eq!(unescape_xml("&amp;lt;script&amp;gt;"), "&lt;script&gt;");
        assert_eq!(unescape_xml("&#38;lt;x&#38;gt;"), "&lt;x&gt;");
    }

    #[test]
    fn converts_cc_json_to_srt() {
        let json = r#"{"body":[{"from":1.25,"to":3.5,"content":"你好世界"}]}"#;
        let srt = subtitle_json_to_srt(json).unwrap();
        assert!(srt.contains("1\r\n00:00:01,250 --> 00:00:03,500\r\n你好世界"));
    }
}
