use crate::convert::av_str_to_bv;
use crate::error::Result;
use crate::fs_util::write_atomic;
use regex::Regex;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

fn record_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^((?:av|h|cv|opus|BV|season|au|edd_)[0-9a-zA-Z_]+)-([0-9]+)(-p[0-9]+)$")
            .expect("valid repo record regex")
    })
}

/// Download history deduplication repository (compatible with Java `config/repo.config`).
pub struct DownloadRepo {
    file_path: PathBuf,
    strict_definition: bool,
    records: RwLock<HashSet<String>>,
}

impl DownloadRepo {
    pub fn open(file_path: impl AsRef<Path>, strict_definition: bool) -> Result<Self> {
        let path = file_path.as_ref().to_path_buf();
        let mut set = HashSet::new();

        if path.exists() {
            let content = fs::read_to_string(&path)?;
            for line in content.lines() {
                if let Some(key) = normalize_key(line.trim(), strict_definition) {
                    set.insert(key);
                }
            }
        }

        Ok(Self {
            file_path: path,
            strict_definition,
            records: RwLock::new(set),
        })
    }

    pub fn make_record(av_id: &str, qn: u32, page: u32) -> String {
        format!("{av_id}-{qn}-p{page}")
    }

    pub fn contains(&self, record: &str) -> bool {
        if record.contains("-800-") || record.contains("-801-") || record.starts_with("FFmpeg") {
            return false;
        }
        let Some(key) = normalize_key(record, self.strict_definition) else {
            return false;
        };
        self.records
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&key)
    }

    pub fn insert_and_save(&self, record: &str) -> Result<bool> {
        if record.contains("-800-") || record.contains("-801-") {
            return Ok(false);
        }
        let Some(key) = normalize_key(record, self.strict_definition) else {
            return Ok(false);
        };

        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        if guard.contains(&key) {
            return Ok(false);
        }

        if let Some(parent) = self.file_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file_path)?;
        writeln!(file, "{record}")?;
        file.sync_data()?;
        // Only mutate in-memory state after persistence succeeds.
        guard.insert(key);
        Ok(true)
    }

    pub fn count(&self) -> usize {
        self.records.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Remove a record from both in-memory set and persisted `repo.config` atomically.
    pub fn remove_record(&self, record: &str) -> Result<bool> {
        let Some(target_key) = normalize_key(record, self.strict_definition) else {
            return Ok(false);
        };
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        if !guard.contains(&target_key) {
            return Ok(false);
        }
        if self.file_path.exists() {
            let content = fs::read_to_string(&self.file_path)?;
            let kept: Vec<&str> = content
                .lines()
                .filter(|line| {
                    normalize_key(line.trim(), self.strict_definition).as_deref()
                        != Some(target_key.as_str())
                })
                .collect();
            let mut out = kept.join("\n");
            if !out.is_empty() {
                out.push('\n');
            }
            write_atomic(&self.file_path, out.as_bytes())?;
        }
        guard.remove(&target_key);
        Ok(true)
    }

    /// Clear all deduplication records from memory and `repo.config` atomically.
    pub fn clear(&self) -> Result<()> {
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        if self.file_path.exists() {
            write_atomic(&self.file_path, b"")?;
        }
        guard.clear();
        Ok(())
    }
}

fn normalize_key(raw: &str, strict_definition: bool) -> Option<String> {
    let caps = record_regex().captures(raw)?;
    let raw_id = &caps[1];
    let qn = &caps[2];
    let page = &caps[3];

    let canonical_id = if raw_id.starts_with("av") {
        av_str_to_bv(raw_id).unwrap_or_else(|_| raw_id.to_string())
    } else {
        raw_id.to_string()
    };

    if strict_definition {
        Some(format!("{canonical_id}-{qn}{page}"))
    } else {
        Some(format!("{canonical_id}{page}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn normalizes_legacy_av_records_and_deduplicates() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("repo.config");
        fs::write(&path, "av250000-80-p1\n").unwrap();

        let repo = DownloadRepo::open(&path, false).unwrap();
        assert!(repo.contains("BV1Yx411w777-64-p1"));
        assert!(!repo.contains("BV1Yx411w777-80-p2"));
        assert!(!repo.contains("BV1Yx411w777-801-p1"));

        assert!(repo.insert_and_save("BV1Yx411w777-80-p2").unwrap());
        assert!(repo.contains("BV1Yx411w777-32-p2"));

        assert!(repo.remove_record("BV1Yx411w777-80-p2").unwrap());
        assert!(!repo.contains("BV1Yx411w777-80-p2"));
    }
}
