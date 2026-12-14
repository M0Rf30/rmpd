// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::ResponseBuilder;
#[cfg(not(feature = "fingerprint"))]
use super::utils::ACK_ERROR_UNKNOWN;
#[cfg(feature = "fingerprint")]
use super::utils::{ACK_ERROR_NO_EXIST, ACK_ERROR_SYS, ACK_ERROR_UNKNOWN};
use crate::state::AppState;
#[cfg(feature = "fingerprint")]
use rmpd_library::Fingerprinter;
use std::path::PathBuf;
#[cfg(feature = "fingerprint")]
use tracing::{debug, error};

/// Generate an audio fingerprint for a file
///
/// Uses Chromaprint to generate an AcoustID-compatible fingerprint.
/// The fingerprint can be used with the AcoustID service to identify music.
///
/// This operation is CPU-intensive and runs in a blocking task pool.
/// Only the first 120 seconds of audio are processed.
#[cfg(feature = "fingerprint")]
pub async fn handle_getfingerprint_command(state: &AppState, uri: &str) -> String {
    // Resolve the URI to an actual file path
    let path = match resolve_music_path(state, uri) {
        Ok(p) => p,
        Err(e) => {
            return ResponseBuilder::error(ACK_ERROR_NO_EXIST, 0, "getfingerprint", &e);
        }
    };

    // Check if file exists
    if !path.is_file() {
        return ResponseBuilder::error(
            ACK_ERROR_NO_EXIST,
            0,
            "getfingerprint",
            &format!("File not found: {uri}"),
        );
    }

    debug!("generating fingerprint for: {}", path.display());

    // Generate fingerprint in blocking task (CPU-intensive)
    match tokio::task::spawn_blocking(move || {
        let mut fingerprinter = Fingerprinter::new()?;
        fingerprinter.fingerprint_file(&path)
    })
    .await
    {
        Ok(Ok(fingerprint)) => {
            let mut resp = ResponseBuilder::new();
            resp.field("chromaprint", &fingerprint);
            resp.ok()
        }
        Ok(Err(e)) => {
            error!("fingerprinting failed: {}", e);
            // Match MPD's error format: ACK [5@0] {} <error message>
            ResponseBuilder::error(ACK_ERROR_UNKNOWN, 0, "", &e.to_string())
        }
        Err(_) => {
            error!("fingerprinting task panicked");
            ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "getfingerprint",
                "Fingerprinting task panicked",
            )
        }
    }
}

/// Built without the `fingerprint` feature (chromaprint's C library not
/// linked); returns a "not supported" ACK instead of failing to build. See
/// `rmpd-library/Cargo.toml`'s `fingerprint` feature for how to enable this
/// command.
#[cfg(not(feature = "fingerprint"))]
pub async fn handle_getfingerprint_command(_state: &AppState, _uri: &str) -> String {
    ResponseBuilder::error(
        ACK_ERROR_UNKNOWN,
        0,
        "getfingerprint",
        "not supported, rmpd was built without the fingerprint feature",
    )
}

/// Resolve a URI to an absolute file path inside the music directory.
///
/// Delegates to [`super::database::resolve_safe_music_path`] (absolute paths,
/// `..`/`.`/empty segments and symlink escapes are rejected). Every rejection
/// yields the same "File not found" message as a missing file, so the command
/// cannot be used to probe which paths exist outside the music directory.
// Only the fingerprint-enabled handler calls this, but its unit tests run in
// both configurations, so keep it compiled rather than cfg-ing it out.
#[cfg_attr(not(feature = "fingerprint"), allow(dead_code))]
fn resolve_music_path(state: &AppState, uri: &str) -> Result<PathBuf, String> {
    let music_dir = state
        .music_dir
        .as_ref()
        .ok_or_else(|| "Music directory not configured".to_string())?;
    super::database::resolve_safe_music_path(music_dir, uri)
        .map_err(|()| format!("File not found: {uri}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_music_path_traversal() {
        let state = AppState::with_paths("/tmp/db".to_string(), "/music".to_string());

        // Rejected with the same message as a missing file (no oracle).
        let result = resolve_music_path(&state, "../etc/passwd");
        assert_eq!(result.unwrap_err(), "File not found: ../etc/passwd");
    }

    #[test]
    fn test_resolve_music_path_rejects_absolute_and_accepts_dotted_names() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_str().unwrap().to_string();
        let state = AppState::with_paths("/tmp/db".to_string(), dir);

        // An absolute URI must not replace the music directory.
        assert!(resolve_music_path(&state, "//etc/passwd").is_err());
        assert!(resolve_music_path(&state, "/etc/passwd").is_err());
        // A file name merely containing ".." is legitimate.
        std::fs::write(tmp.path().join("a..b.flac"), b"x").unwrap();
        let resolved = resolve_music_path(&state, "a..b.flac").unwrap();
        assert!(resolved.ends_with("a..b.flac"));
    }

    #[test]
    fn test_resolve_music_path_normal() {
        let state = AppState::with_paths("/tmp/db".to_string(), "/tmp".to_string());

        // Normal path should work (even if file doesn't exist)
        let result = resolve_music_path(&state, "music/song.mp3");
        assert!(result.is_ok());
    }

    #[cfg(feature = "fingerprint")]
    #[tokio::test]
    async fn test_getfingerprint_no_music_dir() {
        let state = AppState::new();

        let response = handle_getfingerprint_command(&state, "song.mp3").await;

        // Should return error about missing music directory
        assert!(response.contains("ACK"));
        assert!(response.contains("Music directory"));
    }

    #[cfg(feature = "fingerprint")]
    #[tokio::test]
    async fn test_getfingerprint_nonexistent_file() {
        let state = AppState::with_paths("/tmp/db".to_string(), "/tmp".to_string());

        let response = handle_getfingerprint_command(&state, "nonexistent.mp3").await;

        // Should return error about file not found
        assert!(response.contains("ACK"));
        assert!(response.contains("not found"));
    }
}
