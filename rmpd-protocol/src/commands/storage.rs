// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Storage and mount commands
//!
//! MPD supports mounting remote storage locations and discovering network neighbors.
//! This module handles storage-related commands.
//!
//! IMPLEMENTATION STATUS:
//! - listneighbors: ✅ Fully implemented with mDNS discovery
//! - mount/unmount/listmounts: ✅ Tier 1 (tracking) + Tier 2 (actual mounting) implemented

use super::ResponseBuilder;
use super::utils::{ACK_ERROR_ARG, ACK_ERROR_SYS};
use crate::state::AppState;
use rmpd_core::storage::platform::get_default_backend;
use std::path::PathBuf;

/// Mount a storage location
///
/// Tier 2 Implementation: Performs actual filesystem mounting using platform backends.
/// URI format: protocol://address/path (e.g., nfs://192.168.1.100/music)
///
/// Supports NFS, SMB/CIFS, and WebDAV (with davfs2) on Linux.
/// Requires appropriate permissions (may need sudo/polkit configuration).
///
/// Set `disable_actual_mount` on AppState to disable actual mounting
/// and only track mounts in registry (Tier 1 mode).
pub async fn handle_mount_command(state: &AppState, path: &str, uri: &str) -> String {
    // Mirrors MPD's `handle_mount` (src/command/StorageCommands.cxx): an
    // empty mount point, or any containing '/' ("allow only top-level mounts
    // for now"), is a "Bad mount point". "." and ".." are additionally
    // rejected here because rmpd really mounts at `<music_dir>/<path>`, so
    // they would otherwise escape the music directory.
    if path.is_empty() || path.contains('/') || path == "." || path == ".." {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "mount", "Bad mount point");
    }

    // Held until the mount is registered, so two concurrent `mount`s of the
    // same point or storage cannot both pass the checks below.
    let _mount_guard = state.mount_lock.lock().await;

    // Any registered entry at this mount point (tracked or really mounted)
    // makes it busy (MPD: `composite.IsMountPoint`).
    if state.mount_registry.get(path).await.is_some() {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "mount", "Mount point busy");
    }

    // The same remote storage may only be mounted once (MPD:
    // `composite.IsMounted(remote_uri)`).
    if state
        .mount_registry
        .list()
        .await
        .iter()
        .any(|m| m.uri == uri)
    {
        return ResponseBuilder::error(
            ACK_ERROR_ARG,
            0,
            "mount",
            "This storage is already mounted",
        );
    }

    // Check if music directory is configured
    let music_dir = match &state.music_dir {
        Some(dir) => dir,
        None => {
            return ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "mount",
                "Music directory not configured",
            );
        }
    };

    // Create full mountpoint path
    let mountpoint = PathBuf::from(music_dir).join(path);

    if !state.disable_actual_mount {
        // Tier 2: Perform actual mounting
        tracing::info!(
            "mounting {} to {}",
            rmpd_core::path::redact_uri(uri),
            mountpoint.display()
        );

        // Never mount through a symlink planted at the mount point: it would
        // redirect the mount outside the music directory.
        if tokio::fs::symlink_metadata(&mountpoint)
            .await
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return ResponseBuilder::error(
                ACK_ERROR_ARG,
                0,
                "mount",
                "Mount point is a symbolic link",
            );
        }

        // Create mountpoint directory if it doesn't exist
        if let Err(e) = tokio::fs::create_dir_all(&mountpoint).await {
            return ResponseBuilder::error(
                50,
                0,
                "mount",
                &format!("Failed to create mountpoint: {e}"),
            );
        }

        // Perform mount in blocking task (system calls)
        let uri_clone = uri.to_string();
        let mountpoint_clone = mountpoint.clone();

        match tokio::task::spawn_blocking(move || {
            let backend = get_default_backend();
            backend.mount(&uri_clone, &mountpoint_clone, &[])
        })
        .await
        {
            Ok(Ok(_)) => {
                tracing::info!(
                    "successfully mounted {} to {}",
                    rmpd_core::path::redact_uri(uri),
                    mountpoint.display()
                );

                // Register as mounted in registry
                if let Err(e) = state
                    .mount_registry
                    .register_mounted(path.to_string(), uri.to_string())
                    .await
                {
                    tracing::error!("failed to register mount: {}", e);
                    return ResponseBuilder::error(
                        50,
                        0,
                        "mount",
                        &format!("Mount succeeded but registration failed: {e}"),
                    );
                }

                state.event_bus.emit(rmpd_core::event::Event::MountsChanged);
                ResponseBuilder::new().ok()
            }
            Ok(Err(e)) => {
                tracing::error!("mount failed: {}", e);
                ResponseBuilder::error(ACK_ERROR_SYS, 0, "mount", &format!("Mount failed: {e}"))
            }
            Err(_) => {
                tracing::error!("mount task panicked");
                ResponseBuilder::error(ACK_ERROR_SYS, 0, "mount", "Mount task panicked")
            }
        }
    } else {
        // Tier 1: Only register mount without actual mounting
        match state
            .mount_registry
            .register(path.to_string(), uri.to_string())
            .await
        {
            Ok(_) => {
                state.event_bus.emit(rmpd_core::event::Event::MountsChanged);
                ResponseBuilder::new().ok()
            }
            Err(e) => ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "mount",
                &format!("Mount registration failed: {e}"),
            ),
        }
    }
}

/// Unmount a storage location
///
/// Tier 2 Implementation: Performs actual filesystem unmounting using platform backends.
///
/// Set `disable_actual_mount` on AppState to disable actual unmounting
/// and only remove from registry (Tier 1 mode).
pub async fn handle_unmount_command(state: &AppState, path: &str) -> String {
    // MPD: empty mount point is always rejected ("Bad mount point").
    if path.is_empty() {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "unmount", "Bad mount point");
    }

    if state.mount_registry.get(path).await.is_none() {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "unmount", "Not a mount point");
    }

    // Check if music directory is configured
    let music_dir = match &state.music_dir {
        Some(dir) => dir,
        None => {
            return ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "unmount",
                "Music directory not configured",
            );
        }
    };

    // Create full mountpoint path
    let mountpoint = PathBuf::from(music_dir).join(path);

    if !state.disable_actual_mount {
        // Tier 2: Perform actual unmounting
        tracing::info!("unmounting {}", mountpoint.display());

        // Perform unmount in blocking task (system calls)
        let mountpoint_clone = mountpoint.clone();

        match tokio::task::spawn_blocking(move || {
            let backend = get_default_backend();
            backend.unmount(&mountpoint_clone)
        })
        .await
        {
            Ok(Ok(_)) => {
                tracing::info!("successfully unmounted {}", mountpoint.display());

                // Remove from registry
                if let Err(e) = state.mount_registry.unmount(path).await {
                    tracing::error!("failed to unregister mount: {}", e);
                }

                state.event_bus.emit(rmpd_core::event::Event::MountsChanged);
                ResponseBuilder::new().ok()
            }
            Ok(Err(e)) => {
                // The storage is still mounted at the OS level: keep it
                // registered so a later `mount` cannot stack on top of it.
                tracing::error!("unmount failed: {}", e);
                ResponseBuilder::error(ACK_ERROR_SYS, 0, "unmount", &format!("Unmount failed: {e}"))
            }
            Err(_) => {
                tracing::error!("unmount task panicked");
                ResponseBuilder::error(ACK_ERROR_SYS, 0, "unmount", "Unmount task panicked")
            }
        }
    } else {
        // Tier 1: Only remove from registry
        match state.mount_registry.unmount(path).await {
            Ok(_) => {
                state.event_bus.emit(rmpd_core::event::Event::MountsChanged);
                ResponseBuilder::new().ok()
            }
            Err(e) => {
                ResponseBuilder::error(ACK_ERROR_SYS, 0, "unmount", &format!("Unmount failed: {e}"))
            }
        }
    }
}

/// List all mounted storage locations
///
/// Returns registered mounts in MPD format:
/// - mount: uri
/// - storage: path
pub async fn handle_listmounts_command(state: &AppState) -> String {
    let mounts = state.mount_registry.list().await;
    let mut resp = ResponseBuilder::new();

    for mount in mounts {
        resp.field("mount", &mount.path);
        resp.field("storage", &mount.uri);
    }
    resp.ok()
}

/// List network neighbors for storage discovery
///
/// Scans the local network for MPD servers, SMB shares, NFS servers, and HTTP/WebDAV services.
/// Uses mDNS/DNS-SD for discovery. Results are cached for 5 minutes.
///
/// Returns:
/// - neighbor: protocol://address (e.g., mpd://192.168.1.100:6600)
/// - name: friendly_name (service name from mDNS)
///
/// If discovery service is unavailable, returns empty list.
pub async fn handle_listneighbors_command(state: &AppState) -> String {
    // Check if discovery service is available
    let discovery = match &state.discovery {
        Some(d) => d,
        None => {
            // No discovery plugin configured — return empty OK (MPD behaviour)
            return ResponseBuilder::new().ok();
        }
    };

    // Scan for network services
    match discovery.scan_services().await {
        Ok(neighbors) => {
            let mut resp = ResponseBuilder::new();

            for neighbor in neighbors {
                // Format: neighbor: protocol://address
                resp.field(
                    "neighbor",
                    format!("{}://{}", neighbor.protocol, neighbor.address),
                );
                resp.field("name", &neighbor.name);
            }

            resp.ok()
        }
        Err(e) => {
            // Log error but return empty list (graceful degradation)
            tracing::error!("network discovery failed: {}", e);
            ResponseBuilder::new().ok()
        }
    }
}
