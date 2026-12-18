//! `com-forward console`：附着到会话的人工终端（0014 §4.3）。
//! 设备数据原样写到标准输出（或 --listen 的 TCP 连接），服务提示写到标准错误。
use crate::{
    config::{self, Paths},
    console::{
        CONTROL, END, From, HELLO, INPUT, NOTICE, READY, RX, SOCKET, TX, VERSION, read_frame_sync,
        write_frame_sync,
    },
    session::INPUT_MAX,
};
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, ValueEnum};
use serde_json::{Value, json};
use std::{
    io::{self, IsTerminal, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone, Copy, ValueEnum)]
pub enum Enter {
    Cr,
    Lf,
    Crlf,
}
#[derive(Clone, Copy, ValueEnum)]
pub enum Parity {
    None,
    Odd,
    Even,
}
#[derive(Clone, Copy, ValueEnum)]
pub enum LogMode {
    Text,
    Binary,
    Off,
}
#[derive(Clone, Copy, ValueEnum)]
pub enum Start {
    Tail,
    Base,
    End,
}
/// 附着到共享会话，实时查看设备输出并输入命令
#[derive(Args)]
pub struct Console {
    /// 会话 ID；省略且只有一个打开的会话时附着到它
    #[arg(conflicts_with_all = ["host", "port"])]
    session_id: Option<String>,
    /// 主机别名；端口已有会话时直接附着，否则打开端口
    #[arg(long, requires = "port")]
    host: Option<String>,
    /// 串口名，如 COM4 或 /dev/ttyUSB0
    #[arg(long, requires = "host")]
    port: Option<String>,
    /// 打开端口时的波特率，默认 115200
    #[arg(long, requires = "host")]
    baud_rate: Option<u32>,
    /// 打开端口时的数据位，默认 8
    #[arg(long, requires = "host")]
    data_bits: Option<u8>,
    /// 打开端口时的校验位，默认 none
    #[arg(long, requires = "host")]
    parity: Option<Parity>,
    /// 打开端口时的停止位，默认 1
    #[arg(long, requires = "host")]
    stop_bits: Option<u8>,
    /// 打开端口时的空闲释放分钟数，默认 30；控制台附着期间不会空闲释放
    #[arg(long, requires = "host")]
    idle_timeout_min: Option<u32>,
    /// 日志模式；涉及口令时请用 off，否则键盘输入会写入日志
    #[arg(long, requires = "host")]
    log_mode: Option<LogMode>,
    /// 只看不写
    #[arg(long)]
    read_only: bool,
    /// 回放起点：tail 为最近 4 KiB 的完整行，base 为缓冲区全部，end 为只看新数据
    #[arg(long, value_enum, default_value = "tail")]
    from: Start,
    /// 显示 Agent 发送内容
    #[arg(long)]
    show_tx: bool,
    /// Enter 键发送的行尾
    #[arg(long, value_enum, default_value = "cr")]
    enter: Enter,
    /// 转义键，形如 ^]（Ctrl-]）
    #[arg(long, default_value = "^]")]
    escape: String,
    /// 在回环地址监听一个 TCP 连接，供终端软件以 Raw 模式接入
    #[arg(long, value_name = "127.0.0.1:PORT")]
    listen: Option<SocketAddr>,
}
/// 退出码：0 用户断开，1 连接或附着失败，2 需要指定会话，3 会话结束。
pub fn run(paths: &Paths, args: Console) -> i32 {
    match attach(paths, args) {
        Ok(code) => code,
        Err(e) => {
            restore();
            eprintln!("com-forward console: {e:#}");
            1
        }
    }
}
fn escape_byte(s: &str) -> Result<u8> {
    let b = s.as_bytes();
    match b {
        [b'^', c] if (b'@'..=b'_').contains(&c.to_ascii_uppercase()) => {
            Ok(c.to_ascii_uppercase() & 0x1f)
        }
        _ => bail!("--escape 须为 ^ 加一个字符，如 ^] 或 ^A"),
    }
}
fn hello(args: &Console) -> Result<Value> {
    let from = match args.from {
        Start::Tail => From::Tail,
        Start::Base => From::Base,
        Start::End => From::End,
    };
    let mut v = json!({
        "version":VERSION,"read_only":args.read_only,
        "from":match from {From::Tail=>"tail",From::Base=>"base",From::End=>"end"}
    });
    if let Some(id) = &args.session_id {
        ensure!(crate::valid_id(id, "s_"), "会话 ID 格式错误");
        v["session_id"] = json!(id);
    }
    if let (Some(host), Some(port)) = (&args.host, &args.port) {
        let mut open = json!({"host":host,"port":port});
        let fields = [
            ("baud_rate", args.baud_rate.map(|v| json!(v))),
            ("data_bits", args.data_bits.map(|v| json!(v))),
            ("stop_bits", args.stop_bits.map(|v| json!(v))),
            ("idle_timeout_min", args.idle_timeout_min.map(|v| json!(v))),
            (
                "parity",
                args.parity.map(|p| {
                    json!(match p {
                        Parity::None => "none",
                        Parity::Odd => "odd",
                        Parity::Even => "even",
                    })
                }),
            ),
            (
                "log_mode",
                args.log_mode.map(|m| {
                    json!(match m {
                        LogMode::Text => "text",
                        LogMode::Binary => "binary",
                        LogMode::Off => "off",
                    })
                }),
            ),
        ];
        for (k, value) in fields {
            if let Some(value) = value {
                open[k] = value
            }
        }
        v["open"] = open;
    }
    Ok(v)
}
/// 设备数据和提示的去向。
struct Sink {
    data: Box<dyn Write + Send>,
    /// 提示是否也写入数据通道（TCP 桥接时）
    notices_in_data: bool,
    color: bool,
}
impl Sink {
    fn data(&mut self, bytes: &[u8]) {
        let _ = self.data.write_all(bytes);
        let _ = self.data.flush();
    }
    fn notice(&mut self, text: &str) {
        let line = if self.color {
            format!("\r\n\x1b[2;36m[com-forward] {text}\x1b[0m\r\n")
        } else {
            format!("\r\n[com-forward] {text}\r\n")
        };
        let mut err = io::stderr().lock();
        let _ = err.write_all(line.as_bytes());
        let _ = err.flush();
        if self.notices_in_data {
            self.data(format!("\r\n[com-forward] {text}\r\n").as_bytes())
        }
    }
}
fn connect(paths: &Paths) -> Result<UnixStream> {
    config::check(&paths.run, true).context("运行目录异常")?;
    let path = paths.run.join(SOCKET);
    UnixStream::connect(&path).with_context(|| {
        format!(
            "无法连接 {}，请检查 systemctl --user status com-forward.service",
            path.display()
        )
    })
}
fn error_text(e: &Value) -> String {
    let mut text = format!(
        "{} {}",
        e["code"].as_str().unwrap_or("UNKNOWN"),
        e["message"].as_str().unwrap_or("")
    );
    if let Some(d) = e.get("details").filter(|d| d.is_object()) {
        let mut d = d.clone();
        d.as_object_mut().unwrap().remove("sessions");
        if d.as_object().is_some_and(|o| !o.is_empty()) {
            text.push_str(&format!(" {d}"));
        }
    }
    text
}
/// 附着到已有会话时横幅中的归属说明：打开者、用途与最近的操作。
fn owner_note(session: &Value) -> String {
    let mut parts = vec![];
    if let Some(by) = session["opened_by"].as_str() {
        parts.push(format!("由 {by} 打开"));
    }
    if let Some(list) = session["purpose"].as_array() {
        let all: Vec<_> = list.iter().filter_map(Value::as_str).collect();
        parts.push(format!("用途：{}", all.join("；")));
    }
    if let (Some(op), Some(at)) = (
        session["last_operation"].as_str(),
        session["last_call_at"].as_str(),
    ) {
        parts.push(format!("最近操作 {op}（{at}）"));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("{}。", parts.join("，"))
}
fn attach(paths: &Paths, args: Console) -> Result<i32> {
    let escape = escape_byte(&args.escape)?;
    if let Some(addr) = args.listen {
        ensure!(addr.ip().is_loopback(), "--listen 只能使用回环地址");
    }
    // 标准输入不是终端且没有 TCP 桥接时只读，不读取标准输入
    let interactive = args.listen.is_some() || io::stdin().is_terminal();
    let mut hello = hello(&args)?;
    hello["read_only"] = json!(args.read_only || !interactive);
    let mut socket = connect(paths)?;
    write_frame_sync(&mut socket, HELLO, &serde_json::to_vec(&hello)?)?;
    let (kind, payload) = read_frame_sync(&mut socket)?.context("服务在附着前关闭了连接")?;
    let v: Value = serde_json::from_slice(&payload).context("服务响应格式错误")?;
    match kind {
        READY => {}
        END => {
            if let Some(sessions) = v["details"]["sessions"].as_array() {
                eprintln!("{}", v["message"].as_str().unwrap_or(""));
                if sessions.is_empty() {
                    eprintln!("当前没有会话。用 --host 和 --port 打开端口。");
                }
                for s in sessions {
                    eprintln!(
                        "{}\t{}\t{}\t{}",
                        s["session_id"].as_str().unwrap_or(""),
                        s["host"].as_str().unwrap_or(""),
                        s["port"].as_str().unwrap_or(""),
                        s["state"].as_str().unwrap_or("")
                    );
                }
                return Ok(2);
            }
            bail!("{}", error_text(&v));
        }
        _ => bail!("服务响应类型错误"),
    }
    let session = &v["session"];
    let id = session["session_id"].as_str().unwrap_or("").to_owned();
    let idle = v["idle_timeout_min"].as_u64().unwrap_or(0);
    let console_id = v["console"].as_u64().unwrap_or(0);

    // 数据来源与去向：TCP 桥接时都走该连接，否则为标准输入输出
    let (input, data, tty_in): (Box<dyn Read + Send>, Box<dyn Write + Send>, bool) = match args
        .listen
    {
        Some(addr) => {
            let listener = TcpListener::bind(addr).with_context(|| format!("无法监听 {addr}"))?;
            eprintln!(
                "[com-forward] 已附着会话 {id}，等待一个 TCP 连接 {}。回环端口对本机所有用户可见，连接后不再接受其他连接。",
                listener.local_addr()?
            );
            let (stream, peer) = listener.accept()?;
            drop(listener);
            eprintln!("[com-forward] 已接受 {peer}");
            let reader: TcpStream = stream.try_clone()?;
            (Box::new(reader), Box::new(stream), false)
        }
        None => (
            Box::new(io::stdin()),
            Box::new(io::stdout()),
            io::stdin().is_terminal(),
        ),
    };
    let read_only = Arc::new(AtomicBool::new(args.read_only || !interactive));
    let color = args.listen.is_none() && io::stderr().is_terminal();
    let sink = Arc::new(Mutex::new(Sink {
        data,
        notices_in_data: args.listen.is_some(),
        color,
    }));
    if tty_in {
        raw()?;
    }
    {
        let mut s = sink.lock().unwrap();
        let mut banner = format!(
            "已附着会话 {id}（{} {}，{} 波特）。控制台 #{console_id}，转义键 {} 后按 ? 查看帮助。",
            session["host"].as_str().unwrap_or(""),
            session["port"].as_str().unwrap_or(""),
            session["baud_rate"]
                .as_u64()
                .map_or("?".into(), |b| b.to_string()),
            args.escape
        );
        if v["existing"] == false {
            banner.push_str("本控制台打开了该端口。");
        } else {
            banner.push_str(&owner_note(session));
        }
        if let Some(path) = session["log_path"].as_str() {
            banner.push_str(&format!("键盘输入会写入日志 {path}。"));
        }
        if read_only.load(Ordering::Relaxed) {
            banner.push_str("只读模式。");
        }
        if session["control"] == "takeover" {
            banner.push_str("该会话已由其他控制台接管。");
        }
        s.notice(&banner);
    }
    let show_tx = Arc::new(AtomicBool::new(args.show_tx));
    let holding = Arc::new(AtomicBool::new(false));
    let writer = Arc::new(Mutex::new(socket.try_clone()?));
    // 接收线程：把服务帧转成输出；会话结束时退出进程
    {
        let sink = sink.clone();
        let show_tx = show_tx.clone();
        let holding = holding.clone();
        let read_only = read_only.clone();
        let mut socket = socket.try_clone()?;
        let id = id.clone();
        std::thread::spawn(move || {
            let code = receive(&mut socket, &sink, &show_tx, &holding, &read_only, &id);
            if DETACHING.load(Ordering::SeqCst) {
                // 用户主动断开，由主线程收尾并退出
                loop {
                    std::thread::park()
                }
            }
            restore();
            std::process::exit(code)
        });
    }
    if !interactive {
        // 只读管道模式：等待接收线程结束进程
        loop {
            std::thread::park();
        }
    }
    let code = keyboard(
        input, escape, args.enter, &writer, &sink, &show_tx, &holding, &read_only,
    )?;
    DETACHING.store(true, Ordering::SeqCst);
    let _ = socket.shutdown(std::net::Shutdown::Both);
    restore();
    if code == 0 {
        eprintln!(
            "[com-forward] 已断开控制台。会话 {id} 仍在运行：没有控制台附着且无调用 {idle} 分钟后释放，立即释放用 com-forward session close {id}。"
        );
    }
    Ok(code)
}
fn printable(head: &[u8]) -> String {
    head.iter()
        .flat_map(|b| std::ascii::escape_default(*b))
        .map(char::from)
        .collect()
}
fn receive(
    socket: &mut UnixStream,
    sink: &Mutex<Sink>,
    show_tx: &AtomicBool,
    holding: &AtomicBool,
    read_only: &AtomicBool,
    id: &str,
) -> i32 {
    loop {
        let (kind, payload) = match read_frame_sync(socket) {
            Ok(Some(f)) => f,
            Ok(None) | Err(_) => {
                if !DETACHING.load(Ordering::SeqCst) {
                    sink.lock().unwrap().notice("与服务的连接已断开");
                }
                return 1;
            }
        };
        let mut s = sink.lock().unwrap();
        if kind == RX && payload.len() >= 8 {
            s.data(&payload[8..]);
            continue;
        }
        let v: Value = serde_json::from_slice(&payload).unwrap_or(Value::Null);
        match kind {
            TX => {
                if v["self"] == true {
                    continue;
                }
                let who = if v["by"] == "agent" {
                    "Agent".to_string()
                } else {
                    format!("控制台 #{}", v["console"])
                };
                let total = v["total"].as_u64().unwrap_or(0);
                if show_tx.load(Ordering::Relaxed) {
                    let head = hex::decode(v["head"].as_str().unwrap_or("")).unwrap_or_default();
                    let more = if (head.len() as u64) < total {
                        "…"
                    } else {
                        ""
                    };
                    s.notice(&format!(
                        "{who} 发送 {total} 字节：\"{}\"{more}",
                        printable(&head)
                    ));
                } else {
                    s.notice(&format!("{who} 发送 {total} 字节"));
                }
            }
            NOTICE => {
                let text = match v["kind"].as_str() {
                    Some("lost") => format!("显示落后，丢失 {} 字节", v["bytes"]),
                    Some("lagged") => format!("省略 {} 条发送记录", v["events"]),
                    Some("control") => {
                        holding.store(v["self"] == true, Ordering::Relaxed);
                        match v["takeover"].as_u64() {
                            Some(_) if v["self"] == true => {
                                "已接管：Agent 的写入和关闭会被拒绝".to_string()
                            }
                            Some(n) => format!("控制台 #{n} 已接管该会话"),
                            None => format!("当前无接管，{} 个控制台附着", v["consoles"]),
                        }
                    }
                    Some("blocked") => {
                        let cause = match v["cause"].as_str() {
                            Some("typing") => "你正在输入",
                            Some("takeover") => "会话已被接管",
                            _ => "控制台仍附着",
                        };
                        format!(
                            "Agent 的 {} 被拒绝：{cause}",
                            v["op"].as_str().unwrap_or("")
                        )
                    }
                    Some("mode") => {
                        let ro = v["read_only"] == true;
                        read_only.store(ro, Ordering::Relaxed);
                        if ro { "只读模式" } else { "可写模式" }.to_string()
                    }
                    Some("rejected") => format!("未发送：{}", error_text(&v["error"])),
                    _ => continue,
                };
                s.notice(&text);
            }
            END => {
                let reason = if v.is_null() {
                    "会话已结束".to_string()
                } else {
                    error_text(&v)
                };
                s.notice(&format!("会话 {id} 已结束：{reason}"));
                return 3;
            }
            _ => {
                s.notice("服务帧类型错误");
                return 1;
            }
        }
    }
}
const HELP: &str = "转义键后：q 断开附着，t 接管或释放，w 切换只读，x 切换显示 Agent 发送内容，? 帮助，再按一次转义键发送它本身";
#[allow(clippy::too_many_arguments)]
fn keyboard(
    mut input: Box<dyn Read + Send>,
    escape: u8,
    enter: Enter,
    writer: &Mutex<UnixStream>,
    sink: &Mutex<Sink>,
    show_tx: &AtomicBool,
    holding: &AtomicBool,
    read_only: &AtomicBool,
) -> Result<i32> {
    let mut buf = [0; INPUT_MAX / 2];
    let mut escaped = false;
    let mut warned = false;
    let send = |kind: u8, payload: &[u8]| -> Result<()> {
        write_frame_sync(&mut *writer.lock().unwrap(), kind, payload).context("发送到服务失败")
    };
    // 发出已缓冲的输入；只读时丢弃并提示一次
    let mut flush = |out: &mut Vec<u8>| -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        if read_only.load(Ordering::Relaxed) {
            if !warned {
                warned = true;
                sink.lock()
                    .unwrap()
                    .notice("只读模式，输入未发送。转义键后按 w 切换为可写");
            }
        } else {
            send(INPUT, out)?;
        }
        out.clear();
        Ok(())
    };
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => return Ok(0),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        // Enter 映射最多使长度翻倍，块长不超过 INPUT_MAX
        let mut out = Vec::with_capacity(n * 2);
        for &b in &buf[..n] {
            if escaped {
                escaped = false;
                match b {
                    b'q' | b'Q' | b'.' => return Ok(0),
                    b't' | b'T' => {
                        let op = if holding.load(Ordering::Relaxed) {
                            "release"
                        } else {
                            "takeover"
                        };
                        send(CONTROL, json!({"op":op}).to_string().as_bytes())?
                    }
                    b'w' | b'W' => {
                        let op = if read_only.load(Ordering::Relaxed) {
                            "writable"
                        } else {
                            "read_only"
                        };
                        send(CONTROL, json!({"op":op}).to_string().as_bytes())?
                    }
                    b'x' | b'X' => {
                        let on = !show_tx.fetch_xor(true, Ordering::Relaxed);
                        sink.lock().unwrap().notice(if on {
                            "显示 Agent 发送内容"
                        } else {
                            "只显示 Agent 发送字节数"
                        });
                    }
                    _ if b == escape => out.push(b),
                    _ => sink.lock().unwrap().notice(HELP),
                }
                continue;
            }
            if b == escape {
                // 先发出转义键之前的输入，保持与控制命令的先后顺序
                flush(&mut out)?;
                escaped = true;
                continue;
            }
            match (b, enter) {
                (b'\r', Enter::Lf) => out.push(b'\n'),
                (b'\r', Enter::Crlf) => out.extend(b"\r\n"),
                _ => out.push(b),
            }
        }
        flush(&mut out)?;
    }
}

/// 用户主动断开后，接收线程不再报告连接断开或自行退出。
static DETACHING: AtomicBool = AtomicBool::new(false);
/// 进入 raw 模式前的终端设置，退出、信号和 panic 时恢复。
static SAVED: OnceLock<libc::termios> = OnceLock::new();
fn restore() {
    if let Some(t) = SAVED.get() {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, t) };
    }
}
extern "C" fn on_signal(sig: libc::c_int) {
    // tcsetattr 与 _exit 都是异步信号安全的
    if let Some(t) = SAVED.get() {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, t) };
    }
    unsafe { libc::_exit(128 + sig) };
}
fn raw() -> Result<()> {
    let mut t = std::mem::MaybeUninit::<libc::termios>::uninit();
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, t.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).context("读取终端设置失败");
    }
    let original = unsafe { t.assume_init() };
    let _ = SAVED.set(original);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        previous(info)
    }));
    for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
        unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
    }
    let mut raw = original;
    unsafe { libc::cfmakeraw(&mut raw) };
    // 输出保留换行转换以外的设置：cfmakeraw 关闭 OPOST，设备的 \r\n 原样显示
    if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } != 0 {
        return Err(io::Error::last_os_error()).context("设置终端 raw 模式失败");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);
    impl Write for Buffer {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    fn sink(buffer: &Buffer) -> Mutex<Sink> {
        Mutex::new(Sink {
            data: Box::new(buffer.clone()),
            notices_in_data: false,
            color: false,
        })
    }
    fn frames(mut s: UnixStream) -> Vec<(u8, Vec<u8>)> {
        let mut out = vec![];
        while let Some(f) = read_frame_sync(&mut s).unwrap() {
            out.push(f)
        }
        out
    }

    #[test]
    fn owner_banner() {
        // REQ-10：附着横幅说明会话属于谁；没有记录时不加内容
        let s = json!({"opened_by":"cli","purpose":["复现 bug","抓日志"],"last_operation":"expect","last_call_at":"2026-12-18T08:00:00.000Z"});
        assert_eq!(
            owner_note(&s),
            "由 cli 打开，用途：复现 bug；抓日志，最近操作 expect（2026-12-18T08:00:00.000Z）。"
        );
        assert_eq!(owner_note(&json!({})), "");
    }
    #[test]
    fn escape_parsing() {
        assert_eq!(escape_byte("^]").unwrap(), 0x1d);
        assert_eq!(escape_byte("^a").unwrap(), 0x01);
        assert!(escape_byte("]").is_err() && escape_byte("^1").is_err());
    }
    #[test]
    fn keyboard_escapes_and_enter() {
        let (a, b) = UnixStream::pair().unwrap();
        let writer = Mutex::new(a);
        let out = Buffer::default();
        let (show, holding, ro) = (
            AtomicBool::new(false),
            AtomicBool::new(false),
            AtomicBool::new(false),
        );
        // 输入、转义 t、转义 x、两次转义发送 0x1d 本身、转义 q 断开；q 之后的字节不发送。
        // 转义键之前的输入先单独发出，保证与控制命令的先后顺序
        let keys = b"ls\r\x1dt\x1dx\x03\x1d\x1d\x1dqafter".to_vec();
        let code = keyboard(
            Box::new(io::Cursor::new(keys)),
            0x1d,
            Enter::Crlf,
            &writer,
            &sink(&out),
            &show,
            &holding,
            &ro,
        )
        .unwrap();
        assert_eq!(code, 0);
        assert!(show.load(Ordering::Relaxed));
        drop(writer);
        let got = frames(b);
        assert_eq!(
            got,
            [
                (INPUT, b"ls\r\n".to_vec()),
                (CONTROL, br#"{"op":"takeover"}"#.to_vec()),
                (INPUT, vec![0x03]),
                (INPUT, vec![0x1d]),
            ]
        );
    }
    #[test]
    fn keyboard_read_only_and_release() {
        let (a, b) = UnixStream::pair().unwrap();
        let writer = Mutex::new(a);
        let out = Buffer::default();
        let (show, holding, ro) = (
            AtomicBool::new(false),
            AtomicBool::new(true),
            AtomicBool::new(true),
        );
        let keys = b"abc\x1dt\x1dw".to_vec();
        let code = keyboard(
            Box::new(io::Cursor::new(keys)),
            0x1d,
            Enter::Cr,
            &writer,
            &sink(&out),
            &show,
            &holding,
            &ro,
        )
        .unwrap();
        assert_eq!(code, 0, "输入结束视为断开");
        drop(writer);
        assert_eq!(
            frames(b),
            [
                (CONTROL, br#"{"op":"release"}"#.to_vec()),
                (CONTROL, br#"{"op":"writable"}"#.to_vec()),
            ]
        );
        assert!(out.0.lock().unwrap().is_empty(), "提示不写入数据通道");
    }
    #[test]
    fn receive_frames_until_end() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let mut rx = 5u64.to_be_bytes().to_vec();
        rx.extend(b"hello\r\n");
        write_frame_sync(&mut a, RX, &rx).unwrap();
        let tx = json!({"by":"agent","total":2,"self":false,"head":"4154"});
        write_frame_sync(&mut a, TX, tx.to_string().as_bytes()).unwrap();
        let control = json!({"kind":"control","takeover":1,"consoles":1,"self":true});
        write_frame_sync(&mut a, NOTICE, control.to_string().as_bytes()).unwrap();
        let mode = json!({"kind":"mode","read_only":true});
        write_frame_sync(&mut a, NOTICE, mode.to_string().as_bytes()).unwrap();
        let end = json!({"code":"USER_CLOSED","message":"用户关闭"});
        write_frame_sync(&mut a, END, end.to_string().as_bytes()).unwrap();
        let out = Buffer::default();
        let (show, holding, ro) = (
            AtomicBool::new(true),
            AtomicBool::new(false),
            AtomicBool::new(false),
        );
        assert_eq!(receive(&mut b, &sink(&out), &show, &holding, &ro, "s_x"), 3);
        assert_eq!(&*out.0.lock().unwrap(), b"hello\r\n");
        assert!(holding.load(Ordering::Relaxed) && ro.load(Ordering::Relaxed));
        // 未收到 END 就断开时为连接失败
        drop(a);
        assert_eq!(receive(&mut b, &sink(&out), &show, &holding, &ro, "s_x"), 1);
    }
}
