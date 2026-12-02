//! Messages between nodes for native protocol tables.
//!
//! Each message is a length-prefixed JSON document sent over its own TCP
//! connection, answered with one response on the same connection.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::schema::Catalog;
use super::storage::Partition;

pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_MESSAGE: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    /// Merge a partition into a table. Used for writes, hints and read repair.
    Apply {
        table: String,
        partition: Partition,
    },
    /// Read one partition (`Some(key)`) or the whole table (`None`).
    Read {
        table: String,
        key: Option<String>,
    },
    Truncate {
        table: String,
    },
    /// Send our catalog; the receiver keeps it if newer and answers with its own.
    Schema(Catalog),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Response {
    Ok,
    Partitions(Vec<Partition>),
    Schema(Catalog),
    Error(String),
}

pub fn write_message<T: Serialize>(stream: &mut TcpStream, msg: &T) -> std::io::Result<()> {
    let body = serde_json::to_vec(msg)?;
    stream.write_all(&(body.len() as u32).to_be_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

pub fn read_message<T: for<'de> Deserialize<'de>>(stream: &mut TcpStream) -> std::io::Result<T> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_MESSAGE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "internode message too large",
        ));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Sends a request and waits for the answer.
pub fn call(addr: SocketAddr, req: &Request) -> std::io::Result<Response> {
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
    stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
    stream.set_nodelay(true)?;
    write_message(&mut stream, req)?;
    read_message(&mut stream)
}
