//! Read-only tables that drivers and cqlsh query to learn about the cluster:
//! `system.local`, `system.peers` and the `system_schema` tables.
//!
//! They are built on the fly from the gossip membership and the catalog.

use std::collections::HashMap;
use std::net::IpAddr;

use fasthash::murmur3;

use crate::config::RF;
use crate::partitioning::token_map::TokenMap;

use super::cluster::Cluster;
use super::codec::inet_bytes;
use super::error::{CqlError, CqlResult};
use super::executor::{RowMap, Value};
use super::schema::{is_system_keyspace, Catalog, ColumnKind, SYSTEM_KEYSPACES};
use super::types::{self, CqlType};

pub const CLUSTER_NAME: &str = "Rustic Cluster";
pub const RELEASE_VERSION: &str = "4.0.11";
pub const CQL_VERSION: &str = "3.4.5";
pub const DATACENTER: &str = "datacenter1";
pub const RACK: &str = "rack1";
pub const PARTITIONER: &str = "org.apache.cassandra.dht.Murmur3Partitioner";

pub fn host_id(ip: &IpAddr) -> [u8; 16] {
    let mut u = murmur3::hash128(ip.to_string().as_bytes()).to_be_bytes();
    u[6] = (u[6] & 0x0F) | 0x40;
    u[8] = (u[8] & 0x3F) | 0x80;
    u
}

fn tokens(ip: &IpAddr) -> Vec<String> {
    let mut map = TokenMap::new(RF);
    map.get_tokens(&ip.to_string())
        .into_iter()
        .map(|t| t.to_string())
        .collect()
}

fn inet(ip: &IpAddr) -> Value {
    Some(inet_bytes(ip))
}

fn uuid(u: [u8; 16]) -> Value {
    Some(u.to_vec())
}

type Columns = Vec<(String, CqlType)>;

fn cols(spec: &[(&str, CqlType)]) -> Columns {
    spec.iter()
        .map(|(n, t)| (n.to_string(), t.clone()))
        .collect()
}

fn row(values: Vec<(&str, Value)>) -> RowMap {
    RowMap {
        values: values
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect::<HashMap<_, _>>(),
        writetimes: HashMap::new(),
    }
}

fn set_text() -> CqlType {
    CqlType::Set(Box::new(CqlType::Text))
}

fn map_text() -> CqlType {
    CqlType::Map(Box::new(CqlType::Text), Box::new(CqlType::Text))
}

/// Returns the columns and rows of a system table.
pub fn table(
    cluster: &Cluster,
    catalog: &Catalog,
    keyspace: &str,
    name: &str,
) -> CqlResult<(Columns, Vec<RowMap>)> {
    match (keyspace, name) {
        ("system", "local") => Ok(local(cluster, catalog)),
        ("system", "peers") => Ok(peers(cluster, catalog)),
        ("system_schema", "keyspaces") => Ok(keyspaces(catalog)),
        ("system_schema", "tables") => Ok(tables(catalog)),
        ("system_schema", "columns") => Ok(columns(catalog)),
        ("system_schema", other) => Ok(empty_schema_table(other)),
        ("system_virtual_schema", "keyspaces") => {
            Ok((cols(&[("keyspace_name", CqlType::Text)]), Vec::new()))
        }
        ("system_virtual_schema", _) => Ok((
            cols(&[
                ("keyspace_name", CqlType::Text),
                ("table_name", CqlType::Text),
                ("column_name", CqlType::Text),
            ]),
            Vec::new(),
        )),
        _ => Err(CqlError::invalid(format!("unconfigured table {}", name))),
    }
}

fn local(cluster: &Cluster, catalog: &Catalog) -> (Columns, Vec<RowMap>) {
    let me = cluster.me;
    let columns = cols(&[
        ("key", CqlType::Text),
        ("bootstrapped", CqlType::Text),
        ("broadcast_address", CqlType::Inet),
        ("cluster_name", CqlType::Text),
        ("cql_version", CqlType::Text),
        ("data_center", CqlType::Text),
        ("gossip_generation", CqlType::Int),
        ("host_id", CqlType::Uuid),
        ("listen_address", CqlType::Inet),
        ("native_protocol_version", CqlType::Text),
        ("partitioner", CqlType::Text),
        ("rack", CqlType::Text),
        ("release_version", CqlType::Text),
        ("rpc_address", CqlType::Inet),
        ("schema_version", CqlType::Uuid),
        ("tokens", set_text()),
    ]);
    let r = row(vec![
        ("key", types::text("local")),
        ("bootstrapped", types::text("COMPLETED")),
        ("broadcast_address", inet(&me)),
        ("cluster_name", types::text(CLUSTER_NAME)),
        ("cql_version", types::text(CQL_VERSION)),
        ("data_center", types::text(DATACENTER)),
        ("gossip_generation", types::int(1)),
        ("host_id", uuid(host_id(&me))),
        ("listen_address", inet(&me)),
        ("native_protocol_version", types::text("4")),
        ("partitioner", types::text(PARTITIONER)),
        ("rack", types::text(RACK)),
        ("release_version", types::text(RELEASE_VERSION)),
        ("rpc_address", inet(&me)),
        ("schema_version", uuid(catalog.version())),
        ("tokens", types::set_of_text(&tokens(&me))),
    ]);
    (columns, vec![r])
}

fn peers(cluster: &Cluster, catalog: &Catalog) -> (Columns, Vec<RowMap>) {
    let columns = cols(&[
        ("peer", CqlType::Inet),
        ("data_center", CqlType::Text),
        ("host_id", CqlType::Uuid),
        ("preferred_ip", CqlType::Inet),
        ("rack", CqlType::Text),
        ("release_version", CqlType::Text),
        ("rpc_address", CqlType::Inet),
        ("schema_version", CqlType::Uuid),
        ("tokens", set_text()),
    ]);
    let rows = cluster
        .members()
        .into_iter()
        .filter(|m| m.ip != cluster.me)
        .map(|m| {
            row(vec![
                ("peer", inet(&m.ip)),
                ("data_center", types::text(DATACENTER)),
                ("host_id", uuid(host_id(&m.ip))),
                ("preferred_ip", inet(&m.ip)),
                ("rack", types::text(RACK)),
                ("release_version", types::text(RELEASE_VERSION)),
                ("rpc_address", inet(&m.ip)),
                ("schema_version", uuid(catalog.version())),
                ("tokens", types::set_of_text(&tokens(&m.ip))),
            ])
        })
        .collect();
    (columns, rows)
}

fn keyspaces(catalog: &Catalog) -> (Columns, Vec<RowMap>) {
    let columns = cols(&[
        ("keyspace_name", CqlType::Text),
        ("durable_writes", CqlType::Boolean),
        ("replication", map_text()),
    ]);
    let mut rows = Vec::new();
    for ks in SYSTEM_KEYSPACES {
        let replication = if ks == "system" || ks == "system_schema" {
            vec![(
                "class".to_string(),
                "org.apache.cassandra.locator.LocalStrategy".to_string(),
            )]
        } else {
            vec![
                (
                    "class".to_string(),
                    "org.apache.cassandra.locator.SimpleStrategy".to_string(),
                ),
                ("replication_factor".to_string(), "1".to_string()),
            ]
        };
        rows.push(row(vec![
            ("keyspace_name", types::text(ks)),
            ("durable_writes", types::boolean(true)),
            ("replication", types::map_of_text(&replication)),
        ]));
    }
    for ks in catalog.keyspaces.values() {
        let replication: Vec<(String, String)> = ks
            .replication
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        rows.push(row(vec![
            ("keyspace_name", types::text(&ks.name)),
            ("durable_writes", types::boolean(ks.durable_writes)),
            ("replication", types::map_of_text(&replication)),
        ]));
    }
    (columns, rows)
}

fn tables(catalog: &Catalog) -> (Columns, Vec<RowMap>) {
    let columns = cols(&[
        ("keyspace_name", CqlType::Text),
        ("table_name", CqlType::Text),
        ("bloom_filter_fp_chance", CqlType::Double),
        ("caching", map_text()),
        ("cdc", CqlType::Boolean),
        ("comment", CqlType::Text),
        ("compaction", map_text()),
        ("compression", map_text()),
        ("crc_check_chance", CqlType::Double),
        ("dclocal_read_repair_chance", CqlType::Double),
        ("default_time_to_live", CqlType::Int),
        ("flags", set_text()),
        ("gc_grace_seconds", CqlType::Int),
        ("id", CqlType::Uuid),
        ("max_index_interval", CqlType::Int),
        ("memtable_flush_period_in_ms", CqlType::Int),
        ("min_index_interval", CqlType::Int),
        ("read_repair_chance", CqlType::Double),
        ("speculative_retry", CqlType::Text),
    ]);
    let rows = catalog
        .tables
        .values()
        .map(|t| {
            row(vec![
                ("keyspace_name", types::text(&t.keyspace)),
                ("table_name", types::text(&t.name)),
                ("bloom_filter_fp_chance", types::double(0.01)),
                (
                    "caching",
                    types::map_of_text(&[
                        ("keys".into(), "ALL".into()),
                        ("rows_per_partition".into(), "NONE".into()),
                    ]),
                ),
                ("cdc", types::boolean(false)),
                ("comment", types::text("")),
                (
                    "compaction",
                    types::map_of_text(&[(
                        "class".into(),
                        "org.apache.cassandra.db.compaction.SizeTieredCompactionStrategy".into(),
                    )]),
                ),
                ("compression", types::map_of_text(&[])),
                ("crc_check_chance", types::double(1.0)),
                ("dclocal_read_repair_chance", types::double(0.0)),
                ("default_time_to_live", types::int(0)),
                ("flags", types::set_of_text(&["compound".to_string()])),
                ("gc_grace_seconds", types::int(864000)),
                ("id", types::parse_uuid(&t.id).map(|u| u.to_vec())),
                ("max_index_interval", types::int(2048)),
                ("memtable_flush_period_in_ms", types::int(0)),
                ("min_index_interval", types::int(128)),
                ("read_repair_chance", types::double(0.0)),
                ("speculative_retry", types::text("99PERCENTILE")),
            ])
        })
        .collect();
    (columns, rows)
}

fn columns(catalog: &Catalog) -> (Columns, Vec<RowMap>) {
    let columns = cols(&[
        ("keyspace_name", CqlType::Text),
        ("table_name", CqlType::Text),
        ("column_name", CqlType::Text),
        ("clustering_order", CqlType::Text),
        ("column_name_bytes", CqlType::Blob),
        ("kind", CqlType::Text),
        ("position", CqlType::Int),
        ("type", CqlType::Text),
    ]);
    let mut rows = Vec::new();
    for t in catalog.tables.values() {
        // Cassandra returns them ordered by name (column_name is a clustering column).
        let mut sorted: Vec<_> = t.columns.iter().collect();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        for c in sorted {
            let (kind, position, order) = match c.kind {
                ColumnKind::PartitionKey => ("partition_key", c.position as i32, "none"),
                ColumnKind::Clustering => (
                    "clustering",
                    c.position as i32,
                    if c.desc { "desc" } else { "asc" },
                ),
                ColumnKind::Regular => ("regular", -1, "none"),
            };
            rows.push(row(vec![
                ("keyspace_name", types::text(&t.keyspace)),
                ("table_name", types::text(&t.name)),
                ("column_name", types::text(&c.name)),
                ("clustering_order", types::text(order)),
                ("column_name_bytes", Some(c.name.as_bytes().to_vec())),
                ("kind", types::text(kind)),
                ("position", types::int(position)),
                ("type", types::text(&c.ty.cql_name())),
            ]));
        }
    }
    (columns, rows)
}

/// Tables for features we don't have (types, functions, indexes, views...).
/// They exist, with the columns drivers filter on, and are always empty.
fn empty_schema_table(name: &str) -> (Columns, Vec<RowMap>) {
    let second = match name {
        "types" => "type_name",
        "functions" => "function_name",
        "aggregates" => "aggregate_name",
        "indexes" | "views" | "triggers" | "dropped_columns" => "table_name",
        _ => "name",
    };
    let mut c = cols(&[("keyspace_name", CqlType::Text), (second, CqlType::Text)]);
    match name {
        "indexes" => c.push(("index_name".into(), CqlType::Text)),
        "views" => c.push(("view_name".into(), CqlType::Text)),
        "triggers" => c.push(("trigger_name".into(), CqlType::Text)),
        "dropped_columns" => c.push(("column_name".into(), CqlType::Text)),
        _ => {}
    }
    (c, Vec::new())
}

/// True for names that are system tables we can answer.
pub fn is_virtual(keyspace: &str) -> bool {
    is_system_keyspace(keyspace) || keyspace == "system_virtual_schema"
}
