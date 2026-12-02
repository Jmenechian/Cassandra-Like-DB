//! Runs parsed CQL statements against the cluster.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::Utc;

use super::cluster::Cluster;
use super::cql::{Operator, Relation, Select, Selector, Statement, TableName, Term, Using};
use super::describe;
use super::error::{CqlError, CqlResult};
use super::schema::{is_system_keyspace, Catalog, ColumnDef, ColumnKind, KeyspaceDef, TableDef};
use super::storage::{encode_key, Cell, Partition};
use super::system;
use super::types::{compare, encode_literal, random_uuid, time_uuid, CqlType};

/// Column description sent in result and prepared metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnSpec {
    pub keyspace: String,
    pub table: String,
    pub name: String,
    pub ty: CqlType,
}

pub type Value = Option<Vec<u8>>;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ResultSet {
    pub columns: Vec<ColumnSpec>,
    pub rows: Vec<Vec<Value>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum QueryResult {
    Void,
    Rows(ResultSet),
    SetKeyspace(String),
    SchemaChange {
        change: &'static str,
        target: &'static str,
        keyspace: String,
        table: Option<String>,
    },
}

/// Per connection state.
#[derive(Debug, Clone, Default)]
pub struct Session {
    pub keyspace: Option<String>,
}

/// Options that come with a QUERY, EXECUTE or BATCH request.
#[derive(Debug, Clone)]
pub struct Options {
    pub consistency: u16,
    pub values: Vec<Value>,
    /// Client supplied write timestamp in microseconds.
    pub timestamp: Option<i64>,
}

/// A row while a query runs: column name to value, plus write times.
#[derive(Debug, Clone, Default)]
pub struct RowMap {
    pub values: HashMap<String, Value>,
    pub writetimes: HashMap<String, i64>,
}

pub struct Executor {
    pub cluster: Arc<Cluster>,
}

fn now_micros() -> i64 {
    Utc::now().timestamp_micros()
}

/// Turns a term into a value of type `ty`.
pub fn bind_term(term: &Term, ty: &CqlType, values: &[Value]) -> CqlResult<Value> {
    match term {
        Term::Literal(lit) => encode_literal(ty, lit),
        Term::Bind(i) => {
            let v = values.get(*i).ok_or_else(|| {
                CqlError::invalid(format!(
                    "There were {} markers(?) in CQL but {} bound variables",
                    i + 1,
                    values.len()
                ))
            })?;
            if let Some(bytes) = v {
                ty.validate(bytes)?;
            }
            Ok(v.clone())
        }
        Term::Now => match ty {
            CqlType::TimeUuid => Ok(Some(time_uuid().to_vec())),
            CqlType::Timestamp => Ok(Some(Utc::now().timestamp_millis().to_be_bytes().to_vec())),
            _ => Err(CqlError::invalid(format!(
                "now() returns a timeuuid, not a {}",
                ty.cql_name()
            ))),
        },
        Term::Uuid => match ty {
            CqlType::Uuid => Ok(Some(random_uuid().to_vec())),
            _ => Err(CqlError::invalid(format!(
                "uuid() returns a uuid, not a {}",
                ty.cql_name()
            ))),
        },
        Term::CurrentTimestamp => match ty {
            CqlType::Timestamp => Ok(Some(Utc::now().timestamp_millis().to_be_bytes().to_vec())),
            _ => Err(CqlError::invalid(format!(
                "currentTimestamp() returns a timestamp, not a {}",
                ty.cql_name()
            ))),
        },
    }
}

fn bind_long(term: &Term, values: &[Value], what: &str) -> CqlResult<i64> {
    let ty = if what == "limit" || what == "ttl" {
        CqlType::Int
    } else {
        CqlType::BigInt
    };
    let bytes = bind_term(term, &ty, values)?
        .ok_or_else(|| CqlError::invalid(format!("Invalid null value of {}", what)))?;
    Ok(if bytes.len() == 4 {
        i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i64
    } else {
        let mut a = [0u8; 8];
        a.copy_from_slice(&bytes[..8]);
        i64::from_be_bytes(a)
    })
}

fn write_settings(
    using: &Using,
    values: &[Value],
    default_ts: Option<i64>,
) -> CqlResult<(i64, Option<i64>)> {
    let ts = match &using.timestamp {
        Some(t) => bind_long(t, values, "timestamp")?,
        None => default_ts.unwrap_or_else(now_micros),
    };
    let expires = match &using.ttl {
        Some(t) => {
            let ttl = bind_long(t, values, "ttl")?;
            if ttl < 0 {
                return Err(CqlError::invalid("A TTL must be greater or equal to 0"));
            }
            if ttl == 0 {
                None
            } else {
                Some(Utc::now().timestamp_millis() + ttl * 1000)
            }
        }
        None => None,
    };
    Ok((ts, expires))
}

impl Executor {
    pub fn new(cluster: Arc<Cluster>) -> Self {
        Executor { cluster }
    }

    pub fn catalog(&self) -> Catalog {
        self.cluster.schema.snapshot()
    }

    pub fn resolve_keyspace(name: &TableName, session: &Session) -> CqlResult<String> {
        match (&name.keyspace, &session.keyspace) {
            (Some(k), _) => Ok(k.clone()),
            (None, Some(k)) => Ok(k.clone()),
            (None, None) => Err(CqlError::invalid(
                "No keyspace has been specified. USE a keyspace, or explicitly specify keyspace.tablename",
            )),
        }
    }

    fn table(&self, catalog: &Catalog, name: &TableName, session: &Session) -> CqlResult<TableDef> {
        let ks = Self::resolve_keyspace(name, session)?;
        if !catalog.keyspaces.contains_key(&ks) && !is_system_keyspace(&ks) {
            return Err(CqlError::invalid(format!("Keyspace {} does not exist", ks)));
        }
        catalog
            .table(&ks, &name.name)
            .cloned()
            .ok_or_else(|| CqlError::invalid(format!("unconfigured table {}", name.name)))
    }

    fn replication_factor(catalog: &Catalog, keyspace: &str) -> usize {
        catalog
            .keyspaces
            .get(keyspace)
            .map(KeyspaceDef::replication_factor)
            .unwrap_or(1)
    }

    pub fn execute(
        &self,
        stmt: &Statement,
        session: &mut Session,
        opts: &Options,
    ) -> CqlResult<QueryResult> {
        match stmt {
            Statement::Use(ks) => {
                if !self.catalog().keyspaces.contains_key(ks) && !system::is_virtual(ks) {
                    return Err(CqlError::invalid(format!(
                        "Keyspace '{}' does not exist",
                        ks
                    )));
                }
                session.keyspace = Some(ks.clone());
                Ok(QueryResult::SetKeyspace(ks.clone()))
            }
            Statement::CreateKeyspace {
                name,
                if_not_exists,
                replication,
                durable_writes,
            } => self.create_keyspace(name, *if_not_exists, replication, *durable_writes),
            Statement::DropKeyspace { name, if_exists } => self.drop_keyspace(name, *if_exists),
            Statement::CreateTable { .. } => self.create_table(stmt, session),
            Statement::DropTable { table, if_exists } => {
                self.drop_table(table, *if_exists, session)
            }
            Statement::Truncate(name) => {
                let t = self.table(&self.catalog(), name, session)?;
                self.cluster.truncate(&t.id)?;
                Ok(QueryResult::Void)
            }
            Statement::Insert { .. } | Statement::Update { .. } | Statement::Delete { .. } => {
                self.modify(stmt, session, opts, opts.timestamp)
            }
            Statement::Batch { statements, using } => {
                let ts = match &using.timestamp {
                    Some(t) => Some(bind_long(t, &opts.values, "timestamp")?),
                    None => Some(opts.timestamp.unwrap_or_else(now_micros)),
                };
                for s in statements {
                    if let QueryResult::Rows(r) = self.modify(s, session, opts, ts)? {
                        // A conditional statement that did not apply stops the batch.
                        if r.rows
                            .first()
                            .and_then(|row| row.first())
                            .cloned()
                            .flatten()
                            == Some(vec![0])
                        {
                            return Ok(QueryResult::Rows(r));
                        }
                    }
                }
                Ok(QueryResult::Void)
            }
            Statement::Select(sel) => self.select(sel, session, opts).map(QueryResult::Rows),
            Statement::Describe(d) => {
                describe::describe(d, &self.catalog(), session).map(QueryResult::Rows)
            }
        }
    }

    fn create_keyspace(
        &self,
        name: &str,
        if_not_exists: bool,
        replication: &[(String, String)],
        durable_writes: bool,
    ) -> CqlResult<QueryResult> {
        if is_system_keyspace(name) {
            return Err(CqlError::invalid(format!(
                "Keyspace {} is a system keyspace and can't be created",
                name
            )));
        }
        validate_name(name)?;
        let mut repl: BTreeMap<String, String> = replication.iter().cloned().collect();
        let class = repl
            .get("class")
            .cloned()
            .ok_or_else(|| CqlError::config("Missing replication strategy class"))?;
        let short = class.rsplit('.').next().unwrap_or(&class).to_string();
        match short.as_str() {
            "SimpleStrategy" => {
                let rf = repl.get("replication_factor").ok_or_else(|| {
                    CqlError::config(
                        "SimpleStrategy requires a replication_factor strategy option.",
                    )
                })?;
                if rf.parse::<usize>().map(|n| n == 0).unwrap_or(true) {
                    return Err(CqlError::config(format!(
                        "Replication factor must be a positive integer, got {}",
                        rf
                    )));
                }
            }
            "NetworkTopologyStrategy" => {}
            _ => {
                return Err(CqlError::config(format!(
                    "Unable to find replication strategy class '{}'",
                    class
                )))
            }
        }
        repl.insert(
            "class".into(),
            format!("org.apache.cassandra.locator.{}", short),
        );

        let mut existed = false;
        self.cluster.schema.update(|c| {
            if c.keyspaces.contains_key(name) {
                existed = true;
                return if if_not_exists {
                    Ok(())
                } else {
                    Err(CqlError::keyspace_exists(name))
                };
            }
            c.keyspaces.insert(
                name.to_string(),
                KeyspaceDef {
                    name: name.to_string(),
                    replication: repl.clone(),
                    durable_writes,
                },
            );
            Ok(())
        })?;
        if existed {
            return Ok(QueryResult::Void);
        }
        self.cluster.push_schema();
        Ok(QueryResult::SchemaChange {
            change: "CREATED",
            target: "KEYSPACE",
            keyspace: name.to_string(),
            table: None,
        })
    }

    fn drop_keyspace(&self, name: &str, if_exists: bool) -> CqlResult<QueryResult> {
        if is_system_keyspace(name) {
            return Err(CqlError::invalid(format!(
                "Cannot drop system keyspace {}",
                name
            )));
        }
        let before = self.catalog();
        let mut missing = false;
        let after = self.cluster.schema.update(|c| {
            if c.keyspaces.remove(name).is_none() {
                missing = true;
                return if if_exists {
                    Ok(())
                } else {
                    Err(CqlError::config(format!(
                        "Cannot drop non existing keyspace '{}'.",
                        name
                    )))
                };
            }
            c.tables.retain(|_, t| t.keyspace != name);
            Ok(())
        })?;
        if missing {
            return Ok(QueryResult::Void);
        }
        self.cluster.drop_removed_tables(&before, &after);
        self.cluster.push_schema();
        Ok(QueryResult::SchemaChange {
            change: "DROPPED",
            target: "KEYSPACE",
            keyspace: name.to_string(),
            table: None,
        })
    }

    fn create_table(&self, stmt: &Statement, session: &Session) -> CqlResult<QueryResult> {
        let Statement::CreateTable {
            table,
            if_not_exists,
            columns,
            partition_key,
            clustering,
            clustering_order,
        } = stmt
        else {
            return Err(CqlError::server("not a CREATE TABLE"));
        };
        let ks = Self::resolve_keyspace(table, session)?;
        if is_system_keyspace(&ks) {
            return Err(CqlError::invalid(format!(
                "Cannot create tables in system keyspace {}",
                ks
            )));
        }
        validate_name(&table.name)?;

        let mut defs: Vec<ColumnDef> = Vec::new();
        for c in columns {
            if defs.iter().any(|d| d.name == c.name) {
                return Err(CqlError::invalid(format!(
                    "Multiple definition of identifier {}",
                    c.name
                )));
            }
            defs.push(ColumnDef {
                name: c.name.clone(),
                ty: c.ty.clone(),
                kind: ColumnKind::Regular,
                position: 0,
                desc: false,
            });
        }
        for (kind, keys) in [
            (ColumnKind::PartitionKey, partition_key),
            (ColumnKind::Clustering, clustering),
        ] {
            for (i, k) in keys.iter().enumerate() {
                let def = defs.iter_mut().find(|d| &d.name == k).ok_or_else(|| {
                    CqlError::invalid(format!(
                        "Unknown definition {} referenced in PRIMARY KEY",
                        k
                    ))
                })?;
                if def.kind != ColumnKind::Regular {
                    return Err(CqlError::invalid(format!(
                        "Column {} appears twice in PRIMARY KEY",
                        k
                    )));
                }
                if def.ty.is_collection() {
                    return Err(CqlError::invalid(format!(
                        "Invalid collection type for PRIMARY KEY component {}",
                        k
                    )));
                }
                def.kind = kind;
                def.position = i;
            }
        }
        if !clustering_order.is_empty() {
            let names: Vec<&String> = clustering_order.iter().map(|(c, _)| c).collect();
            let expected: Vec<&String> = clustering.iter().take(names.len()).collect();
            if names != expected {
                return Err(CqlError::invalid(
                    "Columns in CLUSTERING ORDER BY must be clustering columns, in order",
                ));
            }
            for (col, desc) in clustering_order {
                if let Some(d) = defs.iter_mut().find(|d| &d.name == col) {
                    d.desc = *desc;
                }
            }
        }

        let def = TableDef {
            keyspace: ks.clone(),
            name: table.name.clone(),
            id: super::types::format_uuid(&random_uuid()),
            columns: defs,
        };
        let mut existed = false;
        self.cluster.schema.update(|c| {
            if !c.keyspaces.contains_key(&ks) {
                return Err(CqlError::invalid(format!("Keyspace {} doesn't exist", ks)));
            }
            if c.table(&ks, &table.name).is_some() {
                existed = true;
                return if *if_not_exists {
                    Ok(())
                } else {
                    Err(CqlError::table_exists(&ks, &table.name))
                };
            }
            c.tables
                .insert(format!("{}.{}", ks, table.name), def.clone());
            Ok(())
        })?;
        if existed {
            return Ok(QueryResult::Void);
        }
        self.cluster.push_schema();
        Ok(QueryResult::SchemaChange {
            change: "CREATED",
            target: "TABLE",
            keyspace: ks,
            table: Some(table.name.clone()),
        })
    }

    fn drop_table(
        &self,
        table: &TableName,
        if_exists: bool,
        session: &Session,
    ) -> CqlResult<QueryResult> {
        let ks = Self::resolve_keyspace(table, session)?;
        if is_system_keyspace(&ks) {
            return Err(CqlError::invalid("Cannot drop system tables"));
        }
        let before = self.catalog();
        let mut missing = false;
        let after = self.cluster.schema.update(|c| {
            if c.tables.remove(&format!("{}.{}", ks, table.name)).is_none() {
                missing = true;
                return if if_exists {
                    Ok(())
                } else {
                    Err(CqlError::invalid(format!(
                        "Table '{}.{}' doesn't exist",
                        ks, table.name
                    )))
                };
            }
            Ok(())
        })?;
        if missing {
            return Ok(QueryResult::Void);
        }
        self.cluster.drop_removed_tables(&before, &after);
        self.cluster.push_schema();
        Ok(QueryResult::SchemaChange {
            change: "DROPPED",
            target: "TABLE",
            keyspace: ks,
            table: Some(table.name.clone()),
        })
    }

    /// Values allowed for each column of `keys`, from `col = x` and `col IN (...)`.
    /// Returns None if some column is not restricted that way.
    fn key_values(
        keys: &[&ColumnDef],
        relations: &[Relation],
        values: &[Value],
    ) -> CqlResult<Option<Vec<Vec<Vec<u8>>>>> {
        let mut out = Vec::new();
        for k in keys {
            let mut found: Option<Vec<Vec<u8>>> = None;
            for r in relations.iter().filter(|r| r.column() == k.name) {
                let vals = match r {
                    Relation::Compare {
                        op: Operator::Eq,
                        value,
                        ..
                    } => vec![value.clone()],
                    Relation::In { values: vs, .. } => vs.clone(),
                    _ => continue,
                };
                let mut bytes = Vec::new();
                for v in &vals {
                    let b = bind_term(v, &k.ty, values)?.ok_or_else(|| {
                        CqlError::invalid(format!(
                            "Invalid null value in condition for column {}",
                            k.name
                        ))
                    })?;
                    bytes.push(b);
                }
                found = Some(bytes);
            }
            match found {
                Some(v) => out.push(v),
                None => return Ok(None),
            }
        }
        Ok(Some(out))
    }

    /// All combinations of per-column values.
    fn combinations(columns: &[Vec<Vec<u8>>]) -> Vec<Vec<Vec<u8>>> {
        let mut out: Vec<Vec<Vec<u8>>> = vec![Vec::new()];
        for options in columns {
            let mut next = Vec::new();
            for prefix in &out {
                for o in options {
                    let mut p = prefix.clone();
                    p.push(o.clone());
                    next.push(p);
                }
            }
            out = next;
        }
        out
    }

    fn modify(
        &self,
        stmt: &Statement,
        session: &Session,
        opts: &Options,
        default_ts: Option<i64>,
    ) -> CqlResult<QueryResult> {
        let catalog = self.catalog();
        let values = &opts.values;
        let (table_name, using) = match stmt {
            Statement::Insert { table, using, .. }
            | Statement::Update { table, using, .. }
            | Statement::Delete { table, using, .. } => (table, using),
            _ => return Err(CqlError::server("not a modification")),
        };
        let table = self.table(&catalog, table_name, session)?;
        if is_system_keyspace(&table.keyspace) {
            return Err(CqlError::invalid("System tables are read-only"));
        }
        let rf = Self::replication_factor(&catalog, &table.keyspace);
        let (ts, expires) = write_settings(using, values, default_ts)?;
        let pk_cols = table.partition_key();
        let ck_cols = table.clustering();

        // Work out which rows the statement touches and what to write in each.
        let mut writes: Vec<Partition> = Vec::new();
        let mut condition: Option<bool> = None; // Some(want_exists) for IF [NOT] EXISTS
        match stmt {
            Statement::Insert {
                columns,
                values: terms,
                if_not_exists,
                ..
            } => {
                let mut row_values: HashMap<String, Value> = HashMap::new();
                for (c, t) in columns.iter().zip(terms) {
                    let def = table.column_or_err(c)?;
                    if row_values.contains_key(c) {
                        return Err(CqlError::invalid(format!(
                            "Multiple definitions found for column {}",
                            c
                        )));
                    }
                    row_values.insert(c.clone(), bind_term(t, &def.ty, values)?);
                }
                let key_of = |cols: &[&ColumnDef]| -> CqlResult<Vec<Vec<u8>>> {
                    cols.iter()
                        .map(|c| match row_values.get(&c.name) {
                            Some(Some(v)) => Ok(v.clone()),
                            Some(None) => Err(CqlError::invalid(format!(
                                "Invalid null value in condition for column {}",
                                c.name
                            ))),
                            None => Err(CqlError::invalid(format!(
                                "Some {} parts are missing: {}",
                                if c.kind == ColumnKind::PartitionKey {
                                    "partition key"
                                } else {
                                    "clustering key"
                                },
                                c.name
                            ))),
                        })
                        .collect()
                };
                let mut p = Partition::new(key_of(&pk_cols)?);
                let row = p.row_mut(key_of(&ck_cols)?);
                row.marker = Some(ts);
                row.marker_expires = expires;
                for c in table.regular() {
                    if let Some(v) = row_values.get(&c.name) {
                        row.cells.insert(
                            c.name.clone(),
                            Cell {
                                value: v.clone(),
                                ts,
                                expires: v.as_ref().and(expires),
                            },
                        );
                    }
                }
                writes.push(p);
                if *if_not_exists {
                    condition = Some(false);
                }
            }
            Statement::Update {
                assignments,
                relations,
                if_exists,
                ..
            } => {
                check_key_relations(&table, relations)?;
                let pks = Self::key_values(&pk_cols, relations, values)?
                    .ok_or_else(|| missing_key(&pk_cols, relations))?;
                let cks = Self::key_values(&ck_cols, relations, values)?
                    .ok_or_else(|| missing_key(&ck_cols, relations))?;
                let mut cells = Vec::new();
                for (col, term) in assignments {
                    let def = table.column_or_err(col)?;
                    if def.kind != ColumnKind::Regular {
                        return Err(CqlError::invalid(format!(
                            "PRIMARY KEY part {} found in SET part",
                            col
                        )));
                    }
                    let v = bind_term(term, &def.ty, values)?;
                    cells.push((
                        col.clone(),
                        Cell {
                            expires: v.as_ref().and(expires),
                            value: v,
                            ts,
                        },
                    ));
                }
                for pk in Self::combinations(&pks) {
                    let mut p = Partition::new(pk);
                    for ck in Self::combinations(&cks) {
                        let row = p.row_mut(ck);
                        for (c, cell) in &cells {
                            row.cells.insert(c.clone(), cell.clone());
                        }
                    }
                    writes.push(p);
                }
                if *if_exists {
                    condition = Some(true);
                }
            }
            Statement::Delete {
                columns,
                relations,
                if_exists,
                ..
            } => {
                check_key_relations(&table, relations)?;
                let pks = Self::key_values(&pk_cols, relations, values)?
                    .ok_or_else(|| missing_key(&pk_cols, relations))?;
                let cks = Self::key_values(&ck_cols, relations, values)?;
                let restricted_ck = relations
                    .iter()
                    .any(|r| ck_cols.iter().any(|c| c.name == r.column()));
                for c in columns {
                    let def = table.column_or_err(c)?;
                    if def.kind != ColumnKind::Regular {
                        return Err(CqlError::invalid(format!(
                            "Invalid identifier {} for deletion (should not be a PRIMARY KEY part)",
                            c
                        )));
                    }
                }
                for pk in Self::combinations(&pks) {
                    let mut p = Partition::new(pk);
                    match &cks {
                        Some(cks) => {
                            for ck in Self::combinations(cks) {
                                let row = p.row_mut(ck);
                                if columns.is_empty() {
                                    row.deleted = Some(ts);
                                } else {
                                    for c in columns {
                                        row.cells.insert(
                                            c.clone(),
                                            Cell {
                                                value: None,
                                                ts,
                                                expires: None,
                                            },
                                        );
                                    }
                                }
                            }
                        }
                        None if restricted_ck => {
                            return Err(CqlError::invalid(
                                "Range deletions (on part of the clustering key) are not supported",
                            ))
                        }
                        None if !columns.is_empty() => {
                            return Err(missing_key(&ck_cols, relations));
                        }
                        None => p.deleted = Some(ts),
                    }
                    writes.push(p);
                }
                if *if_exists {
                    condition = Some(true);
                }
            }
            _ => {}
        }

        if let Some(want_exists) = condition {
            // Lightweight transactions are emulated with a read before the
            // write. It is not linearizable like Paxos in Cassandra.
            let mut exists = false;
            for p in &writes {
                let current = self.cluster.read(
                    &table.id,
                    rf,
                    &encode_key(&p.key),
                    super::cluster::consistency::QUORUM.min(opts.consistency.max(1)),
                )?;
                let now = Utc::now().timestamp_millis();
                exists |= current
                    .rows
                    .values()
                    .any(|r| r.is_live(now) && p.rows.contains_key(&encode_key(&r.clustering)))
                    || (p.rows.is_empty() && current.rows.values().any(|r| r.is_live(now)));
            }
            let applied = exists == want_exists;
            let rs = ResultSet {
                columns: vec![ColumnSpec {
                    keyspace: table.keyspace.clone(),
                    table: table.name.clone(),
                    name: "[applied]".into(),
                    ty: CqlType::Boolean,
                }],
                rows: vec![vec![Some(vec![applied as u8])]],
            };
            if !applied {
                return Ok(QueryResult::Rows(rs));
            }
            for p in writes {
                self.cluster.write(&table.id, rf, p, opts.consistency)?;
            }
            return Ok(QueryResult::Rows(rs));
        }

        for p in writes {
            self.cluster.write(&table.id, rf, p, opts.consistency)?;
        }
        Ok(QueryResult::Void)
    }

    fn select(&self, sel: &Select, session: &Session, opts: &Options) -> CqlResult<ResultSet> {
        if sel.json {
            return Err(CqlError::invalid("SELECT JSON is not supported"));
        }
        let ks = Self::resolve_keyspace(&sel.table, session)?;
        if system::is_virtual(&ks) {
            let catalog = self.catalog();
            let (columns, rows) = system::table(&self.cluster, &catalog, &ks, &sel.table.name)?;
            return finish_select(sel, &ks, &sel.table.name, &columns, rows, &opts.values);
        }

        let catalog = self.catalog();
        let table = self.table(&catalog, &sel.table, session)?;
        let rf = Self::replication_factor(&catalog, &table.keyspace);
        let pk_cols = table.partition_key();
        let ck_cols = table.clustering();

        for r in &sel.relations {
            table.column_or_err(r.column())?;
        }
        let pks = Self::key_values(&pk_cols, &sel.relations, &opts.values)?;
        let needs_filtering = sel.relations.iter().any(|r| {
            let def = table.column(r.column());
            match def.map(|d| d.kind) {
                Some(ColumnKind::Regular) => true,
                Some(ColumnKind::Clustering) => pks.is_none(),
                Some(ColumnKind::PartitionKey) => {
                    pks.is_none()
                        || !matches!(
                            r,
                            Relation::In { .. }
                                | Relation::Compare {
                                    op: Operator::Eq,
                                    ..
                                }
                        )
                }
                None => false,
            }
        });
        if needs_filtering && !sel.allow_filtering {
            return Err(CqlError::invalid(
                "Cannot execute this query as it might involve data filtering and thus may have \
                 unpredictable performance. If you want to execute this query despite the \
                 performance unpredictability, use ALLOW FILTERING",
            ));
        }

        let partitions: Vec<Partition> = match &pks {
            Some(pks) => {
                let mut out = Vec::new();
                for pk in Self::combinations(pks) {
                    let p = self
                        .cluster
                        .read(&table.id, rf, &encode_key(&pk), opts.consistency)?;
                    out.push(p);
                }
                out
            }
            None => self.cluster.scan(&table.id)?,
        };

        // ORDER BY can only reverse the table's clustering order.
        let mut reverse = false;
        if let Some((first, desc)) = sel.order_by.first() {
            let def = table.column_or_err(first)?;
            if def.kind != ColumnKind::Clustering {
                return Err(CqlError::invalid(
                    "Order by is currently only supported on the clustered columns of the PRIMARY KEY",
                ));
            }
            if pks.is_none() {
                return Err(CqlError::invalid(
                    "ORDER BY is only supported when the partition key is restricted by an EQ or an IN.",
                ));
            }
            reverse = *desc != def.desc;
        }

        let now = Utc::now().timestamp_millis();
        let mut rows = Vec::new();
        for p in partitions {
            if p.key.is_empty() {
                continue;
            }
            let mut prows: Vec<_> = p.rows.values().filter(|r| r.is_live(now)).collect();
            prows.sort_by(|a, b| {
                for (i, c) in ck_cols.iter().enumerate() {
                    let ord = match (a.clustering.get(i), b.clustering.get(i)) {
                        (Some(x), Some(y)) => compare(&c.ty, x, y),
                        _ => Ordering::Equal,
                    };
                    let ord = if c.desc { ord.reverse() } else { ord };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            });
            if reverse {
                prows.reverse();
            }
            for r in prows {
                let mut m = RowMap::default();
                for (c, v) in pk_cols.iter().zip(&p.key) {
                    m.values.insert(c.name.clone(), Some(v.clone()));
                }
                for (c, v) in ck_cols.iter().zip(&r.clustering) {
                    m.values.insert(c.name.clone(), Some(v.clone()));
                }
                for c in table.regular() {
                    let cell = r.cells.get(&c.name);
                    m.values.insert(
                        c.name.clone(),
                        cell.and_then(|cell| cell.live_value(now).cloned()),
                    );
                    if let Some(cell) = cell.filter(|c| c.live_value(now).is_some()) {
                        m.writetimes.insert(c.name.clone(), cell.ts);
                    }
                }
                rows.push(m);
            }
        }

        let columns: Vec<(String, CqlType)> = table
            .select_star_order()
            .iter()
            .map(|c| (c.name.clone(), c.ty.clone()))
            .collect();
        finish_select(
            sel,
            &table.keyspace,
            &table.name,
            &columns,
            rows,
            &opts.values,
        )
    }
}

fn validate_name(name: &str) -> CqlResult<()> {
    if name.is_empty() || name.len() > 48 || !name.chars().all(|c| c.is_alphanumeric() || c == '_')
    {
        return Err(CqlError::invalid(format!(
            "\"{}\" is not a valid name (only letters, digits and _, up to 48 characters)",
            name
        )));
    }
    Ok(())
}

fn check_key_relations(table: &TableDef, relations: &[Relation]) -> CqlResult<()> {
    for r in relations {
        let def = table.column_or_err(r.column())?;
        if def.kind == ColumnKind::Regular {
            return Err(CqlError::invalid(format!(
                "Non PRIMARY KEY columns found in where clause: {}",
                def.name
            )));
        }
        if let Relation::Compare { op, .. } = r {
            if *op != Operator::Eq {
                return Err(CqlError::invalid(format!(
                    "Only EQ and IN relation are supported on the primary key column {} for updates and deletes",
                    def.name
                )));
            }
        }
    }
    Ok(())
}

fn missing_key(cols: &[&ColumnDef], relations: &[Relation]) -> CqlError {
    let missing: Vec<&str> = cols
        .iter()
        .filter(|c| !relations.iter().any(|r| r.column() == c.name))
        .map(|c| c.name.as_str())
        .collect();
    CqlError::invalid(format!(
        "Some {} parts are missing: {}",
        if cols
            .first()
            .is_some_and(|c| c.kind == ColumnKind::Clustering)
        {
            "clustering key"
        } else {
            "partition key"
        },
        missing.join(", ")
    ))
}

fn matches_relation(
    rel: &Relation,
    ty: &CqlType,
    value: &Value,
    values: &[Value],
) -> CqlResult<bool> {
    let Some(v) = value else {
        return Ok(false);
    };
    match rel {
        Relation::Compare { op, value: t, .. } => {
            let Some(target) = bind_term(t, ty, values)? else {
                return Ok(false);
            };
            let ord = compare(ty, v, &target);
            Ok(match op {
                Operator::Eq => ord == Ordering::Equal,
                Operator::Ne => ord != Ordering::Equal,
                Operator::Lt => ord == Ordering::Less,
                Operator::Le => ord != Ordering::Greater,
                Operator::Gt => ord == Ordering::Greater,
                Operator::Ge => ord != Ordering::Less,
            })
        }
        Relation::In { values: ts, .. } => {
            for t in ts {
                if let Some(target) = bind_term(t, ty, values)? {
                    if compare(ty, v, &target) == Ordering::Equal {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
    }
}

/// Filtering, DISTINCT, LIMIT and projection, shared by user and system tables.
pub fn finish_select(
    sel: &Select,
    keyspace: &str,
    table: &str,
    columns: &[(String, CqlType)],
    rows: Vec<RowMap>,
    values: &[Value],
) -> CqlResult<ResultSet> {
    let type_of = |name: &str| -> CqlResult<CqlType> {
        columns
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, t)| t.clone())
            .ok_or_else(|| CqlError::invalid(format!("Undefined column name {}", name)))
    };
    let spec = |name: String, ty: CqlType| ColumnSpec {
        keyspace: keyspace.to_string(),
        table: table.to_string(),
        name,
        ty,
    };

    let mut kept = Vec::new();
    for row in rows {
        let mut ok = true;
        for rel in &sel.relations {
            let ty = type_of(rel.column())?;
            let v = row.values.get(rel.column()).cloned().flatten();
            if !matches_relation(rel, &ty, &v, values)? {
                ok = false;
                break;
            }
        }
        if ok {
            kept.push(row);
        }
    }

    let limit = match &sel.limit {
        Some(t) => {
            let n = bind_long(t, values, "limit")?;
            if n <= 0 {
                return Err(CqlError::invalid("LIMIT must be strictly positive"));
            }
            Some(n as usize)
        }
        None => None,
    };

    // Which columns to return.
    let selectors: Vec<Selector> = match &sel.selectors {
        Some(s) => s.clone(),
        None => columns
            .iter()
            .map(|(n, _)| Selector::Column {
                name: n.clone(),
                alias: None,
            })
            .collect(),
    };

    if selectors
        .iter()
        .any(|s| matches!(s, Selector::CountStar { .. }))
    {
        if selectors.len() > 1 {
            return Err(CqlError::invalid(
                "count(*) can't be mixed with other selectors here",
            ));
        }
        let count = match limit {
            Some(l) => kept.len().min(l),
            None => kept.len(),
        };
        let name = match &selectors[0] {
            Selector::CountStar { alias: Some(a) } => a.clone(),
            _ => "count".to_string(),
        };
        return Ok(ResultSet {
            columns: vec![spec(name, CqlType::BigInt)],
            rows: vec![vec![Some((count as i64).to_be_bytes().to_vec())]],
        });
    }

    let mut out_cols = Vec::new();
    for s in &selectors {
        match s {
            Selector::Column { name, alias } => {
                let ty = type_of(name)?;
                out_cols.push(spec(alias.clone().unwrap_or_else(|| name.clone()), ty));
            }
            Selector::WriteTime { column, alias } => {
                type_of(column)?;
                out_cols.push(spec(
                    alias
                        .clone()
                        .unwrap_or_else(|| format!("writetime({})", column)),
                    CqlType::BigInt,
                ));
            }
            Selector::CountStar { .. } => {}
        }
    }

    if sel.distinct {
        let mut seen = std::collections::HashSet::new();
        kept.retain(|r| {
            let key: Vec<Value> = selectors
                .iter()
                .map(|s| match s {
                    Selector::Column { name, .. } => r.values.get(name).cloned().flatten(),
                    _ => None,
                })
                .collect();
            seen.insert(key)
        });
    }
    if let Some(l) = limit {
        kept.truncate(l);
    }

    let rows = kept
        .into_iter()
        .map(|r| {
            selectors
                .iter()
                .filter_map(|s| match s {
                    Selector::Column { name, .. } => Some(r.values.get(name).cloned().flatten()),
                    Selector::WriteTime { column, .. } => {
                        Some(r.writetimes.get(column).map(|t| t.to_be_bytes().to_vec()))
                    }
                    Selector::CountStar { .. } => None,
                })
                .collect()
        })
        .collect();

    Ok(ResultSet {
        columns: out_cols,
        rows,
    })
}

/// Types of the `?` markers of a statement, used in PREPARED results.
pub fn bind_specs(
    stmt: &Statement,
    catalog: &Catalog,
    session: &Session,
    count: usize,
) -> CqlResult<Vec<ColumnSpec>> {
    let mut specs: Vec<Option<ColumnSpec>> = vec![None; count];
    collect_bind_specs(stmt, catalog, session, &mut specs)?;
    Ok(specs
        .into_iter()
        .enumerate()
        .map(|(i, s)| {
            s.unwrap_or(ColumnSpec {
                keyspace: String::new(),
                table: String::new(),
                name: format!("arg{}", i),
                ty: CqlType::Blob,
            })
        })
        .collect())
}

fn set_spec(
    specs: &mut [Option<ColumnSpec>],
    term: &Term,
    ks: &str,
    table: &str,
    name: &str,
    ty: CqlType,
) {
    if let Term::Bind(i) = term {
        if let Some(slot) = specs.get_mut(*i) {
            *slot = Some(ColumnSpec {
                keyspace: ks.to_string(),
                table: table.to_string(),
                name: name.to_string(),
                ty,
            });
        }
    }
}

fn type_in(cols: &[(String, CqlType)], name: &str) -> CqlType {
    cols.iter()
        .find(|(n, _)| n == name)
        .map(|(_, t)| t.clone())
        .unwrap_or(CqlType::Text)
}

fn relation_specs(
    specs: &mut [Option<ColumnSpec>],
    rels: &[Relation],
    using: Option<&Using>,
    ks: &str,
    table: &str,
    cols: &[(String, CqlType)],
) {
    for r in rels {
        let ty = type_in(cols, r.column());
        match r {
            Relation::Compare { value, column, .. } => {
                set_spec(specs, value, ks, table, column, ty)
            }
            Relation::In { values, column } => {
                for v in values {
                    set_spec(specs, v, ks, table, column, ty.clone());
                }
            }
        }
    }
    if let Some(u) = using {
        if let Some(t) = &u.timestamp {
            set_spec(specs, t, ks, table, "[timestamp]", CqlType::BigInt);
        }
        if let Some(t) = &u.ttl {
            set_spec(specs, t, ks, table, "[ttl]", CqlType::Int);
        }
    }
}

fn collect_bind_specs(
    stmt: &Statement,
    catalog: &Catalog,
    session: &Session,
    specs: &mut [Option<ColumnSpec>],
) -> CqlResult<()> {
    let lookup = |name: &TableName| -> CqlResult<(String, Vec<(String, CqlType)>)> {
        let ks = Executor::resolve_keyspace(name, session)?;
        if system::is_virtual(&ks) {
            return Ok((ks, Vec::new()));
        }
        let t = catalog
            .table(&ks, &name.name)
            .ok_or_else(|| CqlError::invalid(format!("unconfigured table {}", name.name)))?;
        Ok((
            ks,
            t.columns
                .iter()
                .map(|c| (c.name.clone(), c.ty.clone()))
                .collect(),
        ))
    };

    match stmt {
        Statement::Insert {
            table,
            columns,
            values,
            using,
            ..
        } => {
            let (ks, cols) = lookup(table)?;
            for (c, v) in columns.iter().zip(values) {
                set_spec(specs, v, &ks, &table.name, c, type_in(&cols, c));
            }
            relation_specs(specs, &[], Some(using), &ks, &table.name, &cols);
        }
        Statement::Update {
            table,
            assignments,
            relations,
            using,
            ..
        } => {
            let (ks, cols) = lookup(table)?;
            for (c, v) in assignments {
                set_spec(specs, v, &ks, &table.name, c, type_in(&cols, c));
            }
            relation_specs(specs, relations, Some(using), &ks, &table.name, &cols);
        }
        Statement::Delete {
            table,
            relations,
            using,
            ..
        } => {
            let (ks, cols) = lookup(table)?;
            relation_specs(specs, relations, Some(using), &ks, &table.name, &cols);
        }
        Statement::Select(sel) => {
            let (ks, cols) = lookup(&sel.table)?;
            relation_specs(specs, &sel.relations, None, &ks, &sel.table.name, &cols);
            if let Some(l) = &sel.limit {
                set_spec(specs, l, &ks, &sel.table.name, "[limit]", CqlType::Int);
            }
        }
        Statement::Batch { statements, using } => {
            if let Some(t) = &using.timestamp {
                set_spec(specs, t, "", "", "[timestamp]", CqlType::BigInt);
            }
            for s in statements {
                collect_bind_specs(s, catalog, session, specs)?;
            }
        }
        _ => {}
    }
    Ok(())
}
