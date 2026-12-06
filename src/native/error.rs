//! Errors that can be sent back to a client as an ERROR frame.

use std::fmt;

use super::codec::Writer;

pub const SERVER_ERROR: i32 = 0x0000;
pub const PROTOCOL_ERROR: i32 = 0x000A;
pub const UNAVAILABLE: i32 = 0x1000;
pub const WRITE_TIMEOUT: i32 = 0x1100;
pub const READ_TIMEOUT: i32 = 0x1200;
pub const SYNTAX_ERROR: i32 = 0x2000;
pub const INVALID: i32 = 0x2200;
pub const CONFIG_ERROR: i32 = 0x2300;
pub const ALREADY_EXISTS: i32 = 0x2400;
pub const UNPREPARED: i32 = 0x2500;

pub fn consistency_name(cl: u16) -> &'static str {
    match cl {
        0x0000 => "ANY",
        0x0001 => "ONE",
        0x0002 => "TWO",
        0x0003 => "THREE",
        0x0004 => "QUORUM",
        0x0005 => "ALL",
        0x0006 => "LOCAL_QUORUM",
        0x0007 => "EACH_QUORUM",
        0x0008 => "SERIAL",
        0x0009 => "LOCAL_SERIAL",
        0x000A => "LOCAL_ONE",
        _ => "UNKNOWN",
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ErrorDetail {
    None,
    Unavailable {
        consistency: u16,
        required: i32,
        alive: i32,
    },
    WriteTimeout {
        consistency: u16,
        received: i32,
        block_for: i32,
    },
    ReadTimeout {
        consistency: u16,
        received: i32,
        block_for: i32,
    },
    AlreadyExists {
        keyspace: String,
        table: String,
    },
    Unprepared {
        id: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CqlError {
    pub code: i32,
    pub message: String,
    pub detail: ErrorDetail,
}

pub type CqlResult<T> = Result<T, CqlError>;

impl CqlError {
    fn new(code: i32, message: impl Into<String>) -> Self {
        CqlError {
            code,
            message: message.into(),
            detail: ErrorDetail::None,
        }
    }

    pub fn server(message: impl Into<String>) -> Self {
        Self::new(SERVER_ERROR, message)
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(PROTOCOL_ERROR, message)
    }

    pub fn syntax(message: impl Into<String>) -> Self {
        Self::new(SYNTAX_ERROR, message)
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(INVALID, message)
    }

    pub fn config(message: impl Into<String>) -> Self {
        Self::new(CONFIG_ERROR, message)
    }

    pub fn unavailable(consistency: u16, required: usize, alive: usize) -> Self {
        CqlError {
            code: UNAVAILABLE,
            message: format!(
                "Cannot achieve consistency level {}",
                consistency_name(consistency)
            ),
            detail: ErrorDetail::Unavailable {
                consistency,
                required: required as i32,
                alive: alive as i32,
            },
        }
    }

    pub fn write_timeout(consistency: u16, received: usize, block_for: usize) -> Self {
        CqlError {
            code: WRITE_TIMEOUT,
            message: "Operation timed out - received only some responses".to_string(),
            detail: ErrorDetail::WriteTimeout {
                consistency,
                received: received as i32,
                block_for: block_for as i32,
            },
        }
    }

    pub fn read_timeout(consistency: u16, received: usize, block_for: usize) -> Self {
        CqlError {
            code: READ_TIMEOUT,
            message: "Operation timed out - received only some responses".to_string(),
            detail: ErrorDetail::ReadTimeout {
                consistency,
                received: received as i32,
                block_for: block_for as i32,
            },
        }
    }

    pub fn keyspace_exists(keyspace: &str) -> Self {
        CqlError {
            code: ALREADY_EXISTS,
            message: format!("Keyspace {} already exists", keyspace),
            detail: ErrorDetail::AlreadyExists {
                keyspace: keyspace.to_string(),
                table: String::new(),
            },
        }
    }

    pub fn table_exists(keyspace: &str, table: &str) -> Self {
        CqlError {
            code: ALREADY_EXISTS,
            message: format!("Table {}.{} already exists", keyspace, table),
            detail: ErrorDetail::AlreadyExists {
                keyspace: keyspace.to_string(),
                table: table.to_string(),
            },
        }
    }

    pub fn unprepared(id: &[u8]) -> Self {
        CqlError {
            code: UNPREPARED,
            message: "Prepared query with ID not found".to_string(),
            detail: ErrorDetail::Unprepared { id: id.to_vec() },
        }
    }

    /// Body of an ERROR frame.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.int(self.code);
        w.string(&self.message);
        match &self.detail {
            ErrorDetail::None => {}
            ErrorDetail::Unavailable {
                consistency,
                required,
                alive,
            } => {
                w.short(*consistency);
                w.int(*required);
                w.int(*alive);
            }
            ErrorDetail::WriteTimeout {
                consistency,
                received,
                block_for,
            } => {
                w.short(*consistency);
                w.int(*received);
                w.int(*block_for);
                w.string("SIMPLE");
            }
            ErrorDetail::ReadTimeout {
                consistency,
                received,
                block_for,
            } => {
                w.short(*consistency);
                w.int(*received);
                w.int(*block_for);
                w.byte(0);
            }
            ErrorDetail::AlreadyExists { keyspace, table } => {
                w.string(keyspace);
                w.string(table);
            }
            ErrorDetail::Unprepared { id } => {
                w.short_bytes(id);
            }
        }
        w.into_inner()
    }
}

impl fmt::Display for CqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{:#06x}] {}", self.code, self.message)
    }
}

impl std::error::Error for CqlError {}
