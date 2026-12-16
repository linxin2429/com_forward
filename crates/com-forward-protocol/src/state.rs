use crate::{Frame, Message, WireError, WireResult};

#[derive(Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Initial,
    Listing(u32),
    Opening(u32),
    Open,
    Writing(u32, u32),
    Closing(u32),
    Done,
}

// 每个通道独立维护请求和确认。发生错误后调用方必须终止通道。
#[derive(Debug, Default)]
pub struct Sequence {
    last_id: u32,
    phase: Phase,
    pings: Vec<u32>,
}

impl Sequence {
    pub fn next_id(&self) -> WireResult<u32> {
        self.last_id
            .checked_add(1)
            .ok_or(WireError("request id exhausted"))
    }

    pub fn request(&mut self, frame: &Frame) -> WireResult<()> {
        use Phase::*;
        let id = frame.id;
        if id != self.next_id()? {
            return Err(WireError("unexpected request id"));
        }
        frame.message.validate(id)?;
        match (&self.phase, &frame.message) {
            (Initial, Message::List) => self.phase = Listing(id),
            (Initial, Message::Open(_)) => self.phase = Opening(id),
            (Open, Message::Write(data)) => self.phase = Writing(id, data.len() as u32),
            (Open, Message::Close) => self.phase = Closing(id),
            (Open | Writing(..), Message::Ping) if self.pings.len() < 3 => self.pings.push(id),
            _ => return Err(WireError("unexpected request")),
        }
        self.last_id = id;
        Ok(())
    }

    pub fn response(&mut self, frame: &Frame) -> WireResult<()> {
        use Phase::*;
        let id = frame.id;
        frame.message.validate(id)?;
        match (&self.phase, &frame.message) {
            (Done, _) => return Err(WireError("response after end")),
            (phase, Message::Fault(f)) => {
                let valid = match phase {
                    Writing(n, len) if *n == id => f.accepted <= *len,
                    Listing(n) | Opening(n) | Closing(n) if *n == id => f.accepted == 0,
                    _ => (id == 0 || self.pings.contains(&id)) && f.accepted == 0,
                };
                if !valid {
                    return Err(WireError("invalid fault association"));
                }
                self.phase = Done;
            }
            (Listing(n), Message::Ports(_)) if *n == id => self.phase = Done,
            (Opening(n), Message::Opened) if *n == id => self.phase = Open,
            (Writing(n, len), Message::Written { accepted, .. }) if *n == id && len == accepted => {
                self.phase = Open
            }
            (Closing(n), Message::Closed) if *n == id && self.pings.is_empty() => self.phase = Done,
            (Open | Writing(..) | Closing(_), Message::Rx { .. }) => {}
            (_, Message::Pong) => {
                let index = self
                    .pings
                    .iter()
                    .position(|p| *p == id)
                    .ok_or(WireError("unknown pong"))?;
                self.pings.remove(index);
            }
            _ => return Err(WireError("unexpected response")),
        }
        Ok(())
    }

    pub fn finished(&self) -> bool {
        self.phase == Phase::Done
    }
}
