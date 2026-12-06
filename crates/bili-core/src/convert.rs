use crate::error::{BiliError, Result};

/// Exact Bilibili AV <-> BV conversion algorithm (ported from Java `ConvertUtil`, Colerar/abv).
const TABLE: &[u8; 58] = b"FcwAPNKTMug3GV5Lj7EJnHpWsx4tb8haYeviqBz6rkCy12mUSDQX9RdoZf";
const XOR: u64 = 23_442_827_791_579;
const MASK: u64 = 2_251_799_813_685_247;
const MAX_AID: u64 = 1 << 51;

fn table_index(b: u8) -> Result<u64> {
    TABLE
        .iter()
        .position(|&c| c == b)
        .map(|i| i as u64)
        .ok_or_else(|| BiliError::InvalidId(format!("Invalid BV character: {}", b as char)))
}

/// Convert a BV string (e.g. `BV1L9Uoa9EUx`) into its numeric AV id (`aid`).
pub fn bv_to_av(bv_id: &str) -> Result<u64> {
    let trimmed = bv_id.trim();
    if trimmed.len() != 12 || !trimmed.starts_with("BV1") {
        return Err(BiliError::InvalidId(trimmed.to_string()));
    }
    let mut bv = trimmed.as_bytes().to_vec();
    bv.swap(3, 9);
    bv.swap(4, 7);

    let mut tmp: u64 = 0;
    for &ch in &bv[3..] {
        tmp = tmp
            .checked_mul(58)
            .and_then(|v| v.checked_add(table_index(ch).ok()?))
            .ok_or_else(|| BiliError::InvalidId(trimmed.to_string()))?;
    }
    Ok((tmp & MASK) ^ XOR)
}

/// Convert a numeric AV id (`aid`) into its canonical 12-character BV string.
pub fn av_to_bv(av_num: u64) -> String {
    let mut bv = *b"BV1000000000";
    let mut bv_idx = 11usize;
    let mut tmp = (MAX_AID | av_num) ^ XOR;
    while tmp != 0 {
        let idx = (tmp % 58) as usize;
        bv[bv_idx] = TABLE[idx];
        tmp /= 58;
        if bv_idx == 0 {
            break;
        }
        bv_idx -= 1;
    }
    bv.swap(3, 9);
    bv.swap(4, 7);
    String::from_utf8(bv.to_vec()).expect("TABLE is valid ASCII")
}

/// Parse an `av123456` or raw numeric string and convert to BV.
pub fn av_str_to_bv(av: &str) -> Result<String> {
    let trimmed = av.trim();
    let digits = trimmed
        .strip_prefix("av")
        .or_else(|| trimmed.strip_prefix("AV"))
        .unwrap_or(trimmed);
    let num: u64 = digits
        .parse()
        .map_err(|_| BiliError::InvalidId(trimmed.to_string()))?;
    Ok(av_to_bv(num))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_java_convert_util_vectors() {
        let cases = [
            ("BV1L9Uoa9EUx", 111_298_867_365_120u64),
            ("BV1UM411d7LQ", 536_870_911u64),
            ("BV1Si4y1e72D", 536_870_912u64),
            ("BV1Yx411w777", 250_000u64),
        ];

        for (bv, av) in cases {
            assert_eq!(bv_to_av(bv).unwrap(), av);
            assert_eq!(av_to_bv(av), bv);
        }
        assert_eq!(av_str_to_bv("av250000").unwrap(), "BV1Yx411w777");
        assert_eq!(av_str_to_bv("250000").unwrap(), "BV1Yx411w777");
    }

    #[test]
    fn rejects_malformed_bv() {
        assert!(bv_to_av("not-a-bv").is_err());
        assert!(bv_to_av("BV2123456789").is_err());
    }
}
