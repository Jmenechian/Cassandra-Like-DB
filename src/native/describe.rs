//! Server side DESCRIBE (what cqlsh sends to Cassandra 4.0 and later).

use super::cql::{Describe, TableName};
use super::error::{CqlError, CqlResult};
use super::executor::{ColumnSpec, ResultSet, Session, Value};
use super::schema::{Catalog, ColumnKind, KeyspaceDef, TableDef, SYSTEM_KEYSPACES};
use super::system::{CLUSTER_NAME, PARTITIONER};
use super::types::{self, CqlType};

fn spec(name: &str) -> ColumnSpec {
    ColumnSpec {
        keyspace: String::new(),
        table: String::new(),
        name: name.to_string(),
        ty: CqlType::Text,
    }
}

fn result(names: &[&str], rows: Vec<Vec<String>>) -> ResultSet {
    ResultSet {
        columns: names.iter().map(|n| spec(n)).collect(),
        rows: rows
            .into_iter()
            .map(|r| r.iter().map(|v| types::text(v)).collect::<Vec<Value>>())
            .collect(),
    }
}

/// Quotes an identifier when it isn't plain lowercase.
pub fn quote(name: &str) -> String {
    let plain = name.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if plain {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

pub fn create_keyspace(ks: &KeyspaceDef) -> String {
    let repl: Vec<String> = ks
        .replication
        .iter()
        .map(|(k, v)| format!("'{}': '{}'", k, v))
        .collect();
    format!(
        "CREATE KEYSPACE {} WITH replication = {{{}}}  AND durable_writes = {};",
        quote(&ks.name),
        repl.join(", "),
        ks.durable_writes
    )
}

pub fn create_table(t: &TableDef) -> String {
    let pk = t.partition_key();
    let ck = t.clustering();
    let single_pk = pk.len() == 1 && ck.is_empty();
    let mut lines: Vec<String> = t
        .select_star_order()
        .iter()
        .map(|c| {
            let suffix = if single_pk && c.kind == ColumnKind::PartitionKey {
                " PRIMARY KEY"
            } else {
                ""
            };
            format!("    {} {}{}", quote(&c.name), c.ty.cql_name(), suffix)
        })
        .collect();
    if !single_pk {
        let pk_names: Vec<String> = pk.iter().map(|c| quote(&c.name)).collect();
        let pk_part = if pk.len() == 1 {
            pk_names[0].clone()
        } else {
            format!("({})", pk_names.join(", "))
        };
        let mut key = vec![pk_part];
        key.extend(ck.iter().map(|c| quote(&c.name)));
        lines.push(format!("    PRIMARY KEY ({})", key.join(", ")));
    }
    let mut out = format!(
        "CREATE TABLE {}.{} (\n{}\n)",
        quote(&t.keyspace),
        quote(&t.name),
        lines.join(",\n")
    );
    if !ck.is_empty() {
        let order: Vec<String> = ck
            .iter()
            .map(|c| format!("{} {}", quote(&c.name), if c.desc { "DESC" } else { "ASC" }))
            .collect();
        out.push_str(&format!(" WITH CLUSTERING ORDER BY ({})", order.join(", ")));
    }
    out.push(';');
    out
}

fn keyspace_rows(catalog: &Catalog, ks: &KeyspaceDef) -> Vec<Vec<String>> {
    let mut rows = vec![vec![
        ks.name.clone(),
        "keyspace".into(),
        ks.name.clone(),
        create_keyspace(ks),
    ]];
    for t in catalog.tables_in(&ks.name) {
        rows.push(vec![
            ks.name.clone(),
            "table".into(),
            t.name.clone(),
            create_table(t),
        ]);
    }
    rows
}

const ELEMENT: [&str; 4] = ["keyspace_name", "type", "name", "create_statement"];

pub fn describe(d: &Describe, catalog: &Catalog, session: &Session) -> CqlResult<ResultSet> {
    match d {
        Describe::Cluster => Ok(result(
            &["cluster", "partitioner", "snitch"],
            vec![vec![
                CLUSTER_NAME.into(),
                PARTITIONER.into(),
                "org.apache.cassandra.locator.SimpleSnitch".into(),
            ]],
        )),
        Describe::Keyspaces => {
            let mut names: Vec<String> = SYSTEM_KEYSPACES.iter().map(|s| s.to_string()).collect();
            names.extend(catalog.keyspaces.keys().cloned());
            names.sort();
            Ok(result(
                &["keyspace_name", "type", "name"],
                names
                    .into_iter()
                    .map(|n| vec![n.clone(), "keyspace".into(), n])
                    .collect(),
            ))
        }
        Describe::Tables => {
            let rows = catalog
                .tables
                .values()
                .filter(|t| session.keyspace.as_ref().map_or(true, |k| *k == t.keyspace))
                .map(|t| vec![t.keyspace.clone(), "table".into(), t.name.clone()])
                .collect();
            Ok(result(&["keyspace_name", "type", "name"], rows))
        }
        Describe::EmptyList => Ok(result(&["keyspace_name", "type", "name"], Vec::new())),
        Describe::Schema { .. } => {
            let mut rows = Vec::new();
            for ks in catalog.keyspaces.values() {
                rows.extend(keyspace_rows(catalog, ks));
            }
            Ok(result(&ELEMENT, rows))
        }
        Describe::Keyspace(name) => {
            let name = name
                .clone()
                .or_else(|| session.keyspace.clone())
                .ok_or_else(|| {
                    CqlError::invalid("No keyspace specified and no current keyspace")
                })?;
            let ks = catalog
                .keyspaces
                .get(&name)
                .ok_or_else(|| CqlError::invalid(format!("'{}' not found in keyspaces", name)))?;
            Ok(result(&ELEMENT, keyspace_rows(catalog, ks)))
        }
        Describe::Table(name) => describe_table(name, catalog, session),
        Describe::Any(name) => {
            if name.keyspace.is_none() {
                if let Some(ks) = catalog.keyspaces.get(&name.name) {
                    return Ok(result(&ELEMENT, keyspace_rows(catalog, ks)));
                }
            }
            describe_table(name, catalog, session)
        }
    }
}

fn describe_table(name: &TableName, catalog: &Catalog, session: &Session) -> CqlResult<ResultSet> {
    let ks = name
        .keyspace
        .clone()
        .or_else(|| session.keyspace.clone())
        .ok_or_else(|| CqlError::invalid("No keyspace specified and no current keyspace"))?;
    let t = catalog.table(&ks, &name.name).ok_or_else(|| {
        CqlError::invalid(format!("'{}' not found in keyspace '{}'", name.name, ks))
    })?;
    Ok(result(
        &ELEMENT,
        vec![vec![ks, "table".into(), t.name.clone(), create_table(t)]],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::schema::ColumnDef;

    fn col(name: &str, ty: CqlType, kind: ColumnKind, position: usize, desc: bool) -> ColumnDef {
        ColumnDef {
            name: name.into(),
            ty,
            kind,
            position,
            desc,
        }
    }

    #[test]
    fn writes_create_table_statements() {
        let t = TableDef {
            keyspace: "demo".into(),
            name: "flights".into(),
            id: String::new(),
            columns: vec![
                col("status", CqlType::Text, ColumnKind::Regular, 0, false),
                col("airport", CqlType::Text, ColumnKind::PartitionKey, 0, false),
                col("day", CqlType::Date, ColumnKind::PartitionKey, 1, false),
                col("flight", CqlType::Text, ColumnKind::Clustering, 0, true),
            ],
        };
        assert_eq!(
            create_table(&t),
            "CREATE TABLE demo.flights (\n    airport text,\n    day date,\n    flight text,\n    \
             status text,\n    PRIMARY KEY ((airport, day), flight)\n) WITH CLUSTERING ORDER BY (flight DESC);"
        );

        let simple = TableDef {
            keyspace: "demo".into(),
            name: "Users".into(),
            id: String::new(),
            columns: vec![
                col("id", CqlType::Uuid, ColumnKind::PartitionKey, 0, false),
                col("name", CqlType::Text, ColumnKind::Regular, 0, false),
            ],
        };
        assert_eq!(
            create_table(&simple),
            "CREATE TABLE demo.\"Users\" (\n    id uuid PRIMARY KEY,\n    name text\n);"
        );
    }
}
