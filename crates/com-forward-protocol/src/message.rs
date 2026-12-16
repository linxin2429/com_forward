use crate::{WireError, WireResult};

pub const MAX_DATA: usize = 65536;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortInfo {
    pub port: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub port: String,
    pub baud: u32,
    pub bits: u8,
    pub parity: u8,
    pub stop: u8,
}

impl Settings {
    pub fn validate(&self) -> WireResult<()> {
        if self.baud == 0
            || !(5..=8).contains(&self.bits)
            || self.parity > 2
            || !(1..=2).contains(&self.stop)
        {
            return Err(WireError("invalid serial settings"));
        }
        check_string(&self.port, 1, 255)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(u16)]
pub enum Code {
    PortNotFound = 1,
    PortBusy,
    PermissionDenied,
    SerialFailed,
    ProtocolError,
    ResourceLimit,
    HeartbeatTimeout,
}

impl TryFrom<u16> for Code {
    type Error = WireError;
    fn try_from(n: u16) -> WireResult<Self> {
        use Code::*;
        match n {
            1 => Ok(PortNotFound),
            2 => Ok(PortBusy),
            3 => Ok(PermissionDenied),
            4 => Ok(SerialFailed),
            5 => Ok(ProtocolError),
            6 => Ok(ResourceLimit),
            7 => Ok(HeartbeatTimeout),
            _ => Err(WireError("unknown fault code")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub code: Code,
    pub os_code: Option<i32>,
    pub accepted: u32,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    List,
    Ports(Vec<PortInfo>),
    Open(Settings),
    Opened,
    Write(Vec<u8>),
    Written { ts: i64, accepted: u32 },
    Close,
    Closed,
    Ping,
    Pong,
    Rx { ts: i64, data: Vec<u8> },
    Fault(Fault),
}

pub(crate) fn check_string(value: &str, min: usize, max: usize) -> WireResult<()> {
    if !(min..=max).contains(&value.len()) || value.contains('\0') {
        return Err(WireError("invalid string length or NUL"));
    }
    Ok(())
}

impl Message {
    pub fn is_request(&self) -> bool {
        matches!(
            self,
            Self::List | Self::Open(_) | Self::Write(_) | Self::Close | Self::Ping
        )
    }

    pub(crate) fn validate(&self, id: u32) -> WireResult<()> {
        use Message::*;
        if !matches!(self, Fault(_)) && (matches!(self, Rx { .. }) != (id == 0)) {
            return Err(WireError("invalid frame id"));
        }
        if let Written { ts, .. } | Rx { ts, .. } = self
            && !(-62_167_219_200_000..=253_402_300_799_999).contains(ts)
        {
            return Err(WireError("timestamp outside four digit year"));
        }
        match self {
            Open(settings) => settings.validate(),
            Write(data) | Rx { data, .. } if !(1..=MAX_DATA).contains(&data.len()) => {
                Err(WireError("invalid data length"))
            }
            Written { accepted, .. } if !(1..=MAX_DATA).contains(&(*accepted as usize)) => {
                Err(WireError("invalid write count"))
            }
            Fault(f) => {
                if f.os_code == Some(-1)
                    || f.accepted as usize > MAX_DATA
                    || (id == 0 && f.accepted != 0)
                {
                    return Err(WireError("invalid fault fields"));
                }
                check_string(&f.message, 0, 512)
            }
            _ => Ok(()),
        }
    }
}
