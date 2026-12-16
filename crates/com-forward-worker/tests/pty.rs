use com_forward_protocol::{Code, Frame, HELLO_LEN, Hello, Message, PortInfo, Settings};
use com_forward_worker::{executable_hash, pipe, runtime};
use nix::{
    fcntl::OFlag,
    poll::{PollFd, PollFlags, poll},
    pty::{self, PtyMaster},
};
use std::{
    fs::OpenOptions,
    io::{self, Read, Write},
    os::fd::AsFd,
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Worker {
    child: Child,
    end: Instant,
}
impl Drop for Worker {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            self.child.kill().unwrap();
            self.child.wait().unwrap();
        }
    }
}

struct Timed<'a, T>(&'a mut T, Instant);
impl<T: Read + AsFd> Read for Timed<'_, T> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let mut fd = [PollFd::new(self.0.as_fd(), PollFlags::POLLIN)];
        let left = self.1.saturating_duration_since(Instant::now()).as_millis() as u16;
        if left == 0 || poll(&mut fd, left)? == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.0.read(b)
    }
}

fn open(name: &str) -> Message {
    Message::Open(Settings {
        port: name.into(),
        baud: 115200,
        bits: 8,
        parity: 0,
        stop: 1,
    })
}
fn millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

impl Worker {
    fn start(name: &str, timeout_ms: u32) -> Self {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--slave", name, &timeout_ms.to_string()]);
        Self::launch(cmd, executable_hash().unwrap())
    }
    fn launch(mut cmd: Command, hash: [u8; 32]) -> Self {
        let child = cmd
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut w = Self {
            child,
            end: Instant::now() + Duration::from_secs(10),
        };
        let mut hello = [0; HELLO_LEN];
        Timed(w.child.stdout.as_mut().unwrap(), w.end)
            .read_exact(&mut hello)
            .unwrap();
        Hello(hash).verify(&hello).unwrap();
        w
    }
    fn opened(name: &str, timeout_ms: u32) -> Self {
        let mut w = Self::start(name, timeout_ms);
        w.send(1, open(name));
        assert_eq!(
            w.read(),
            Frame {
                id: 1,
                message: Message::Opened
            }
        );
        w
    }
    fn send(&mut self, id: u32, message: Message) {
        let bytes = Frame { id, message }.encode().unwrap();
        pipe::send(self.child.stdin.as_mut().unwrap(), &bytes).unwrap();
    }
    fn read(&mut self) -> Frame {
        pipe::read_frame(&mut Timed(self.child.stdout.as_mut().unwrap(), self.end))
            .unwrap()
            .unwrap()
    }
    fn exit(mut self, code: i32) -> String {
        let mut diagnostics = String::new();
        Timed(self.child.stderr.as_mut().unwrap(), self.end)
            .read_to_string(&mut diagnostics)
            .unwrap();
        assert_eq!(
            self.child.wait().unwrap().code(),
            Some(code),
            "{diagnostics}"
        );
        if code == 0 {
            assert!(
                pipe::read_frame(self.child.stdout.as_mut().unwrap())
                    .unwrap()
                    .is_none()
            );
        }
        diagnostics
    }
    fn fault(&mut self, id: u32, code: Code) {
        let frame = self.read();
        assert_eq!(frame.id, id);
        assert!(
            matches!(&frame.message,Message::Fault(f) if f.code==code),
            "{frame:?}"
        );
    }
}

fn device() -> (PtyMaster, String) {
    let master = pty::posix_openpt(OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC).unwrap();
    pty::grantpt(&master).unwrap();
    pty::unlockpt(&master).unwrap();
    let name = pty::ptsname_r(&master).unwrap();
    (master, name)
}

fn released(name: &str) {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(name)
        .unwrap();
}

fn exchange() {
    let (mut master, name) = device();
    let mut list = Worker::start(&name, 5000);
    list.send(1, Message::List);
    assert_eq!(
        list.read(),
        Frame {
            id: 1,
            message: Message::Ports(vec![PortInfo {
                port: name.clone(),
                description: String::new()
            }])
        }
    );
    list.exit(0);
    let mut w = Worker::opened(&name, 5000);
    let mut second = Worker::start(&name, 5000);
    second.send(1, open(&name));
    second.fault(1, Code::PortBusy);
    second.exit(3);

    // 保持写操作在途，此时回显和心跳均应可达。
    let bytes = [0, 10, 13, 26, 255, 10, 126, 46].repeat(8192);
    let start = millis();
    w.send(2, Message::Write(bytes.clone()));
    let mut received = vec![0; bytes.len()];
    Timed(&mut master, w.end)
        .read_exact(&mut received[..8])
        .unwrap();
    master.write_all(&received[..6]).unwrap();
    master.write_all(&received[6..8]).unwrap();
    w.send(3, Message::Ping);
    let mut rx = vec![];
    let mut pong = false;
    while rx.len() < 8 || !pong {
        match w.read() {
            Frame {
                id: 0,
                message: Message::Rx { ts, data },
            } => {
                assert!((start..=millis()).contains(&ts));
                rx.extend(data);
            }
            Frame {
                id: 3,
                message: Message::Pong,
            } => pong = true,
            f => panic!("unexpected event: {f:?}"),
        }
    }
    assert_eq!(rx, bytes[..8]);
    let before_drain = millis();
    Timed(&mut master, w.end)
        .read_exact(&mut received[8..])
        .unwrap();
    assert_eq!(received, bytes);
    assert!(
        matches!(w.read(),Frame{id:2,message:Message::Written{ts,accepted:65536}} if (start..=before_drain).contains(&ts))
    );
    w.send(4, Message::Close);
    assert_eq!(
        w.read(),
        Frame {
            id: 4,
            message: Message::Closed
        }
    );
    released(&name);
    w.exit(0);
    let mut reopened = Worker::opened(&name, 3000);
    drop(reopened.child.stdin.take());
    reopened.exit(4);
    released(&name);
}

fn failures() {
    use sha2::{Digest, Sha256};
    let exe = env!("CARGO_BIN_EXE_com-forward-worker");
    let hash = Sha256::digest(std::fs::read(exe).unwrap());
    let mut production = Worker::launch(Command::new(exe), hash.into());
    production.send(1, Message::Pong);
    production.fault(0, Code::ProtocolError);
    production.exit(2);
    let (master, name) = device();
    let mut w = Worker::start(&name, 3000);
    w.send(1, open("/dev/ttyS0"));
    w.fault(1, Code::PortNotFound);
    w.exit(3);
    let mut bad = Worker::opened(&name, 3000);
    bad.send(1, Message::Ping);
    bad.fault(0, Code::ProtocolError);
    bad.exit(2);
    released(&name);
    let mut unplug = Worker::opened(&name, 3000);
    drop(master);
    unplug.fault(0, Code::SerialFailed);
    unplug.exit(3);
}

fn watchdog() {
    let (mut master, name) = device();
    let mut w = Worker::opened(&name, 500);
    w.send(2, Message::Write(vec![123; 65536]));
    let mut byte = [0; 1];
    Timed(&mut master, w.end).read_exact(&mut byte).unwrap();
    w.send(3, Message::Ping);
    assert_eq!(
        w.read(),
        Frame {
            id: 3,
            message: Message::Pong
        }
    );
    w.fault(0, Code::HeartbeatTimeout);
    w.exit(4);
    released(&name);

    let (mut master, name) = device();
    let mut w = Worker::opened(&name, 500);
    let mut count = 0;
    loop {
        if master.write_all(&[42]).is_err() {
            break;
        }
        match w.read().message {
            Message::Rx { .. } => count += 1,
            Message::Fault(f) => {
                assert_eq!(f.code, Code::HeartbeatTimeout);
                break;
            }
            _ => panic!("unexpected response"),
        }
    }
    assert!(count > 0);
    assert!(w.exit(4).contains("HeartbeatTimeout"));
    released(&name);
}

fn blocked_stdout() {
    let (mut master, name) = device();
    let w = Worker::opened(&name, 8000);
    use nix::fcntl::{FcntlArg, fcntl};
    fcntl(&master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).unwrap();
    let mut total = 0;
    loop {
        let mut fds = [
            PollFd::new(master.as_fd(), PollFlags::POLLOUT),
            PollFd::new(w.child.stderr.as_ref().unwrap().as_fd(), PollFlags::POLLIN),
        ];
        let left = w.end.saturating_duration_since(Instant::now()).as_millis() as u16;
        assert!(left > 0 && poll(&mut fds, left).unwrap() > 0);
        if !fds[1].revents().unwrap().is_empty()
            || !fds[0].revents().unwrap().contains(PollFlags::POLLOUT)
        {
            break;
        }
        match master.write(&[0x5a; 16384]) {
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => panic!("PTY: {e}"),
        }
        assert!(total < 4 * 1024 * 1024);
    }
    let diagnostics = w.exit(4);
    assert!(diagnostics.contains("ResourceLimit"), "{diagnostics}");
    released(&name);
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args.get(1).is_some_and(|s| s == "--slave") {
        let name = args[2].clone();
        name.strip_prefix("/dev/pts/")
            .unwrap()
            .parse::<u32>()
            .unwrap();
        let timeout = Duration::from_millis(args[3].parse().unwrap());
        std::process::exit(runtime::run(
            move || {
                Ok(vec![PortInfo {
                    port: name,
                    description: String::new(),
                }])
            },
            timeout,
        ));
    }
    for (name, test) in [
        ("exchange", exchange as fn()),
        ("failures", failures),
        ("watchdog", watchdog),
        ("blocked_stdout", blocked_stdout),
    ] {
        test();
        println!("PTY {name} ... ok");
    }
}
