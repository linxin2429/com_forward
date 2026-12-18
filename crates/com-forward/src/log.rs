use crate::{Error, Result, config, now, timestamp, valid_id};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

const META: u64 = 8192;
const WINDOW: Duration = Duration::from_millis(100);
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Text,
    Binary,
    Off,
}
fn failure(stage: &str, path: &Path, cause: impl std::fmt::Display) -> Error {
    Error::new("LOG_FAILED", "会话日志失败")
        .with(json!({"path":path,"stage":stage,"cause":cause.to_string()}))
}
fn encode(s: &str) -> String {
    let mut name = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_') {
            name.push(b as char)
        } else {
            name.push_str(&format!("%{b:02X}"))
        }
    }
    name
}
fn meta(dir: &Path, v: &Value) -> Result<()> {
    let data = serde_json::to_vec(v).unwrap();
    if data.len() > META as usize {
        return Err(failure("metadata", dir, "元数据超限"));
    }
    config::replace(&dir.join("session.json"), &data, &mut false)
        .map_err(|e| failure("metadata", dir, e))
}
fn new_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| failure("create", path, e))
}
struct Entry {
    size: u64,
    end: Option<(String, String)>,
}
#[derive(Default)]
struct Index {
    used: u64,
    entries: HashMap<PathBuf, Entry>,
}
pub struct Logs {
    root: PathBuf,
    index: Mutex<Index>,
    quota: u64,
    rotate: u64,
}

fn inspect(path: &Path) -> anyhow::Result<(Value, u64)> {
    config::check(path, true)?;
    let metadata = path.join("session.json");
    config::check(&metadata, false)?;
    anyhow::ensure!(metadata.metadata()?.len() <= META, "元数据超限");
    let v: Value = serde_json::from_reader(File::open(metadata)?)?;
    let field = |key: &str| {
        v[key]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("元数据字段无效 {key}"))
    };
    let id = field("session_id")?;
    let start = chrono::DateTime::parse_from_rfc3339(field("started_at")?)?;
    let name = format!("{}_{id}", start.format("%Y%m%dT%H%M%SZ"));
    anyhow::ensure!(
        valid_id(id, "s_")
            && path.ends_with(
                Path::new(&encode(field("host")?))
                    .join(encode(field("port")?))
                    .join(name)
            )
            && v.get("ended_at").is_some()
            && v["complete"].is_boolean(),
        "目录与元数据不匹配"
    );
    if !v["ended_at"].is_null() {
        chrono::DateTime::parse_from_rfc3339(field("ended_at")?)?;
    }
    let mut size = META;
    for item in fs::read_dir(path)? {
        let file = item?.path();
        let name = file.file_name().unwrap().to_string_lossy();
        anyhow::ensure!(
            matches!(&*name, "session.json" | "current.jsonl")
                || name
                    .strip_suffix(".jsonl")
                    .is_some_and(|n| n.len() == 6 && n.bytes().all(|b| b.is_ascii_digit())),
            "非受管文件"
        );
        config::check(&file, false)?;
        if name != "session.json" {
            size += file.metadata()?.len()
        }
    }
    Ok((v, size))
}
impl Logs {
    /// 当前总限额与已计入字节数。
    pub fn usage(&self) -> (u64, u64) {
        (self.quota, self.index.lock().unwrap().used)
    }
    pub fn recover(root: PathBuf, quota: u64) -> anyhow::Result<Self> {
        use anyhow::Context;
        config::directory(&root)?;
        let mut index = Index::default();
        for host in fs::read_dir(&root)? {
            let host = host?.path();
            config::check(&host, true)?;
            for port in fs::read_dir(host)? {
                let port = port?.path();
                config::check(&port, true)?;
                for session in fs::read_dir(port)? {
                    let path = session?.path();
                    let (mut v, size) = inspect(&path)
                        .with_context(|| format!("无法恢复日志 {}", path.display()))?;
                    if v["ended_at"].is_null() {
                        v["ended_at"] = json!(now());
                        v["complete"] = json!(false);
                        v["reason"] = json!(Error::new("SERVICE_INTERRUPTED", "服务中断"));
                        meta(&path, &v)?;
                    }
                    let end = Some((
                        v["ended_at"].as_str().unwrap().into(),
                        v["session_id"].as_str().unwrap().into(),
                    ));
                    index.used += size;
                    index.entries.insert(path, Entry { size, end });
                }
            }
        }
        Ok(Self {
            root,
            index: Mutex::new(index),
            quota,
            rotate: 50 << 20,
        })
    }
    fn reserve(&self, dir: &Path, n: u64) -> Result<()> {
        let mut state = self.index.lock().unwrap();
        while state.used + n > self.quota {
            let old = state
                .entries
                .iter()
                .filter_map(|(path, e)| e.end.as_ref().map(|key| (key, path)))
                .min()
                .map(|(_, path)| path.clone())
                .ok_or_else(|| failure("quota", dir, "活动日志已用满配额"))?;
            for parent in old.ancestors().skip(1).take(2) {
                config::check(parent, true).map_err(|e| failure("cleanup", parent, e))?;
            }
            let (v, size) = inspect(&old).map_err(|e| failure("cleanup", &old, e))?;
            if size != state.entries[&old].size || v["ended_at"].is_null() {
                return Err(failure("cleanup", &old, "日志被修改"));
            }
            fs::remove_dir_all(&old).map_err(|e| failure("cleanup", &old, e))?;
            state.used -= state.entries.remove(&old).unwrap().size;
        }
        state.used += n;
        state
            .entries
            .entry(dir.into())
            .or_insert(Entry { size: 0, end: None })
            .size += n;
        Ok(())
    }
    fn refund(&self, dir: &Path, n: u64) {
        let mut state = self.index.lock().unwrap();
        state.used -= n;
        let e = state.entries.get_mut(dir).unwrap();
        e.size -= n;
        if e.size == 0 {
            state.entries.remove(dir);
        }
    }
    pub async fn begin(self: &Arc<Self>, mut v: Value, mode: Mode) -> Result<Option<Sink>> {
        if mode == Mode::Off {
            return Ok(None);
        }
        let logs = self.clone();
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let mut dir = logs.root.clone();
            for key in ["host", "port"] {
                dir.push(encode(v[key].as_str().unwrap()));
                config::directory(&dir).map_err(|e| failure("create", &dir, e))?;
            }
            let started = chrono::Utc::now();
            v["started_at"] = json!(timestamp(started.timestamp_millis()));
            v["ended_at"] = Value::Null;
            v["reason"] = Value::Null;
            v["complete"] = json!(false);
            dir.push(format!(
                "{}_{}",
                started.format("%Y%m%dT%H%M%SZ"),
                v["session_id"].as_str().unwrap()
            ));
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .map_err(|e| failure("create", &dir, e))?;
            let path = dir.join("current.jsonl");
            let file = match logs
                .reserve(&dir, META)
                .and_then(|_| meta(&dir, &v))
                .and_then(|_| new_file(&path))
            {
                Ok(f) => f,
                Err(mut e) => {
                    if logs.index.lock().unwrap().entries.contains_key(&dir) {
                        logs.refund(&dir, META)
                    }
                    if let Err(cleanup) = fs::remove_dir_all(&dir) {
                        e.details["cleanup"] = json!(cleanup.to_string())
                    }
                    return Err(e);
                }
            };
            let writer = Writer {
                logs,
                dir,
                metadata: v,
                mode,
                file,
                seq: 0,
                size: 0,
                archive: 0,
                partial: vec![],
                ts: 0,
                batch: vec![],
            };
            Ok(Some(Sink::start(path, writer)))
        })
        .await
        .map_err(|e| failure("create", &root, e))?
    }
}
enum Kind {
    Rx,
    /// console 为 true 表示人工控制台的输入
    Tx {
        console: bool,
    },
    /// 服务端操作的起止标记，ts 为服务本机时间
    Mark(Value),
}
struct Event {
    kind: Kind,
    ts: i64,
    time: Instant,
    data: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}
pub struct Sink {
    pub path: PathBuf,
    // 会话与 drive 任务共用，finish 取走后队列关闭
    sender: Mutex<Option<mpsc::SyncSender<Event>>>,
    capacity: Arc<Semaphore>,
    reason: Arc<Mutex<Option<(Error, bool)>>>,
    pub done: watch::Receiver<Option<Result<()>>>,
}
impl Sink {
    fn start(path: PathBuf, mut writer: Writer) -> Self {
        let (sender, rx) = mpsc::sync_channel(1024);
        let (tx, done) = watch::channel(None);
        let reason = Arc::new(Mutex::new(None));
        let end = reason.clone();
        tokio::task::spawn_blocking(move || {
            let result = writer.consume(rx);
            let (reason, opened) = end
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| (Error::new("SERVICE_INTERRUPTED", "服务中断"), false));
            tx.send_replace(Some(writer.finish(reason, opened, result)));
        });
        Self {
            path,
            sender: Mutex::new(Some(sender)),
            capacity: Arc::new(Semaphore::new(1 << 20)),
            reason,
            done,
        }
    }
    fn send(&self, kind: Kind, ts: i64, data: Vec<u8>, weight: usize) -> Result<()> {
        let err = || {
            self.done
                .borrow()
                .clone()
                .and_then(Result::err)
                .unwrap_or_else(|| failure("queue", &self.path, "日志队列已满或已关闭"))
        };
        let permit = self
            .capacity
            .clone()
            .try_acquire_many_owned(weight as u32)
            .map_err(|_| err())?;
        self.sender
            .lock()
            .unwrap()
            .as_ref()
            .ok_or_else(err)?
            .try_send(Event {
                kind,
                ts,
                time: Instant::now(),
                data,
                _permit: permit,
            })
            .map_err(|_| err())
    }
    pub fn append(&self, tx: bool, ts: i64, data: Vec<u8>) -> Result<()> {
        let n = data.len();
        self.send(
            if tx {
                Kind::Tx { console: false }
            } else {
                Kind::Rx
            },
            ts,
            data,
            n,
        )
    }
    /// 已确认的写入；人工控制台的记录带 `"by":"console"`。
    pub fn append_tx(&self, console: bool, ts: i64, data: Vec<u8>) -> Result<()> {
        let n = data.len();
        self.send(Kind::Tx { console }, ts, data, n)
    }
    /// 写入 mark 记录，与 Rx、Tx 共用队列和配额。
    pub fn mark(&self, v: Value) -> Result<()> {
        let ts = chrono::Utc::now().timestamp_millis();
        self.send(Kind::Mark(v), ts, vec![], 256)
    }
    pub async fn finish(&self, reason: Error, opened: bool) -> Result<()> {
        *self.reason.lock().unwrap() = Some((reason, opened));
        self.sender.lock().unwrap().take();
        self.done
            .clone()
            .wait_for(Option::is_some)
            .await
            .map_err(|e| failure("flush", &self.path, e))?
            .clone()
            .unwrap()
    }
}
struct Writer {
    logs: Arc<Logs>,
    dir: PathBuf,
    metadata: Value,
    mode: Mode,
    file: File,
    seq: u64,
    size: u64,
    archive: u32,
    partial: Vec<u8>,
    ts: i64,
    batch: Vec<u8>,
}
impl Writer {
    fn consume(&mut self, rx: mpsc::Receiver<Event>) -> Result<()> {
        while let Ok(first) = rx.recv() {
            let deadline = first.time + WINDOW;
            self.event(first)?;
            while Instant::now() < deadline {
                let Ok(event) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                else {
                    break;
                };
                self.event(event)?;
            }
            self.segment()?;
            self.flush()?;
        }
        self.sync()
    }
    fn event(&mut self, event: Event) -> Result<()> {
        match event.kind {
            Kind::Mark(mut v) => {
                // 先写出已缓存的接收片段，mark 的 seq 才能反映先后
                self.segment()?;
                self.seq += 1;
                v["seq"] = json!(self.seq);
                v["ts"] = json!(timestamp(event.ts));
                v["dir"] = json!("mark");
                return self.record(&v);
            }
            Kind::Tx { console } => {
                return self.line(true, event.ts, &event.data, console);
            }
            Kind::Rx => {}
        }
        if self.mode == Mode::Binary {
            return self.line(false, event.ts, &event.data, false);
        }
        for chunk in event.data.split_inclusive(|b| *b == b'\n') {
            let mut rest = chunk;
            while !rest.is_empty() {
                if self.partial.is_empty() {
                    self.ts = event.ts
                }
                let n = rest.len().min(65536 - self.partial.len());
                self.partial.extend_from_slice(&rest[..n]);
                rest = &rest[n..];
                if self.partial.len() == 65536 {
                    let suffix = match std::str::from_utf8(&self.partial) {
                        Err(e) if e.error_len().is_none() => {
                            self.partial.split_off(e.valid_up_to())
                        }
                        _ => vec![],
                    };
                    self.segment()?;
                    self.partial = suffix;
                    self.ts = event.ts;
                }
            }
            if chunk.ends_with(b"\n") {
                self.segment()?
            }
        }
        Ok(())
    }
    fn segment(&mut self) -> Result<()> {
        if !self.partial.is_empty() {
            let data = std::mem::take(&mut self.partial);
            self.line(false, self.ts, &data, false)?
        }
        Ok(())
    }
    fn line(&mut self, tx: bool, ts: i64, bytes: &[u8], console: bool) -> Result<()> {
        self.seq += 1;
        let mut record = json!({"seq":self.seq,"ts":timestamp(ts),"dir":if tx{"tx"}else{"rx"}});
        if console {
            record["by"] = json!("console")
        }
        if self.mode == Mode::Text
            && let Ok(text) = std::str::from_utf8(bytes)
        {
            record["data"] = json!(text)
        } else {
            record["encoding"] = json!("base64");
            record["data"] = json!(STANDARD.encode(bytes))
        }
        self.record(&record)
    }
    fn record(&mut self, record: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(record).unwrap();
        line.push(b'\n');
        if self.size + self.batch.len() as u64 + line.len() as u64 > self.logs.rotate
            && self.size + self.batch.len() as u64 > 0
        {
            self.flush()?;
            self.sync()?;
            self.archive += 1;
            let current = self.dir.join("current.jsonl");
            let archive = self.dir.join(format!("{:06}.jsonl", self.archive));
            use rustix::fs::{CWD, RenameFlags, renameat_with};
            renameat_with(CWD, &current, CWD, archive, RenameFlags::NOREPLACE)
                .map_err(|e| failure("rotate", &self.dir, e))?;
            self.file = new_file(&current)?;
            self.size = 0;
        }
        self.batch.extend(line);
        if self.batch.len() >= 65536 {
            self.flush()?
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let n = self.batch.len() as u64;
        self.logs.reserve(&self.dir, n)?;
        if let Err(e) = self.file.write_all(&self.batch) {
            if let Ok(m) = self.file.metadata() {
                self.logs
                    .refund(&self.dir, (self.size + n).saturating_sub(m.len()))
            }
            return Err(failure("write", &self.dir, e));
        }
        self.size += n;
        self.batch.clear();
        self.file
            .flush()
            .map_err(|e| failure("flush", &self.dir, e))
    }
    fn sync(&self) -> Result<()> {
        self.file
            .sync_data()
            .map_err(|e| failure("flush", &self.dir, e))
    }
    fn finish(&mut self, reason: Error, opened: bool, mut result: Result<()>) -> Result<()> {
        if !opened && self.seq == 0 && result.is_ok() {
            fs::remove_dir_all(&self.dir).map_err(|e| failure("cleanup", &self.dir, e))?;
            self.logs.refund(&self.dir, META);
            return Ok(());
        }
        let end = now();
        self.metadata["ended_at"] = json!(end);
        self.metadata["complete"] = json!(
            result.is_ok() && reason.code != "LOG_FAILED" && reason.code != "SERVICE_INTERRUPTED"
        );
        self.metadata["reason"] = json!(result.as_ref().err().unwrap_or(&reason));
        if let Err(e) = meta(&self.dir, &self.metadata) {
            if let Err(previous) = &mut result {
                previous.details["metadata"] = json!(e)
            } else {
                result = Err(e)
            }
        } else {
            let id = self.metadata["session_id"].as_str().unwrap().to_owned();
            self.logs
                .index
                .lock()
                .unwrap()
                .entries
                .get_mut(&self.dir)
                .unwrap()
                .end = Some((end, id));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn metadata() -> Value {
        json!({"session_id":format!("s_{}",crate::random::<16>()),"host":"lab","port":"/dev/ttyS0","log_mode":"text","baud_rate":115200,"data_bits":8,"parity":"none","stop_bits":1})
    }
    fn reason() -> Error {
        Error::new("USER_CLOSED", "正常关闭")
    }
    #[tokio::test]
    async fn text_binary_rotation_and_recovery() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("logs");
        let mut logs = Logs::recover(path.clone(), 1 << 30).unwrap();
        logs.rotate = 100;
        let logs = Arc::new(logs);
        assert!(logs.begin(metadata(), Mode::Off).await.unwrap().is_none());
        assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
        let sink = logs.begin(metadata(), Mode::Text).await.unwrap().unwrap();
        let dir = sink.path.parent().unwrap().to_owned();
        assert!(dir.to_str().unwrap().contains("%2Fdev%2FttyS0"));
        sink.append(false, 1000, vec![0xe4, 0xb8]).unwrap();
        sink.append(false, 2000, vec![0xad, 13, 10, 0xff]).unwrap();
        sink.append(true, 500, b"hello\r\n".to_vec()).unwrap();
        sink.finish(reason(), true).await.unwrap();
        let records: Vec<Value> = ["000001.jsonl", "000002.jsonl", "current.jsonl"]
            .iter()
            .map(|name| {
                let path = dir.join(name);
                config::check(&path, false).unwrap();
                serde_json::from_reader(File::open(path).unwrap()).unwrap()
            })
            .collect();
        assert_eq!(
            records[0],
            json!({"data":"中\r\n","dir":"rx","seq":1,"ts":timestamp(1000)})
        );
        assert_eq!(
            records[1],
            json!({"data":"hello\r\n","dir":"tx","seq":2,"ts":timestamp(500)})
        );
        assert_eq!(
            records[2],
            json!({"data":"/w==","encoding":"base64","dir":"rx","seq":3,"ts":timestamp(2000)})
        );
        let (mut v, size) = inspect(&dir).unwrap();
        assert_eq!(v["complete"], true);
        v["ended_at"] = Value::Null;
        meta(&dir, &v).unwrap();
        let restored = Logs::recover(path, 1 << 30).unwrap();
        assert_eq!(restored.index.lock().unwrap().used, size);
        let (v, _) = inspect(&dir).unwrap();
        assert_eq!(v["complete"], false);
        assert_eq!(v["reason"]["code"], "SERVICE_INTERRUPTED");
    }
    #[tokio::test]
    async fn quota_and_queue() {
        let root = tempfile::tempdir().unwrap();
        let mut logs = Logs::recover(root.path().join("logs"), 1 << 30).unwrap();
        logs.quota = 2 * META;
        let logs = Arc::new(logs);
        let a = logs.begin(metadata(), Mode::Text).await.unwrap().unwrap();
        let b = logs.begin(metadata(), Mode::Text).await.unwrap().unwrap();
        let old = a.path.clone();
        assert_eq!(
            a.append(false, 0, vec![0; 1 + (1 << 20)])
                .unwrap_err()
                .details["stage"],
            "queue"
        );
        assert!(logs.begin(metadata(), Mode::Text).await.is_err());
        assert!(old.exists() && b.path.exists());
        a.finish(reason(), true).await.unwrap();
        b.append(false, 0, b"prompt".to_vec()).unwrap();
        let current = b.path.clone();
        b.finish(reason(), true).await.unwrap();
        assert!(current.exists() && !old.exists());
        assert_eq!(
            logs.index.lock().unwrap().used,
            META + current.metadata().unwrap().len()
        );
    }
}
