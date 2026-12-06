use crate::error::{BiliError, Result};
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Resolve a configured FFmpeg path by checking:
/// 1. Direct path if it exists on disk.
/// 2. Ancestor directories of current working directory (handles running from `rust/` or `rust/apps/desktop/src-tauri/`).
/// 3. Executable directory (handles packaged desktop/CLI binaries).
/// 4. Falls back to the configured string (e.g. `"ffmpeg"` on `PATH`).
pub fn resolve_ffmpeg_path(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    let candidate = Path::new(trimmed);
    if !trimmed.is_empty() && candidate.exists() {
        return candidate.to_path_buf();
    }

    let relative_names: Vec<&str> = if trimmed.is_empty() || trimmed == "ffmpeg" || trimmed == "ffmpeg.exe" {
        vec![
            "resources/ffmpeg.exe",
            "release/ffmpeg.exe",
            "release/ffmpeg",
            "ffmpeg.exe",
            "ffmpeg",
        ]
    } else {
        vec![
            trimmed,
            "resources/ffmpeg.exe",
            "release/ffmpeg.exe",
            "release/ffmpeg",
            "ffmpeg.exe",
        ]
    };

    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors().take(7) {
            for rel in &relative_names {
                let p = ancestor.join(rel);
                if p.is_file() {
                    return p;
                }
            }
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            for ancestor in exe_dir.ancestors().take(5) {
                for rel in &relative_names {
                    let p = ancestor.join(rel);
                    if p.is_file() {
                        return p;
                    }
                }
            }
        }
    }

    PathBuf::from(if trimmed.is_empty() { "ffmpeg" } else { trimmed })
}

fn ffmpeg_command(resolved: &Path) -> Command {
    let mut cmd = Command::new(resolved);
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Check whether the configured FFmpeg binary is callable and return its version banner.
pub async fn check_ffmpeg(ffmpeg_path: &str) -> Result<String> {
    let resolved = resolve_ffmpeg_path(ffmpeg_path);
    let output = ffmpeg_command(&resolved)
        .arg("-version")
        .output()
        .await
        .map_err(|e| {
            BiliError::Ffmpeg(format!(
                "Cannot execute '{}' (resolved: '{}'): {e}",
                ffmpeg_path,
                resolved.display()
            ))
        })?;

    if !output.status.success() {
        return Err(BiliError::Ffmpeg(format!(
            "FFmpeg exited with status {}",
            output.status
        )));
    }
    let first_line = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("ffmpeg")
        .to_string();
    Ok(format!("{first_line} [{}]", resolved.display()))
}

/// Mux separate DASH video and audio `.m4s` files into a single `.mp4` container without re-encoding.
pub async fn mux_video_audio(
    ffmpeg_path: &str,
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
) -> Result<()> {
    if let Some(parent) = output_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let resolved = resolve_ffmpeg_path(ffmpeg_path);
    let output = ffmpeg_command(&resolved)
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(video_path)
        .arg("-i")
        .arg(audio_path)
        .args(["-c", "copy"])
        .arg(output_path)
        .output()
        .await
        .map_err(|e| {
            BiliError::Ffmpeg(format!(
                "Failed to launch FFmpeg '{}': {e}",
                resolved.display()
            ))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BiliError::Ffmpeg(format!("FFmpeg mux failed: {stderr}")));
    }

    let out_meta = tokio::fs::metadata(output_path).await?;
    if out_meta.len() == 0 {
        return Err(BiliError::Ffmpeg("FFmpeg produced an empty output file".into()));
    }
    Ok(())
}

/// Remux a single video or audio stream into the target container (`-c copy`).
pub async fn remux_single(
    ffmpeg_path: &str,
    input_path: &Path,
    output_path: &Path,
    audio_only: bool,
) -> Result<()> {
    if let Some(parent) = output_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let resolved = resolve_ffmpeg_path(ffmpeg_path);
    let mut cmd = ffmpeg_command(&resolved);
    cmd.args(["-y", "-loglevel", "error", "-i"]).arg(input_path);
    if audio_only {
        cmd.args(["-vn", "-c:a", "copy"]);
    } else {
        cmd.args(["-c", "copy"]);
    }
    cmd.arg(output_path);

    let output = cmd.output().await.map_err(|e| {
        BiliError::Ffmpeg(format!(
            "Failed to launch FFmpeg '{}': {e}",
            resolved.display()
        ))
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BiliError::Ffmpeg(format!("FFmpeg remux failed: {stderr}")));
    }
    Ok(())
}

/// Concatenate multiple FLV/MP4 segments via FFmpeg concat demuxer.
pub async fn concat_segments(
    ffmpeg_path: &str,
    segments: &[std::path::PathBuf],
    output_path: &Path,
) -> Result<()> {
    if let Some(parent) = output_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let list_path = output_path.with_extension("concat.txt");
    let mut list_content = String::new();
    for seg in segments {
        let escaped = seg.to_string_lossy().replace('\'', "'\\''");
        list_content.push_str(&format!("file '{escaped}'\n"));
    }
    tokio::fs::write(&list_path, list_content).await?;

    let resolved = resolve_ffmpeg_path(ffmpeg_path);
    let output = ffmpeg_command(&resolved)
        .args(["-y", "-loglevel", "error", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list_path)
        .args(["-c", "copy"])
        .arg(output_path)
        .output()
        .await
        .map_err(|e| {
            BiliError::Ffmpeg(format!(
                "Failed to launch FFmpeg '{}': {e}",
                resolved.display()
            ))
        })?;

    let _ = tokio::fs::remove_file(&list_path).await;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BiliError::Ffmpeg(format!("FFmpeg concat failed: {stderr}")));
    }
    Ok(())
}
