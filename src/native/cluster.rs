//! Replication for native protocol tables.
//!
//! Membership comes from the existing gossip layer (`Node::neighbors`) and
//! replicas are picked with the existing consistent hashing ring, so these
//! tables are spread over the same nodes as the flight tables. On top of that
//! this module adds tunable consistency, hinted handoff for replicas that are
//! down, read repair, and schema propagation.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};

use crate::config::RF;
use crate::partitioning::consistent_hashing::ConsistentHash;
use crate::serverstuff::neighbor_node::NeighborNode;
use crate::serverstuff::node::Node;
use crate::serverstuff::node_status::Status;

use super::error::{CqlError, CqlResult};
use super::internode::{self, Request, Response};
use super::schema::{Catalog, SchemaStore};
use super::storage::{encode_key, Partition, Storage};

pub const INTERNODE_PORT: u16 = 7001;

/// Consistency levels as numbered in the protocol.
pub mod consistency {
    pub const ANY: u16 = 0x0000;
    pub const ONE: u16 = 0x0001;
    pub const TWO: u16 = 0x0002;
    pub const THREE: u16 = 0x0003;
    pub const QUORUM: u16 = 0x0004;
    pub const ALL: u16 = 0x0005;
    pub const LOCAL_QUORUM: u16 = 0x0006;
    pub const EACH_QUORUM: u16 = 0x0007;
    pub const SERIAL: u16 = 0x0008;
    pub const LOCAL_SERIAL: u16 = 0x0009;
    pub const LOCAL_ONE: u16 = 0x000A;

    /// How many replicas have to answer for a keyspace with `rf` replicas.
    pub fn block_for(cl: u16, rf: usize) -> usize {
        match cl {
            ANY | ONE | LOCAL_ONE => 1,
            TWO => 2,
            THREE => 3,
            ALL => rf,
            QUORUM | LOCAL_QUORUM | EACH_QUORUM | SERIAL | LOCAL_SERIAL => rf / 2 + 1,
            _ => 1,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Hint {
    table: String,
    partition: Partition,
}

pub struct Cluster {
    pub node: Arc<RwLock<Node>>,
    pub me: IpAddr,
    pub storage: Arc<Storage>,
    pub schema: Arc<SchemaStore>,
    hints_dir: PathBuf,
    hints_lock: Mutex<()>,
}

impl Cluster {
    pub fn new(node: Arc<RwLock<Node>>, me: IpAddr, data_dir: PathBuf) -> std::io::Result<Self> {
        let storage = Arc::new(Storage::open(&data_dir.join("data"))?);
        let schema = Arc::new(SchemaStore::open(&data_dir));
        let hints_dir = data_dir.join("hints");
        fs::create_dir_all(&hints_dir)?;
        Ok(Cluster {
            node,
            me,
            storage,
            schema,
            hints_dir,
            hints_lock: Mutex::new(()),
        })
    }

    /// Every node this node knows about, itself included.
    pub fn members(&self) -> Vec<NeighborNode> {
        let mut members = match self.node.read() {
            Ok(n) => n.neighbors.clone(),
            Err(p) => p.into_inner().neighbors.clone(),
        };
        if !members.iter().any(|m| m.ip == self.me) {
            members.push(NeighborNode::new(self.me));
        }
        members.retain(|m| m.status != Status::Disengaged);
        members.sort_by_key(|m| m.ip);
        members
    }

    pub fn is_alive(&self, n: &NeighborNode) -> bool {
        n.ip == self.me || n.status == Status::Connected
    }

    pub fn internode_addr(ip: IpAddr) -> SocketAddr {
        SocketAddr::new(ip, INTERNODE_PORT)
    }

    /// The nodes that store a partition, in ring order.
    pub fn replicas(&self, rf: usize, key: &str) -> Vec<NeighborNode> {
        // The ring is built with at least the project's default RF so that the
        // vnode layout is the same for every keyspace with RF <= 3.
        let mut ring = ConsistentHash::new(rf.max(RF));
        ring.add_nodes(self.members());
        ring.get_nodes(key).into_iter().take(rf).collect()
    }

    fn call(&self, ip: IpAddr, req: &Request) -> std::io::Result<Response> {
        internode::call(Self::internode_addr(ip), req)
    }

    /// Runs `req` on each target in parallel (locally for this node).
    /// Returns, per target, the response or None if it could not be reached.
    fn fan_out(&self, targets: &[IpAddr], req: Request) -> Vec<(IpAddr, Option<Response>)> {
        let (tx, rx) = mpsc::channel();
        let req = Arc::new(req);
        for ip in targets {
            let ip = *ip;
            if ip == self.me {
                let _ = tx.send((ip, Some(self.handle(&req))));
                continue;
            }
            let tx = tx.clone();
            let req = req.clone();
            thread::spawn(move || {
                let res = internode::call(Self::internode_addr(ip), &req).ok();
                let _ = tx.send((ip, res));
            });
        }
        drop(tx);
        rx.iter().collect()
    }

    /// Writes a partition update to its replicas.
    pub fn write(&self, table_id: &str, rf: usize, partition: Partition, cl: u16) -> CqlResult<()> {
        let key = encode_key(&partition.key);
        let replicas = self.replicas(rf, &key);
        let required = consistency::block_for(cl, rf);
        let alive: Vec<IpAddr> = replicas
            .iter()
            .filter(|r| self.is_alive(r))
            .map(|r| r.ip)
            .collect();
        if cl != consistency::ANY && alive.len() < required {
            return Err(CqlError::unavailable(cl, required, alive.len()));
        }

        let results = self.fan_out(
            &alive,
            Request::Apply {
                table: table_id.to_string(),
                partition: partition.clone(),
            },
        );
        let mut acks = 0;
        let mut hinted = 0;
        for (ip, res) in &results {
            if matches!(res, Some(Response::Ok)) {
                acks += 1;
            } else {
                self.store_hint(*ip, table_id, &partition);
                hinted += 1;
            }
        }
        // Replicas known to be down get the write later.
        for r in replicas.iter().filter(|r| !self.is_alive(r)) {
            self.store_hint(r.ip, table_id, &partition);
            hinted += 1;
        }

        let enough = if cl == consistency::ANY {
            acks + hinted >= 1
        } else {
            acks >= required
        };
        if !enough {
            return Err(CqlError::write_timeout(cl, acks, required));
        }
        Ok(())
    }

    /// Reads one partition from its replicas, merges the answers and repairs
    /// replicas that were out of date.
    pub fn read(&self, table_id: &str, rf: usize, key: &str, cl: u16) -> CqlResult<Partition> {
        let replicas = self.replicas(rf, key);
        let required = consistency::block_for(cl, rf);
        let alive: Vec<IpAddr> = replicas
            .iter()
            .filter(|r| self.is_alive(r))
            .map(|r| r.ip)
            .collect();
        if alive.len() < required {
            return Err(CqlError::unavailable(cl, required, alive.len()));
        }
        let results = self.fan_out(
            &alive,
            Request::Read {
                table: table_id.to_string(),
                key: Some(key.to_string()),
            },
        );

        let mut answers: Vec<(IpAddr, Partition)> = Vec::new();
        for (ip, res) in results {
            if let Some(Response::Partitions(mut parts)) = res {
                let mut p = Partition::default();
                if let Some(found) = parts.pop() {
                    p.merge(&found);
                }
                answers.push((ip, p));
            }
        }
        if answers.len() < required {
            return Err(CqlError::read_timeout(cl, answers.len(), required));
        }

        let mut merged = Partition::default();
        for (_, p) in &answers {
            merged.merge(p);
        }
        if merged.key.is_empty() {
            return Ok(merged);
        }

        // Read repair: send the merged result to replicas that had less.
        for (ip, p) in answers {
            let mut theirs = p.clone();
            theirs.merge(&merged);
            if theirs != p {
                let req = Request::Apply {
                    table: table_id.to_string(),
                    partition: merged.clone(),
                };
                if ip == self.me {
                    self.handle(&req);
                } else {
                    thread::spawn(move || {
                        let _ = internode::call(Self::internode_addr(ip), &req);
                    });
                }
                println!("[NATIVE] read repair of partition {} on {}", key, ip);
            }
        }
        Ok(merged)
    }

    /// Reads a whole table from every live node.
    pub fn scan(&self, table_id: &str) -> CqlResult<Vec<Partition>> {
        let alive: Vec<IpAddr> = self
            .members()
            .iter()
            .filter(|m| self.is_alive(m))
            .map(|m| m.ip)
            .collect();
        let results = self.fan_out(
            &alive,
            Request::Read {
                table: table_id.to_string(),
                key: None,
            },
        );
        let mut merged: BTreeMap<String, Partition> = BTreeMap::new();
        let mut answered = 0;
        for (_, res) in results {
            if let Some(Response::Partitions(parts)) = res {
                answered += 1;
                for p in parts {
                    merged.entry(encode_key(&p.key)).or_default().merge(&p);
                }
            }
        }
        if answered == 0 {
            return Err(CqlError::read_timeout(consistency::ONE, 0, 1));
        }
        Ok(merged.into_values().collect())
    }

    /// Truncates a table everywhere. Like Cassandra, it needs every node up.
    pub fn truncate(&self, table_id: &str) -> CqlResult<()> {
        let members = self.members();
        let down = members.iter().filter(|m| !self.is_alive(m)).count();
        if down > 0 {
            return Err(CqlError::unavailable(
                consistency::ALL,
                members.len(),
                members.len() - down,
            ));
        }
        let targets: Vec<IpAddr> = members.iter().map(|m| m.ip).collect();
        let results = self.fan_out(
            &targets,
            Request::Truncate {
                table: table_id.to_string(),
            },
        );
        if results
            .iter()
            .any(|(_, r)| !matches!(r, Some(Response::Ok)))
        {
            return Err(CqlError::server("Truncate failed on some nodes"));
        }
        Ok(())
    }

    /// Sends the current catalog to every live node. Called after a schema
    /// change so that the change is visible everywhere before we answer.
    pub fn push_schema(&self) {
        let catalog = self.schema.snapshot();
        let targets: Vec<IpAddr> = self
            .members()
            .iter()
            .filter(|m| m.ip != self.me && self.is_alive(m))
            .map(|m| m.ip)
            .collect();
        let _ = self.fan_out(&targets, Request::Schema(catalog));
    }

    /// Keeps a newer catalog and drops the data of tables that no longer exist.
    pub fn adopt_schema(&self, incoming: Catalog) {
        let before = self.schema.snapshot();
        if self.schema.adopt(incoming) {
            let after = self.schema.snapshot();
            self.drop_removed_tables(&before, &after);
        }
    }

    pub fn drop_removed_tables(&self, before: &Catalog, after: &Catalog) {
        for (name, t) in &before.tables {
            let still_there = after.tables.get(name).is_some_and(|n| n.id == t.id);
            if !still_there {
                let _ = self.storage.truncate(&t.id);
            }
        }
    }

    /// Handles a request from another node (or from ourselves).
    pub fn handle(&self, req: &Request) -> Response {
        match req {
            Request::Apply { table, partition } => match self.storage.apply(table, partition) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error(e.to_string()),
            },
            Request::Read { table, key } => match key {
                Some(k) => Response::Partitions(self.storage.read(table, k).into_iter().collect()),
                None => Response::Partitions(self.storage.scan(table)),
            },
            Request::Truncate { table } => match self.storage.truncate(table) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error(e.to_string()),
            },
            Request::Schema(catalog) => {
                self.adopt_schema(catalog.clone());
                Response::Schema(self.schema.snapshot())
            }
        }
    }

    fn hint_file(&self, ip: IpAddr) -> PathBuf {
        self.hints_dir.join(format!("{}.jsonl", ip))
    }

    fn store_hint(&self, ip: IpAddr, table: &str, partition: &Partition) {
        let _guard = self.hints_lock.lock();
        let hint = Hint {
            table: table.to_string(),
            partition: partition.clone(),
        };
        if let Ok(line) = serde_json::to_string(&hint) {
            if let Ok(mut f) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.hint_file(ip))
            {
                let _ = writeln!(f, "{}", line);
                println!("[NATIVE] stored hint for {}", ip);
            }
        }
    }

    /// Delivers stored hints to nodes that are back up.
    pub fn replay_hints(&self) {
        for member in self.members() {
            if member.ip == self.me || member.status != Status::Connected {
                continue;
            }
            let path = self.hint_file(member.ip);
            if !path.exists() {
                continue;
            }
            let _guard = self.hints_lock.lock();
            let lines: Vec<String> = match fs::File::open(&path) {
                Ok(f) => BufReader::new(f).lines().map_while(Result::ok).collect(),
                Err(_) => continue,
            };
            let mut pending = Vec::new();
            let mut delivered = 0;
            for line in lines {
                let Ok(hint) = serde_json::from_str::<Hint>(&line) else {
                    continue;
                };
                let req = Request::Apply {
                    table: hint.table,
                    partition: hint.partition,
                };
                match self.call(member.ip, &req) {
                    Ok(Response::Ok) => delivered += 1,
                    _ => pending.push(line),
                }
            }
            if pending.is_empty() {
                let _ = fs::remove_file(&path);
            } else {
                let _ = fs::write(&path, pending.join("\n") + "\n");
            }
            if delivered > 0 {
                println!("[NATIVE] delivered {} hints to {}", delivered, member.ip);
            }
        }
    }

    /// Exchanges catalogs with a random live node.
    fn sync_schema(&self) {
        let peers: Vec<IpAddr> = self
            .members()
            .iter()
            .filter(|m| m.ip != self.me && self.is_alive(m))
            .map(|m| m.ip)
            .collect();
        if let Some(ip) = peers.choose(&mut rand::thread_rng()) {
            if let Ok(Response::Schema(theirs)) =
                self.call(*ip, &Request::Schema(self.schema.snapshot()))
            {
                self.adopt_schema(theirs);
            }
        }
    }

    /// Starts the internode listener and the background tasks.
    pub fn start(self: &Arc<Self>) -> std::io::Result<()> {
        let listener = TcpListener::bind(Self::internode_addr(self.me))?;
        let cluster = self.clone();
        thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let cluster = cluster.clone();
                thread::spawn(move || cluster.serve(stream));
            }
        });

        let cluster = self.clone();
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(2));
            cluster.replay_hints();
            cluster.sync_schema();
        });
        Ok(())
    }

    fn serve(&self, mut stream: TcpStream) {
        let _ = stream.set_read_timeout(Some(internode::REQUEST_TIMEOUT));
        if let Ok(req) = internode::read_message::<Request>(&mut stream) {
            let res = self.handle(&req);
            let _ = internode::write_message(&mut stream, &res);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::consistency::*;

    #[test]
    fn block_for_matches_cassandra() {
        assert_eq!(block_for(ONE, 3), 1);
        assert_eq!(block_for(QUORUM, 3), 2);
        assert_eq!(block_for(QUORUM, 5), 3);
        assert_eq!(block_for(ALL, 3), 3);
        assert_eq!(block_for(LOCAL_QUORUM, 1), 1);
    }
}
