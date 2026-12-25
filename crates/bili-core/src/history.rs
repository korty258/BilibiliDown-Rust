use crate::error::Result;
use crate::fs_util::write_atomic;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadHistoryEntry {
    pub id: String,
    pub av_id: String,
    pub cid: u64,
    pub page: u32,
    pub av_title: String,
    pub title: String,
    pub up_name: String,
    pub qn: u32,
    pub output_path: String,
    pub file_size: u64,
    #[serde(default)]
    pub content_uri: Option<String>,
    #[serde(default)]
    pub mode: Option<crate::model::DownloadMode>,
    pub downloaded_at_ms: i64,
}

/// Maximum number of persisted entries retained in `history.json`.
pub const MAX_HISTORY_ENTRIES: usize = 2000;

/// Persistent JSON download history store (`config/history.json`), newest entries first.
/// Uses atomic writes, lock-poison recovery, and corrupt-file backup so history is never silently wiped.
pub struct DownloadHistory {
    file_path: PathBuf,
    entries: RwLock<Vec<DownloadHistoryEntry>>,
}

impl DownloadHistory {
    pub fn open(file_path: impl AsRef<Path>) -> Result<Self> {
        let path = file_path.as_ref().to_path_buf();
        let entries = if path.exists() {
            let content = fs::read_to_string(&path)?;
            if content.trim().is_empty() {
                Vec::new()
            } else {
                match serde_json::from_str::<Vec<DownloadHistoryEntry>>(&content) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        let ts = Utc::now().timestamp();
                        let backup_name = format!("history.json.corrupt.{ts}");
                        let backup_path = path.with_file_name(backup_name);
                        let _ = fs::copy(&path, &backup_path);
                        tracing::error!(
                            "Corrupted history file at '{}': {err}. Backed up to '{}'",
                            path.display(),
                            backup_path.display()
                        );
                        Vec::new()
                    }
                }
            }
        } else {
            Vec::new()
        };

        Ok(Self {
            file_path: path,
            entries: RwLock::new(entries),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        av_id: &str,
        cid: u64,
        page: u32,
        av_title: &str,
        title: &str,
        up_name: &str,
        qn: u32,
        output_path: &str,
        file_size: u64,
    ) -> Result<DownloadHistoryEntry> {
        self.record_with_uri(
            av_id,
            cid,
            page,
            av_title,
            title,
            up_name,
            qn,
            output_path,
            file_size,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_with_uri(
        &self,
        av_id: &str,
        cid: u64,
        page: u32,
        av_title: &str,
        title: &str,
        up_name: &str,
        qn: u32,
        output_path: &str,
        file_size: u64,
        content_uri: Option<String>,
    ) -> Result<DownloadHistoryEntry> {
        self.record_full(
            av_id,
            cid,
            page,
            av_title,
            title,
            up_name,
            qn,
            output_path,
            file_size,
            content_uri,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_full(
        &self,
        av_id: &str,
        cid: u64,
        page: u32,
        av_title: &str,
        title: &str,
        up_name: &str,
        qn: u32,
        output_path: &str,
        file_size: u64,
        content_uri: Option<String>,
        mode: Option<crate::model::DownloadMode>,
    ) -> Result<DownloadHistoryEntry> {
        let entry = DownloadHistoryEntry {
            id: Uuid::new_v4().to_string(),
            av_id: av_id.to_string(),
            cid,
            page,
            av_title: av_title.to_string(),
            title: title.to_string(),
            up_name: up_name.to_string(),
            qn,
            output_path: output_path.to_string(),
            file_size,
            content_uri,
            mode,
            downloaded_at_ms: Utc::now().timestamp_millis(),
        };

        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let mut next = guard.clone();
        next.insert(0, entry.clone());
        if next.len() > MAX_HISTORY_ENTRIES {
            next.truncate(MAX_HISTORY_ENTRIES);
        }
        self.save_locked(&next)?;
        // Only mutate in-memory state after persistence succeeds.
        *guard = next;
        Ok(entry)
    }

    pub fn list(&self, keyword: Option<&str>) -> Vec<DownloadHistoryEntry> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let Some(kw) = keyword.map(str::trim).filter(|s| !s.is_empty()) else {
            return guard.clone();
        };
        let lower = kw.to_lowercase();
        guard
            .iter()
            .filter(|e| {
                e.av_title.to_lowercase().contains(&lower)
                    || e.title.to_lowercase().contains(&lower)
                    || e.av_id.to_lowercase().contains(&lower)
                    || e.up_name.to_lowercase().contains(&lower)
                    || e.output_path.to_lowercase().contains(&lower)
            })
            .cloned()
            .collect()
    }

    pub fn remove(&self, id: &str) -> Result<Option<DownloadHistoryEntry>> {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let Some(pos) = guard.iter().position(|e| e.id == id) else {
            return Ok(None);
        };
        let mut next = guard.clone();
        let removed = next.remove(pos);
        self.save_locked(&next)?;
        *guard = next;
        Ok(Some(removed))
    }

    pub fn clear(&self) -> Result<()> {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        self.save_locked(&[])?;
        guard.clear();
        Ok(())
    }

    pub fn count(&self) -> usize {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Return all recorded entries matching `(av_id, page)` (and `qn` when `strict_definition` is true),
    /// newest first.
    pub fn find_matching(
        &self,
        av_id: &str,
        page: u32,
        qn: u32,
        strict_definition: bool,
    ) -> Vec<DownloadHistoryEntry> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .filter(|e| {
                e.av_id.eq_ignore_ascii_case(av_id)
                    && e.page == page
                    && (!strict_definition || e.qn == qn)
            })
            .cloned()
            .collect()
    }

    fn save_locked(&self, entries: &[DownloadHistoryEntry]) -> Result<()> {
        let json = serde_json::to_string_pretty(entries)?;
        write_atomic(&self.file_path, json.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn records_searches_and_deletes_history() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("history.json");
        let hist = DownloadHistory::open(&path).unwrap();

        let e1 = hist
            .record(
                "BV1Yx411w777",
                1001,
                1,
                "Rust 实战",
                "第一讲",
                "Alice",
                80,
                "/tmp/a.mp4",
                1024,
            )
            .unwrap();
        let _e2 = hist
            .record(
                "BV1L9Uoa9EUx",
                1002,
                2,
                "番剧测试",
                "第二话",
                "Bob",
                64,
                "/tmp/b.mp4",
                2048,
            )
            .unwrap();

        assert_eq!(hist.count(), 2);
        assert_eq!(hist.list(Some("rust")).len(), 1);
        assert_eq!(hist.list(Some("BV1L9")).len(), 1);

        let removed = hist.remove(&e1.id).unwrap();
        assert!(removed.is_some());
        assert_eq!(hist.count(), 1);

        let reloaded = DownloadHistory::open(&path).unwrap();
        assert_eq!(reloaded.count(), 1);
    }

    #[test]
    fn backs_up_corrupted_history_instead_of_silently_wiping() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("history.json");
        fs::write(&path, "{ invalid json truncated").unwrap();

        let hist = DownloadHistory::open(&path).unwrap();
        assert_eq!(hist.count(), 0);

        let backups: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("history.json.corrupt.")
            })
            .collect();
        assert_eq!(backups.len(), 1);
    }

    #[test]
    fn legacy_json_without_mode_defaults_to_none_and_record_full_persists_mode() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("history.json");
        let legacy = r#"[
            {
                "id": "legacy-1",
                "avId": "BV1Legacy",
                "cid": 1,
                "page": 1,
                "avTitle": "Legacy",
                "title": "P1",
                "upName": "UP",
                "qn": 80,
                "outputPath": "/tmp/legacy.mp4",
                "fileSize": 123,
                "contentUri": null,
                "downloadedAtMs": 1
            }
        ]"#;
        fs::write(&path, legacy).unwrap();

        let hist = DownloadHistory::open(&path).unwrap();
        assert_eq!(hist.count(), 1);
        assert_eq!(hist.list(None)[0].mode, None);

        let recorded = hist
            .record_full(
                "BV1Legacy",
                1,
                1,
                "Legacy",
                "P1",
                "UP",
                80,
                "/tmp/all.mp4",
                456,
                Some("content://uri".into()),
                Some(crate::model::DownloadMode::All),
            )
            .unwrap();
        assert_eq!(recorded.mode, Some(crate::model::DownloadMode::All));

        let reloaded = DownloadHistory::open(&path).unwrap();
        let entries = reloaded.list(None);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].mode, Some(crate::model::DownloadMode::All));
        assert_eq!(entries[1].mode, None);
    }
}
