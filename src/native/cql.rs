//! Tokenizer and recursive descent parser for the subset of CQL 3 that the
//! native protocol server understands.

use super::error::{CqlError, CqlResult};
use super::types::{parse_uuid, CqlType, Literal};
use crate::native::codec::from_hex;

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    /// Unquoted identifiers and keywords, already lowercased.
    Ident(String),
    /// "Quoted" identifiers keep their case.
    QuotedIdent(String),
    Str(String),
    Integer(String),
    Float(f64),
    Uuid([u8; 16]),
    Blob(Vec<u8>),
    Bind,
    Sym(char),
    /// Two character operators: <=, >=, !=
    Op(&'static str),
}

fn tokenize(input: &str) -> CqlResult<Vec<Tok>> {
    let chars: Vec<char> = input.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // Comments
        if (c == '-' && chars.get(i + 1) == Some(&'-'))
            || (c == '/' && chars.get(i + 1) == Some(&'/'))
        {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
            continue;
        }
        // UUID constants look like identifiers or numbers, so try them first.
        if c.is_ascii_hexdigit() && i + 36 <= chars.len() {
            let candidate: String = chars[i..i + 36].iter().collect();
            let next_is_word = chars
                .get(i + 36)
                .is_some_and(|n| n.is_ascii_alphanumeric() || *n == '_');
            if !next_is_word {
                if let Some(u) = parse_uuid(&candidate) {
                    toks.push(Tok::Uuid(u));
                    i += 36;
                    continue;
                }
            }
        }
        if c == '0' && matches!(chars.get(i + 1), Some('x') | Some('X')) {
            let start = i + 2;
            let mut j = start;
            while j < chars.len() && chars[j].is_ascii_hexdigit() {
                j += 1;
            }
            let hex: String = chars[start..j].iter().collect();
            let bytes = from_hex(&hex).ok_or_else(|| CqlError::syntax("Invalid blob constant"))?;
            toks.push(Tok::Blob(bytes));
            i = j;
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            let mut is_float = false;
            if i < chars.len()
                && chars[i] == '.'
                && chars.get(i + 1).is_some_and(|d| d.is_ascii_digit())
            {
                is_float = true;
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
                let mut j = i + 1;
                if j < chars.len() && (chars[j] == '+' || chars[j] == '-') {
                    j += 1;
                }
                if j < chars.len() && chars[j].is_ascii_digit() {
                    is_float = true;
                    i = j;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            let text: String = chars[start..i].iter().collect();
            if is_float {
                let f = text
                    .parse::<f64>()
                    .map_err(|_| CqlError::syntax(format!("Invalid number {}", text)))?;
                toks.push(Tok::Float(f));
            } else {
                toks.push(Tok::Integer(text));
            }
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            toks.push(Tok::Ident(word.to_lowercase()));
            continue;
        }
        if c == '\'' {
            let mut s = String::new();
            i += 1;
            loop {
                match chars.get(i) {
                    None => return Err(CqlError::syntax("Unterminated string literal")),
                    Some('\'') if chars.get(i + 1) == Some(&'\'') => {
                        s.push('\'');
                        i += 2;
                    }
                    Some('\'') => {
                        i += 1;
                        break;
                    }
                    Some(ch) => {
                        s.push(*ch);
                        i += 1;
                    }
                }
            }
            toks.push(Tok::Str(s));
            continue;
        }
        if c == '$' && chars.get(i + 1) == Some(&'$') {
            let start = i + 2;
            let mut j = start;
            while j + 1 < chars.len() && !(chars[j] == '$' && chars[j + 1] == '$') {
                j += 1;
            }
            if j + 1 >= chars.len() {
                return Err(CqlError::syntax("Unterminated $$ string"));
            }
            toks.push(Tok::Str(chars[start..j].iter().collect()));
            i = j + 2;
            continue;
        }
        if c == '"' {
            let mut s = String::new();
            i += 1;
            loop {
                match chars.get(i) {
                    None => return Err(CqlError::syntax("Unterminated quoted identifier")),
                    Some('"') if chars.get(i + 1) == Some(&'"') => {
                        s.push('"');
                        i += 2;
                    }
                    Some('"') => {
                        i += 1;
                        break;
                    }
                    Some(ch) => {
                        s.push(*ch);
                        i += 1;
                    }
                }
            }
            toks.push(Tok::QuotedIdent(s));
            continue;
        }
        let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
        match two.as_str() {
            "<=" => {
                toks.push(Tok::Op("<="));
                i += 2;
                continue;
            }
            ">=" => {
                toks.push(Tok::Op(">="));
                i += 2;
                continue;
            }
            "!=" => {
                toks.push(Tok::Op("!="));
                i += 2;
                continue;
            }
            _ => {}
        }
        match c {
            '?' => toks.push(Tok::Bind),
            '(' | ')' | ',' | ';' | '.' | '=' | '<' | '>' | '*' | '[' | ']' | '{' | '}' | ':'
            | '+' | '-' => toks.push(Tok::Sym(c)),
            _ => return Err(CqlError::syntax(format!("Unexpected character '{}'", c))),
        }
        i += 1;
    }
    Ok(toks)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Term {
    Literal(Literal),
    /// A `?` marker; the number is its position among all markers.
    Bind(usize),
    /// `now()`: a new timeuuid.
    Now,
    /// `uuid()`: a new random uuid.
    Uuid,
    /// `toTimestamp(now())` or `currentTimestamp()`.
    CurrentTimestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operator {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
    Ne,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Relation {
    Compare {
        column: String,
        op: Operator,
        value: Term,
    },
    In {
        column: String,
        values: Vec<Term>,
    },
}

impl Relation {
    pub fn column(&self) -> &str {
        match self {
            Relation::Compare { column, .. } | Relation::In { column, .. } => column,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableName {
    pub keyspace: Option<String>,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Selector {
    Column {
        name: String,
        alias: Option<String>,
    },
    CountStar {
        alias: Option<String>,
    },
    WriteTime {
        column: String,
        alias: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Using {
    pub timestamp: Option<Term>,
    pub ttl: Option<Term>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    pub table: TableName,
    /// `None` means `*`.
    pub selectors: Option<Vec<Selector>>,
    pub distinct: bool,
    pub json: bool,
    pub relations: Vec<Relation>,
    pub order_by: Vec<(String, bool)>,
    pub limit: Option<Term>,
    pub allow_filtering: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDefinition {
    pub name: String,
    pub ty: CqlType,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    Use(String),
    CreateKeyspace {
        name: String,
        if_not_exists: bool,
        replication: Vec<(String, String)>,
        durable_writes: bool,
    },
    DropKeyspace {
        name: String,
        if_exists: bool,
    },
    CreateTable {
        table: TableName,
        if_not_exists: bool,
        columns: Vec<ColumnDefinition>,
        partition_key: Vec<String>,
        clustering: Vec<String>,
        /// Column name and whether it is DESC.
        clustering_order: Vec<(String, bool)>,
    },
    DropTable {
        table: TableName,
        if_exists: bool,
    },
    Truncate(TableName),
    Insert {
        table: TableName,
        columns: Vec<String>,
        values: Vec<Term>,
        if_not_exists: bool,
        using: Using,
    },
    Update {
        table: TableName,
        assignments: Vec<(String, Term)>,
        relations: Vec<Relation>,
        using: Using,
        if_exists: bool,
    },
    Delete {
        table: TableName,
        columns: Vec<String>,
        relations: Vec<Relation>,
        using: Using,
        if_exists: bool,
    },
    Select(Select),
    Batch {
        statements: Vec<Statement>,
        using: Using,
    },
    Describe(Describe),
}

/// Server side DESCRIBE, as cqlsh 6 sends it to Cassandra 4.
#[derive(Debug, Clone, PartialEq)]
pub enum Describe {
    Cluster,
    Keyspaces,
    Tables,
    /// Types, functions and aggregates: always empty here.
    EmptyList,
    Schema {
        full: bool,
    },
    Keyspace(Option<String>),
    Table(TableName),
    /// `DESCRIBE name`: a keyspace or a table.
    Any(TableName),
}

impl Statement {
    pub fn is_ddl(&self) -> bool {
        matches!(
            self,
            Statement::CreateKeyspace { .. }
                | Statement::DropKeyspace { .. }
                | Statement::CreateTable { .. }
                | Statement::DropTable { .. }
        )
    }
}

/// Parses one statement. A trailing `;` is allowed.
pub fn parse(input: &str) -> CqlResult<(Statement, usize)> {
    let toks = tokenize(input)?;
    let mut p = Parser {
        toks,
        pos: 0,
        binds: 0,
    };
    let stmt = p.statement()?;
    while p.eat_sym(';') {}
    if p.pos < p.toks.len() {
        return Err(CqlError::syntax(format!(
            "line 1: unexpected input {:?} at the end of the statement",
            p.toks[p.pos]
        )));
    }
    Ok((stmt, p.binds))
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    binds: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn peek_at(&self, offset: usize) -> Option<&Tok> {
        self.toks.get(self.pos + offset)
    }

    fn next(&mut self) -> CqlResult<Tok> {
        let t = self
            .toks
            .get(self.pos)
            .cloned()
            .ok_or_else(|| CqlError::syntax("Unexpected end of statement"))?;
        self.pos += 1;
        Ok(t)
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(w)) if w == kw)
    }

    fn is_kw_at(&self, offset: usize, kw: &str) -> bool {
        matches!(self.peek_at(offset), Some(Tok::Ident(w)) if w == kw)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> CqlResult<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.unexpected(&kw.to_uppercase()))
        }
    }

    fn eat_sym(&mut self, c: char) -> bool {
        if self.peek() == Some(&Tok::Sym(c)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_sym(&mut self, c: char) -> CqlResult<()> {
        if self.eat_sym(c) {
            Ok(())
        } else {
            Err(self.unexpected(&format!("'{}'", c)))
        }
    }

    fn unexpected(&self, wanted: &str) -> CqlError {
        match self.peek() {
            Some(t) => CqlError::syntax(format!(
                "line 1: expecting {} but found {}",
                wanted,
                describe(t)
            )),
            None => CqlError::syntax(format!(
                "line 1: expecting {} but the statement ended",
                wanted
            )),
        }
    }

    fn ident(&mut self) -> CqlResult<String> {
        match self.next()? {
            Tok::Ident(s) | Tok::QuotedIdent(s) => Ok(s),
            Tok::Str(s) => Ok(s),
            other => {
                self.pos -= 1;
                Err(CqlError::syntax(format!(
                    "line 1: expecting an identifier but found {}",
                    describe(&other)
                )))
            }
        }
    }

    fn table_name(&mut self) -> CqlResult<TableName> {
        let first = self.ident()?;
        if self.eat_sym('.') {
            let name = self.ident()?;
            Ok(TableName {
                keyspace: Some(first),
                name,
            })
        } else {
            Ok(TableName {
                keyspace: None,
                name: first,
            })
        }
    }

    fn statement(&mut self) -> CqlResult<Statement> {
        let kw = match self.peek() {
            Some(Tok::Ident(w)) => w.clone(),
            _ => return Err(self.unexpected("a statement")),
        };
        match kw.as_str() {
            "select" => self.select().map(Statement::Select),
            "insert" => self.insert(),
            "update" => self.update(),
            "delete" => self.delete(),
            "create" => self.create(),
            "drop" => self.drop(),
            "use" => {
                self.pos += 1;
                Ok(Statement::Use(self.ident()?))
            }
            "truncate" => {
                self.pos += 1;
                self.eat_kw("table");
                Ok(Statement::Truncate(self.table_name()?))
            }
            "begin" => self.batch(),
            "describe" | "desc" => {
                self.pos += 1;
                self.describe()
            }
            other => Err(CqlError::syntax(format!(
                "line 1: unsupported statement starting with '{}'",
                other
            ))),
        }
    }

    fn select(&mut self) -> CqlResult<Select> {
        self.expect_kw("select")?;
        let json = self.eat_kw("json");
        let distinct = self.eat_kw("distinct");
        let selectors = if self.eat_sym('*') {
            None
        } else {
            let mut sels = vec![self.selector()?];
            while self.eat_sym(',') {
                sels.push(self.selector()?);
            }
            Some(sels)
        };
        self.expect_kw("from")?;
        let table = self.table_name()?;
        let relations = if self.eat_kw("where") {
            self.relations()?
        } else {
            Vec::new()
        };
        let mut order_by = Vec::new();
        if self.eat_kw("order") {
            self.expect_kw("by")?;
            loop {
                let col = self.ident()?;
                let desc = if self.eat_kw("desc") {
                    true
                } else {
                    self.eat_kw("asc");
                    false
                };
                order_by.push((col, desc));
                if !self.eat_sym(',') {
                    break;
                }
            }
        }
        let limit = if self.eat_kw("limit") {
            Some(self.term()?)
        } else {
            None
        };
        let allow_filtering = if self.eat_kw("allow") {
            self.expect_kw("filtering")?;
            true
        } else {
            false
        };
        Ok(Select {
            table,
            selectors,
            distinct,
            json,
            relations,
            order_by,
            limit,
            allow_filtering,
        })
    }

    fn alias(&mut self) -> CqlResult<Option<String>> {
        if self.eat_kw("as") {
            Ok(Some(self.ident()?))
        } else {
            Ok(None)
        }
    }

    fn selector(&mut self) -> CqlResult<Selector> {
        if self.is_kw("count") && self.peek_at(1) == Some(&Tok::Sym('(')) {
            self.pos += 2;
            if !self.eat_sym('*') {
                match self.next()? {
                    Tok::Integer(_) | Tok::Ident(_) | Tok::QuotedIdent(_) => {}
                    other => {
                        return Err(CqlError::syntax(format!(
                            "Unsupported argument to count: {}",
                            describe(&other)
                        )))
                    }
                }
            }
            self.expect_sym(')')?;
            let alias = self.alias()?;
            return Ok(Selector::CountStar { alias });
        }
        if self.is_kw("writetime") && self.peek_at(1) == Some(&Tok::Sym('(')) {
            self.pos += 2;
            let column = self.ident()?;
            self.expect_sym(')')?;
            let alias = self.alias()?;
            return Ok(Selector::WriteTime { column, alias });
        }
        let name = self.ident()?;
        let alias = self.alias()?;
        Ok(Selector::Column { name, alias })
    }

    fn relations(&mut self) -> CqlResult<Vec<Relation>> {
        let mut rels = vec![self.relation()?];
        while self.eat_kw("and") {
            rels.push(self.relation()?);
        }
        Ok(rels)
    }

    fn relation(&mut self) -> CqlResult<Relation> {
        let column = self.ident()?;
        if self.eat_kw("in") {
            if self.peek() == Some(&Tok::Bind) {
                return Err(CqlError::invalid(
                    "IN ? is not supported, use IN (?, ?, ...)",
                ));
            }
            self.expect_sym('(')?;
            let mut values = Vec::new();
            if !self.eat_sym(')') {
                values.push(self.term()?);
                while self.eat_sym(',') {
                    values.push(self.term()?);
                }
                self.expect_sym(')')?;
            }
            return Ok(Relation::In { column, values });
        }
        let op = match self.next()? {
            Tok::Sym('=') => Operator::Eq,
            Tok::Sym('<') => Operator::Lt,
            Tok::Sym('>') => Operator::Gt,
            Tok::Op("<=") => Operator::Le,
            Tok::Op(">=") => Operator::Ge,
            Tok::Op("!=") => Operator::Ne,
            other => {
                return Err(CqlError::syntax(format!(
                    "line 1: expecting an operator after {} but found {}",
                    column,
                    describe(&other)
                )))
            }
        };
        let value = self.term()?;
        Ok(Relation::Compare { column, op, value })
    }

    fn term(&mut self) -> CqlResult<Term> {
        if self.peek() == Some(&Tok::Bind) {
            self.pos += 1;
            let idx = self.binds;
            self.binds += 1;
            return Ok(Term::Bind(idx));
        }
        if let Some(Tok::Ident(name)) = self.peek().cloned() {
            if self.peek_at(1) == Some(&Tok::Sym('(')) {
                return self.function(&name);
            }
        }
        Ok(Term::Literal(self.literal()?))
    }

    fn function(&mut self, name: &str) -> CqlResult<Term> {
        self.pos += 2; // name and '('
        let term = match name {
            "now" => Term::Now,
            "uuid" => Term::Uuid,
            "currenttimestamp" => Term::CurrentTimestamp,
            "totimestamp" => {
                self.expect_kw("now")?;
                self.expect_sym('(')?;
                self.expect_sym(')')?;
                Term::CurrentTimestamp
            }
            other => {
                return Err(CqlError::invalid(format!("Unknown function {}", other)));
            }
        };
        self.expect_sym(')')?;
        Ok(term)
    }

    fn literal(&mut self) -> CqlResult<Literal> {
        match self.next()? {
            Tok::Str(s) => Ok(Literal::Str(s)),
            Tok::Integer(s) => Ok(Literal::Integer(s)),
            Tok::Float(f) => Ok(Literal::Float(f)),
            Tok::Uuid(u) => Ok(Literal::Uuid(u)),
            Tok::Blob(b) => Ok(Literal::Blob(b)),
            Tok::Sym('-') => match self.next()? {
                Tok::Integer(s) => Ok(Literal::Integer(format!("-{}", s))),
                Tok::Float(f) => Ok(Literal::Float(-f)),
                other => Err(CqlError::syntax(format!(
                    "line 1: expecting a number after '-' but found {}",
                    describe(&other)
                ))),
            },
            Tok::Ident(w) if w == "true" => Ok(Literal::Bool(true)),
            Tok::Ident(w) if w == "false" => Ok(Literal::Bool(false)),
            Tok::Ident(w) if w == "null" => Ok(Literal::Null),
            Tok::Ident(w) if w == "nan" => Ok(Literal::Float(f64::NAN)),
            Tok::Ident(w) if w == "infinity" => Ok(Literal::Float(f64::INFINITY)),
            Tok::Sym('[') => {
                let mut items = Vec::new();
                if !self.eat_sym(']') {
                    items.push(self.literal()?);
                    while self.eat_sym(',') {
                        items.push(self.literal()?);
                    }
                    self.expect_sym(']')?;
                }
                Ok(Literal::List(items))
            }
            Tok::Sym('{') => {
                if self.eat_sym('}') {
                    return Ok(Literal::Map(Vec::new()));
                }
                let first = self.literal()?;
                if self.eat_sym(':') {
                    let mut pairs = vec![(first, self.literal()?)];
                    while self.eat_sym(',') {
                        let k = self.literal()?;
                        self.expect_sym(':')?;
                        pairs.push((k, self.literal()?));
                    }
                    self.expect_sym('}')?;
                    Ok(Literal::Map(pairs))
                } else {
                    let mut items = vec![first];
                    while self.eat_sym(',') {
                        items.push(self.literal()?);
                    }
                    self.expect_sym('}')?;
                    Ok(Literal::Set(items))
                }
            }
            other => {
                self.pos -= 1;
                Err(CqlError::syntax(format!(
                    "line 1: expecting a value but found {}",
                    describe(&other)
                )))
            }
        }
    }

    fn using(&mut self) -> CqlResult<Using> {
        let mut using = Using::default();
        if !self.eat_kw("using") {
            return Ok(using);
        }
        loop {
            if self.eat_kw("timestamp") {
                using.timestamp = Some(self.term()?);
            } else if self.eat_kw("ttl") {
                using.ttl = Some(self.term()?);
            } else {
                return Err(self.unexpected("TIMESTAMP or TTL"));
            }
            if !self.eat_kw("and") {
                break;
            }
        }
        Ok(using)
    }

    fn insert(&mut self) -> CqlResult<Statement> {
        self.expect_kw("insert")?;
        self.expect_kw("into")?;
        let table = self.table_name()?;
        if self.is_kw("json") {
            return Err(CqlError::invalid("INSERT JSON is not supported"));
        }
        self.expect_sym('(')?;
        let mut columns = vec![self.ident()?];
        while self.eat_sym(',') {
            columns.push(self.ident()?);
        }
        self.expect_sym(')')?;
        self.expect_kw("values")?;
        self.expect_sym('(')?;
        let mut values = vec![self.term()?];
        while self.eat_sym(',') {
            values.push(self.term()?);
        }
        self.expect_sym(')')?;
        if columns.len() != values.len() {
            return Err(CqlError::invalid(format!(
                "Unmatched column names/values: {} columns but {} values",
                columns.len(),
                values.len()
            )));
        }
        let if_not_exists = self.if_not_exists()?;
        let using = self.using()?;
        Ok(Statement::Insert {
            table,
            columns,
            values,
            if_not_exists,
            using,
        })
    }

    fn update(&mut self) -> CqlResult<Statement> {
        self.expect_kw("update")?;
        let table = self.table_name()?;
        let using = self.using()?;
        self.expect_kw("set")?;
        let mut assignments = Vec::new();
        loop {
            let col = self.ident()?;
            self.expect_sym('=')?;
            if matches!(self.peek(), Some(Tok::Ident(w)) | Some(Tok::QuotedIdent(w)) if *w == col)
                && matches!(self.peek_at(1), Some(Tok::Sym('+')) | Some(Tok::Sym('-')))
            {
                return Err(CqlError::invalid(
                    "Collection and counter updates (col = col + ...) are not supported",
                ));
            }
            assignments.push((col, self.term()?));
            if !self.eat_sym(',') {
                break;
            }
        }
        self.expect_kw("where")?;
        let relations = self.relations()?;
        let if_exists = self.if_exists()?;
        Ok(Statement::Update {
            table,
            assignments,
            relations,
            using,
            if_exists,
        })
    }

    fn delete(&mut self) -> CqlResult<Statement> {
        self.expect_kw("delete")?;
        let mut columns = Vec::new();
        if !self.is_kw("from") {
            columns.push(self.ident()?);
            while self.eat_sym(',') {
                columns.push(self.ident()?);
            }
        }
        self.expect_kw("from")?;
        let table = self.table_name()?;
        let using = self.using()?;
        self.expect_kw("where")?;
        let relations = self.relations()?;
        let if_exists = self.if_exists()?;
        Ok(Statement::Delete {
            table,
            columns,
            relations,
            using,
            if_exists,
        })
    }

    fn if_not_exists(&mut self) -> CqlResult<bool> {
        if self.is_kw("if") && self.is_kw_at(1, "not") {
            self.pos += 2;
            self.expect_kw("exists")?;
            return Ok(true);
        }
        Ok(false)
    }

    fn if_exists(&mut self) -> CqlResult<bool> {
        if self.is_kw("if") && self.is_kw_at(1, "exists") {
            self.pos += 2;
            return Ok(true);
        }
        Ok(false)
    }

    fn create(&mut self) -> CqlResult<Statement> {
        self.expect_kw("create")?;
        if self.eat_kw("keyspace") || self.eat_kw("schema") {
            return self.create_keyspace();
        }
        if self.eat_kw("table") || self.eat_kw("columnfamily") {
            return self.create_table();
        }
        Err(CqlError::invalid(
            "Only CREATE KEYSPACE and CREATE TABLE are supported",
        ))
    }

    fn create_keyspace(&mut self) -> CqlResult<Statement> {
        let if_not_exists = self.if_not_exists()?;
        let name = self.ident()?;
        let mut replication = Vec::new();
        let mut durable_writes = true;
        if self.eat_kw("with") {
            loop {
                let key = self.ident()?;
                self.expect_sym('=')?;
                let value = self.literal()?;
                match (key.as_str(), value) {
                    ("replication", Literal::Map(pairs)) => {
                        for (k, v) in pairs {
                            replication.push((literal_text(&k)?, literal_text(&v)?));
                        }
                    }
                    ("durable_writes", Literal::Bool(b)) => durable_writes = b,
                    (other, _) => {
                        return Err(CqlError::syntax(format!(
                            "Unknown keyspace property {}",
                            other
                        )))
                    }
                }
                if !self.eat_kw("and") {
                    break;
                }
            }
        }
        Ok(Statement::CreateKeyspace {
            name,
            if_not_exists,
            replication,
            durable_writes,
        })
    }

    fn cql_type(&mut self) -> CqlResult<CqlType> {
        let mut text = self.ident()?;
        if self.eat_sym('<') {
            text.push('<');
            let mut first = true;
            loop {
                if !first {
                    text.push(',');
                }
                first = false;
                text.push_str(&self.cql_type()?.cql_name());
                if !self.eat_sym(',') {
                    break;
                }
            }
            self.expect_sym('>')?;
            text.push('>');
        }
        CqlType::parse(&text)
    }

    fn create_table(&mut self) -> CqlResult<Statement> {
        let if_not_exists = self.if_not_exists()?;
        let table = self.table_name()?;
        self.expect_sym('(')?;
        let mut columns = Vec::new();
        let mut partition_key = Vec::new();
        let mut clustering = Vec::new();
        loop {
            if self.is_kw("primary") && self.is_kw_at(1, "key") {
                self.pos += 2;
                self.expect_sym('(')?;
                if self.eat_sym('(') {
                    partition_key.push(self.ident()?);
                    while self.eat_sym(',') {
                        partition_key.push(self.ident()?);
                    }
                    self.expect_sym(')')?;
                } else {
                    partition_key.push(self.ident()?);
                }
                while self.eat_sym(',') {
                    clustering.push(self.ident()?);
                }
                self.expect_sym(')')?;
            } else {
                let name = self.ident()?;
                let ty = self.cql_type()?;
                if self.eat_kw("static") {
                    return Err(CqlError::invalid("Static columns are not supported"));
                }
                if self.is_kw("primary") {
                    self.pos += 1;
                    self.expect_kw("key")?;
                    partition_key = vec![name.clone()];
                }
                columns.push(ColumnDefinition { name, ty });
            }
            if !self.eat_sym(',') {
                break;
            }
            // A trailing comma before ')' is tolerated.
            if self.peek() == Some(&Tok::Sym(')')) {
                break;
            }
        }
        self.expect_sym(')')?;
        if partition_key.is_empty() {
            return Err(CqlError::invalid(
                "No PRIMARY KEY specified (exactly one required)",
            ));
        }
        let mut clustering_order = Vec::new();
        if self.eat_kw("with") {
            loop {
                if self.eat_kw("clustering") {
                    self.expect_kw("order")?;
                    self.expect_kw("by")?;
                    self.expect_sym('(')?;
                    loop {
                        let col = self.ident()?;
                        let desc = if self.eat_kw("desc") {
                            true
                        } else {
                            self.expect_kw("asc")?;
                            false
                        };
                        clustering_order.push((col, desc));
                        if !self.eat_sym(',') {
                            break;
                        }
                    }
                    self.expect_sym(')')?;
                } else if self.eat_kw("compact") {
                    self.expect_kw("storage")?;
                } else {
                    // Table options such as comment or compaction are accepted and ignored.
                    self.ident()?;
                    self.expect_sym('=')?;
                    self.literal()?;
                }
                if !self.eat_kw("and") {
                    break;
                }
            }
        }
        Ok(Statement::CreateTable {
            table,
            if_not_exists,
            columns,
            partition_key,
            clustering,
            clustering_order,
        })
    }

    fn drop(&mut self) -> CqlResult<Statement> {
        self.expect_kw("drop")?;
        if self.eat_kw("keyspace") || self.eat_kw("schema") {
            let if_exists = self.if_exists()?;
            let name = self.ident()?;
            return Ok(Statement::DropKeyspace { name, if_exists });
        }
        if self.eat_kw("table") || self.eat_kw("columnfamily") {
            let if_exists = self.if_exists()?;
            let table = self.table_name()?;
            return Ok(Statement::DropTable { table, if_exists });
        }
        Err(CqlError::invalid(
            "Only DROP KEYSPACE and DROP TABLE are supported",
        ))
    }

    fn describe(&mut self) -> CqlResult<Statement> {
        let full = self.eat_kw("full");
        let d = if self.eat_kw("schema") {
            Describe::Schema { full }
        } else if self.eat_kw("cluster") {
            Describe::Cluster
        } else if self.eat_kw("keyspaces") {
            Describe::Keyspaces
        } else if self.eat_kw("tables") || self.eat_kw("columnfamilies") {
            Describe::Tables
        } else if self.eat_kw("types") || self.eat_kw("functions") || self.eat_kw("aggregates") {
            Describe::EmptyList
        } else if self.eat_kw("keyspace") {
            if self.peek().is_some() && self.peek() != Some(&Tok::Sym(';')) {
                Describe::Keyspace(Some(self.ident()?))
            } else {
                Describe::Keyspace(None)
            }
        } else if self.eat_kw("table") || self.eat_kw("columnfamily") {
            Describe::Table(self.table_name()?)
        } else if self.peek().is_none() {
            Describe::Keyspace(None)
        } else {
            Describe::Any(self.table_name()?)
        };
        // `WITH INTERNALS` is accepted and ignored.
        if self.eat_kw("with") {
            self.expect_kw("internals")?;
        }
        Ok(Statement::Describe(d))
    }

    fn batch(&mut self) -> CqlResult<Statement> {
        self.expect_kw("begin")?;
        if self.eat_kw("counter") {
            return Err(CqlError::invalid("Counter batches are not supported"));
        }
        self.eat_kw("unlogged");
        self.eat_kw("logged");
        self.expect_kw("batch")?;
        let using = self.using()?;
        let mut statements = Vec::new();
        loop {
            while self.eat_sym(';') {}
            if self.eat_kw("apply") {
                self.expect_kw("batch")?;
                break;
            }
            let stmt = match self.peek() {
                Some(Tok::Ident(w)) if w == "insert" => self.insert()?,
                Some(Tok::Ident(w)) if w == "update" => self.update()?,
                Some(Tok::Ident(w)) if w == "delete" => self.delete()?,
                _ => return Err(self.unexpected("INSERT, UPDATE, DELETE or APPLY BATCH")),
            };
            statements.push(stmt);
        }
        Ok(Statement::Batch { statements, using })
    }
}

fn literal_text(l: &Literal) -> CqlResult<String> {
    match l {
        Literal::Str(s) => Ok(s.clone()),
        Literal::Integer(s) => Ok(s.clone()),
        Literal::Float(f) => Ok(f.to_string()),
        Literal::Bool(b) => Ok(b.to_string()),
        _ => Err(CqlError::syntax("Expected a string value")),
    }
}

fn describe(t: &Tok) -> String {
    match t {
        Tok::Ident(s) => format!("'{}'", s),
        Tok::QuotedIdent(s) => format!("'\"{}\"'", s),
        Tok::Str(s) => format!("'{}'", s),
        Tok::Integer(s) => s.clone(),
        Tok::Float(f) => f.to_string(),
        Tok::Uuid(_) => "a uuid".into(),
        Tok::Blob(_) => "a blob".into(),
        Tok::Bind => "'?'".into(),
        Tok::Sym(c) => format!("'{}'", c),
        Tok::Op(o) => format!("'{}'", o),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stmt(s: &str) -> Statement {
        parse(s).unwrap().0
    }

    #[test]
    fn parses_select_with_everything() {
        let (s, binds) = parse(
            "select a, b AS bee, count(*) FROM ks.\"Tbl\" WHERE a = 'x' AND b IN (1, ?) AND c >= -2.5 \
             ORDER BY b DESC LIMIT ? ALLOW FILTERING;",
        )
        .unwrap();
        assert_eq!(binds, 2);
        let Statement::Select(sel) = s else {
            panic!("not a select")
        };
        assert_eq!(
            sel.table,
            TableName {
                keyspace: Some("ks".into()),
                name: "Tbl".into()
            }
        );
        assert_eq!(sel.selectors.as_ref().unwrap().len(), 3);
        assert_eq!(sel.relations.len(), 3);
        assert_eq!(
            sel.relations[1],
            Relation::In {
                column: "b".into(),
                values: vec![Term::Literal(Literal::Integer("1".into())), Term::Bind(0)]
            }
        );
        assert_eq!(
            sel.relations[2],
            Relation::Compare {
                column: "c".into(),
                op: Operator::Ge,
                value: Term::Literal(Literal::Float(-2.5))
            }
        );
        assert_eq!(sel.order_by, vec![("b".to_string(), true)]);
        assert_eq!(sel.limit, Some(Term::Bind(1)));
        assert!(sel.allow_filtering);
    }

    #[test]
    fn parses_create_table_variants() {
        let s = stmt(
            "CREATE TABLE IF NOT EXISTS flights (airport text, day date, flight text, status text, \
             positions list<frozen<map<text, double>>>, PRIMARY KEY ((airport, day), flight)) \
             WITH CLUSTERING ORDER BY (flight DESC) AND comment = 'hi'",
        );
        let Statement::CreateTable {
            if_not_exists,
            columns,
            partition_key,
            clustering,
            clustering_order,
            ..
        } = s
        else {
            panic!("not a create table")
        };
        assert!(if_not_exists);
        assert_eq!(columns.len(), 5);
        assert_eq!(partition_key, vec!["airport", "day"]);
        assert_eq!(clustering, vec!["flight"]);
        assert_eq!(clustering_order, vec![("flight".to_string(), true)]);

        let s = stmt("CREATE TABLE users (id uuid PRIMARY KEY, name text)");
        let Statement::CreateTable { partition_key, .. } = s else {
            panic!()
        };
        assert_eq!(partition_key, vec!["id"]);
    }

    #[test]
    fn parses_keyspace_options() {
        let s = stmt(
            "CREATE KEYSPACE demo WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 2} \
             AND durable_writes = false",
        );
        assert_eq!(
            s,
            Statement::CreateKeyspace {
                name: "demo".into(),
                if_not_exists: false,
                replication: vec![
                    ("class".into(), "SimpleStrategy".into()),
                    ("replication_factor".into(), "2".into())
                ],
                durable_writes: false
            }
        );
    }

    #[test]
    fn parses_dml() {
        let s = stmt(
            "INSERT INTO t (id, name, tags, at) VALUES (123e4567-e89b-12d3-a456-426614174000, 'it''s', {'a', 'b'}, toTimestamp(now())) USING TTL 60",
        );
        let Statement::Insert { values, using, .. } = s else {
            panic!()
        };
        assert_eq!(values[1], Term::Literal(Literal::Str("it's".into())));
        assert_eq!(values[3], Term::CurrentTimestamp);
        assert_eq!(
            using.ttl,
            Some(Term::Literal(Literal::Integer("60".into())))
        );

        let s = stmt("UPDATE t USING TIMESTAMP 10 SET a = 1, b = null WHERE id = 5 IF EXISTS");
        let Statement::Update {
            assignments,
            if_exists,
            ..
        } = s
        else {
            panic!()
        };
        assert_eq!(assignments.len(), 2);
        assert!(if_exists);

        let s = stmt("DELETE a, b FROM t WHERE id = 1");
        let Statement::Delete { columns, .. } = s else {
            panic!()
        };
        assert_eq!(columns, vec!["a", "b"]);
    }

    #[test]
    fn parses_batches() {
        let (s, binds) = parse(
            "BEGIN BATCH INSERT INTO t (a) VALUES (?); UPDATE t SET b = 2 WHERE a = ?; APPLY BATCH;",
        )
        .unwrap();
        assert_eq!(binds, 2);
        let Statement::Batch { statements, .. } = s else {
            panic!()
        };
        assert_eq!(statements.len(), 2);
    }

    #[test]
    fn reports_syntax_errors() {
        let err = parse("SELECT FROM t").unwrap_err();
        assert_eq!(err.code, crate::native::error::SYNTAX_ERROR);
        assert!(parse("SELECT * FROM t WHERE").is_err());
        assert!(parse("INSERT INTO t (a, b) VALUES (1)").is_err());
        assert!(parse("SELECT * FROM t extra").is_err());
    }

    #[test]
    fn ignores_comments_and_keeps_quoted_case() {
        let s = stmt("-- hello\nSELECT \"MixedCase\" /* inline */ FROM t");
        let Statement::Select(sel) = s else { panic!() };
        assert_eq!(
            sel.selectors.unwrap()[0],
            Selector::Column {
                name: "MixedCase".into(),
                alias: None
            }
        );
    }
}
