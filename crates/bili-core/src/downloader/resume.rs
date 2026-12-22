use crate::error::{BiliError, Result};
use crate::fs_util::write_atomic;
use crate::model::DownloadMode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use super::output::stable_digest;

/// Schema v6 isolates any v1/v2/v3/v4/v5 manifest that may have been polluted when the
/// transport HTTP client auto-decompressed gzip/deflate media responses prior to R2-09.
/// Request lock directory layout (`.bili-work/v1/<request_digest>/owner.lock`) stays unchanged.
pub(crate) const MANIFEST_SCHEMA_VERSION: u32 = 6;
pub(crate) const LAYOUT_ALGO_VERSION: u32 = 1;
pub(crate) const MANIFEST_FILENAME: &str = "manifest.json";
pub(crate) const VERIFY_BUF_SIZE: usize = 64 * 1024;

pub(crate) fn empty_sha256_hex() -> String {
    hex::encode(Sha256::digest([]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ManifestState {
    Active,
    Paused,
    Assembled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MediaIdentity {
    pub av_id: String,
    pub cid: u64,
    pub page: u32,
    pub real_qn: u32,
    pub mode: DownloadMode,
    pub stream_kind: String,
    pub track_id: Option<String>,
    pub codec: Option<String>,
    pub segment_index: usize,
    pub total_segments: usize,
}

impl MediaIdentity {
    pub(crate) fn transfer_digest(&self, request_digest: &str) -> String {
        let cid_s = self.cid.to_string();
        let page_s = self.page.to_string();
        let qn_s = self.real_qn.to_string();
        let mode_s = match self.mode {
            DownloadMode::All => "all",
            DownloadMode::VideoOnly => "video_only",
            DownloadMode::AudioOnly => "audio_only",
        };
        let track_s = self.track_id.as_deref().unwrap_or("");
        let codec_s = self.codec.as_deref().unwrap_or("");
        let seg_i = self.segment_index.to_string();
        let seg_n = self.total_segments.to_string();
        stable_digest(
            "transfer",
            &[
                request_digest,
                &self.av_id,
                &cid_s,
                &page_s,
                &qn_s,
                mode_s,
                &self.stream_kind,
                track_s,
                codec_s,
                &seg_i,
                &seg_n,
            ],
        )
    }
}

/// Remote version evidence. NEVER stores plaintext signed URLs, Cookies, tokens, or headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SourceEvidence {
    pub source_id_digest: String,
    /// Only strong ETags (never weak `W/...` ETags).
    pub strong_etag: Option<String>,
    pub content_sha256: Option<String>,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SegmentCheckpoint {
    pub index: usize,
    pub start: u64,
    pub end: u64,
    pub expected_len: u64,
    pub verified_len: u64,
    pub verified_sha256: String,
    pub filename: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TransferManifest {
    pub schema_version: u32,
    pub request_digest: String,
    pub workspace_id: String,
    pub transfer_digest: String,
    pub state: ManifestState,
    pub identity: MediaIdentity,
    pub source: SourceEvidence,
    pub layout_algo_version: u32,
    pub transport_mode: String,
    pub segment_count: usize,
    pub segments: Vec<SegmentCheckpoint>,
}

pub(crate) fn controlled_seg_filename(index: usize) -> String {
    format!("seg-{index:04}.part")
}

/// Compute a case-sensitive SHA-256 digest of the full resource identifier (excluding `#fragment`,
/// RETAINING the query string so distinct `?resource=1` vs `?resource=2` never collide under A01).
/// Plaintext signed URLs, Cookies, and tokens are NEVER persisted to disk.
pub(crate) fn source_id_digest(url: &str) -> String {
    let without_frag = url.split('#').next().unwrap_or(url);
    stable_digest("source", &[without_frag])
}

fn has_ascii_ctl(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7F)
}

fn is_valid_etag_opaque(inner: &str) -> bool {
    !inner.contains('"') && !has_ascii_ctl(inner)
}

/// Strictly parse `ETag` across ALL header lines (R2-09):
/// - 0 header lines -> `Ok(None)`.
/// - >1 header lines, non-UTF-8, comma-joined multi-values (`"A", "B"`), internal quotes, or ASCII control chars -> `Err(...)` (NEVER silently trust the first value!).
/// - Valid weak tag `W/"..."` / `w/"..."` -> `Ok(None)` (no strong version proof).
/// - Valid single strong tag `"..."` (including commas inside quotes like `"v,1"`) -> `Ok(Some(tag))`.
pub(crate) fn parse_strong_etag(headers: &reqwest::header::HeaderMap) -> Result<Option<String>> {
    let mut iter = headers.get_all(reqwest::header::ETAG).iter();
    let Some(first) = iter.next() else {
        return Ok(None);
    };
    if iter.next().is_some() {
        return Err(BiliError::Other(
            "Conflicting duplicate ETag headers on media response".into(),
        ));
    }
    let raw = first
        .to_str()
        .map_err(|_| BiliError::Other("Invalid non-UTF-8 ETag header on media response".into()))?
        .trim();
    if let Some(rest) = raw.strip_prefix("W/").or_else(|| raw.strip_prefix("w/")) {
        if rest.len() >= 2
            && rest.starts_with('"')
            && rest.ends_with('"')
            && is_valid_etag_opaque(&rest[1..rest.len() - 1])
        {
            return Ok(None);
        }
        return Err(BiliError::Other(
            "Malformed weak ETag header on media response".into(),
        ));
    }
    if raw.len() >= 2
        && raw.starts_with('"')
        && raw.ends_with('"')
        && is_valid_etag_opaque(&raw[1..raw.len() - 1])
    {
        Ok(Some(raw.to_string()))
    } else {
        Err(BiliError::Other(
            "Malformed or multi-value ETag header on media response".into(),
        ))
    }
}

/// Compute planned inclusive `[start, end]` segment ranges covering `[0, total_bytes - 1]`.
pub(crate) fn plan_segment_ranges(total_bytes: u64, threads: usize) -> Vec<(u64, u64)> {
    if total_bytes == 0 {
        return Vec::new();
    }
    let count = threads.clamp(1, 16) as u64;
    let seg_size = total_bytes.div_ceil(count);
    let mut ranges = Vec::with_capacity(count as usize);
    for i in 0..count {
        let Some(start) = i.checked_mul(seg_size) else {
            break;
        };
        if start >= total_bytes {
            break;
        }
        let end = start
            .checked_add(seg_size)
            .and_then(|v| v.checked_sub(1))
            .unwrap_or(total_bytes - 1)
            .min(total_bytes - 1);
        ranges.push((start, end));
    }
    ranges
}

impl TransferManifest {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        request_digest: String,
        workspace_id: String,
        transfer_digest: String,
        identity: MediaIdentity,
        source: SourceEvidence,
        transport_mode: String,
        ranges: &[(u64, u64)],
    ) -> Self {
        let empty_hash = empty_sha256_hex();
        let segments: Vec<SegmentCheckpoint> = ranges
            .iter()
            .enumerate()
            .map(|(i, &(start, end))| SegmentCheckpoint {
                index: i,
                start,
                end,
                expected_len: end - start + 1,
                verified_len: 0,
                verified_sha256: empty_hash.clone(),
                filename: controlled_seg_filename(i),
            })
            .collect();
        let segment_count = segments.len();
        Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            request_digest,
            workspace_id,
            transfer_digest,
            state: ManifestState::Active,
            identity,
            source,
            layout_algo_version: LAYOUT_ALGO_VERSION,
            transport_mode,
            segment_count,
            segments,
        }
    }

    /// Strict structural validation: version, ownership, controlled filenames, and contiguous coverage.
    pub(crate) fn validate_structure(
        &self,
        expected_req_digest: &str,
        expected_ws_id: &str,
        expected_transfer_digest: &str,
    ) -> bool {
        if self.schema_version != MANIFEST_SCHEMA_VERSION
            || self.layout_algo_version != LAYOUT_ALGO_VERSION
        {
            return false;
        }
        if self.request_digest != expected_req_digest
            || self.workspace_id != expected_ws_id
            || self.transfer_digest != expected_transfer_digest
        {
            return false;
        }
        if self.segment_count == 0 || self.segment_count != self.segments.len() {
            return false;
        }
        let total = self.source.total_bytes;
        if total == 0 {
            return false;
        }
        let mut expected_cursor: u64 = 0;
        for (idx, seg) in self.segments.iter().enumerate() {
            if seg.index != idx {
                return false;
            }
            if seg.filename != controlled_seg_filename(idx) {
                return false;
            }
            if seg.start != expected_cursor || seg.end < seg.start || seg.end >= total {
                return false;
            }
            let Some(len) = seg
                .end
                .checked_sub(seg.start)
                .and_then(|v| v.checked_add(1))
            else {
                return false;
            };
            if seg.expected_len != len || seg.verified_len > seg.expected_len {
                return false;
            }
            let Some(next) = seg.end.checked_add(1) else {
                return false;
            };
            expected_cursor = next;
        }
        expected_cursor == total
    }

    /// Check whether an existing validated manifest is compatible with the newly probed
    /// media identity, source version evidence, transport mode, and exact byte layout.
    pub(crate) fn can_resume_with(
        &self,
        identity: &MediaIdentity,
        source: &SourceEvidence,
        transport_mode: &str,
        ranges: &[(u64, u64)],
    ) -> std::result::Result<(), &'static str> {
        if &self.identity != identity {
            return Err("media identity changed");
        }
        if self.transport_mode != transport_mode {
            return Err("transport mode changed");
        }
        if self.source.total_bytes != source.total_bytes || source.total_bytes == 0 {
            return Err("total byte length changed");
        }
        if self.segments.len() != ranges.len() {
            return Err("segment count changed");
        }
        for (seg, &(start, end)) in self.segments.iter().zip(ranges.iter()) {
            if seg.start != start || seg.end != end {
                return Err("segment range layout changed");
            }
        }
        // Trusted shared content SHA-256 proves cross-source equivalence if provided
        if let (Some(old_sha), Some(new_sha)) =
            (&self.source.content_sha256, &source.content_sha256)
        {
            if old_sha == new_sha {
                return Ok(());
            }
            return Err("trusted content sha256 mismatch");
        }
        // Otherwise require SAME source origin/path AND matching STRONG ETag.
        if self.source.source_id_digest != source.source_id_digest {
            return Err("source changed without shared content version proof");
        }
        match (&self.source.strong_etag, &source.strong_etag) {
            (Some(old_e), Some(new_e)) if old_e == new_e => Ok(()),
            (Some(_), Some(_)) => Err("remote strong ETag changed"),
            _ => Err("missing strong ETag for cross-execution resume"),
        }
    }

    pub(crate) fn save_atomic(&self, transfer_dir: &Path) -> Result<()> {
        let path = transfer_dir.join(MANIFEST_FILENAME);
        let bytes = serde_json::to_vec_pretty(self)?;
        write_atomic(&path, &bytes)
    }

    pub(crate) fn load(transfer_dir: &Path) -> Option<Self> {
        let path = transfer_dir.join(MANIFEST_FILENAME);
        let raw = fs::read_to_string(&path).ok()?;
        serde_json::from_str::<Self>(&raw).ok()
    }
}

/// Streaming verification of a segment file's confirmed prefix `[0..verified_len)`.
///
/// Never loads the whole segment into memory.
/// - If the file is missing, shorter than `verified_len`, longer than `expected_len`, or its
///   SHA-256 mismatches -> returns `Ok(false)` (caller must rebuild segment from 0).
/// - If the file has extra unverified trailing bytes beyond `verified_len` (but `<= expected_len`),
///   truncates the unverified tail down to `verified_len` so unverified bytes can NEVER enter assembly.
pub(crate) fn verify_segment_prefix_blocking(
    seg_path: &Path,
    expected_len: u64,
    verified_len: u64,
    verified_sha256: &str,
) -> bool {
    if verified_len == 0 {
        // Empty checkpoint: remove/truncate any stray unverified bytes
        if let Ok(meta) = fs::metadata(seg_path) {
            if meta.len() > 0 {
                let _ = File::create(seg_path);
            }
        }
        return verified_sha256.eq_ignore_ascii_case(&empty_sha256_hex());
    }
    if verified_len > expected_len {
        return false;
    }
    let Ok(meta) = fs::metadata(seg_path) else {
        return false;
    };
    let actual_len = meta.len();
    if actual_len < verified_len || actual_len > expected_len {
        return false;
    }

    let Ok(mut file) = File::open(seg_path) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; VERIFY_BUF_SIZE];
    let mut remaining = verified_len;
    while remaining > 0 {
        let to_read = (remaining as usize).min(VERIFY_BUF_SIZE);
        match file.read(&mut buf[..to_read]) {
            Ok(0) => return false,
            Ok(n) => {
                hasher.update(&buf[..n]);
                remaining -= n as u64;
            }
            Err(_) => return false,
        }
    }
    let actual_hex = hex::encode(hasher.finalize());
    drop(file);

    if !actual_hex.eq_ignore_ascii_case(verified_sha256) {
        return false;
    }
    if actual_len > verified_len {
        // Strip unverified trailing bytes before resuming or assembling
        if let Ok(f) = fs::OpenOptions::new().write(true).open(seg_path) {
            let _ = f.set_len(verified_len);
            let _ = f.sync_all();
        } else {
            return false;
        }
    }
    true
}

/// Seed an incremental `Sha256` hasher from the first `len` bytes of `seg_path`.
pub(crate) fn seed_hasher_from_prefix(seg_path: &Path, len: u64) -> Result<Sha256> {
    let mut hasher = Sha256::new();
    if len == 0 {
        return Ok(hasher);
    }
    let mut file = File::open(seg_path)?;
    let mut buf = [0u8; VERIFY_BUF_SIZE];
    let mut remaining = len;
    while remaining > 0 {
        let to_read = (remaining as usize).min(VERIFY_BUF_SIZE);
        let n = file.read(&mut buf[..to_read])?;
        if n == 0 {
            return Err(BiliError::Other(
                "Unexpected EOF while hashing segment prefix".into(),
            ));
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(hasher)
}

/// Compute SHA-256 of an entire file in streaming chunks.
pub(crate) fn sha256_file_blocking(path: &Path) -> Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; VERIFY_BUF_SIZE];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex::encode(hasher.finalize())))
}

/// Extract exactly ONE valid UTF-8 `Content-Range` header value (R2-09).
fn single_content_range_header(headers: &reqwest::header::HeaderMap) -> Result<&str> {
    let mut iter = headers.get_all(reqwest::header::CONTENT_RANGE).iter();
    let Some(first) = iter.next() else {
        return Err(BiliError::Other(
            "Range response missing Content-Range header".into(),
        ));
    };
    if iter.next().is_some() {
        return Err(BiliError::Other(
            "Conflicting duplicate Content-Range headers on media response".into(),
        ));
    }
    first.to_str().map_err(|_| {
        BiliError::Other("Invalid non-UTF-8 Content-Range header on media response".into())
    })
}

/// Parse `Content-Range: bytes <start>-<end>/<total>` strictly across all header lines (R2-09).
pub(crate) fn parse_content_range_bounds(
    headers: &reqwest::header::HeaderMap,
) -> Result<(u64, u64, u64)> {
    let val = single_content_range_header(headers)?;
    let rest = val
        .trim()
        .strip_prefix("bytes ")
        .ok_or_else(|| BiliError::Other("Malformed Content-Range header prefix".into()))?;
    let (range_part, total_part) = rest
        .split_once('/')
        .ok_or_else(|| BiliError::Other("Malformed Content-Range header syntax".into()))?;
    if total_part.trim() == "*" {
        return Err(BiliError::Other(
            "Content-Range total length must be concrete for 206 response".into(),
        ));
    }
    let (start_s, end_s) = range_part
        .split_once('-')
        .ok_or_else(|| BiliError::Other("Malformed Content-Range bounds".into()))?;
    let start = start_s
        .trim()
        .parse::<u64>()
        .map_err(|_| BiliError::Other("Invalid Content-Range start".into()))?;
    let end = end_s
        .trim()
        .parse::<u64>()
        .map_err(|_| BiliError::Other("Invalid Content-Range end".into()))?;
    let total = total_part
        .trim()
        .parse::<u64>()
        .map_err(|_| BiliError::Other("Invalid Content-Range total".into()))?;
    if end < start || total == 0 || end >= total {
        return Err(BiliError::Other(
            "Content-Range bounds out of valid range".into(),
        ));
    }
    Ok((start, end, total))
}

/// Parse `Content-Range: bytes */<total>` strictly across all header lines (HTTP 416 / R2-09).
pub(crate) fn parse_content_range_unsatisfiable(
    headers: &reqwest::header::HeaderMap,
) -> Option<u64> {
    let val = single_content_range_header(headers).ok()?;
    let rest = val.trim().strip_prefix("bytes ")?;
    let total_s = rest.strip_prefix("*/")?.trim();
    let total = total_s.parse::<u64>().ok()?;
    if total > 0 {
        Some(total)
    } else {
        None
    }
}

/// Reject ANY non-`identity` or non-UTF-8 `Content-Encoding` across ALL header lines and
/// comma-separated tokens (R2-09 / A02).
pub(crate) fn validate_content_encoding(headers: &reqwest::header::HeaderMap) -> Result<()> {
    for enc in headers.get_all(reqwest::header::CONTENT_ENCODING) {
        let s = enc.to_str().map_err(|_| {
            BiliError::Other("Invalid non-ASCII Content-Encoding on media response".into())
        })?;
        for part in s.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("identity") {
                return Err(BiliError::Other(format!(
                    "Incompatible Content-Encoding '{trimmed}' on media response"
                )));
            }
        }
    }
    Ok(())
}

/// Strictly parse `Content-Length` across ALL header lines and comma-separated values (R2-09).
/// Rejects non-UTF-8 values, malformed integers, or conflicting lengths.
pub(crate) fn parse_content_length_strict(
    headers: &reqwest::header::HeaderMap,
) -> Result<Option<u64>> {
    let mut found: Option<u64> = None;
    for val in headers.get_all(reqwest::header::CONTENT_LENGTH) {
        let s = val.to_str().map_err(|_| {
            BiliError::Other("Invalid non-UTF-8 Content-Length header on media response".into())
        })?;
        let trimmed_line = s.trim();
        if trimmed_line.is_empty() {
            return Err(BiliError::Other(
                "Empty Content-Length header on media response".into(),
            ));
        }
        for part in trimmed_line.split(',') {
            let t = part.trim();
            if t.is_empty() {
                return Err(BiliError::Other(
                    "Malformed empty item in Content-Length header on media response".into(),
                ));
            }
            let n = t.parse::<u64>().map_err(|_| {
                BiliError::Other(format!(
                    "Invalid Content-Length value '{t}' on media response"
                ))
            })?;
            if let Some(prev) = found {
                if prev != n {
                    return Err(BiliError::Other(format!(
                        "Conflicting Content-Length headers on media response ({prev} vs {n})"
                    )));
                }
            } else {
                found = Some(n);
            }
        }
    }
    Ok(found)
}

/// Explicitly classify allowed HTTP status codes for media body responses (A02).
/// Never treats 302 (without Location), 204, or other non-media responses as successful media.
pub(crate) fn validate_media_http_status(
    status: reqwest::StatusCode,
    allow_partial: bool,
) -> Result<()> {
    if status == reqwest::StatusCode::OK {
        return Ok(());
    }
    if allow_partial && status == reqwest::StatusCode::PARTIAL_CONTENT {
        return Ok(());
    }
    Err(BiliError::Other(format!(
        "Unexpected HTTP status {} for media response",
        status.as_u16()
    )))
}

/// Strictly verify whether a `416 Range Not Satisfiable` response proves completion of the exact
/// verified local file under the exact same remote strong version (A02).
#[allow(clippy::too_many_arguments)]
pub(crate) fn is_416_verified_complete(
    headers: &reqwest::header::HeaderMap,
    has_manifest: bool,
    manifest_total: u64,
    known_total: u64,
    cursor: u64,
    verified_len: u64,
    manifest_etag: Option<&str>,
    probe_etag: Option<&str>,
) -> bool {
    let Some(n) = parse_content_range_unsatisfiable(headers) else {
        return false;
    };
    if !has_manifest || n == 0 {
        return false;
    }
    if cursor != n || verified_len != n || manifest_total != n || known_total != n {
        return false;
    }
    let Some(m_etag) = manifest_etag else {
        return false;
    };
    if probe_etag != Some(m_etag) {
        return false;
    }
    // If the 416 response itself carries an ETag header, it MUST be a single valid matching strong ETag.
    if headers.contains_key(reqwest::header::ETAG) {
        let Ok(resp_etag) = parse_strong_etag(headers) else {
            return false;
        };
        if resp_etag.as_deref() != Some(m_etag) {
            return false;
        }
    }
    true
}

/// Verify that a media response carries no duplicate/malformed ETag headers and matches
/// the expected strong ETag when resuming non-zero bytes or validating an established version (A01 / R2-09).
pub(crate) fn verify_response_etag(
    headers: &reqwest::header::HeaderMap,
    expected_etag: Option<&str>,
    require_when_expected: bool,
) -> Result<Option<String>> {
    let has_hdr = headers.contains_key(reqwest::header::ETAG);
    let parsed = parse_strong_etag(headers)?;
    if let Some(exp) = expected_etag {
        if (has_hdr || require_when_expected) && parsed.as_deref() != Some(exp) {
            return Err(BiliError::Other(
                "Remote strong ETag mismatch or missing on media response".into(),
            ));
        }
    }
    Ok(parsed)
}

/// Validate a `206 Partial Content` response strictly against requested range and known total.
/// Returns `(start, end, total, declared_len)`.
pub(crate) fn validate_206_response(
    headers: &reqwest::header::HeaderMap,
    expected_start: u64,
    max_end: Option<u64>,
    known_total: Option<u64>,
) -> Result<(u64, u64, u64, u64)> {
    validate_content_encoding(headers)?;
    let (start, end, total) = parse_content_range_bounds(headers)?;
    if start != expected_start {
        return Err(BiliError::Other(format!(
            "Content-Range start mismatch: got {start}, expected {expected_start}"
        )));
    }
    if let Some(limit_end) = max_end {
        if end > limit_end {
            return Err(BiliError::Other(format!(
                "Content-Range end {end} exceeds requested end {limit_end}"
            )));
        }
    }
    if let Some(kt) = known_total {
        if kt > 0 && total != kt {
            return Err(BiliError::Other(format!(
                "Content-Range total mismatch: got {total}, expected {kt}"
            )));
        }
    }
    let declared_len = end
        .checked_sub(start)
        .and_then(|v| v.checked_add(1))
        .ok_or_else(|| BiliError::Other("Invalid Content-Range span overflow".into()))?;
    if declared_len == 0 {
        return Err(BiliError::Other(
            "Range 206 response declared zero length".into(),
        ));
    }
    if let Some(cl) = parse_content_length_strict(headers)? {
        if cl != declared_len {
            return Err(BiliError::Other(format!(
                "Content-Length mismatch on 206 response: got {cl}, expected {declared_len}"
            )));
        }
    }
    Ok((start, end, total, declared_len))
}

/// Remove a stale transfer directory safely, creating a clean fresh directory.
pub(crate) fn reset_transfer_dir(transfer_dir: &Path) -> Result<()> {
    if transfer_dir.exists() {
        let _ = fs::remove_dir_all(transfer_dir);
    }
    fs::create_dir_all(transfer_dir)?;
    Ok(())
}

/// Build the controlled path for a segment file inside `transfer_dir`.
pub(crate) fn seg_file_path(transfer_dir: &Path, index: usize) -> PathBuf {
    transfer_dir.join(controlled_seg_filename(index))
}
