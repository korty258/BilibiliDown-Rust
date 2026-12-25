use crate::error::Result;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use uuid::Uuid;

/// Atomically write bytes to `path` by writing to a sibling temporary file, calling `sync_all()`,
/// and renaming over the destination. Prevents truncated or corrupted files on crash/power loss.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    write_atomic_impl(path, data, false)
}

/// Atomically write sensitive bytes (e.g. cookies), restricting permissions to `0o600` on Unix.
pub fn write_atomic_private(path: &Path, data: &[u8]) -> Result<()> {
    write_atomic_impl(path, data, true)
}

fn write_atomic_impl(path: &Path, data: &[u8], private_mode: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let tmp_name = format!(".{file_name}.tmp.{}", Uuid::new_v4().simple());
    let tmp_path = path.with_file_name(tmp_name);

    let write_res = (|| -> Result<()> {
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            if private_mode {
                opts.mode(0o600);
            }
            opts.open(&tmp_path)?
        };
        #[cfg(not(unix))]
        let mut file = {
            let _ = private_mode;
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?
        };
        #[cfg(unix)]
        if private_mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }

        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}
