use crate::error::Result;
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
    pub downloaded_at_ms: i64,
}

/// Persistent JSON download history store (`config/history.json`), newest entries first.
pub struct DownloadHistory {
    file_path: PathBuf,
    entries: RwLock<Vec<DownloadHistoryEntry>>,
}

impl DownloadHistory {
    pub fn open(file_path: impl AsRef<Path>) -> Result<Self> {
        let path = file_path.as_ref().to_path_buf();
        let entries = if path.exists() {
            let content = fs::read_to_string(&path)?;
            serde_json::from_str::<Vec<DownloadHistoryEntry>>(&content).unwrap_or_default()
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
            downloaded_at_ms: Utc::now().timestamp_millis(),
        };

        let mut guard = self.entries.write().unwrap();
        guard.insert(0, entry.clone());
        // Cap persisted history at 2000 entries to keep JSON light
        if guard.len() > 2000 {
            guard.truncate(2000);
        }
        self.save_locked(&guard)?;
        Ok(entry)
    }

    pub fn list(&self, keyword: Option<&str>) -> Vec<DownloadHistoryEntry> {
        let guard = self.entries.read().unwrap();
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
        let mut guard = self.entries.write().unwrap();
        let Some(pos) = guard.iter().position(|e| e.id == id) else {
            return Ok(None);
        };
        let removed = guard.remove(pos);
        self.save_locked(&guard)?;
        Ok(Some(removed))
    }

    pub fn clear(&self) -> Result<()> {
        let mut guard = self.entries.write().unwrap();
        guard.clear();
        self.save_locked(&guard)?;
        Ok(())
    }

    pub fn count(&self) -> usize {
        self.entries.read().unwrap().len()
    }

    fn save_locked(&self, entries: &[DownloadHistoryEntry]) -> Result<()> {
        if let Some(parent) = self.file_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(entries)?;
        fs::write(&self.file_path, json)?;
        Ok(())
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

        // Reload from disk to verify persistence
        let reloaded = DownloadHistory::open(&path).unwrap();
        assert_eq!(reloaded.count(), 1);
    }
}
