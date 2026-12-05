// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;

/// Name of the partition that always exists and cannot be deleted.
pub const DEFAULT_PARTITION: &str = "default";

/// A named partition.
///
/// rmpd partitions are *output groups*: a partition owns a set of audio
/// outputs, and clients select which group `outputs`, `enableoutput`,
/// `moveoutput`, ... act on. The queue, player and playback status are
/// daemon-wide and shared by every partition; MPD's per-partition queues and
/// players are not implemented.
#[derive(Clone, Debug)]
pub struct PartitionState {
    /// Partition name
    pub name: String,

    /// Output IDs assigned to this partition
    pub assigned_outputs: Arc<RwLock<Vec<u32>>>,
}

impl PartitionState {
    /// Create a new partition with the given name
    pub fn new(name: String) -> Self {
        Self {
            name,
            assigned_outputs: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// Assign an output to this partition
    pub async fn assign_output(&self, output_id: u32) {
        let mut outputs = self.assigned_outputs.write().await;
        if !outputs.contains(&output_id) {
            outputs.push(output_id);
        }
    }

    /// Remove an output from this partition
    pub async fn remove_output(&self, output_id: u32) {
        let mut outputs = self.assigned_outputs.write().await;
        outputs.retain(|&id| id != output_id);
    }

    /// Get all assigned output IDs
    pub async fn get_outputs(&self) -> Vec<u32> {
        self.assigned_outputs.read().await.clone()
    }
}

/// Information about a partition for serialization
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PartitionInfo {
    pub name: String,
    pub output_ids: Vec<u32>,
}

/// Manager for multiple partitions
pub struct PartitionManager {
    partitions: RwLock<HashMap<String, Arc<PartitionState>>>,
    /// Which partition each connected client (by connection id) is in.
    /// Deleting a partition moves its clients back to "default". Held only
    /// for short non-async critical sections.
    clients: Mutex<HashMap<u64, String>>,
    /// Creation order of partition names, "default" always first. MPD lists
    /// `listpartitions` in creation order, not alphabetically; a plain
    /// `HashMap` iteration order would not match that.
    order: RwLock<Vec<String>>,
}

/// MPD's arbitrary partition count limit (AllCommands.cxx: "too many partitions").
const MAX_PARTITIONS: usize = 16;

impl PartitionManager {
    /// Create a new partition manager with a default partition
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Record that client `id` is connected, in the "default" partition.
    pub fn register_client(&self, id: u64) {
        self.clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, DEFAULT_PARTITION.to_string());
    }

    /// Forget a disconnected client.
    pub fn unregister_client(&self, id: u64) {
        self.clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }

    /// The partition client `id` is in, or `None` if it is not registered.
    /// Reflects a deletion that moved the client back to "default".
    pub fn client_partition(&self, id: u64) -> Option<String> {
        self.clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .cloned()
    }

    /// Put client `id` into partition `name`. Fails if there is no such
    /// partition. Registers the client if it was not yet known.
    pub async fn set_client_partition(&self, id: u64, name: &str) -> Result<(), String> {
        // Hold the partitions lock across the insert so a concurrent
        // `delete_partition` cannot remove `name` between check and insert.
        let partitions = self.partitions.read().await;
        if !partitions.contains_key(name) {
            return Err(format!("Partition not found: {}", name));
        }
        self.clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, name.to_string());
        Ok(())
    }

    /// Number of clients currently in partition `name`.
    pub fn client_count(&self, name: &str) -> usize {
        self.clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|p| p.as_str() == name)
            .count()
    }

    /// Create a new partition
    pub async fn create_partition(&self, name: String) -> Result<Arc<PartitionState>, String> {
        let mut partitions = self.partitions.write().await;

        if partitions.contains_key(&name) {
            return Err(format!("Partition already exists: {}", name));
        }

        if partitions.len() >= MAX_PARTITIONS {
            return Err("Too many partitions".to_string());
        }

        let partition = Arc::new(PartitionState::new(name.clone()));
        partitions.insert(name.clone(), partition.clone());
        self.order.write().await.push(name);

        Ok(partition)
    }

    /// Delete a partition
    pub async fn delete_partition(&self, name: &str) -> Result<(), String> {
        // Cannot delete default partition
        if name == DEFAULT_PARTITION {
            return Err("Cannot delete default partition".to_string());
        }

        let mut partitions = self.partitions.write().await;

        let partition = match partitions.get(name) {
            Some(p) => p.clone(),
            None => return Err(format!("Partition not found: {}", name)),
        };

        if !partition.get_outputs().await.is_empty() {
            return Err(format!("Partition '{}' still has outputs", name));
        }

        partitions.remove(name);
        self.order.write().await.retain(|n| n != name);
        // Clients of the deleted partition fall back to "default".
        for p in self
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values_mut()
        {
            if p == name {
                *p = DEFAULT_PARTITION.to_string();
            }
        }
        Ok(())
    }

    /// Get a partition by name
    pub async fn get_partition(&self, name: &str) -> Option<Arc<PartitionState>> {
        let partitions = self.partitions.read().await;
        partitions.get(name).cloned()
    }

    /// List all partition names in creation order ("default" first)
    pub async fn list_partitions(&self) -> Vec<String> {
        self.order.read().await.clone()
    }

    /// Get partition count
    pub async fn count(&self) -> usize {
        let partitions = self.partitions.read().await;
        partitions.len()
    }

    /// Move an output from one partition to another
    pub async fn move_output(
        &self,
        output_id: u32,
        from_partition: &str,
        to_partition: &str,
    ) -> Result<(), String> {
        // Get both partitions and extract Arc references
        let (from, to) = {
            let partitions = self.partitions.read().await;

            let from = partitions
                .get(from_partition)
                .ok_or_else(|| format!("Source partition not found: {}", from_partition))?
                .clone();

            let to = partitions
                .get(to_partition)
                .ok_or_else(|| format!("Target partition not found: {}", to_partition))?
                .clone();

            (from, to)
        }; // Drop read lock here

        // Remove from source
        from.remove_output(output_id).await;

        // Add to target
        to.assign_output(output_id).await;

        Ok(())
    }

    /// Get all partition info for serialization
    pub async fn get_all_info(&self) -> Vec<PartitionInfo> {
        let partitions = self.partitions.read().await;
        let mut infos = Vec::new();

        for (name, partition) in partitions.iter() {
            infos.push(PartitionInfo {
                name: name.clone(),
                output_ids: partition.get_outputs().await,
            });
        }

        infos
    }

    /// Load partitions from saved info
    pub async fn load_partitions(&self, infos: Vec<PartitionInfo>) {
        for info in infos {
            if let Ok(partition) = self.create_partition(info.name).await {
                for output_id in info.output_ids {
                    partition.assign_output(output_id).await;
                }
            }
        }
    }
}

impl Default for PartitionManager {
    /// A manager holding only the always-present "default" partition.
    fn default() -> Self {
        let mut partitions = HashMap::new();
        partitions.insert(
            DEFAULT_PARTITION.to_string(),
            Arc::new(PartitionState::new(DEFAULT_PARTITION.to_string())),
        );
        Self {
            partitions: RwLock::new(partitions),
            clients: Mutex::new(HashMap::new()),
            order: RwLock::new(vec![DEFAULT_PARTITION.to_string()]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_create_partition() {
        let manager = PartitionManager::new();

        let result = manager.create_partition("test".to_string()).await;
        assert!(result.is_ok());

        let partition = result.unwrap();
        assert_eq!(partition.name, "test");
    }

    #[tokio::test]
    async fn test_create_duplicate_partition() {
        let manager = PartitionManager::new();

        manager.create_partition("test".to_string()).await.unwrap();
        let result = manager.create_partition("test".to_string()).await;

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("already exists"));
    }

    #[tokio::test]
    async fn test_delete_partition() {
        let manager = PartitionManager::new();

        manager.create_partition("test".to_string()).await.unwrap();
        let result = manager.delete_partition("test").await;

        assert!(result.is_ok());
        assert!(manager.get_partition("test").await.is_none());
    }

    #[tokio::test]
    async fn test_cannot_delete_default_partition() {
        let manager = PartitionManager::new();

        // "default" partition is already created by PartitionManager::new(),
        // so we just try to delete it directly.
        let result = manager.delete_partition("default").await;

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Cannot delete default"));
    }

    #[tokio::test]
    async fn test_list_partitions() {
        let manager = PartitionManager::new();

        manager.create_partition("part1".to_string()).await.unwrap();
        manager.create_partition("part2".to_string()).await.unwrap();

        let names = manager.list_partitions().await;
        assert_eq!(names.len(), 3);
        assert!(names.contains(&"part1".to_string()));
        assert!(names.contains(&"part2".to_string()));
        assert!(names.contains(&"default".to_string()));
    }

    #[tokio::test]
    async fn test_list_partitions_creation_order() {
        let manager = PartitionManager::new();

        manager.create_partition("zzz".to_string()).await.unwrap();
        manager.create_partition("aaa".to_string()).await.unwrap();

        // MPD lists partitions in creation order, not alphabetically;
        // "default" is always first.
        assert_eq!(
            manager.list_partitions().await,
            vec!["default".to_string(), "zzz".to_string(), "aaa".to_string()]
        );
    }

    #[tokio::test]
    async fn test_output_assignment() {
        let partition = PartitionState::new("test".to_string());

        partition.assign_output(0).await;
        partition.assign_output(1).await;

        let outputs = partition.get_outputs().await;
        assert_eq!(outputs.len(), 2);
        assert!(outputs.contains(&0));
        assert!(outputs.contains(&1));
    }

    #[tokio::test]
    async fn test_remove_output() {
        let partition = PartitionState::new("test".to_string());

        partition.assign_output(0).await;
        partition.assign_output(1).await;
        partition.remove_output(0).await;

        let outputs = partition.get_outputs().await;
        assert_eq!(outputs.len(), 1);
        assert!(outputs.contains(&1));
    }

    #[tokio::test]
    async fn test_move_output() {
        let manager = PartitionManager::new();

        let part1 = manager.create_partition("part1".to_string()).await.unwrap();
        let part2 = manager.create_partition("part2".to_string()).await.unwrap();

        part1.assign_output(0).await;

        manager.move_output(0, "part1", "part2").await.unwrap();

        assert_eq!(part1.get_outputs().await.len(), 0);
        assert_eq!(part2.get_outputs().await.len(), 1);
    }

    #[tokio::test]
    async fn test_delete_partition_with_outputs_refused() {
        let manager = PartitionManager::new();

        let part = manager.create_partition("test".to_string()).await.unwrap();
        part.assign_output(0).await;

        let result = manager.delete_partition("test").await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("still has outputs"));
        assert!(manager.get_partition("test").await.is_some());
    }

    #[tokio::test]
    async fn test_create_partition_limit() {
        let manager = PartitionManager::new();

        // "default" already counts as one; fill up to the 16-partition cap.
        for i in 0..15 {
            manager.create_partition(format!("part{i}")).await.unwrap();
        }

        let result = manager.create_partition("one_too_many".to_string()).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Too many partitions"));
    }

    #[tokio::test]
    async fn test_default_manager_contains_default_partition() {
        let manager = PartitionManager::default();
        assert!(manager.get_partition("default").await.is_some());
        assert_eq!(manager.list_partitions().await, vec!["default".to_string()]);
        assert!(manager.delete_partition("default").await.is_err());
    }

    #[tokio::test]
    async fn test_deleting_partition_moves_its_clients_to_default() {
        let manager = PartitionManager::new();
        manager.create_partition("room".to_string()).await.unwrap();
        manager.register_client(1);
        manager.register_client(2);
        manager.set_client_partition(1, "room").await.unwrap();
        assert_eq!(manager.client_count("room"), 1);
        assert_eq!(manager.client_count("default"), 1);

        manager.delete_partition("room").await.unwrap();

        assert_eq!(manager.client_partition(1).as_deref(), Some("default"));
        assert_eq!(manager.client_partition(2).as_deref(), Some("default"));
        assert_eq!(manager.client_count("room"), 0);
        assert!(manager.set_client_partition(1, "room").await.is_err());
    }

    #[tokio::test]
    async fn test_unregister_client() {
        let manager = PartitionManager::new();
        manager.register_client(7);
        manager.unregister_client(7);
        assert_eq!(manager.client_partition(7), None);
        assert_eq!(manager.client_count("default"), 0);
    }
}
