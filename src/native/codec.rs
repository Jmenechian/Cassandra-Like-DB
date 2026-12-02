//! Reading and writing the primitive notations of the native protocol
//! ([int], [string], [bytes], [string map], ...).

use std::collections::BTreeMap;
use std::net::IpAddr;

use super::error::{CqlError, CqlResult};

/// Builds a frame body.
#[derive(Debug, Default)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Writer { buf: Vec::new() }
    }

    pub fn into_inner(self) -> Vec<u8> {
        self.buf
    }

    pub fn byte(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn short(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn int(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn long(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn raw(&mut self, v: &[u8]) {
        self.buf.extend_from_slice(v);
    }

    pub fn string(&mut self, v: &str) {
        self.short(v.len() as u16);
        self.raw(v.as_bytes());
    }

    pub fn long_string(&mut self, v: &str) {
        self.int(v.len() as i32);
        self.raw(v.as_bytes());
    }

    pub fn string_list(&mut self, v: &[String]) {
        self.short(v.len() as u16);
        for s in v {
            self.string(s);
        }
    }

    /// [bytes]: a negative length means null.
    pub fn bytes(&mut self, v: Option<&[u8]>) {
        match v {
            Some(b) => {
                self.int(b.len() as i32);
                self.raw(b);
            }
            None => self.int(-1),
        }
    }

    pub fn short_bytes(&mut self, v: &[u8]) {
        self.short(v.len() as u16);
        self.raw(v);
    }

    pub fn string_multimap(&mut self, v: &BTreeMap<String, Vec<String>>) {
        self.short(v.len() as u16);
        for (k, vals) in v {
            self.string(k);
            self.string_list(vals);
        }
    }
}

/// Reads a frame body.
#[derive(Debug)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn take(&mut self, n: usize) -> CqlResult<&'a [u8]> {
        if self.remaining() < n {
            return Err(CqlError::protocol(format!(
                "Not enough bytes to read: needed {}, have {}",
                n,
                self.remaining()
            )));
        }
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    pub fn byte(&mut self) -> CqlResult<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn short(&mut self) -> CqlResult<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    pub fn int(&mut self) -> CqlResult<i32> {
        let b = self.take(4)?;
        Ok(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn long(&mut self) -> CqlResult<i64> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(i64::from_be_bytes(a))
    }

    pub fn string(&mut self) -> CqlResult<String> {
        let n = self.short()? as usize;
        utf8(self.take(n)?)
    }

    pub fn long_string(&mut self) -> CqlResult<String> {
        let n = self.int()?;
        if n < 0 {
            return Err(CqlError::protocol("Negative length for [long string]"));
        }
        utf8(self.take(n as usize)?)
    }

    pub fn bytes(&mut self) -> CqlResult<Option<Vec<u8>>> {
        let n = self.int()?;
        if n < 0 {
            return Ok(None);
        }
        Ok(Some(self.take(n as usize)?.to_vec()))
    }

    /// [value]: like [bytes], but -2 means "not set". We treat "not set" as null.
    pub fn value(&mut self) -> CqlResult<Option<Vec<u8>>> {
        self.bytes()
    }

    pub fn short_bytes(&mut self) -> CqlResult<Vec<u8>> {
        let n = self.short()? as usize;
        Ok(self.take(n)?.to_vec())
    }

    pub fn string_map(&mut self) -> CqlResult<BTreeMap<String, String>> {
        let n = self.short()?;
        let mut map = BTreeMap::new();
        for _ in 0..n {
            let k = self.string()?;
            let v = self.string()?;
            map.insert(k, v);
        }
        Ok(map)
    }
}

fn utf8(b: &[u8]) -> CqlResult<String> {
    String::from_utf8(b.to_vec()).map_err(|_| CqlError::protocol("Invalid UTF-8 string"))
}

/// [inet] as used in the protocol and in `inet` values.
pub fn inet_bytes(ip: &IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(v4) => v4.octets().to_vec(),
        IpAddr::V6(v6) => v6.octets().to_vec(),
    }
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_primitives() {
        let mut w = Writer::new();
        w.byte(7);
        w.short(513);
        w.int(-5);
        w.long(1 << 40);
        w.string("hola");
        w.long_string("SELECT * FROM t");
        w.bytes(Some(&[1, 2, 3]));
        w.bytes(None);
        w.short_bytes(&[9, 9]);
        let buf = w.into_inner();

        let mut r = Reader::new(&buf);
        assert_eq!(r.byte().unwrap(), 7);
        assert_eq!(r.short().unwrap(), 513);
        assert_eq!(r.int().unwrap(), -5);
        assert_eq!(r.long().unwrap(), 1 << 40);
        assert_eq!(r.string().unwrap(), "hola");
        assert_eq!(r.long_string().unwrap(), "SELECT * FROM t");
        assert_eq!(r.bytes().unwrap(), Some(vec![1, 2, 3]));
        assert_eq!(r.bytes().unwrap(), None);
        assert_eq!(r.short_bytes().unwrap(), vec![9, 9]);
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn short_buffer_is_a_protocol_error() {
        let mut r = Reader::new(&[0, 1]);
        let err = r.int().unwrap_err();
        assert_eq!(err.code, crate::native::error::PROTOCOL_ERROR);
    }

    #[test]
    fn hex_round_trip() {
        let bytes = vec![0, 15, 255, 16];
        assert_eq!(from_hex(&to_hex(&bytes)), Some(bytes));
        assert_eq!(from_hex("abc"), None);
    }
}
