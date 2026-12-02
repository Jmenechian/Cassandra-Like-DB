//! CQL data types: how they are named in CQL, how they are identified in the
//! protocol, how literals are converted to their binary form, and how two
//! values of the same type are compared.

use std::cmp::Ordering;
use std::net::IpAddr;

use chrono::{NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use rand::Rng;
use serde::{Deserialize, Serialize};

use super::codec::{inet_bytes, Writer};
use super::error::{CqlError, CqlResult};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CqlType {
    Ascii,
    BigInt,
    Blob,
    Boolean,
    Double,
    Float,
    Int,
    Timestamp,
    Uuid,
    Text,
    TimeUuid,
    Inet,
    Date,
    Time,
    SmallInt,
    TinyInt,
    List(Box<CqlType>),
    Set(Box<CqlType>),
    Map(Box<CqlType>, Box<CqlType>),
}

impl CqlType {
    /// Parses a type as written in CQL (`text`, `map<text, int>`, `frozen<list<int>>`).
    pub fn parse(name: &str) -> CqlResult<CqlType> {
        let name = name.trim().to_ascii_lowercase();
        if let Some(inner) = strip_generic(&name, "frozen") {
            return CqlType::parse(inner);
        }
        if let Some(inner) = strip_generic(&name, "list") {
            return Ok(CqlType::List(Box::new(CqlType::parse(inner)?)));
        }
        if let Some(inner) = strip_generic(&name, "set") {
            return Ok(CqlType::Set(Box::new(CqlType::parse(inner)?)));
        }
        if let Some(inner) = strip_generic(&name, "map") {
            let (k, v) = split_top_level_comma(inner)
                .ok_or_else(|| CqlError::syntax(format!("Invalid map type: {}", name)))?;
            return Ok(CqlType::Map(
                Box::new(CqlType::parse(k)?),
                Box::new(CqlType::parse(v)?),
            ));
        }
        Ok(match name.as_str() {
            "ascii" => CqlType::Ascii,
            "bigint" => CqlType::BigInt,
            "blob" => CqlType::Blob,
            "boolean" => CqlType::Boolean,
            "double" => CqlType::Double,
            "float" => CqlType::Float,
            "int" => CqlType::Int,
            "timestamp" => CqlType::Timestamp,
            "uuid" => CqlType::Uuid,
            "text" | "varchar" => CqlType::Text,
            "timeuuid" => CqlType::TimeUuid,
            "inet" => CqlType::Inet,
            "date" => CqlType::Date,
            "time" => CqlType::Time,
            "smallint" => CqlType::SmallInt,
            "tinyint" => CqlType::TinyInt,
            "counter" | "decimal" | "varint" | "duration" => {
                return Err(CqlError::invalid(format!("Type {} is not supported", name)))
            }
            _ => return Err(CqlError::syntax(format!("Unknown type {}", name))),
        })
    }

    /// The name used in CQL and in `system_schema.columns`.
    pub fn cql_name(&self) -> String {
        match self {
            CqlType::Ascii => "ascii".into(),
            CqlType::BigInt => "bigint".into(),
            CqlType::Blob => "blob".into(),
            CqlType::Boolean => "boolean".into(),
            CqlType::Double => "double".into(),
            CqlType::Float => "float".into(),
            CqlType::Int => "int".into(),
            CqlType::Timestamp => "timestamp".into(),
            CqlType::Uuid => "uuid".into(),
            CqlType::Text => "text".into(),
            CqlType::TimeUuid => "timeuuid".into(),
            CqlType::Inet => "inet".into(),
            CqlType::Date => "date".into(),
            CqlType::Time => "time".into(),
            CqlType::SmallInt => "smallint".into(),
            CqlType::TinyInt => "tinyint".into(),
            CqlType::List(t) => format!("list<{}>", t.cql_name()),
            CqlType::Set(t) => format!("set<{}>", t.cql_name()),
            CqlType::Map(k, v) => format!("map<{}, {}>", k.cql_name(), v.cql_name()),
        }
    }

    /// Writes the [option] that identifies this type in result metadata.
    pub fn write_option(&self, w: &mut Writer) {
        let id: u16 = match self {
            CqlType::Ascii => 0x0001,
            CqlType::BigInt => 0x0002,
            CqlType::Blob => 0x0003,
            CqlType::Boolean => 0x0004,
            CqlType::Double => 0x0007,
            CqlType::Float => 0x0008,
            CqlType::Int => 0x0009,
            CqlType::Timestamp => 0x000B,
            CqlType::Uuid => 0x000C,
            CqlType::Text => 0x000D,
            CqlType::TimeUuid => 0x000F,
            CqlType::Inet => 0x0010,
            CqlType::Date => 0x0011,
            CqlType::Time => 0x0012,
            CqlType::SmallInt => 0x0013,
            CqlType::TinyInt => 0x0014,
            CqlType::List(_) => 0x0020,
            CqlType::Map(_, _) => 0x0021,
            CqlType::Set(_) => 0x0022,
        };
        w.short(id);
        match self {
            CqlType::List(t) | CqlType::Set(t) => t.write_option(w),
            CqlType::Map(k, v) => {
                k.write_option(w);
                v.write_option(w);
            }
            _ => {}
        }
    }

    pub fn is_collection(&self) -> bool {
        matches!(
            self,
            CqlType::List(_) | CqlType::Set(_) | CqlType::Map(_, _)
        )
    }

    /// Checks that a value received from a client (bound to a `?`) has the
    /// right shape for this type.
    pub fn validate(&self, bytes: &[u8]) -> CqlResult<()> {
        let expected = match self {
            CqlType::BigInt | CqlType::Timestamp | CqlType::Double | CqlType::Time => Some(8),
            CqlType::Int | CqlType::Float | CqlType::Date => Some(4),
            CqlType::SmallInt => Some(2),
            CqlType::TinyInt | CqlType::Boolean => Some(1),
            CqlType::Uuid | CqlType::TimeUuid => Some(16),
            _ => None,
        };
        if let Some(n) = expected {
            if bytes.len() != n {
                return Err(CqlError::invalid(format!(
                    "Expected {} bytes for a {} value, got {}",
                    n,
                    self.cql_name(),
                    bytes.len()
                )));
            }
        }
        if matches!(self, CqlType::Text) && std::str::from_utf8(bytes).is_err() {
            return Err(CqlError::invalid("String didn't validate as UTF-8"));
        }
        Ok(())
    }
}

fn strip_generic<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = name.strip_prefix(prefix)?.trim_start();
    let inner = rest.strip_prefix('<')?.strip_suffix('>')?;
    Some(inner)
}

fn split_top_level_comma(s: &str) -> Option<(&str, &str)> {
    let mut depth = 0;
    for (i, c) in s.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => depth -= 1,
            ',' if depth == 0 => return Some((&s[..i], &s[i + 1..])),
            _ => {}
        }
    }
    None
}

/// A constant written in a CQL statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Str(String),
    /// Integers are kept as text so that they can be converted to any width.
    Integer(String),
    Float(f64),
    Bool(bool),
    Uuid([u8; 16]),
    Blob(Vec<u8>),
    Null,
    List(Vec<Literal>),
    Set(Vec<Literal>),
    Map(Vec<(Literal, Literal)>),
}

/// Converts a literal to the binary form of `ty`. `None` means null.
pub fn encode_literal(ty: &CqlType, lit: &Literal) -> CqlResult<Option<Vec<u8>>> {
    if let Literal::Null = lit {
        return Ok(None);
    }
    let mismatch = || {
        CqlError::invalid(format!(
            "Invalid literal {} for a column of type {}",
            describe_literal(lit),
            ty.cql_name()
        ))
    };
    let bytes = match (ty, lit) {
        (CqlType::Text, Literal::Str(s)) => s.as_bytes().to_vec(),
        (CqlType::Ascii, Literal::Str(s)) if s.is_ascii() => s.as_bytes().to_vec(),
        (CqlType::Int, Literal::Integer(s)) => s
            .parse::<i32>()
            .map_err(|_| mismatch())?
            .to_be_bytes()
            .to_vec(),
        (CqlType::BigInt, Literal::Integer(s)) => s
            .parse::<i64>()
            .map_err(|_| mismatch())?
            .to_be_bytes()
            .to_vec(),
        (CqlType::SmallInt, Literal::Integer(s)) => s
            .parse::<i16>()
            .map_err(|_| mismatch())?
            .to_be_bytes()
            .to_vec(),
        (CqlType::TinyInt, Literal::Integer(s)) => s
            .parse::<i8>()
            .map_err(|_| mismatch())?
            .to_be_bytes()
            .to_vec(),
        (CqlType::Double, Literal::Integer(s)) => s
            .parse::<f64>()
            .map_err(|_| mismatch())?
            .to_be_bytes()
            .to_vec(),
        (CqlType::Double, Literal::Float(f)) => f.to_be_bytes().to_vec(),
        (CqlType::Float, Literal::Integer(s)) => s
            .parse::<f32>()
            .map_err(|_| mismatch())?
            .to_be_bytes()
            .to_vec(),
        (CqlType::Float, Literal::Float(f)) => (*f as f32).to_be_bytes().to_vec(),
        (CqlType::Boolean, Literal::Bool(b)) => vec![*b as u8],
        (CqlType::Uuid, Literal::Uuid(u)) => u.to_vec(),
        (CqlType::TimeUuid, Literal::Uuid(u)) if u[6] >> 4 == 1 => u.to_vec(),
        (CqlType::Blob, Literal::Blob(b)) => b.clone(),
        (CqlType::Timestamp, Literal::Integer(s)) => s
            .parse::<i64>()
            .map_err(|_| mismatch())?
            .to_be_bytes()
            .to_vec(),
        (CqlType::Timestamp, Literal::Str(s)) => parse_timestamp(s)
            .ok_or_else(mismatch)?
            .to_be_bytes()
            .to_vec(),
        (CqlType::Date, Literal::Str(s)) => {
            let date = NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|_| mismatch())?;
            let days = date
                .signed_duration_since(NaiveDate::from_ymd_opt(1970, 1, 1).unwrap_or_default())
                .num_days();
            ((days + (1i64 << 31)) as u32).to_be_bytes().to_vec()
        }
        (CqlType::Date, Literal::Integer(s)) => s
            .parse::<u32>()
            .map_err(|_| mismatch())?
            .to_be_bytes()
            .to_vec(),
        (CqlType::Time, Literal::Str(s)) => {
            let t = NaiveTime::parse_from_str(s, "%H:%M:%S%.f")
                .or_else(|_| NaiveTime::parse_from_str(s, "%H:%M:%S"))
                .map_err(|_| mismatch())?;
            let nanos =
                t.num_seconds_from_midnight() as i64 * 1_000_000_000 + t.nanosecond() as i64;
            nanos.to_be_bytes().to_vec()
        }
        (CqlType::Time, Literal::Integer(s)) => s
            .parse::<i64>()
            .map_err(|_| mismatch())?
            .to_be_bytes()
            .to_vec(),
        (CqlType::Inet, Literal::Str(s)) => {
            let ip: IpAddr = s.parse().map_err(|_| mismatch())?;
            inet_bytes(&ip)
        }
        (CqlType::List(t), Literal::List(items)) => encode_collection(t, items)?,
        (CqlType::Set(t), Literal::Set(items)) | (CqlType::Set(t), Literal::List(items)) => {
            let mut encoded = items
                .iter()
                .map(|i| encode_literal(t, i)?.ok_or_else(|| CqlError::invalid("null in set")))
                .collect::<CqlResult<Vec<_>>>()?;
            encoded.sort_by(|a, b| compare(t, a, b));
            encoded.dedup();
            write_collection(encoded.iter().map(|e| vec![e.clone()]))
        }
        // `{}` is parsed as an empty map; it is also a valid empty set.
        (CqlType::Set(_), Literal::Map(items)) if items.is_empty() => write_collection(Vec::new()),
        (CqlType::Map(kt, vt), Literal::Map(pairs)) => {
            let mut encoded = Vec::new();
            for (k, v) in pairs {
                let k = encode_literal(kt, k)?.ok_or_else(|| CqlError::invalid("null map key"))?;
                let v =
                    encode_literal(vt, v)?.ok_or_else(|| CqlError::invalid("null map value"))?;
                encoded.push((k, v));
            }
            encoded.sort_by(|a, b| compare(kt, &a.0, &b.0));
            encoded.dedup_by(|a, b| a.0 == b.0);
            write_collection(encoded.into_iter().map(|(k, v)| vec![k, v]))
        }
        _ => return Err(mismatch()),
    };
    Ok(Some(bytes))
}

fn encode_collection(t: &CqlType, items: &[Literal]) -> CqlResult<Vec<u8>> {
    let encoded = items
        .iter()
        .map(|i| encode_literal(t, i)?.ok_or_else(|| CqlError::invalid("null in collection")))
        .collect::<CqlResult<Vec<_>>>()?;
    Ok(write_collection(encoded.into_iter().map(|e| vec![e])))
}

/// Protocol v3+ collection layout: [int] n, then each element as [bytes].
/// Map entries are passed as two-element vectors.
pub fn write_collection<I: IntoIterator<Item = Vec<Vec<u8>>>>(entries: I) -> Vec<u8> {
    let entries: Vec<Vec<Vec<u8>>> = entries.into_iter().collect();
    let mut w = Writer::new();
    w.int(entries.len() as i32);
    for entry in entries {
        for part in entry {
            w.bytes(Some(&part));
        }
    }
    w.into_inner()
}

fn describe_literal(lit: &Literal) -> String {
    match lit {
        Literal::Str(s) => format!("'{}'", s),
        Literal::Integer(s) => s.clone(),
        Literal::Float(f) => f.to_string(),
        Literal::Bool(b) => b.to_string(),
        Literal::Uuid(_) => "uuid".into(),
        Literal::Blob(_) => "blob".into(),
        Literal::Null => "null".into(),
        Literal::List(_) => "list".into(),
        Literal::Set(_) => "set".into(),
        Literal::Map(_) => "map".into(),
    }
}

/// Accepts the formats cqlsh users usually type:
/// `2024-12-25`, `2024-12-25 10:30:00`, `2024-12-25T10:30:00.123Z`, `2024-12-25 10:30:00+0000`.
pub fn parse_timestamp(s: &str) -> Option<i64> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f%z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M%z",
    ] {
        if let Ok(dt) = chrono::DateTime::parse_from_str(s, fmt) {
            return Some(dt.timestamp_millis());
        }
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(dt.and_utc().timestamp_millis());
        }
    }
    let date = NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
    Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis())
}

/// Orders two values of the same type the way Cassandra does.
pub fn compare(ty: &CqlType, a: &[u8], b: &[u8]) -> Ordering {
    fn signed(a: &[u8], b: &[u8]) -> Ordering {
        let to_i64 = |x: &[u8]| {
            let mut v: i64 = if x.first().is_some_and(|f| f & 0x80 != 0) {
                -1
            } else {
                0
            };
            for byte in x {
                v = (v << 8) | *byte as i64;
            }
            v
        };
        to_i64(a).cmp(&to_i64(b))
    }
    match ty {
        CqlType::Int
        | CqlType::BigInt
        | CqlType::SmallInt
        | CqlType::TinyInt
        | CqlType::Timestamp
        | CqlType::Time => signed(a, b),
        CqlType::Double if a.len() == 8 && b.len() == 8 => {
            let x = f64::from_be_bytes(a.try_into().unwrap_or([0; 8]));
            let y = f64::from_be_bytes(b.try_into().unwrap_or([0; 8]));
            x.partial_cmp(&y).unwrap_or(Ordering::Equal)
        }
        CqlType::Float if a.len() == 4 && b.len() == 4 => {
            let x = f32::from_be_bytes(a.try_into().unwrap_or([0; 4]));
            let y = f32::from_be_bytes(b.try_into().unwrap_or([0; 4]));
            x.partial_cmp(&y).unwrap_or(Ordering::Equal)
        }
        CqlType::TimeUuid if a.len() == 16 && b.len() == 16 => timeuuid_timestamp(a)
            .cmp(&timeuuid_timestamp(b))
            .then_with(|| a.cmp(b)),
        _ => a.cmp(b),
    }
}

fn timeuuid_timestamp(u: &[u8]) -> u64 {
    let time_low = u64::from(u32::from_be_bytes([u[0], u[1], u[2], u[3]]));
    let time_mid = u64::from(u16::from_be_bytes([u[4], u[5]]));
    let time_hi = u64::from(u16::from_be_bytes([u[6], u[7]]) & 0x0FFF);
    (time_hi << 48) | (time_mid << 32) | time_low
}

pub fn parse_uuid(s: &str) -> Option<[u8; 16]> {
    let parts: Vec<&str> = s.split('-').collect();
    let lens: Vec<usize> = parts.iter().map(|p| p.len()).collect();
    if lens != [8, 4, 4, 4, 12] {
        return None;
    }
    let hex = super::codec::from_hex(&parts.concat())?;
    hex.try_into().ok()
}

pub fn format_uuid(u: &[u8]) -> String {
    let h = super::codec::to_hex(u);
    if h.len() != 32 {
        return h;
    }
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

pub fn random_uuid() -> [u8; 16] {
    let mut u: [u8; 16] = rand::thread_rng().gen();
    u[6] = (u[6] & 0x0F) | 0x40;
    u[8] = (u[8] & 0x3F) | 0x80;
    u
}

/// A version 1 (time based) UUID, as returned by `now()`.
pub fn time_uuid() -> [u8; 16] {
    // 100ns intervals between 1582-10-15 and 1970-01-01.
    const GREGORIAN_OFFSET: u64 = 0x01B2_1DD2_1381_4000;
    let now = Utc::now();
    let ticks = GREGORIAN_OFFSET
        + (now.timestamp() as u64) * 10_000_000
        + u64::from(now.timestamp_subsec_nanos()) / 100;
    let mut rng = rand::thread_rng();
    let mut u = [0u8; 16];
    u[0..4].copy_from_slice(&((ticks & 0xFFFF_FFFF) as u32).to_be_bytes());
    u[4..6].copy_from_slice(&(((ticks >> 32) & 0xFFFF) as u16).to_be_bytes());
    u[6..8].copy_from_slice(&((((ticks >> 48) & 0x0FFF) as u16) | 0x1000).to_be_bytes());
    let clock_seq: u16 = rng.gen::<u16>() & 0x3FFF | 0x8000;
    u[8..10].copy_from_slice(&clock_seq.to_be_bytes());
    let node: [u8; 6] = rng.gen();
    u[10..16].copy_from_slice(&node);
    u[10] |= 0x01;
    u
}

/// Milliseconds since the Unix epoch encoded in a version 1 UUID.
pub fn timeuuid_to_millis(u: &[u8]) -> i64 {
    const GREGORIAN_OFFSET: u64 = 0x01B2_1DD2_1381_4000;
    (timeuuid_timestamp(u).saturating_sub(GREGORIAN_OFFSET) / 10_000) as i64
}

// Helpers used to build values for the system tables.

pub fn text(s: &str) -> Option<Vec<u8>> {
    Some(s.as_bytes().to_vec())
}

pub fn int(v: i32) -> Option<Vec<u8>> {
    Some(v.to_be_bytes().to_vec())
}

pub fn bigint(v: i64) -> Option<Vec<u8>> {
    Some(v.to_be_bytes().to_vec())
}

pub fn double(v: f64) -> Option<Vec<u8>> {
    Some(v.to_be_bytes().to_vec())
}

pub fn boolean(v: bool) -> Option<Vec<u8>> {
    Some(vec![v as u8])
}

pub fn set_of_text(items: &[String]) -> Option<Vec<u8>> {
    let mut items = items.to_vec();
    items.sort();
    Some(write_collection(
        items.into_iter().map(|s| vec![s.into_bytes()]),
    ))
}

pub fn map_of_text(pairs: &[(String, String)]) -> Option<Vec<u8>> {
    let mut pairs = pairs.to_vec();
    pairs.sort();
    Some(write_collection(
        pairs
            .into_iter()
            .map(|(k, v)| vec![k.into_bytes(), v.into_bytes()]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_type_names() {
        assert_eq!(CqlType::parse("TEXT").unwrap(), CqlType::Text);
        assert_eq!(CqlType::parse("varchar").unwrap(), CqlType::Text);
        assert_eq!(
            CqlType::parse("map<text, frozen<list<int>>>").unwrap(),
            CqlType::Map(
                Box::new(CqlType::Text),
                Box::new(CqlType::List(Box::new(CqlType::Int)))
            )
        );
        assert!(CqlType::parse("nonsense").is_err());
        assert_eq!(
            CqlType::parse("map<text,int>").unwrap().cql_name(),
            "map<text, int>"
        );
    }

    #[test]
    fn encodes_numbers() {
        let lit = Literal::Integer("42".into());
        assert_eq!(
            encode_literal(&CqlType::Int, &lit).unwrap(),
            Some(vec![0, 0, 0, 42])
        );
        assert_eq!(
            encode_literal(&CqlType::BigInt, &lit).unwrap(),
            Some(42i64.to_be_bytes().to_vec())
        );
        assert!(encode_literal(&CqlType::TinyInt, &Literal::Integer("300".into())).is_err());
        assert!(encode_literal(&CqlType::Int, &Literal::Str("42".into())).is_err());
    }

    #[test]
    fn encodes_timestamps_from_strings() {
        let expected = 1735122600000i64; // 2024-12-25 10:30:00 UTC
        for s in [
            "2024-12-25 10:30:00",
            "2024-12-25T10:30:00Z",
            "2024-12-25 10:30:00+0000",
            "2024-12-25 07:30:00-0300",
        ] {
            assert_eq!(parse_timestamp(s), Some(expected), "{}", s);
        }
        assert_eq!(parse_timestamp("2024-12-25"), Some(1735084800000));
    }

    #[test]
    fn sets_are_sorted_and_deduplicated() {
        let lit = Literal::Set(vec![
            Literal::Integer("3".into()),
            Literal::Integer("1".into()),
            Literal::Integer("3".into()),
        ]);
        let bytes = encode_literal(&CqlType::Set(Box::new(CqlType::Int)), &lit)
            .unwrap()
            .unwrap();
        let expected = write_collection(vec![vec![vec![0, 0, 0, 1]], vec![vec![0, 0, 0, 3]]]);
        assert_eq!(bytes, expected);
    }

    #[test]
    fn compares_signed_integers() {
        let neg = (-5i32).to_be_bytes();
        let pos = 3i32.to_be_bytes();
        assert_eq!(compare(&CqlType::Int, &neg, &pos), Ordering::Less);
        assert_eq!(compare(&CqlType::Text, b"b", b"a"), Ordering::Greater);
    }

    #[test]
    fn uuid_round_trip() {
        let s = "123e4567-e89b-12d3-a456-426614174000";
        let u = parse_uuid(s).unwrap();
        assert_eq!(format_uuid(&u), s);
        assert!(parse_uuid("not-a-uuid").is_none());
    }

    #[test]
    fn time_uuids_are_version_1_and_ordered() {
        let a = time_uuid();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = time_uuid();
        assert_eq!(a[6] >> 4, 1);
        assert_eq!(compare(&CqlType::TimeUuid, &a, &b), Ordering::Less);
        let millis = timeuuid_to_millis(&a);
        assert!((Utc::now().timestamp_millis() - millis).abs() < 5_000);
    }
}
