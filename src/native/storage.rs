//! Per-node storage for tables created through the native protocol.
//!
//! Data is kept in memory as partitions of rows of cells, where every cell
//! carries the timestamp of the write that produced it. Writes and repairs are
//! both expressed as a partition to merge, and merging always keeps the newest
//! value of each cell (last write wins), so applying the same write twice or in
//! a different order gives the same result. That is what makes replication,
//! read repair and hinted handoff safe.
//!
//! Every change is appended to a commit log before it is applied. On start the
//! node loads the last snapshot, replays the log, and writes a new snapshot.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};

use super::codec::{from_hex, to_hex};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cell {
    /// `None` is a tombstone: the column was deleted or set to null.
    pub value: Option<Vec<u8>>,
    /// Write timestamp in microseconds.
    pub ts: i64,
    /// Expiration time in milliseconds since the epoch, for writes with a TTL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
}

impl Cell {
    pub fn live_value(&self, now_ms: i64) -> Option<&Vec<u8>> {
        match self.expires {
            Some(e) if e <= now_ms => None,
            _ => self.value.as_ref(),
        }
    }

    /// True if `self` should replace `other`.
    fn beats(&self, other: &Cell) -> bool {
        if self.ts != other.ts {
            return self.ts > other.ts;
        }
        // Same timestamp: a deletion wins, then the bigger value (like Cassandra).
        match (&self.value, &other.value) {
            (None, Some(_)) => true,
            (Some(_), None) => false,
            (a, b) => a > b,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub clustering: Vec<Vec<u8>>,
    /// Set by INSERT: the row exists even if all its regular columns are null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_expires: Option<i64>,
    /// Row deletion timestamp: anything written at or before it is gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<i64>,
    pub cells: BTreeMap<String, Cell>,
}

impl Row {
    fn merge(&mut self, other: &Row) {
        self.deleted = self.deleted.max(other.deleted);
        if other.marker > self.marker {
            self.marker = other.marker;
            self.marker_expires = other.marker_expires;
        }
        for (name, cell) in &other.cells {
            match self.cells.get(name) {
                Some(existing) if !cell.beats(existing) => {}
                _ => {
                    self.cells.insert(name.clone(), cell.clone());
                }
            }
        }
    }

    /// Drops whatever a deletion at `deleted_at` hides.
    fn purge(&mut self, deleted_at: Option<i64>) {
        let Some(d) = deleted_at.max(self.deleted) else {
            return;
        };
        if self.marker.is_some_and(|m| m <= d) {
            self.marker = None;
            self.marker_expires = None;
        }
        self.cells.retain(|_, c| c.ts > d);
    }

    pub fn is_live(&self, now_ms: i64) -> bool {
        let marker_live = self.marker.is_some() && self.marker_expires.map_or(true, |e| e > now_ms);
        marker_live || self.cells.values().any(|c| c.live_value(now_ms).is_some())
    }

    /// Latest write timestamp of the row, used for `writetime()` and repairs.
    pub fn newest_write(&self) -> Option<i64> {
        self.cells.values().map(|c| c.ts).chain(self.marker).max()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Partition {
    /// The partition key, one entry per partition key column.
    pub key: Vec<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<i64>,
    /// Keyed by `encode_key(clustering)`.
    pub rows: BTreeMap<String, Row>,
}

impl Partition {
    pub fn new(key: Vec<Vec<u8>>) -> Self {
        Partition {
            key,
            deleted: None,
            rows: BTreeMap::new(),
        }
    }

    pub fn merge(&mut self, other: &Partition) {
        if self.key.is_empty() {
            self.key = other.key.clone();
        }
        self.deleted = self.deleted.max(other.deleted);
        for (k, row) in &other.rows {
            self.rows
                .entry(k.clone())
                .or_insert_with(|| Row {
                    clustering: row.clustering.clone(),
                    ..Default::default()
                })
                .merge(row);
        }
        let deleted = self.deleted;
        for row in self.rows.values_mut() {
            row.purge(deleted);
        }
        self.rows
            .retain(|_, r| r.deleted.is_some() || r.marker.is_some() || !r.cells.is_empty());
    }

    pub fn row_mut(&mut self, clustering: Vec<Vec<u8>>) -> &mut Row {
        let k = encode_key(&clustering);
        self.rows.entry(k).or_insert_with(|| Row {
            clustering,
            ..Default::default()
        })
    }

    pub fn is_empty(&self) -> bool {
        self.deleted.is_none() && self.rows.is_empty()
    }
}

/// Encodes a multi-part key as text, used as map key and as the token input.
pub fn encode_key(parts: &[Vec<u8>]) -> String {
    let mut buf = Vec::new();
    for p in parts {
        buf.extend_from_slice(&(p.len() as u16).to_be_bytes());
        buf.extend_from_slice(p);
    }
    to_hex(&buf)
}

pub fn decode_key(s: &str) -> Option<Vec<Vec<u8>>> {
    let buf = from_hex(s)?;
    let mut parts = Vec::new();
    let mut i = 0;
    while i < buf.len() {
        if i + 2 > buf.len() {
            return None;
        }
        let n = u16::from_be_bytes([buf[i], buf[i + 1]]) as usize;
        i += 2;
        parts.push(buf.get(i..i + n)?.to_vec());
        i += n;
    }
    Some(parts)
}

type TableData = BTreeMap<String, Partition>;

#[derive(Debug, Serialize, Deserialize)]
enum LogEntry {
    Apply { table: String, partition: Partition },
    Truncate { table: String },
}

pub struct Storage {
    dir: PathBuf,
    tables: RwLock<HashMap<String, Arc<RwLock<TableData>>>>,
    log: Mutex<BufWriter<File>>,
}

impl Storage {
    pub fn open(dir: &Path) -> std::io::Result<Storage> {
        fs::create_dir_all(dir)?;
        let snapshot_path = dir.join("snapshot.json");
        let log_path = dir.join("commitlog.jsonl");

        let mut tables: HashMap<String, TableData> = fs::read_to_string(&snapshot_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        if let Ok(f) = File::open(&log_path) {
            for line in BufReader::new(f).lines().map_while(Result::ok) {
                // A torn last line from a crash is skipped.
                match serde_json::from_str::<LogEntry>(&line) {
                    Ok(LogEntry::Apply { table, partition }) => {
                        merge_into(tables.entry(table).or_default(), &partition)
                    }
                    Ok(LogEntry::Truncate { table }) => {
                        tables.remove(&table);
                    }
                    Err(_) => {}
                }
            }
        }

        // Compact: the snapshot now holds everything, so start a new log.
        let tmp = dir.join("snapshot.json.tmp");
        fs::write(&tmp, serde_json::to_string(&tables).unwrap_or_default())?;
        fs::rename(&tmp, &snapshot_path)?;
        let log = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)?;

        Ok(Storage {
            dir: dir.to_path_buf(),
            tables: RwLock::new(
                tables
                    .into_iter()
                    .map(|(k, v)| (k, Arc::new(RwLock::new(v))))
                    .collect(),
            ),
            log: Mutex::new(BufWriter::new(log)),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn table(&self, id: &str) -> Arc<RwLock<TableData>> {
        if let Ok(tables) = self.tables.read() {
            if let Some(t) = tables.get(id) {
                return t.clone();
            }
        }
        let mut tables = match self.tables.write() {
            Ok(t) => t,
            Err(p) => p.into_inner(),
        };
        tables.entry(id.to_string()).or_default().clone()
    }

    fn append_log(&self, entry: &LogEntry) -> std::io::Result<()> {
        let line = serde_json::to_string(entry)?;
        let mut log = match self.log.lock() {
            Ok(l) => l,
            Err(p) => p.into_inner(),
        };
        writeln!(log, "{}", line)?;
        log.flush()
    }

    /// Merges `partition` into the table. Used for writes, repairs and hints.
    pub fn apply(&self, table_id: &str, partition: &Partition) -> std::io::Result<()> {
        self.append_log(&LogEntry::Apply {
            table: table_id.to_string(),
            partition: partition.clone(),
        })?;
        let table = self.table(table_id);
        let mut data = match table.write() {
            Ok(d) => d,
            Err(p) => p.into_inner(),
        };
        merge_into(&mut data, partition);
        Ok(())
    }

    pub fn read(&self, table_id: &str, key: &str) -> Option<Partition> {
        let table = self.table(table_id);
        let data = table.read().ok()?;
        data.get(key).cloned()
    }

    pub fn scan(&self, table_id: &str) -> Vec<Partition> {
        let table = self.table(table_id);
        let data = match table.read() {
            Ok(d) => d,
            Err(p) => p.into_inner(),
        };
        data.values().cloned().collect()
    }

    pub fn truncate(&self, table_id: &str) -> std::io::Result<()> {
        self.append_log(&LogEntry::Truncate {
            table: table_id.to_string(),
        })?;
        if let Ok(mut tables) = self.tables.write() {
            tables.remove(table_id);
        }
        Ok(())
    }

    /// Number of partitions stored locally for a table (used in tests and logs).
    pub fn partition_count(&self, table_id: &str) -> usize {
        let table = self.table(table_id);
        let data = table.read();
        data.map(|d| d.len()).unwrap_or(0)
    }
}

fn merge_into(data: &mut TableData, partition: &Partition) {
    let key = encode_key(&partition.key);
    data.entry(key)
        .or_insert_with(|| Partition::new(partition.key.clone()))
        .merge(partition);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(v: Option<&str>, ts: i64) -> Cell {
        Cell {
            value: v.map(|s| s.as_bytes().to_vec()),
            ts,
            expires: None,
        }
    }

    fn write(key: &str, ck: &str, col: &str, v: Option<&str>, ts: i64) -> Partition {
        let mut p = Partition::new(vec![key.as_bytes().to_vec()]);
        let row = p.row_mut(vec![ck.as_bytes().to_vec()]);
        row.cells.insert(col.to_string(), cell(v, ts));
        p
    }

    #[test]
    fn newest_write_wins_in_any_order() {
        let a = write("k", "r", "c", Some("old"), 1);
        let b = write("k", "r", "c", Some("new"), 2);

        let mut x = Partition::default();
        x.merge(&a);
        x.merge(&b);
        let mut y = Partition::default();
        y.merge(&b);
        y.merge(&a);
        assert_eq!(x, y);
        let row = x.rows.values().next().unwrap();
        assert_eq!(row.cells["c"].value.as_deref(), Some(b"new".as_slice()));
    }

    #[test]
    fn deletes_hide_older_writes_only() {
        let mut p = write("k", "r", "c", Some("v"), 5);
        let mut del = Partition::new(vec![b"k".to_vec()]);
        del.deleted = Some(6);
        p.merge(&del);
        assert!(p.rows.is_empty());
        p.merge(&write("k", "r", "c", Some("again"), 7));
        assert!(p.rows.values().next().unwrap().is_live(0));
        // A write older than the tombstone that arrives late stays hidden.
        p.merge(&write("k", "r2", "c", Some("late"), 4));
        assert_eq!(p.rows.len(), 1);
    }

    #[test]
    fn tie_goes_to_the_deletion() {
        let mut p = write("k", "r", "c", Some("v"), 5);
        p.merge(&write("k", "r", "c", None, 5));
        assert_eq!(p.rows.values().next().unwrap().cells["c"].value, None);
    }

    #[test]
    fn expired_cells_are_not_live() {
        let mut p = Partition::new(vec![b"k".to_vec()]);
        p.row_mut(vec![]).cells.insert(
            "c".into(),
            Cell {
                value: Some(b"v".to_vec()),
                ts: 1,
                expires: Some(1000),
            },
        );
        let row = p.rows.values().next().unwrap();
        assert!(row.is_live(999));
        assert!(!row.is_live(1000));
    }

    #[test]
    fn keys_round_trip() {
        let parts = vec![b"a".to_vec(), vec![], vec![0, 1, 2]];
        assert_eq!(decode_key(&encode_key(&parts)), Some(parts));
    }

    #[test]
    fn survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("storage-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        {
            let s = Storage::open(&dir).unwrap();
            s.apply("t1", &write("k1", "r", "c", Some("v1"), 1))
                .unwrap();
            s.apply("t1", &write("k2", "r", "c", Some("v2"), 1))
                .unwrap();
            s.apply("t2", &write("k", "r", "c", Some("v"), 1)).unwrap();
            s.truncate("t2").unwrap();
        }
        let s = Storage::open(&dir).unwrap();
        assert_eq!(s.partition_count("t1"), 2);
        assert_eq!(s.partition_count("t2"), 0);
        let key = encode_key(&[b"k1".to_vec()]);
        assert!(s.read("t1", &key).is_some());
        let _ = fs::remove_dir_all(&dir);
    }
}
