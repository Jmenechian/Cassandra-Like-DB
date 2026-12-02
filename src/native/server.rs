//! The CQL native protocol server (protocol v3 and v4, port 9042).
//!
//! Spec: https://github.com/apache/cassandra/blob/cassandra-4.0/doc/native_protocol_v4.spec

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use fasthash::murmur3;

use super::codec::{Reader, Writer};
use super::cql::{self, Statement};
use super::error::{CqlError, CqlResult};
use super::executor::{bind_specs, ColumnSpec, Executor, Options, QueryResult, Session, Value};
use super::system::CQL_VERSION;

pub const NATIVE_PORT: u16 = 9042;

pub mod opcode {
    pub const ERROR: u8 = 0x00;
    pub const STARTUP: u8 = 0x01;
    pub const READY: u8 = 0x02;
    pub const AUTHENTICATE: u8 = 0x03;
    pub const OPTIONS: u8 = 0x05;
    pub const SUPPORTED: u8 = 0x06;
    pub const QUERY: u8 = 0x07;
    pub const RESULT: u8 = 0x08;
    pub const PREPARE: u8 = 0x09;
    pub const EXECUTE: u8 = 0x0A;
    pub const REGISTER: u8 = 0x0B;
    pub const BATCH: u8 = 0x0D;
}

const FLAG_COMPRESSION: u8 = 0x01;
const FLAG_CUSTOM_PAYLOAD: u8 = 0x04;
const MAX_FRAME: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub version: u8,
    pub flags: u8,
    pub stream: i16,
    pub opcode: u8,
    pub body: Vec<u8>,
}

impl Frame {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(9 + self.body.len());
        out.push(self.version);
        out.push(self.flags);
        out.extend_from_slice(&self.stream.to_be_bytes());
        out.push(self.opcode);
        out.extend_from_slice(&(self.body.len() as i32).to_be_bytes());
        out.extend_from_slice(&self.body);
        out
    }

    /// Reads one frame. Returns Ok(None) when the client closed the connection.
    pub fn read_from<R: Read>(r: &mut R) -> std::io::Result<Option<Frame>> {
        let mut header = [0u8; 9];
        match r.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let len = i32::from_be_bytes([header[5], header[6], header[7], header[8]]);
        if len < 0 || len as usize > MAX_FRAME {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid frame length",
            ));
        }
        let mut body = vec![0u8; len as usize];
        r.read_exact(&mut body)?;
        Ok(Some(Frame {
            version: header[0],
            flags: header[1],
            stream: i16::from_be_bytes([header[2], header[3]]),
            opcode: header[4],
            body,
        }))
    }
}

struct Prepared {
    statement: Statement,
    keyspace: Option<String>,
    bind_count: usize,
}

pub struct Server {
    executor: Executor,
    prepared: Mutex<HashMap<Vec<u8>, Arc<Prepared>>>,
}

/// Query options shared by QUERY and EXECUTE.
struct QueryParams {
    options: Options,
}

fn read_query_params(r: &mut Reader, version: u8) -> CqlResult<QueryParams> {
    let consistency = r.short()?;
    let flags = r.byte()?;
    let mut values = Vec::new();
    if flags & 0x01 != 0 {
        let n = r.short()?;
        for _ in 0..n {
            if flags & 0x40 != 0 {
                return Err(CqlError::protocol("Named values are not supported"));
            }
            values.push(r.value()?);
        }
    }
    if flags & 0x04 != 0 {
        r.int()?; // page size: we always return everything in one page
    }
    if flags & 0x08 != 0 {
        r.bytes()?; // paging state
    }
    if flags & 0x10 != 0 {
        r.short()?; // serial consistency
    }
    let mut timestamp = None;
    if flags & 0x20 != 0 && version >= 3 {
        timestamp = Some(r.long()?);
    }
    Ok(QueryParams {
        options: Options {
            consistency,
            values,
            timestamp,
        },
    })
}

fn write_column_specs(w: &mut Writer, columns: &[ColumnSpec]) {
    let global = columns.first().filter(|f| {
        columns
            .iter()
            .all(|c| c.keyspace == f.keyspace && c.table == f.table)
    });
    if let Some(g) = global {
        w.string(&g.keyspace);
        w.string(&g.table);
    }
    for c in columns {
        if global.is_none() {
            w.string(&c.keyspace);
            w.string(&c.table);
        }
        w.string(&c.name);
        c.ty.write_option(w);
    }
}

fn metadata_flags(columns: &[ColumnSpec]) -> i32 {
    let global = columns.first().is_some_and(|f| {
        columns
            .iter()
            .all(|c| c.keyspace == f.keyspace && c.table == f.table)
    });
    if global {
        0x0001
    } else {
        0
    }
}

pub fn encode_result(result: &QueryResult) -> Vec<u8> {
    let mut w = Writer::new();
    match result {
        QueryResult::Void => w.int(0x0001),
        QueryResult::Rows(rs) => {
            w.int(0x0002);
            w.int(metadata_flags(&rs.columns));
            w.int(rs.columns.len() as i32);
            write_column_specs(&mut w, &rs.columns);
            w.int(rs.rows.len() as i32);
            for row in &rs.rows {
                for v in row {
                    w.bytes(v.as_deref());
                }
            }
        }
        QueryResult::SetKeyspace(ks) => {
            w.int(0x0003);
            w.string(ks);
        }
        QueryResult::SchemaChange {
            change,
            target,
            keyspace,
            table,
        } => {
            w.int(0x0005);
            w.string(change);
            w.string(target);
            w.string(keyspace);
            if let Some(t) = table {
                w.string(t);
            }
        }
    }
    w.into_inner()
}

impl Server {
    pub fn new(executor: Executor) -> Self {
        Server {
            executor,
            prepared: Mutex::new(HashMap::new()),
        }
    }

    pub fn listen(self: Arc<Self>, addr: SocketAddr) -> std::io::Result<()> {
        let listener = TcpListener::bind(addr)?;
        println!("[NATIVE] CQL native protocol listening on {}", addr);
        thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let server = self.clone();
                thread::spawn(move || {
                    let peer = stream.peer_addr().ok();
                    if let Err(e) = server.serve(stream) {
                        if e.kind() != std::io::ErrorKind::ConnectionReset {
                            println!("[NATIVE] connection {:?} closed: {}", peer, e);
                        }
                    }
                });
            }
        });
        Ok(())
    }

    fn serve(&self, mut stream: TcpStream) -> std::io::Result<()> {
        stream.set_nodelay(true)?;
        let mut session = Session::default();
        while let Some(frame) = Frame::read_from(&mut stream)? {
            let response = self.handle_frame(&frame, &mut session);
            stream.write_all(&response.to_bytes())?;
            stream.flush()?;
        }
        Ok(())
    }

    pub fn handle_frame(&self, frame: &Frame, session: &mut Session) -> Frame {
        let version = frame.version & 0x7F;
        let reply = |opcode: u8, body: Vec<u8>, v: u8| Frame {
            version: 0x80 | v,
            flags: 0,
            stream: frame.stream,
            opcode,
            body,
        };
        if !(3..=4).contains(&version) {
            let err = CqlError::protocol(format!(
                "Invalid or unsupported protocol version ({}); supported versions are (3/v3, 4/v4)",
                version
            ));
            return reply(opcode::ERROR, err.encode(), version.clamp(3, 4));
        }
        match self.handle_request(frame, version, session) {
            Ok((op, body)) => reply(op, body, version),
            Err(e) => {
                if e.code != super::error::UNPREPARED {
                    println!("[NATIVE] error: {}", e);
                }
                reply(opcode::ERROR, e.encode(), version)
            }
        }
    }

    fn handle_request(
        &self,
        frame: &Frame,
        version: u8,
        session: &mut Session,
    ) -> CqlResult<(u8, Vec<u8>)> {
        if frame.version & 0x80 != 0 {
            return Err(CqlError::protocol(
                "Received a response frame from a client",
            ));
        }
        if frame.flags & FLAG_COMPRESSION != 0 {
            return Err(CqlError::protocol("Compression was not negotiated"));
        }
        let mut r = Reader::new(&frame.body);
        if frame.flags & FLAG_CUSTOM_PAYLOAD != 0 {
            let n = r.short()?;
            for _ in 0..n {
                r.string()?;
                r.bytes()?;
            }
        }
        match frame.opcode {
            opcode::OPTIONS => {
                let mut supported = BTreeMap::new();
                supported.insert("CQL_VERSION".to_string(), vec![CQL_VERSION.to_string()]);
                supported.insert("COMPRESSION".to_string(), vec![]);
                supported.insert(
                    "PROTOCOL_VERSIONS".to_string(),
                    vec!["3/v3".to_string(), "4/v4".to_string()],
                );
                let mut w = Writer::new();
                w.string_multimap(&supported);
                Ok((opcode::SUPPORTED, w.into_inner()))
            }
            opcode::STARTUP => {
                let options = r.string_map()?;
                if let Some(c) = options.get("COMPRESSION") {
                    return Err(CqlError::protocol(format!(
                        "Unsupported compression: {}",
                        c
                    )));
                }
                Ok((opcode::READY, Vec::new()))
            }
            // We never push events, but accepting the registration keeps drivers happy.
            opcode::REGISTER => Ok((opcode::READY, Vec::new())),
            opcode::QUERY => {
                let query = r.long_string()?;
                let params = read_query_params(&mut r, version)?;
                let (stmt, binds) = cql::parse(&query)?;
                if binds != params.options.values.len() {
                    return Err(CqlError::invalid(format!(
                        "There were {} markers(?) in CQL but {} bound variables",
                        binds,
                        params.options.values.len()
                    )));
                }
                let result = self.executor.execute(&stmt, session, &params.options)?;
                Ok((opcode::RESULT, encode_result(&result)))
            }
            opcode::PREPARE => {
                let query = r.long_string()?;
                self.prepare(&query, version, session)
            }
            opcode::EXECUTE => {
                let id = r.short_bytes()?;
                let params = read_query_params(&mut r, version)?;
                let prepared = self.get_prepared(&id)?;
                if prepared.bind_count != params.options.values.len() {
                    return Err(CqlError::invalid(format!(
                        "There were {} markers(?) in CQL but {} bound variables",
                        prepared.bind_count,
                        params.options.values.len()
                    )));
                }
                // Unqualified tables refer to the keyspace in use when it was prepared.
                let mut prepared_session = Session {
                    keyspace: prepared.keyspace.clone().or(session.keyspace.clone()),
                };
                let result = self.executor.execute(
                    &prepared.statement,
                    &mut prepared_session,
                    &params.options,
                )?;
                if let QueryResult::SetKeyspace(ks) = &result {
                    session.keyspace = Some(ks.clone());
                }
                Ok((opcode::RESULT, encode_result(&result)))
            }
            opcode::BATCH => self.batch(&mut r, version, session),
            opcode::AUTHENTICATE => Err(CqlError::protocol("Authentication is not enabled")),
            other => Err(CqlError::protocol(format!("Unknown opcode {:#04x}", other))),
        }
    }

    fn get_prepared(&self, id: &[u8]) -> CqlResult<Arc<Prepared>> {
        let cache = match self.prepared.lock() {
            Ok(c) => c,
            Err(p) => p.into_inner(),
        };
        cache
            .get(id)
            .cloned()
            .ok_or_else(|| CqlError::unprepared(id))
    }

    fn prepare(&self, query: &str, version: u8, session: &Session) -> CqlResult<(u8, Vec<u8>)> {
        let (statement, bind_count) = cql::parse(query)?;
        let catalog = self.executor.catalog();
        let specs = bind_specs(&statement, &catalog, session, bind_count)?;

        let key = format!("{}|{}", session.keyspace.clone().unwrap_or_default(), query);
        let id = murmur3::hash128(key.as_bytes()).to_be_bytes().to_vec();
        if let Ok(mut cache) = self.prepared.lock() {
            cache.insert(
                id.clone(),
                Arc::new(Prepared {
                    statement,
                    keyspace: session.keyspace.clone(),
                    bind_count,
                }),
            );
        }

        let mut w = Writer::new();
        w.int(0x0004); // Prepared
        w.short_bytes(&id);
        // Metadata of the bound variables.
        w.int(metadata_flags(&specs));
        w.int(specs.len() as i32);
        if version >= 4 {
            w.int(0); // no partition key indexes: drivers just won't route by token
        }
        write_column_specs(&mut w, &specs);
        // Result metadata: none, so the columns come with every EXECUTE result.
        w.int(0x0004);
        w.int(0);
        Ok((opcode::RESULT, w.into_inner()))
    }

    fn batch(
        &self,
        r: &mut Reader,
        version: u8,
        session: &mut Session,
    ) -> CqlResult<(u8, Vec<u8>)> {
        let kind = r.byte()?;
        if kind == 2 {
            return Err(CqlError::invalid("Counter batches are not supported"));
        }
        let n = r.short()?;
        let mut items: Vec<(Statement, Vec<Value>, Option<String>)> = Vec::new();
        for _ in 0..n {
            let (stmt, binds, keyspace) = match r.byte()? {
                0 => {
                    let q = r.long_string()?;
                    let (s, b) = cql::parse(&q)?;
                    (s, b, None)
                }
                1 => {
                    let id = r.short_bytes()?;
                    let p = self.get_prepared(&id)?;
                    (p.statement.clone(), p.bind_count, p.keyspace.clone())
                }
                other => {
                    return Err(CqlError::protocol(format!(
                        "Invalid batch entry kind {}",
                        other
                    )))
                }
            };
            if !matches!(
                stmt,
                Statement::Insert { .. } | Statement::Update { .. } | Statement::Delete { .. }
            ) {
                return Err(CqlError::invalid(
                    "Only INSERT, UPDATE and DELETE statements are allowed in a batch",
                ));
            }
            let count = r.short()? as usize;
            let mut values = Vec::with_capacity(count);
            for _ in 0..count {
                values.push(r.value()?);
            }
            if count != binds {
                return Err(CqlError::invalid(format!(
                    "There were {} markers(?) in CQL but {} bound variables",
                    binds, count
                )));
            }
            items.push((stmt, values, keyspace));
        }
        let consistency = r.short()?;
        let flags = r.byte()?;
        if flags & 0x10 != 0 {
            r.short()?;
        }
        let timestamp = if flags & 0x20 != 0 && version >= 3 {
            Some(r.long()?)
        } else {
            None
        };
        let ts = Some(timestamp.unwrap_or_else(|| chrono::Utc::now().timestamp_micros()));
        for (stmt, values, keyspace) in items {
            let mut s = Session {
                keyspace: keyspace.or(session.keyspace.clone()),
            };
            let opts = Options {
                consistency,
                values,
                timestamp: ts,
            };
            self.executor.execute(&stmt, &mut s, &opts)?;
        }
        Ok((opcode::RESULT, encode_result(&QueryResult::Void)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let f = Frame {
            version: 0x04,
            flags: 0,
            stream: -2,
            opcode: opcode::QUERY,
            body: vec![1, 2, 3],
        };
        let bytes = f.to_bytes();
        assert_eq!(bytes.len(), 12);
        let back = Frame::read_from(&mut bytes.as_slice()).unwrap().unwrap();
        assert_eq!(back, f);
        assert!(Frame::read_from(&mut [].as_slice()).unwrap().is_none());
    }

    #[test]
    fn encodes_void_and_schema_change() {
        assert_eq!(encode_result(&QueryResult::Void), vec![0, 0, 0, 1]);
        let body = encode_result(&QueryResult::SchemaChange {
            change: "CREATED",
            target: "TABLE",
            keyspace: "ks".into(),
            table: Some("t".into()),
        });
        let mut r = Reader::new(&body);
        assert_eq!(r.int().unwrap(), 5);
        assert_eq!(r.string().unwrap(), "CREATED");
        assert_eq!(r.string().unwrap(), "TABLE");
        assert_eq!(r.string().unwrap(), "ks");
        assert_eq!(r.string().unwrap(), "t");
    }
}
