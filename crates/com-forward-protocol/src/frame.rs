use crate::{
    Code, Fault, MAX_LINKS, Message, PortInfo, Settings, Usb, WireError, WireResult,
    message::check_string,
};

pub const MAX_FRAME: usize = 1 << 20;
pub fn frame_len(prefix: [u8; 4]) -> WireResult<usize> {
    let n = u32::from_be_bytes(prefix) as usize;
    if !(5..=MAX_FRAME).contains(&n) {
        return Err(WireError("invalid frame length"));
    }
    Ok(n)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub id: u32,
    pub message: Message,
}

fn put_str(out: &mut Vec<u8>, value: &str, min: usize, max: usize) -> WireResult<()> {
    check_string(value, min, max)?;
    if out.len() + 2 + value.len() > MAX_FRAME + 4 {
        return Err(WireError("frame too large"));
    }
    out.extend((value.len() as u16).to_be_bytes());
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

impl Frame {
    pub fn encode(&self) -> WireResult<Vec<u8>> {
        self.message.validate(self.id)?;
        let mut bytes = vec![0; 5];
        bytes.extend(self.id.to_be_bytes());
        let kind = match &self.message {
            Message::List => 1,
            Message::Open(s) => {
                put_str(&mut bytes, &s.port, 1, 255)?;
                bytes.extend(s.baud.to_be_bytes());
                bytes.extend([s.bits, s.parity, s.stop]);
                2
            }
            Message::Write(data) => {
                bytes.extend_from_slice(data);
                3
            }
            Message::Close => 4,
            Message::Ping => 5,
            Message::Ports(ports) => {
                let count = u16::try_from(ports.len()).map_err(|_| WireError("too many ports"))?;
                bytes.extend(count.to_be_bytes());
                for p in ports {
                    put_str(&mut bytes, &p.port, 1, 255)?;
                    put_str(&mut bytes, &p.description, 0, 1024)?;
                    bytes.push(u8::from(p.usb.is_some()));
                    if let Some(u) = &p.usb {
                        bytes.extend(u.vid.to_be_bytes());
                        bytes.extend(u.pid.to_be_bytes());
                        for s in [&u.serial, &u.manufacturer, &u.product] {
                            put_str(&mut bytes, s, 0, 255)?;
                        }
                        bytes.push(u.interface.unwrap_or(0xff));
                    }
                    for links in [&p.by_id, &p.by_path] {
                        bytes.push(links.len() as u8);
                        for l in links {
                            put_str(&mut bytes, l, 1, 255)?;
                        }
                    }
                    put_str(&mut bytes, &p.location, 0, 255)?;
                }
                0x81
            }
            Message::Opened => 0x82,
            Message::Written { ts, accepted } => {
                bytes.extend(ts.to_be_bytes());
                bytes.extend(accepted.to_be_bytes());
                0x83
            }
            Message::Closed => 0x84,
            Message::Pong => 0x85,
            Message::Rx { ts, data } => {
                bytes.extend(ts.to_be_bytes());
                bytes.extend_from_slice(data);
                0x90
            }
            Message::Fault(f) => {
                bytes.extend((f.code as u16).to_be_bytes());
                bytes.extend(f.os_code.unwrap_or(-1).to_be_bytes());
                bytes.extend(f.accepted.to_be_bytes());
                put_str(&mut bytes, &f.message, 0, 512)?;
                0xff
            }
        };
        let size = (bytes.len() - 4) as u32;
        frame_len(size.to_be_bytes())?;
        bytes[..4].copy_from_slice(&size.to_be_bytes());
        bytes[4] = kind;
        Ok(bytes)
    }

    // 输入从 kind 开始，调用方已读完长度前缀。
    pub fn decode(body: &[u8]) -> WireResult<Self> {
        if !(5..=MAX_FRAME).contains(&body.len()) {
            return Err(WireError("invalid frame length"));
        }
        let mut r = Fields(body);
        let kind = r.byte()?;
        let id = u32::from_be_bytes(r.take()?);
        let message = match kind {
            1 => Message::List,
            2 => Message::Open(Settings {
                port: r.string(1, 255)?,
                baud: u32::from_be_bytes(r.take()?),
                bits: r.byte()?,
                parity: r.byte()?,
                stop: r.byte()?,
            }),
            3 => Message::Write(r.raw()?),
            4 => Message::Close,
            5 => Message::Ping,
            0x81 => {
                let count = u16::from_be_bytes(r.take()?);
                let mut ports = Vec::new();
                for _ in 0..count {
                    let port = r.string(1, 255)?;
                    let description = r.string(0, 1024)?;
                    let usb = match r.byte()? {
                        0 => None,
                        1 => Some(Usb {
                            vid: u16::from_be_bytes(r.take()?),
                            pid: u16::from_be_bytes(r.take()?),
                            serial: r.string(0, 255)?,
                            manufacturer: r.string(0, 255)?,
                            product: r.string(0, 255)?,
                            interface: Some(r.byte()?).filter(|n| *n != 0xff),
                        }),
                        _ => return Err(WireError("invalid port flags")),
                    };
                    let mut links = [vec![], vec![]];
                    for list in &mut links {
                        let n = r.byte()? as usize;
                        if n > MAX_LINKS {
                            return Err(WireError("too many port links"));
                        }
                        for _ in 0..n {
                            list.push(r.string(1, 255)?);
                        }
                    }
                    let [by_id, by_path] = links;
                    ports.push(PortInfo {
                        port,
                        description,
                        usb,
                        by_id,
                        by_path,
                        location: r.string(0, 255)?,
                    });
                }
                Message::Ports(ports)
            }
            0x82 => Message::Opened,
            0x83 => Message::Written {
                ts: i64::from_be_bytes(r.take()?),
                accepted: u32::from_be_bytes(r.take()?),
            },
            0x84 => Message::Closed,
            0x85 => Message::Pong,
            0x90 => Message::Rx {
                ts: i64::from_be_bytes(r.take()?),
                data: r.raw()?,
            },
            0xff => {
                let code = Code::try_from(u16::from_be_bytes(r.take()?))?;
                let os = i32::from_be_bytes(r.take()?);
                Message::Fault(Fault {
                    code,
                    os_code: (os != -1).then_some(os),
                    accepted: u32::from_be_bytes(r.take()?),
                    message: r.string(0, 512)?,
                })
            }
            _ => return Err(WireError("unknown frame kind")),
        };
        if !r.0.is_empty() {
            return Err(WireError("trailing bytes"));
        }
        message.validate(id)?;
        Ok(Self { id, message })
    }
}

struct Fields<'a>(&'a [u8]);
impl Fields<'_> {
    fn take<const N: usize>(&mut self) -> WireResult<[u8; N]> {
        let (head, tail) = self
            .0
            .split_first_chunk()
            .ok_or(WireError("truncated field"))?;
        self.0 = tail;
        Ok(*head)
    }
    fn byte(&mut self) -> WireResult<u8> {
        Ok(self.take::<1>()?[0])
    }
    fn string(&mut self, min: usize, max: usize) -> WireResult<String> {
        let n = u16::from_be_bytes(self.take()?) as usize;
        let (head, tail) = self
            .0
            .split_at_checked(n)
            .ok_or(WireError("truncated string"))?;
        let value = std::str::from_utf8(head).map_err(|_| WireError("invalid UTF-8"))?;
        check_string(value, min, max)?;
        self.0 = tail;
        Ok(value.to_owned())
    }
    fn raw(&mut self) -> WireResult<Vec<u8>> {
        if self.0.len() > crate::MAX_DATA {
            return Err(WireError("data too large"));
        }
        Ok(std::mem::take(&mut self.0).to_owned())
    }
}
