use std::{
    env,
    fs::{self, OpenOptions},
    io::{Read, Write, stdin, stdout},
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    process::exit,
};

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
fn worker(root: &Path, name: &str, failure: &str) {
    event(root, "exec");
    assert_eq!(
        name,
        format!(".\\com-forward-worker-{}.exe", "01".repeat(32))
    );
    assert!(root.join(&name[2..]).exists());
    if failure == "exec" {
        exit(127)
    }
    let mut hello = b"CFW\0\n\r\x1a\xff\0\x01".to_vec();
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
                    b"\0\x03\0\x04COM1\0\0\0\x04COM3\0\0\0\x04COM4\0\x03USB",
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
