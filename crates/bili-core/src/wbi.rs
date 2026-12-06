use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use chrono::Utc;
use md5::{Digest, Md5};
use rand::Rng;

/// Official Bilibili WBI mixin permutation table (matches `API.java`).
const MIXIN_KEY_ENC_TAB: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22,
    25, 54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

#[derive(Debug, Clone)]
pub struct WbiKeys {
    pub img_key: String,
    pub sub_key: String,
}

impl WbiKeys {
    pub fn from_urls(img_url: &str, sub_url: &str) -> Option<Self> {
        let extract = |url: &str| -> Option<String> {
            let file = url.rsplit('/').next()?;
            let stem = file.split('.').next()?;
            if stem.is_empty() {
                None
            } else {
                Some(stem.to_string())
            }
        };
        Some(Self {
            img_key: extract(img_url)?,
            sub_key: extract(sub_url)?,
        })
    }

    pub fn mixin_key(&self) -> String {
        let raw = format!("{}{}", self.img_key, self.sub_key);
        let bytes = raw.as_bytes();
        MIXIN_KEY_ENC_TAB
            .iter()
            .take(32)
            .filter_map(|&idx| bytes.get(idx).map(|&b| b as char))
            .collect()
    }
}

/// Filter forbidden characters in WBI parameter values (`!'()*`).
fn sanitize_wbi_value(val: &str) -> String {
    val.chars()
        .filter(|c| !matches!(c, '!' | '\'' | '(' | ')' | '*'))
        .collect()
}

/// Sign query parameters using Bilibili WBI algorithm and return a sorted query string with `w_rid` and `wts`.
pub fn sign_wbi_params(
    params: &[(String, String)],
    keys: &WbiKeys,
    timestamp_sec: Option<i64>,
) -> String {
    let mixin_key = keys.mixin_key();
    let wts = timestamp_sec.unwrap_or_else(|| Utc::now().timestamp());

    let mut pairs: Vec<(String, String)> = params.to_vec();
    pairs.push(("wts".to_string(), wts.to_string()));
    pairs.sort_by(|a, b| a.0.cmp(&b.0));

    let encoded_query = pairs
        .iter()
        .map(|(k, v)| {
            let clean_v = sanitize_wbi_value(v);
            format!(
                "{}={}",
                urlencoding::encode(k),
                urlencoding::encode(&clean_v)
            )
        })
        .collect::<Vec<_>>()
        .join("&");

    let mut hasher = Md5::new();
    hasher.update(encoded_query.as_bytes());
    hasher.update(mixin_key.as_bytes());
    let w_rid = hex::encode(hasher.finalize());

    format!("{encoded_query}&w_rid={w_rid}")
}

/// Generate Bilibili `dm_img_*` anti-bot query parameters (matching `API.genDmImgParams()`).
pub fn gen_dm_img_params() -> Vec<(String, String)> {
    let mut rng = rand::thread_rng();
    let b64_sub2 = |s: &str| {
        let enc = BASE64.encode(s.as_bytes());
        if enc.len() >= 2 {
            enc[..enc.len() - 2].to_string()
        } else {
            enc
        }
    };

    let t1: i32 = rng.gen_range(0..114);
    let (w, h) = (1920, 1080);
    let wh = format!("[{},{},{}]", 2 * w + 2 * h + 3 * t1, 4 * w - h + t1, t1);

    let t2: i32 = rng.gen_range(0..514);
    let of = format!("[{},{},{}]", t2, 2 * t2, t2);

    let dm_img_str = b64_sub2("WebGL 1.0");
    let dm_cover_img_str = b64_sub2("ANGLE (Generic GPU)Google Inc.");
    let dm_img_inter = format!(r#"{{"ds":[],"wh":{wh},"of":{of}}}"#);

    vec![
        ("dm_img_list".to_string(), "[]".to_string()),
        ("dm_img_str".to_string(), dm_img_str),
        ("dm_img_inter".to_string(), dm_img_inter),
        ("dm_cover_img_str".to_string(), dm_cover_img_str),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_official_wbi_mixin_and_signature() {
        let keys = WbiKeys::from_urls(
            "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png",
            "https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png",
        )
        .unwrap();
        assert_eq!(keys.mixin_key(), "ea1db124af3c7062474693fa704f4ff8");

        let query = sign_wbi_params(
            &[
                ("foo".to_string(), "114".to_string()),
                ("bar".to_string(), "514".to_string()),
                ("zab".to_string(), "1919810".to_string()),
            ],
            &keys,
            Some(1702204169),
        );
        // Official bilibili-API-collect WBI test vector:
        // md5("bar=514&foo=114&wts=1702204169&zab=1919810" + "ea1db124af3c7062474693fa704f4ff8")
        assert_eq!(
            query,
            "bar=514&foo=114&wts=1702204169&zab=1919810&w_rid=8f6f2b5b3d485fe1886cec6a0be8c5d4"
        );
    }
}
