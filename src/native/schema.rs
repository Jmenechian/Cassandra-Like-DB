//! Keyspace and table definitions, shared by every node.
//!
//! Every node keeps a full copy of the catalog. A change is applied on the
//! coordinator and pushed to the other nodes; nodes also compare catalogs in
//! the background and keep whichever one is newer, so a node that was down
//! catches up when it comes back.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::RwLock;

use fasthash::murmur3;
use serde::{Deserialize, Serialize};

use super::error::{CqlError, CqlResult};
use super::types::CqlType;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyspaceDef {
    pub name: String,
    pub replication: BTreeMap<String, String>,
    pub durable_writes: bool,
}

impl KeyspaceDef {
    /// Number of replicas asked for by the replication settings.
    pub fn replication_factor(&self) -> usize {
        if let Some(rf) = self.replication.get("replication_factor") {
            return rf.parse().unwrap_or(1);
        }
        // NetworkTopologyStrategy: add up the replicas of every datacenter.
        let total: usize = self
            .replication
            .iter()
            .filter(|(k, _)| k.as_str() != "class")
            .filter_map(|(_, v)| v.parse::<usize>().ok())
            .sum();
        total.max(1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColumnKind {
    PartitionKey,
    Clustering,
    Regular,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    pub ty: CqlType,
    pub kind: ColumnKind,
    /// Position inside the partition key or clustering key.
    pub position: usize,
    pub desc: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableDef {
    pub keyspace: String,
    pub name: String,
    pub id: String,
    /// Columns in declaration order.
    pub columns: Vec<ColumnDef>,
}

impl TableDef {
    pub fn column(&self, name: &str) -> Option<&ColumnDef> {
        self.columns.iter().find(|c| c.name == name)
    }

    pub fn column_or_err(&self, name: &str) -> CqlResult<&ColumnDef> {
        self.column(name)
            .ok_or_else(|| CqlError::invalid(format!("Undefined column name {}", name)))
    }

    fn keys(&self, kind: ColumnKind) -> Vec<&ColumnDef> {
        let mut keys: Vec<&ColumnDef> = self.columns.iter().filter(|c| c.kind == kind).collect();
        keys.sort_by_key(|c| c.position);
        keys
    }

    pub fn partition_key(&self) -> Vec<&ColumnDef> {
        self.keys(ColumnKind::PartitionKey)
    }

    pub fn clustering(&self) -> Vec<&ColumnDef> {
        self.keys(ColumnKind::Clustering)
    }

    pub fn regular(&self) -> Vec<&ColumnDef> {
        self.columns
            .iter()
            .filter(|c| c.kind == ColumnKind::Regular)
            .collect()
    }

    /// Columns in the order `SELECT *` returns them: partition key,
    /// clustering columns, then the rest by name (as Cassandra does).
    pub fn select_star_order(&self) -> Vec<&ColumnDef> {
        let mut cols = self.partition_key();
        cols.extend(self.clustering());
        let mut regular = self.regular();
        regular.sort_by(|a, b| a.name.cmp(&b.name));
        cols.extend(regular);
        cols
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Catalog {
    /// Milliseconds timestamp of the last change. Newer catalogs win.
    pub epoch: i64,
    pub keyspaces: BTreeMap<String, KeyspaceDef>,
    /// Keyed by "keyspace.table".
    pub tables: BTreeMap<String, TableDef>,
}

impl Catalog {
    pub fn table(&self, keyspace: &str, name: &str) -> Option<&TableDef> {
        self.tables.get(&format!("{}.{}", keyspace, name))
    }

    pub fn tables_in(&self, keyspace: &str) -> Vec<&TableDef> {
        self.tables
            .values()
            .filter(|t| t.keyspace == keyspace)
            .collect()
    }

    /// A UUID derived from the content, reported as `schema_version`.
    /// Drivers compare it across nodes to know when a change has spread.
    pub fn version(&self) -> [u8; 16] {
        let json = serde_json::to_string(&(&self.keyspaces, &self.tables)).unwrap_or_default();
        let h = murmur3::hash128(json.as_bytes());
        let mut u = h.to_be_bytes();
        u[6] = (u[6] & 0x0F) | 0x30;
        u[8] = (u[8] & 0x3F) | 0x80;
        u
    }
}

/// Keyspaces that exist on every node and can't be changed by users.
pub const SYSTEM_KEYSPACES: [&str; 5] = [
    "system",
    "system_schema",
    "system_auth",
    "system_distributed",
    "system_traces",
];

pub fn is_system_keyspace(name: &str) -> bool {
    SYSTEM_KEYSPACES.contains(&name)
}

/// The catalog of one node, saved to disk on every change.
pub struct SchemaStore {
    path: PathBuf,
    catalog: RwLock<Catalog>,
}

impl SchemaStore {
    pub fn open(dir: &std::path::Path) -> Self {
        let path = dir.join("schema.json");
        let catalog = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        SchemaStore {
            path,
            catalog: RwLock::new(catalog),
        }
    }

    pub fn snapshot(&self) -> Catalog {
        match self.catalog.read() {
            Ok(c) => c.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Replaces the catalog if `incoming` is newer. Returns true if it changed.
    pub fn adopt(&self, incoming: Catalog) -> bool {
        let mut guard = match self.catalog.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if incoming.epoch <= guard.epoch {
            return false;
        }
        *guard = incoming;
        self.save(&guard);
        true
    }

    /// Applies a change made on this node and returns the new catalog.
    pub fn update<F>(&self, change: F) -> CqlResult<Catalog>
    where
        F: FnOnce(&mut Catalog) -> CqlResult<()>,
    {
        let mut guard = match self.catalog.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut next = guard.clone();
        change(&mut next)?;
        next.epoch = chrono::Utc::now().timestamp_millis().max(guard.epoch + 1);
        *guard = next.clone();
        self.save(&guard);
        Ok(next)
    }

    fn save(&self, catalog: &Catalog) {
        if let Ok(json) = serde_json::to_string_pretty(catalog) {
            let tmp = self.path.with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, &self.path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyspace(replication: &[(&str, &str)]) -> KeyspaceDef {
        KeyspaceDef {
            name: "k".into(),
            replication: replication
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            durable_writes: true,
        }
    }

    #[test]
    fn reads_replication_factor() {
        assert_eq!(
            keyspace(&[("class", "SimpleStrategy"), ("replication_factor", "2")])
                .replication_factor(),
            2
        );
        assert_eq!(
            keyspace(&[
                ("class", "NetworkTopologyStrategy"),
                ("dc1", "2"),
                ("dc2", "1")
            ])
            .replication_factor(),
            3
        );
    }

    #[test]
    fn newer_catalog_wins() {
        let dir = std::env::temp_dir().join(format!("schema-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let store = SchemaStore::open(&dir);
        let after = store
            .update(|c| {
                c.keyspaces.insert("a".into(), keyspace(&[]));
                Ok(())
            })
            .unwrap();
        let older = Catalog {
            epoch: after.epoch - 10,
            ..Default::default()
        };
        assert!(!store.adopt(older));
        assert!(store.snapshot().keyspaces.contains_key("a"));
        let newer = Catalog {
            epoch: after.epoch + 10,
            ..Default::default()
        };
        assert!(store.adopt(newer));
        assert!(store.snapshot().keyspaces.is_empty());
        // It was saved to disk.
        assert_eq!(SchemaStore::open(&dir).snapshot().epoch, after.epoch + 10);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_depends_on_content_only() {
        let mut a = Catalog::default();
        a.keyspaces.insert("x".into(), keyspace(&[]));
        let mut b = a.clone();
        b.epoch = 99;
        assert_eq!(a.version(), b.version());
        b.keyspaces.insert("y".into(), keyspace(&[]));
        assert_ne!(a.version(), b.version());
    }
}
