use crate::{WireError, WireResult};

pub const HELLO_LEN: usize = 42;
const MAGIC: [u8; 8] = *b"CFW\0\n\r\x1a\xff";
/// v2：Ports 每项增加 USB 元数据、链接名与位置。
pub const VERSION: u16 = 2;

#[derive(Debug, PartialEq, Eq)]
pub struct Hello(pub [u8; 32]);

impl Hello {
    pub fn encode(&self) -> [u8; HELLO_LEN] {
        let mut out = [0; HELLO_LEN];
        out[..8].copy_from_slice(&MAGIC);
        out[8..10].copy_from_slice(&VERSION.to_be_bytes());
        out[10..].copy_from_slice(&self.0);
        out
    }

    pub fn verify(&self, bytes: &[u8]) -> WireResult<()> {
        if bytes.len() != HELLO_LEN {
            return Err(WireError("invalid Hello length"));
        }
        if bytes[..8] != MAGIC {
            return Err(WireError("invalid Hello magic"));
        }
        if bytes[8..10] != VERSION.to_be_bytes() {
            return Err(WireError("unsupported version"));
        }
        if bytes[10..] != self.0 {
            return Err(WireError("Worker SHA-256 mismatch"));
        }
        Ok(())
    }
}
