//! 人工控制台（0014）：本机 Unix 套接字上的附着服务与帧编解码。
//! 控制台用私有游标读接收环，人工输入经会话的人工输入队列发送，不占操作许可。
use crate::{
    Error,
    session::{Ack, Attachment, BUDGET, Event, Open, Registry, Session, Source},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{Semaphore, broadcast::error::RecvError, mpsc, oneshot},
    task::JoinSet,
    time::{Instant, timeout},
};

// 客户端到服务
pub const HELLO: u8 = 1;
pub const INPUT: u8 = 2;
pub const CONTROL: u8 = 3;
// 服务到客户端
pub const READY: u8 = 0x81;
pub const RX: u8 = 0x82;
pub const TX: u8 = 0x83;
pub const NOTICE: u8 = 0x84;
pub const END: u8 = 0x85;

pub const VERSION: u32 = 1;
pub const SOCKET: &str = "console.sock";
/// 单帧载荷上限，超限或未知类型时关闭连接。
pub const MAX_FRAME: usize = 65536;
/// 每个 Rx 帧最多携带的接收字节数。
const RX_CHUNK: usize = 16384;
/// 全服务同时连接的控制台数上限。
const MAX_CONSOLES: usize = 8;
/// 附着时 tail 回放的最大字节数。
const TAIL: u64 = 4096;
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(kind);
    out.extend((payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}
/// 读取一帧；在帧边界遇到 EOF 返回 None，帧内截断视为错误。
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0; 5];
    if r.read(&mut head[..1]).await? == 0 {
        return Ok(None);
    }
    r.read_exact(&mut head[1..]).await?;
    let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
    if len > MAX_FRAME {
        return Err(invalid("控制台帧超过上限"));
    }
    let mut payload = vec![0; len];
    r.read_exact(&mut payload).await?;
    Ok(Some((head[0], payload)))
}
pub async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    kind: u8,
    payload: &[u8],
) -> io::Result<()> {
    w.write_all(&frame(kind, payload)).await
}
/// 同步版本，供 CLI 使用。
pub fn read_frame_sync<R: Read>(r: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0; 5];
    loop {
        match r.read(&mut head[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    r.read_exact(&mut head[1..])?;
    let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
    if len > MAX_FRAME {
        return Err(invalid("控制台帧超过上限"));
    }
    let mut payload = vec![0; len];
    r.read_exact(&mut payload)?;
    Ok(Some((head[0], payload)))
}
pub fn write_frame_sync<W: Write>(w: &mut W, kind: u8, payload: &[u8]) -> io::Result<()> {
    w.write_all(&frame(kind, payload))?;
    w.flush()
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum From {
    /// 最近 4 KiB，从其中第一个完整行开始
    #[default]
    Tail,
    /// 接收环内的全部历史
    Base,
    /// 只看新数据
    End,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    version: u32,
    session_id: Option<String>,
    open: Option<Open>,
    #[serde(default)]
    from: From,
    #[serde(default)]
    read_only: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    op: Op,
}
#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Op {
    Takeover,
    Release,
    ReadOnly,
    Writable,
}

/// 准备套接字路径：只删除旧的套接字文件，其他类型或符号链接拒绝。
fn prepare(path: &Path) -> anyhow::Result<()> {
    match path.symlink_metadata() {
        Ok(m) if m.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => anyhow::bail!("控制台套接字路径已被其他文件占用 {}", path.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}
/// 绑定控制台套接字，权限 0600。调用方须已持有服务单例锁。
pub fn bind(path: &Path) -> anyhow::Result<UnixListener> {
    prepare(path)?;
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}
/// 接受控制台连接直到服务停止。对端 uid 必须与服务相同。
pub async fn serve(r: Arc<Registry>, listener: UnixListener) {
    let slots = Arc::new(Semaphore::new(MAX_CONSOLES));
    let uid = unsafe { libc::geteuid() };
    loop {
        let stream = tokio::select! {
            _ = r.stopping.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(_) => {
                    // 文件描述符耗尽等暂时错误，稍后重试
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        if !stream.peer_cred().is_ok_and(|c| c.uid() == uid) {
            continue;
        }
        let r = r.clone();
        let slot = slots.clone().try_acquire_owned();
        tokio::spawn(async move {
            let mut stream = stream;
            match slot {
                Ok(_slot) => connection(r, stream).await,
                Err(_) => {
                    let e = Error::new("RESOURCE_LIMIT", "控制台连接数已达上限")
                        .with(json!({"resource":"consoles","limit":MAX_CONSOLES}));
                    let _ = write_frame(&mut stream, END, &json(&e)).await;
                }
            }
        });
    }
}
fn json(v: &impl serde::Serialize) -> Vec<u8> {
    serde_json::to_vec(v).unwrap()
}
fn notice(v: Value) -> Vec<u8> {
    json(&v)
}
async fn connection(r: Arc<Registry>, stream: UnixStream) {
    let (mut rd, mut wr) = stream.into_split();
    let result = async {
        let hello = match timeout(HELLO_TIMEOUT, read_frame(&mut rd)).await {
            Ok(Ok(Some((HELLO, payload)))) => payload,
            _ => return Err(Error::new("INVALID_ARGUMENT", "控制台握手无效").with(json!({"field":"hello"}))),
        };
        let hello: Hello = serde_json::from_slice(&hello).map_err(|_| Error::field("hello"))?;
        if hello.version != VERSION {
            return Err(Error::field("version"));
        }
        if r.stopping.is_cancelled() {
            return Err(Error::stage("SERVICE_STOPPING", "console", "服务正在停止"));
        }
        let (session, existing) = match (hello.session_id, hello.open) {
            (Some(_), Some(_)) => return Err(Error::field("open")),
            (Some(id), None) => (r.get(&id)?, true),
            (None, Some(open)) => {
                tokio::select! {
                    _ = r.stopping.cancelled() => return Err(Error::stage("SERVICE_STOPPING", "console", "服务正在停止")),
                    result = timeout(BUDGET, r.open_or_find(open, Instant::now() + BUDGET)) =>
                        result.map_err(|_| Error::timeout("channel"))??,
                }
            }
            (None, None) => match r.only_open() {
                Ok(s) => (s, true),
                Err(sessions) => {
                    return Err(Error::new(
                        "INVALID_ARGUMENT",
                        "请指定会话 ID，或用 --host 与 --port 打开端口",
                    )
                    .with(json!({"field":"session_id","sessions":sessions})));
                }
            },
        };
        Ok((session.attach()?, existing, hello.from, hello.read_only))
    }
    .await;
    let (att, existing, from, read_only) = match result {
        Ok(v) => v,
        Err(e) => {
            let _ = write_frame(&mut wr, END, &json(&e)).await;
            return;
        }
    };
    let _ = attached(Arc::new(att), existing, from, read_only, rd, wr).await;
}
/// 起始游标：tail 取最近 TAIL 字节内第一个换行之后，没有换行时从窗口起点开始。
fn start(att: &Attachment, from: From) -> u64 {
    let (base, end) = {
        let (base, _, end) = att.peek(0, 0);
        (base, end)
    };
    match from {
        From::Base => base,
        From::End => end,
        From::Tail => {
            let first = end.saturating_sub(TAIL).max(base);
            if first == base {
                return base;
            }
            let (s, data, _) = att.peek(first, TAIL as usize);
            match data.iter().position(|b| *b == b'\n') {
                Some(i) if i + 1 < data.len() => s + i as u64 + 1,
                _ => s,
            }
        }
    }
}
async fn attached(
    att: Arc<Attachment>,
    existing: bool,
    from: From,
    read_only: bool,
    mut rd: tokio::net::unix::OwnedReadHalf,
    mut wr: tokio::net::unix::OwnedWriteHalf,
) -> io::Result<()> {
    let session: &Arc<Session> = &att.session;
    // 先订阅再计算起点，避免漏掉之间的变化
    let mut changed = session.changed.subscribe();
    let mut events = session.subscribe();
    let mut finished = session.finished();
    let mut cursor = start(&att, from);
    let ready = json!({
        "console":att.id,"existing":existing,"cursor":cursor,
        "idle_timeout_min":session.idle_minutes(),"session":session.snapshot()
    });
    write_frame(&mut wr, READY, &json(&ready)).await?;
    let ro = Arc::new(AtomicBool::new(read_only));
    // 读取任务转来的拒绝通知与控制请求
    let (notices, mut rejected) = mpsc::channel::<Value>(16);
    let (controls, mut control_rx) = mpsc::channel::<Op>(4);
    // 人工输入的确认由主循环结算，会话结束时先报告未确认的输入再发 END
    let (acks, mut ack_rx) = mpsc::channel::<oneshot::Receiver<crate::Result<Ack>>>(16);
    let mut pending = JoinSet::new();
    // 读取任务处理人工输入：队列满时停止读取套接字，背压传回 CLI
    let reader = {
        let att = att.clone();
        let ro = ro.clone();
        tokio::spawn(async move {
            loop {
                match read_frame(&mut rd).await {
                    Ok(Some((INPUT, data))) => {
                        if ro.load(Ordering::Relaxed) {
                            let e = Error::new("CONSOLE_READ_ONLY", "只读模式，输入未发送");
                            let _ = notices.send(json!({"kind":"rejected","error":e})).await;
                            continue;
                        }
                        match att.input(data).await {
                            Ok(reply) => {
                                if acks.send(reply).await.is_err() {
                                    break;
                                }
                            }
                            Err(e) => {
                                let _ = notices.send(json!({"kind":"rejected","error":e})).await;
                            }
                        }
                    }
                    Ok(Some((CONTROL, data))) => match serde_json::from_slice::<Control>(&data) {
                        Ok(c) => {
                            if controls.send(c.op).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    },
                    // 未知帧、截断或 EOF 都结束连接
                    _ => break,
                }
            }
        })
    };
    let result = async {
        loop {
            // 把新增的接收数据发完；落后超过环容量时报告丢失字节
            loop {
                let (s, data, _) = att.peek(cursor, RX_CHUNK);
                if s > cursor {
                    write_frame(&mut wr, NOTICE, &notice(json!({"kind":"lost","bytes":s-cursor}))).await?;
                }
                cursor = s + data.len() as u64;
                if data.is_empty() {
                    break;
                }
                let mut payload = s.to_be_bytes().to_vec();
                payload.extend(data);
                write_frame(&mut wr, RX, &payload).await?;
            }
            if finished.borrow().is_some() {
                let (_, rest, _) = att.peek(cursor, 1);
                if rest.is_empty() {
                    // drive 结束前已答复全部在途和排队的写入，这里不会长时间等待
                    while let Ok(reply) = ack_rx.try_recv() {
                        pending.spawn(reply);
                    }
                    while let Some(done) = pending.join_next().await {
                        if let Ok(Ok(Err(e))) = done {
                            write_frame(&mut wr, NOTICE, &notice(json!({"kind":"rejected","error":e}))).await?;
                        }
                    }
                    while let Ok(v) = rejected.try_recv() {
                        write_frame(&mut wr, NOTICE, &notice(v)).await?;
                    }
                    let reason = session.snapshot()["reason"].clone();
                    write_frame(&mut wr, END, &json(&reason)).await?;
                    return Ok(());
                }
                continue;
            }
            tokio::select! {
                _ = changed.changed() => {}
                _ = finished.changed() => {}
                event = events.recv() => {
                    let v = match event {
                        Ok(Event::Tx { by, total, head }) => {
                            let (who, own) = match by {
                                Source::Agent => (json!({"by":"agent"}), false),
                                Source::Console(id) => (json!({"by":"console","console":id}), id == att.id),
                            };
                            let mut v = who;
                            v["total"] = json!(total);
                            v["self"] = json!(own);
                            v["head"] = json!(hex::encode(head));
                            write_frame(&mut wr, TX, &json(&v)).await?;
                            continue;
                        }
                        Ok(Event::Control { takeover, consoles }) => json!({
                            "kind":"control","takeover":takeover,"consoles":consoles,
                            "self":takeover == Some(att.id)
                        }),
                        Ok(Event::Blocked { op, cause }) => json!({"kind":"blocked","op":op,"cause":cause}),
                        Err(RecvError::Lagged(n)) => json!({"kind":"lagged","events":n}),
                        Err(RecvError::Closed) => continue,
                    };
                    write_frame(&mut wr, NOTICE, &notice(v)).await?;
                }
                Some(v) = rejected.recv() => write_frame(&mut wr, NOTICE, &notice(v)).await?,
                Some(reply) = ack_rx.recv() => {
                    pending.spawn(reply);
                }
                Some(done) = pending.join_next(), if !pending.is_empty() => {
                    if let Ok(Ok(Err(e))) = done {
                        write_frame(&mut wr, NOTICE, &notice(json!({"kind":"rejected","error":e}))).await?;
                    }
                }
                op = control_rx.recv() => {
                    let Some(op) = op else { return Ok(()) };
                    match op {
                        Op::Takeover => if let Err(other) = att.takeover() {
                            let mut e = Error::new("CONSOLE_CONTROL", "其他控制台已接管该会话")
                                .with(json!({"cause":"takeover"}));
                            e.details["console"] = json!(other);
                            write_frame(&mut wr, NOTICE, &notice(json!({"kind":"rejected","error":e}))).await?;
                        },
                        Op::Release => att.release(),
                        Op::ReadOnly | Op::Writable => {
                            let value = matches!(op, Op::ReadOnly);
                            ro.store(value, Ordering::Relaxed);
                            write_frame(&mut wr, NOTICE, &notice(json!({"kind":"mode","read_only":value}))).await?;
                        }
                    }
                }
            }
        }
    }
    .await;
    reader.abort();
    let _ = reader.await;
    result
}
