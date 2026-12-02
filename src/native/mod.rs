//! Cassandra compatible front end.
//!
//! Real Cassandra drivers and `cqlsh` connect to port 9042 and speak the CQL
//! native protocol (v4). Statements are parsed into an AST, run against typed
//! tables, and replicated over the same gossip ring and consistent hashing
//! that the rest of the project uses.

pub mod cluster;
pub mod codec;
pub mod cql;
pub mod describe;
pub mod error;
pub mod executor;
pub mod internode;
pub mod schema;
pub mod server;
pub mod storage;
pub mod system;
pub mod types;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use crate::config::TABLE_PATH;
use crate::serverstuff::node::Node;

/// Where a node keeps its native protocol data. `NATIVE_DATA_DIR` overrides it.
pub fn data_dir(ip: IpAddr) -> PathBuf {
    match std::env::var("NATIVE_DATA_DIR") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(format!("{}/native/{}", TABLE_PATH, ip)),
    }
}

/// Starts the native protocol server and the replication service of a node.
pub fn start(node: Arc<RwLock<Node>>, ip: IpAddr) -> std::io::Result<()> {
    let cluster = Arc::new(cluster::Cluster::new(node, ip, data_dir(ip))?);
    cluster.start()?;
    let server = Arc::new(server::Server::new(executor::Executor::new(cluster)));
    server.listen(SocketAddr::new(ip, server::NATIVE_PORT))
}
