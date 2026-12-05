// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Partition commands
//!
//! rmpd partitions are *output groups*: each partition owns a set of audio
//! outputs, and a client's current partition selects which group `outputs`,
//! `enableoutput`, `disableoutput`, `toggleoutput`, `outputset` and
//! `moveoutput` act on (and what `status` reports as `partition`). The queue,
//! player and playback status are daemon-wide and shared by all partitions;
//! MPD's independent per-partition queues and players are not implemented.
//!
//! - newpartition: create a partition
//! - delpartition: delete a partition (not "default", not one that still has
//!   outputs); clients that were in it fall back to "default"
//! - partition: switch this client to a partition
//! - listpartitions: list partitions in creation order
//! - moveoutput: move an output into this client's partition

use super::utils::{
    ACK_ERROR_ARG, ACK_ERROR_EXIST, ACK_ERROR_NO_EXIST, ACK_ERROR_SYS, ACK_ERROR_UNKNOWN,
};
use super::{AppState, ResponseBuilder};
use crate::connection::ConnectionState;
use tracing::info;

/// Switch to a specific partition
///
/// Changes the client's current partition: output commands and `status`
/// then use it.
///
/// Returns:
/// - OK if partition exists
/// - ACK `[50@0]` {partition} No such partition
pub async fn handle_partition_command(
    state: &AppState,
    conn_state: &mut ConnectionState,
    name: &str,
) -> String {
    // Check if partition manager is available
    let manager = match &state.partition_manager {
        Some(m) => m,
        None => {
            return ResponseBuilder::error(
                ACK_ERROR_SYS,
                0,
                "partition",
                "Partition support not initialized",
            );
        }
    };

    // set_client_partition fails when the partition does not exist
    if manager
        .set_client_partition(conn_state.id, name)
        .await
        .is_ok()
    {
        info!("client switching to partition: {}", name);
        conn_state.current_partition = name.to_string();
        ResponseBuilder::new().ok()
    } else {
        ResponseBuilder::error(
            ACK_ERROR_NO_EXIST,
            0,
            "partition",
            "partition does not exist",
        )
    }
}

/// List all available partitions
///
/// Returns a list of all partition names.
///
/// Response format:
/// ```text
/// partition: default
/// partition: bedroom
/// partition: kitchen
/// OK
/// ```
pub async fn handle_listpartitions_command(state: &AppState) -> String {
    let mut resp = ResponseBuilder::new();

    let names = match &state.partition_manager {
        Some(m) => m.list_partitions().await,
        // If no partition manager, MPD still always has "default".
        None => vec!["default".to_string()],
    };
    for name in names {
        resp.field("partition", &name);
    }
    resp.ok()
}

/// Create a new partition
///
/// Creates a new, initially empty, output group.
///
/// Returns:
/// - OK if partition created successfully
/// - ACK `[56@0]` {newpartition} name already exists
/// - ACK `[2@0]` {newpartition} bad name
fn is_valid_partition_name(name: &str) -> bool {
    // MPD's IsValidPartitionName: non-empty, alphanumeric plus '-'/'_'.
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub async fn handle_newpartition_command(state: &AppState, name: &str) -> String {
    if !is_valid_partition_name(name) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "newpartition", "bad name");
    }

    let manager = match &state.partition_manager {
        Some(m) => m,
        None => {
            return ResponseBuilder::error(
                50,
                0,
                "newpartition",
                "Partition support not initialized",
            );
        }
    };

    match manager.create_partition(name.to_string()).await {
        Ok(_) => {
            info!("created new partition: {}", name);
            state
                .event_bus
                .emit(rmpd_core::event::Event::PartitionsChanged);
            ResponseBuilder::new().ok()
        }
        Err(e) if e.contains("already exists") => {
            ResponseBuilder::error(ACK_ERROR_EXIST, 0, "newpartition", "name already exists")
        }
        Err(_) => {
            ResponseBuilder::error(ACK_ERROR_UNKNOWN, 0, "newpartition", "too many partitions")
        }
    }
}

/// Delete an existing partition
///
/// Cannot delete the default partition or one that still has outputs
/// assigned. Clients in the deleted partition are moved to "default".
///
/// Returns:
/// - OK if partition deleted successfully
/// - ACK `[5@0]` {delpartition} cannot delete the default partition
/// - ACK `[50@0]` {delpartition} no such partition
pub async fn handle_delpartition_command(state: &AppState, name: &str) -> String {
    if !is_valid_partition_name(name) {
        return ResponseBuilder::error(ACK_ERROR_ARG, 0, "delpartition", "bad name");
    }

    let manager = match &state.partition_manager {
        Some(m) => m,
        None => {
            return ResponseBuilder::error(
                50,
                0,
                "delpartition",
                "Partition support not initialized",
            );
        }
    };

    match manager.delete_partition(name).await {
        Ok(_) => {
            info!("deleted partition: {}", name);
            state
                .event_bus
                .emit(rmpd_core::event::Event::PartitionsChanged);
            ResponseBuilder::new().ok()
        }
        Err(e) if e.contains("Cannot delete default") => ResponseBuilder::error(
            ACK_ERROR_UNKNOWN,
            0,
            "delpartition",
            "cannot delete the default partition",
        ),
        Err(e) if e.contains("not found") || e.contains("Not found") => {
            ResponseBuilder::error(ACK_ERROR_NO_EXIST, 0, "delpartition", "no such partition")
        }
        Err(e) if e.contains("still has outputs") => ResponseBuilder::error(
            ACK_ERROR_UNKNOWN,
            0,
            "delpartition",
            "partition still has outputs",
        ),
        Err(_) => ResponseBuilder::error(
            ACK_ERROR_UNKNOWN,
            0,
            "delpartition",
            "cannot delete the default partition",
        ),
    }
}

/// Move an output to the current partition
///
/// Transfers ownership of an output from its current partition to the
/// client's current partition.
///
/// Returns:
/// - OK if output moved successfully
/// - ACK `[50@0]` {moveoutput} No such output
/// - ACK `[50@0]` {moveoutput} Output move failed
pub async fn handle_moveoutput_command(
    state: &AppState,
    conn_state: &ConnectionState,
    output_name: &str,
) -> String {
    let manager = match &state.partition_manager {
        Some(m) => m,
        None => {
            return ResponseBuilder::error(
                50,
                0,
                "moveoutput",
                "Partition support not initialized",
            );
        }
    };

    // Find output by name
    let outputs = state.outputs.read().await;
    let output = outputs.iter().find(|o| o.name == output_name);

    let (output_id, current_partition) = match output {
        Some(o) => (o.id, o.partition.clone()),
        None => {
            return ResponseBuilder::error(ACK_ERROR_NO_EXIST, 0, "moveoutput", "No such output");
        }
    };

    let to = &conn_state.current_partition;

    // Check if output is already assigned to target partition (via OutputInfo)
    if current_partition.as_deref() == Some(to.as_str()) {
        return ResponseBuilder::new().ok();
    }

    // Determine source partition (currently we assume it's in some partition)
    // For now, we'll try to find which partition has this output
    let partitions = manager.list_partitions().await;
    let mut source_partition = None;

    for part_name in &partitions {
        if let Some(partition) = manager.get_partition(part_name).await {
            let assigned_outputs = partition.get_outputs().await;
            if assigned_outputs.contains(&output_id) {
                source_partition = Some(part_name.clone());
                break;
            }
        }
    }

    // If source partition is found, perform the move
    let move_result = if let Some(found_partition) = source_partition {
        // Output is assigned to a known partition, do full move
        let from = found_partition;
        info!("moving output from '{}' to '{}'", from, to);
        manager.move_output(output_id, &from, to).await
    } else {
        // Output is not assigned to any partition yet, just assign to target
        info!("assigning unassigned output to '{}'", to);
        let target = manager.get_partition(to).await;
        if let Some(target_partition) = target {
            target_partition.assign_output(output_id).await;
            Ok(())
        } else {
            Err(format!("Target partition not found: {}", to))
        }
    };

    match move_result {
        Ok(_) => {
            // Update OutputInfo to reflect new partition ownership
            drop(outputs); // Release read lock before acquiring write lock
            {
                let mut outputs_mut = state.outputs.write().await;
                if let Some(output) = outputs_mut.iter_mut().find(|o| o.id == output_id) {
                    output.partition = Some(to.clone());
                }
            }

            state
                .event_bus
                .emit(rmpd_core::event::Event::OutputsChanged);

            info!("moved output '{}' to partition '{}'", output_name, to);
            ResponseBuilder::new().ok()
        }
        Err(e) => ResponseBuilder::error(
            ACK_ERROR_SYS,
            0,
            "moveoutput",
            &format!("Output move failed: {}", e),
        ),
    }
}

/// Bring a connection's cached `current_partition` in line with the
/// manager's record, so a client whose partition was deleted by another
/// connection falls back to "default" before its next command runs.
pub async fn sync_client_partition(state: &AppState, conn_state: &mut ConnectionState) {
    if let Some(manager) = &state.partition_manager
        && let Some(current) = manager.client_partition(conn_state.id)
        && current != conn_state.current_partition
    {
        conn_state.current_partition = current;
    }
}
