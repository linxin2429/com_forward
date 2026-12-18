use std::{
    env,
    fs::{self, OpenOptions},
    io::{Read, Write, stdin, stdout},
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    process::exit,
    sync::atomic::{AtomicU8, Ordering::SeqCst},
};

/// 模拟 U-Boot 自动启动倒数：0 未在倒数，1 倒数中，2 已被按键打断。
static AUTOBOOT: AtomicU8 = AtomicU8::new(0);

fn event(root: &Path, text: &str) {
    let mut out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("events"))
        .unwrap();
    out.write_all(format!("{text}\n").as_bytes()).unwrap();
}
fn send(kind: u8, id: u32, body: &[u8]) {
    let mut out = stdout().lock();
    out.write_all(&(body.len() as u32 + 5).to_be_bytes())
        .unwrap();
    out.write_all(&[kind]).unwrap();
    out.write_all(&id.to_be_bytes()).unwrap();
    out.write_all(body).unwrap();
    out.flush().unwrap();
}
/// 当前 Unix 毫秒，作为模拟 Worker 的 Rx 时间戳。
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}
fn rx(text: &[u8]) {
    for chunk in text.chunks(4096) {
        let mut data = now_ms().to_be_bytes().to_vec();
        data.extend_from_slice(chunk);
        send(0x90, 0, &data);
    }
}
/// 依次发送各段，每段之前等待指定毫秒，用于构造已知的到达间隔。
fn paced(parts: Vec<(u64, String)>) {
    std::thread::spawn(move || {
        for (ms, text) in parts {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            rx(text.as_bytes());
        }
    });
}
fn put(out: &mut Vec<u8>, s: &str) {
    out.extend((s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}
/// 协议 v2 的 Ports 正文。root/ports 存在时按行读取端口：
/// `端口|vid|pid|序列号|接口|产品|by-id|by-path|位置`，vid 为空表示非 USB；否则用 defaults。
fn ports(root: &Path, defaults: &[(&str, &str)]) -> Vec<u8> {
    let lines: Vec<Vec<String>> = match fs::read_to_string(root.join("ports")) {
        Ok(text) => text
            .lines()
            .map(|l| l.split('|').map(str::to_owned).collect())
            .collect(),
        Err(_) => defaults
            .iter()
            .map(|(port, product)| {
                let mut f = vec![port.to_string(), String::new(), String::new(), String::new()];
                f.extend([String::new(), product.to_string()]);
                f
            })
            .collect(),
    };
    let mut out = (lines.len() as u16).to_be_bytes().to_vec();
    for f in lines {
        let get = |i: usize| f.get(i).cloned().unwrap_or_default();
        put(&mut out, &get(0));
        put(&mut out, &get(5));
        if get(1).is_empty() {
            out.push(0);
        } else {
            out.push(1);
            out.extend(u16::from_str_radix(&get(1), 16).unwrap().to_be_bytes());
            out.extend(u16::from_str_radix(&get(2), 16).unwrap().to_be_bytes());
            put(&mut out, &get(3));
            put(&mut out, "Mock");
            put(&mut out, &get(5));
            out.push(get(4).parse().unwrap_or(0xff));
        }
        for i in [6, 7] {
            let links: Vec<String> = get(i).split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect();
            out.push(links.len() as u8);
            for l in links {
                put(&mut out, &l);
            }
        }
        put(&mut out, &get(8));
    }
    out
}
fn later(ms: u64, text: String) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(ms));
        rx(text.as_bytes());
    });
}
/// 模拟 BusyBox ash 控制台：回显输入行，按命令名产生输出、退出标记和提示符。
struct Shell {
    mode: String,
    line: Vec<u8>,
    prompt: String,
    hang: bool,
    cont: bool,
    calls: u32,
    httpd: bool,
    /// 倒数中收到按键时不确认并退出，模拟应答的确认丢失
    drop_key: bool,
}
impl Shell {
    fn new(mode: &str) -> Self {
        Self {
            mode: mode.into(),
            line: vec![],
            prompt: "root@dev:~# ".into(),
            hang: false,
            cont: false,
            calls: 0,
            httpd: true,
            drop_key: false,
        }
    }
    fn start(&self) {
        match self.mode.as_str() {
            "login" => rx(b"\r\nOpenWrt login: "),
            "password" => rx(b"Password: "),
            "bootloader" => rx(b"\r\n=> "),
            "ready" => rx(b"\r\nready>"),
            "silent" => {}
            "busy" => {
                std::thread::spawn(|| {
                    loop {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        rx(b"tick\r\n");
                    }
                });
            }
            "panic" => rx(format!("Kernel panic - not syncing: test\r\n{}", self.prompt).as_bytes()),
            _ => rx(format!("\r\nBusyBox v1.36.1\r\n{}", self.prompt).as_bytes()),
        }
    }
    /// 返回 false 表示模拟进程立即退出。
    fn input(&mut self, data: &[u8], ack: &mut dyn FnMut()) -> bool {
        let mut acked = false;
        for &b in data {
            // 倒数中的任意字节打断自动启动，停在 U-Boot 提示符
            if AUTOBOOT.compare_exchange(1, 2, SeqCst, SeqCst).is_ok() {
                if self.drop_key {
                    return false;
                }
                self.mode = "bootloader".into();
                rx(b"\r\n=> ");
                continue;
            }
            if b == 3 {
                self.hang = false;
                self.cont = false;
                self.line.clear();
                // 静默和持续输出的设备不响应中断
                if !matches!(self.mode.as_str(), "silent" | "busy") {
                    rx(format!("^C\r\n{}", self.prompt).as_bytes());
                }
                continue;
            }
            if self.hang {
                continue;
            }
            if b != b'\r' && b != b'\n' {
                self.line.push(b);
                continue;
            }
            let line = String::from_utf8_lossy(&std::mem::take(&mut self.line)).into_owned();
            if line.contains("drop") {
                return false;
            }
            if self.mode != "noecho" && !matches!(self.mode.as_str(), "silent" | "busy") {
                rx(format!("{line}\r\n").as_bytes());
            }
            if line.contains("die") {
                ack();
                return false;
            }
            if !acked {
                // 推迟确认，模拟写入已提交但确认未到
                if line.contains("slowack") {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
                ack();
                acked = true;
            }
            self.exec(&line);
        }
        if !acked {
            ack()
        }
        true
    }
    fn exec(&mut self, line: &str) {
        match self.mode.as_str() {
            "login" => return rx(b"\r\nOpenWrt login: "),
            "password" => return rx(b"Password: "),
            "bootloader" => return rx(b"=> "),
            "ready" => return rx(b"ready>"),
            "silent" | "busy" => return,
            _ => {}
        }
        if self.cont {
            if line.contains('\'') {
                self.cont = false;
                rx(self.prompt.as_bytes())
            } else {
                rx(b"> ")
            }
            return;
        }
        let (mut cmd, mut marker) = match line.find("; printf '\\n__CF_") {
            Some(i) => {
                let rest = &line[i + "; printf '\\n".len()..];
                (&line[..i], rest.split('=').next().map(str::to_owned))
            }
            None => (line, None),
        };
        if let Some(i) = cmd.find(" #") {
            cmd = &cmd[..i];
            marker = None;
        }
        if cmd.matches('\'').count() % 2 == 1 {
            self.cont = true;
            return rx(b"> ");
        }
        self.calls += 1;
        let words: Vec<&str> = cmd.split_whitespace().collect();
        let arg = |i: usize| words.get(i).copied().unwrap_or("");
        let num = |i: usize| arg(i).parse::<u64>().unwrap_or(0);
        let mut out = String::new();
        let mut code = 0;
        let mut delay = 0;
        match arg(0) {
            "" => return rx(self.prompt.as_bytes()),
            "true" | "bg" => {}
            "false" => code = 1,
            "echo" => out = format!("{}\r\n", words[1..].join(" ")),
            "printf" => out = arg(1).into(),
            "cd" => self.prompt = format!("root@dev:{}# ", arg(1)),
            "big" => {
                for i in 0..num(1) {
                    out.push_str(&format!("line {i:05}\r\n"))
                }
            }
            "slow" => {
                delay = num(1);
                out = format!("{}\r\n", words[2..].join(" "));
            }
            "hang" => {
                self.hang = true;
                return rx(b"hanging\r\n");
            }
            "tick" => {
                // tick <行数> <间隔毫秒>：立即输出 t0，之后每隔一段时间输出一行
                let mut parts = vec![(0, "t0\r\n".to_string())];
                for i in 1..num(1) {
                    parts.push((num(2), format!("t{i}\r\n")));
                }
                let tail = marker.map(|m| format!("\r\n{m}=0\r\n")).unwrap_or_default();
                parts.push((0, format!("{tail}{}", self.prompt)));
                return paced(parts);
            }
            "frag" => {
                // frag <间隔毫秒>：一行拆成两帧，间隔之后再输出下一行
                let tail = marker.map(|m| format!("\r\n{m}=0\r\n")).unwrap_or_default();
                return paced(vec![
                    (0, "hel".into()),
                    (num(1), "lo\r\n".into()),
                    (num(1), format!("world\r\n{tail}{}", self.prompt)),
                ]);
            }
            "oops" => out = "before\r\nInternal error: Oops: 17\r\nafter\r\n".into(),
            "noisy" => out = "a\r\n[   12.345] usb 1-1: new device\r\nb\r\n[   12.400] eth0: link up\r\n".into(),
            "two" => {
                // two <首段字节> <间隔毫秒> <次段字节> <次段开头文本>
                let first = "a".repeat(num(1) as usize);
                rx(format!("{first}\r\n").as_bytes());
                let second = format!("{}\r\n{}\r\n", arg(4), "b".repeat(num(3) as usize));
                let tail = marker.as_ref().map(|m| format!("\r\n{m}=0\r\n")).unwrap_or_default();
                return later(num(2), format!("{second}{tail}{}", self.prompt));
            }
            "reboot" => {
                let prompt = self.prompt.clone();
                let tail = marker.as_ref().map(|m| format!("\r\n{m}=0\r\n")).unwrap_or_default();
                rx(format!("{tail}{prompt}").as_bytes());
                later(300, "\r\nU-Boot 2020.01\r\n".into());
                later(600, "Starting kernel ...\r\n\r\nOpenWrt login: ".into());
                return;
            }
            "uboot" => {
                // uboot <秒数> [mute]：模拟重启进入 U-Boot 自动启动倒数，每秒刷新一次尾行；
                // 倒数中收到任意字节即停在 => 提示符（mute 时不确认并退出），倒数结束则启动系统回到 shell
                let secs = num(1);
                self.drop_key = arg(2) == "mute";
                AUTOBOOT.store(1, SeqCst);
                let prompt = self.prompt.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    rx(format!("\r\nU-Boot 2020.01\r\nHit any key to stop autoboot: {secs:2} ").as_bytes());
                    for n in (0..secs).rev() {
                        std::thread::sleep(std::time::Duration::from_millis(1000));
                        if AUTOBOOT.load(SeqCst) != 1 {
                            return;
                        }
                        rx(format!("\x08\x08\x08{n:2} ").as_bytes());
                    }
                    if AUTOBOOT.compare_exchange(1, 0, SeqCst, SeqCst).is_ok() {
                        rx(format!("\r\nStarting kernel ...\r\n\r\n{prompt}").as_bytes());
                    }
                });
                return;
            }
            "cat" if arg(1) == "/proc/version" => out = "Linux version 5.4.213 (test)\r\n".into(),
            "cat" if arg(1) == "/proc/uptime" => out = format!("{}.50 20.25\r\n", self.calls),
            "cat" if arg(1) == "/proc/meminfo" => {
                let avail = if self.httpd { 51200 } else { 40960 };
                out = format!("MemTotal:  249856 kB\r\nMemFree:  {} kB\r\nMemAvailable:  {avail} kB\r\n", 1000 + self.calls)
            }
            "ps" => {
                out = format!("  PID USER       VSZ STAT COMMAND\r\n    1 root      1234 S    /sbin/procd\r\n  {} root       900 S    sh\r\n", 100 + self.calls);
                if self.httpd {
                    out.push_str("  300 root      2000 S    httpd -f\r\n")
                }
            }
            "killall" => self.httpd = false,
            "lock" => {
                // 输出后进入登录状态，不再回到提示符
                self.mode = "login".into();
                let tail = marker.map(|m| format!("\r\n{m}=0\r\n")).unwrap_or_default();
                return rx(format!("bye\r\n{tail}\r\nOpenWrt login: ").as_bytes());
            }
            "uci" => out = "network.lan.proto='static'\r\nnetwork.wan.key='s3cr3t-v4lue'\r\n".into(),
            "huge" => out = format!("{}\r\n", "z".repeat(num(1) as usize)),
            "boom" => {
                code = 2;
                out = "boom failed\r\n".into()
            }
            other => {
                out = format!("sh: {other}: not found\r\n");
                code = 127
            }
        }
        let tail = marker.map(|m| format!("\r\n{m}={code}\r\n")).unwrap_or_default();
        let text = format!("{out}{tail}{}", self.prompt);
        if delay > 0 {
            later(delay, text)
        } else {
            rx(text.as_bytes())
        }
    }
}
fn worker(root: &Path, name: &str, failure: &str) {
    if let Some(mode) = failure.strip_prefix("shell") {
        return shell(root, name, mode.trim_start_matches(':'));
    }
    worker_plain(root, name, failure)
}
fn handshake(root: &Path, name: &str) {
    event(root, "exec");
    assert_eq!(
        name,
        format!(".\\com-forward-worker-{}.exe", "01".repeat(32))
    );
    let mut hello = b"CFW\0\n\r\x1a\xff\0\x02".to_vec();
    hello.extend([1; 32]);
    stdout().write_all(&hello).unwrap();
    stdout().flush().unwrap();
}
fn shell(root: &Path, name: &str, mode: &str) {
    handshake(root, name);
    let mut sh = Shell::new(mode);
    loop {
        let mut size = [0; 4];
        if stdin().read_exact(&mut size).is_err() {
            return;
        }
        let mut frame = vec![0; u32::from_be_bytes(size) as usize];
        stdin().read_exact(&mut frame).unwrap();
        let id = u32::from_be_bytes(frame[1..5].try_into().unwrap());
        match frame[0] {
            1 => {
                send(0x81, id, &ports(root, &[("COM4", "")]));
                return;
            }
            2 => {
                send(0x82, id, &[]);
                sh.start();
            }
            3 => {
                event(root, "write");
                let data = frame[5..].to_vec();
                fs::write(root.join("last_write"), &data).unwrap();
                // Written 的时间戳取写入前
                let mut ack = now_ms().to_be_bytes().to_vec();
                ack.extend((data.len() as u32).to_be_bytes());
                if !sh.input(&data, &mut || send(0x83, id, &ack)) {
                    return;
                }
            }
            4 => {
                send(0x84, id, &[]);
                return;
            }
            5 => send(0x85, id, &[]),
            _ => exit(2),
        }
    }
}
fn worker_plain(root: &Path, name: &str, failure: &str) {
    event(root, "exec");
    assert_eq!(
        name,
        format!(".\\com-forward-worker-{}.exe", "01".repeat(32))
    );
    assert!(root.join(&name[2..]).exists());
    if failure == "exec" {
        exit(127)
    }
    let mut hello = b"CFW\0\n\r\x1a\xff\0\x02".to_vec();
    hello.extend([1; 32]);
    if failure == "hello" {
        hello[0] = 0
    }
    if failure == "hash" {
        hello[41] = 0
    }
    stdout().write_all(&hello).unwrap();
    stdout().flush().unwrap();
    loop {
        let mut size = [0; 4];
        if stdin().read_exact(&mut size).is_err() {
            return;
        }
        let mut frame = vec![0; u32::from_be_bytes(size) as usize];
        stdin().read_exact(&mut frame).unwrap();
        let id = u32::from_be_bytes(frame[1..5].try_into().unwrap());
        match frame[0] {
            1 => {
                send(
                    0x81,
                    id,
                    &ports(root, &[("COM1", ""), ("COM3", ""), ("COM4", "USB")]),
                );
                return;
            }
            2 => {
                if failure == "denied" {
                    send(0xff, id, b"\0\x03\0\0\0\x05\0\0\0\0\0\0");
                    return;
                }
                send(0x82, id, &[]);
                send(0x90, 0, b"\0\0\0\0\0\0\0\0OK");
                if failure == "stream" {
                    std::thread::spawn(|| {
                        loop {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                            send(0x90, 0, &[0; 136]);
                        }
                    });
                }
            }
            3 => {
                event(root, "write");
                let mut data = vec![0; 8];
                data.extend_from_slice(&frame[5..]);
                send(0x90, 0, &data);
                if failure == "disconnect" {
                    return;
                }
                if failure == "blocked" {
                    continue;
                }
                let mut ack = vec![0; 8];
                ack.extend(((frame.len() - 5) as u32).to_be_bytes());
                if failure == "delayed_ack" {
                    let ready = root.join("ack");
                    std::thread::spawn(move || {
                        while !ready.exists() {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        send(0x83, id, &ack);
                    });
                } else {
                    send(0x83, id, &ack);
                }
            }
            4 => {
                send(0x84, id, &[]);
                return;
            }
            5 => {
                send(0x85, id, &[]);
                event(root, "ping");
            }
            _ => exit(2),
        }
    }
}
fn main() {
    let args: Vec<_> = env::args().collect();
    let has = |s: &str| args.iter().any(|v| v == s);
    let value = |s: &str| &args[args.iter().position(|a| a == s).unwrap() + 1];
    let root = Path::new(&args[0]).parent().unwrap();
    let failure = fs::read_to_string(root.join("failure")).unwrap_or_default();
    assert!(has("StrictHostKeyChecking=yes") && has("ClearAllForwardings=yes"));
    assert_eq!(value("-F"), "/dev/null");
    if has("-M") {
        assert!(has("-N") && has("-T") && !has("-f") && has("IdentityAgent=none"));
        event(root, "master");
        if failure == "delay" {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if failure == "auth" {
            eprintln!("Permission denied");
            exit(255)
        }
        let socket = value("-S");
        let listener = UnixListener::bind(socket).unwrap();
        for stream in listener.incoming() {
            let mut b = [0];
            stream.unwrap().read_exact(&mut b).unwrap();
            if b[0] == 1 {
                break;
            }
        }
        fs::remove_file(socket).unwrap();
        return;
    }
    assert!(has("ProxyCommand=false") && has("BatchMode=yes"));
    if has("-b") {
        assert!(has("User=\"test user\"") && value("-S") == &args[0]);
        let mut line = String::new();
        stdin().read_line(&mut line).unwrap();
        let words: Vec<_> = line.trim_start_matches('@').split_whitespace().collect();
        let stage = words[0];
        event(root, stage);
        if failure == stage {
            exit(1)
        }
        match stage {
            "ls" => {
                for entry in fs::read_dir(root).unwrap() {
                    println!("{}", entry.unwrap().file_name().to_string_lossy());
                }
            }
            "put" => {
                fs::copy(words[1], root.join(words[2])).unwrap();
            }
            "rename" => fs::rename(root.join(words[1]), root.join(words[2])).unwrap(),
            "rm" => fs::remove_file(root.join(words[1])).unwrap(),
            _ => exit(2),
        }
        return;
    }
    assert_eq!(value("-l"), "test user");
    if has("-O") {
        let action = value("-O");
        event(root, action);
        let mut sock = UnixStream::connect(value("-S")).unwrap();
        sock.write_all(&[u8::from(action == "exit")]).unwrap();
    } else {
        assert!(has("-T") && value("-e") == "none");
        worker(root, args.last().unwrap(), &failure)
    }
}
