use crate::{
    executable_hash, pipe,
    ports::{self, PortResult, Stop, fault, io_fault},
};
use com_forward_protocol::{Code, Fault, Frame, Hello, Message, PortInfo, Sequence};
use std::{
    io::{self, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const WRITE_LIMIT: Duration = Duration::from_secs(50);
const GRACE: Duration = Duration::from_secs(1);
const QUEUE_BYTES: usize = 2 * 1024 * 1024;
const QUEUE_FRAMES: usize = 64;

enum Event {
    Input(Frame),
    Reply(Frame),
    Failed(u32, Fault),
    Disconnected,
}

type Events = SyncSender<Event>;

fn now() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

fn input(events: Events) {
    let mut pipe = io::stdin().lock();
    loop {
        let event = match pipe::read_frame(&mut pipe) {
            Ok(Some(frame)) => Event::Input(frame),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                ) =>
            {
                Event::Failed(0, fault(Code::ProtocolError, format!("stdin: {e}")))
            }
            _ => Event::Disconnected,
        };
        let done = !matches!(event, Event::Input(_));
        if events.send(event).is_err() || done {
            return;
        }
    }
}

struct Output {
    tx: SyncSender<Vec<u8>>,
    bytes: Arc<AtomicUsize>,
}

impl Output {
    fn start(events: Events) -> (Self, Receiver<io::Result<()>>) {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(QUEUE_FRAMES);
        let (done, finished) = mpsc::channel();
        let bytes = Arc::new(AtomicUsize::new(0));
        let pending = bytes.clone();
        thread::spawn(move || {
            let mut out = io::stdout().lock();
            for frame in rx {
                pending.fetch_sub(frame.len() - 9, Ordering::Relaxed);
                if let Err(e) = pipe::send(&mut out, &frame) {
                    let _ = done.send(Err(e));
                    let _ = events.send(Event::Disconnected);
                    return;
                }
            }
            let _ = done.send(Ok(()));
        });
        (Self { tx, bytes }, finished)
    }

    fn enqueue(&self, frame: &Frame) -> PortResult<()> {
        let bytes = frame
            .encode()
            .map_err(|e| fault(Code::ResourceLimit, e.0))?;
        let size = bytes.len() - 9;
        if self
            .bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n + size <= QUEUE_BYTES).then_some(n + size)
            })
            .is_err()
        {
            return Err(fault(Code::ResourceLimit, "stdout: byte capacity exceeded"));
        }
        if self.tx.try_send(bytes).is_err() {
            self.bytes.fetch_sub(size, Ordering::Relaxed);
            return Err(fault(
                Code::ResourceLimit,
                "stdout: frame queue unavailable",
            ));
        }
        Ok(())
    }
}

fn receive(mut port: ports::Port, events: Events, stop: Stop) {
    let mut buf = [0; 16384];
    while !stop.load(Ordering::Acquire) {
        let event = match port.read(&mut buf) {
            Ok(0) => Event::Failed(0, fault(Code::SerialFailed, "read: EOF")),
            Ok(n) => Event::Reply(Frame {
                id: 0,
                message: Message::Rx {
                    ts: now(),
                    data: buf[..n].to_vec(),
                },
            }),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => Event::Failed(0, io_fault("read", e)),
        };
        let failed = matches!(event, Event::Failed(..));
        if events.send(event).is_err() || failed {
            return;
        }
    }
}

fn transmit(port: &mut impl Write, data: &[u8]) -> PortResult<Message> {
    let mut accepted = 0;
    let ts = now();
    while accepted < data.len() {
        let e = match port.write(&data[accepted..]) {
            Ok(0) => io::ErrorKind::WriteZero.into(),
            Ok(n) => {
                accepted += n;
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => e,
        };
        return Err(Fault {
            accepted: accepted as u32,
            ..io_fault("write", e)
        });
    }
    Ok(Message::Written {
        ts,
        accepted: accepted as u32,
    })
}

fn business(
    requests: Receiver<Frame>,
    events: Events,
    stop: Stop,
    enumerate: impl FnOnce() -> PortResult<Vec<PortInfo>>,
) {
    let Ok(first) = requests.recv() else { return };
    let reply = |id, message| events.send(Event::Reply(Frame { id, message })).is_ok();
    let ports = match enumerate() {
        Ok(ports) => ports,
        Err(e) => {
            let _ = events.send(Event::Failed(first.id, e));
            return;
        }
    };
    let Message::Open(settings) = first.message else {
        reply(first.id, Message::Ports(ports));
        return;
    };
    if stop.load(Ordering::Acquire) {
        return;
    }
    let (reader, mut writer) = match ports::open(&settings, &ports, stop.clone()) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = events.send(Event::Failed(first.id, e));
            return;
        }
    };
    let (start, ready) = mpsc::channel();
    let rx_events = events.clone();
    let rx_stop = stop.clone();
    let task = thread::spawn(move || {
        if ready.recv().is_ok() {
            receive(reader, rx_events, rx_stop);
        }
    });
    if !reply(first.id, Message::Opened) || start.send(()).is_err() {
        return;
    }
    let mut close = None;
    for cmd in requests {
        if stop.load(Ordering::Acquire) {
            break;
        }
        match cmd.message {
            Message::Write(data) => match transmit(&mut writer, &data) {
                Ok(ack) => {
                    if !reply(cmd.id, ack) {
                        break;
                    }
                }
                Err(e) => {
                    let _ = events.send(Event::Failed(cmd.id, e));
                    break;
                }
            },
            Message::Close => {
                close = Some(cmd.id);
                break;
            }
            _ => unreachable!(),
        }
    }
    stop.store(true, Ordering::Release);
    let joined = task.join();
    drop(writer);
    if joined.is_err() {
        let _ = events.send(Event::Failed(
            0,
            fault(Code::ResourceLimit, "reader panicked"),
        ));
    } else if let Some(id) = close {
        reply(id, Message::Closed);
    }
}

fn status(code: Code) -> i32 {
    match code {
        Code::ProtocolError => 2,
        Code::ResourceLimit | Code::HeartbeatTimeout => 4,
        _ => 3,
    }
}

fn supervise(
    events: &Receiver<Event>,
    requests: &SyncSender<Frame>,
    out: &Output,
    timeout: Duration,
) -> Result<(), Event> {
    let mut seq = Sequence::default();
    let mut contact = Instant::now() + timeout;
    let mut writing = None;
    let protocol =
        |e: com_forward_protocol::WireError| Event::Failed(0, fault(Code::ProtocolError, e.0));
    while !seq.finished() {
        let deadline = writing.map_or(contact, |(_, limit)| contact.min(limit));
        let now = Instant::now();
        if now >= deadline {
            if let Some((id, limit)) = writing
                && now >= limit
            {
                return Err(Event::Failed(
                    id,
                    fault(Code::SerialFailed, "write: timeout"),
                ));
            }
            return Err(Event::Failed(
                0,
                fault(Code::HeartbeatTimeout, "heartbeat timeout"),
            ));
        }
        let frame = match events.recv_timeout(deadline - now) {
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => return Err(Event::Disconnected),
            Ok(Event::Input(frame)) => {
                seq.request(&frame).map_err(protocol)?;
                contact = Instant::now() + timeout;
                match frame.message {
                    Message::Ping => Frame {
                        id: frame.id,
                        message: Message::Pong,
                    },
                    _ => {
                        if matches!(frame.message, Message::Write(_)) {
                            writing = Some((frame.id, Instant::now() + WRITE_LIMIT));
                        }
                        if matches!(frame.message, Message::Close) {
                            contact = Instant::now() + GRACE;
                        }
                        requests.try_send(frame).map_err(|_| Event::Disconnected)?;
                        continue;
                    }
                }
            }
            Ok(Event::Reply(frame)) => frame,
            Ok(other) => return Err(other),
        };
        seq.response(&frame).map_err(protocol)?;
        if matches!(frame.message, Message::Written { .. }) {
            writing = None;
        }
        out.enqueue(&frame)
            .map_err(|e| Event::Failed(frame.id, e))?;
    }
    Ok(())
}

pub fn run(
    enumerate: impl FnOnce() -> PortResult<Vec<PortInfo>> + Send + 'static,
    timeout: Duration,
) -> i32 {
    let hash = match executable_hash() {
        Ok(hash) => hash,
        Err(e) => {
            eprintln!("hash: {e}");
            return 2;
        }
    };
    if let Err(e) = pipe::send(&mut io::stdout().lock(), &Hello(hash).encode()) {
        eprintln!("hello: {e}");
        return 4;
    }

    // 所有阻塞 I/O 都在独立线程。监护线程只做有界的事件处理和等待。
    let (tx, events) = mpsc::sync_channel(1);
    let (requests, rx) = mpsc::sync_channel(1);
    let (done, finished) = mpsc::channel();
    let (output, flushed) = Output::start(tx.clone());
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let business_tx = tx.clone();
    thread::spawn(move || {
        business(rx, business_tx, flag, enumerate);
        let _ = done.send(());
    });
    thread::spawn(move || input(tx));
    let result = supervise(&events, &requests, &output, timeout);
    let deadline = Instant::now() + GRACE;
    stop.store(true, Ordering::Release);
    drop(requests);
    drop(events);
    let code = match result {
        Ok(()) => 0,
        Err(Event::Failed(id, f)) => {
            let code = status(f.code);
            eprintln!("worker: {:?}: {}", f.code, f.message);
            if let Err(e) = output.enqueue(&Frame {
                id,
                message: Message::Fault(f),
            }) {
                eprintln!("fault: {}", e.message);
            }
            code
        }
        Err(_) => {
            eprintln!("worker: pipe disconnected");
            4
        }
    };
    drop(output);
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let released = finished.recv_timeout(remaining()).is_ok();
    let sent = matches!(flushed.recv_timeout(remaining()), Ok(Ok(())));
    if !released || !sent {
        eprintln!("worker: incomplete shutdown (device={released}, stdout={sent})");
        if code == 0 {
            return 4;
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_limits() {
        for (size, count) in [(1, QUEUE_FRAMES), (65536, QUEUE_BYTES / 65536)] {
            let (tx, _rx) = mpsc::sync_channel(QUEUE_FRAMES);
            let out = Output {
                tx,
                bytes: Arc::new(AtomicUsize::new(0)),
            };
            let frame = Frame {
                id: 1,
                message: Message::Write(vec![0; size]),
            };
            for _ in 0..count {
                out.enqueue(&frame).unwrap();
            }
            assert_eq!(out.enqueue(&frame).unwrap_err().code, Code::ResourceLimit);
            assert_eq!(out.bytes.load(Ordering::Relaxed), count * size);
        }
    }

    struct Short(Vec<u8>);
    impl Write for Short {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.0.len() == 2 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            self.0.push(bytes[0]);
            Ok(1)
        }
        fn flush(&mut self) -> io::Result<()> {
            panic!()
        }
    }
    #[test]
    fn short_write() {
        let mut writer = Short(vec![]);
        assert_eq!(transmit(&mut writer, b"abc").unwrap_err().accepted, 2);
        assert_eq!(writer.0, b"ab");
    }
}
