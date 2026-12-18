use crate::{
    Error, Result,
    channel::{read_frame, write_frame},
    config::{Host, Paths, Platform},
    device::{self, Device},
    exec::{Observed, Waiting},
    log::{Logs, Mode, Sink},
    now, profile, random,
    rx::{Encoding, Query, Ring, Wait},
    snapshot::Memory,
    ssh::{Channel, Pool},
    valid_id,
};
use com_forward_protocol::{
    CALL_BUDGET, Code, Fault, Frame, HEARTBEAT_TIMEOUT, Message, PING_INTERVAL, Sequence, Settings,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot, watch},
    time::{Instant, sleep_until, timeout_at},
};
use tokio_util::sync::CancellationToken;

pub const BUDGET: Duration = CALL_BUDGET;
// 接收环至少保留这么长的满速输出：一次调用预算加上 Agent 两次调用之间的推理时间。
const RING_RETAIN_SECS: u64 = 120;
const RING_MIN: usize = 1 << 20;
const RING_MAX: usize = 16 << 20;
// 未应答 Ping 数达到该值时停发，等待心跳超时结算。
const MAX_PINGS: usize = (HEARTBEAT_TIMEOUT.as_secs() / PING_INTERVAL.as_secs()) as usize;
// 人工输入后这段时间内视为正在输入，Agent 写入被拒。
pub const TYPING_QUIET: Duration = Duration::from_secs(3);
// 人工输入未以行结束符收尾时，这段时间内视为半行未完成。
pub const LINE_OPEN: Duration = Duration::from_secs(30);
// 人工输入块的确认截止：固定余量加按波特率估算的发送时间。
const INPUT_MARGIN: Duration = Duration::from_secs(5);
// 每块人工输入的上限与排队块数，队列满时背压到控制台连接。
pub const INPUT_MAX: usize = 4096;
const INPUT_QUEUE: usize = 8;
// 控制台事件广播容量，接收方落后时得到 Lagged 而不阻塞 drive 循环。
const EVENTS: usize = 64;
// 发送事件中供显示的前缀长度。
const TX_HEAD: usize = 1024;

/// 每个字符在线路上占用的位数，含起始位。
fn frame_bits(s: &Settings) -> u64 {
    1 + s.bits as u64 + u64::from(s.parity != 0) + s.stop as u64
}
/// 按波特率计算接收环容量，满足 RING_RETAIN_SECS 的满速保留，限制在 RING_MIN～RING_MAX。
pub fn ring_capacity(s: &Settings) -> usize {
    let per_second = (s.baud as u64).div_ceil(frame_bits(s));
    (per_second.saturating_mul(RING_RETAIN_SECS) as usize).clamp(RING_MIN, RING_MAX)
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Parity {
    #[default]
    None,
    Odd,
    Even,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Open {
    /// 主机别名
    #[schemars(regex(pattern = r"^[A-Za-z0-9][A-Za-z0-9_-]{0,62}$"))]
    pub host: Option<String>,
    /// 串口名，如 COM4、/dev/ttyUSB0
    #[schemars(length(min = 1, max = 255))]
    pub port: Option<String>,
    /// 设备清单中的设备名，与 host、port 互斥
    #[schemars(regex(pattern = r"^[A-Za-z0-9][A-Za-z0-9_-]{0,62}$"))]
    pub device: Option<String>,
    /// 默认 115200
    #[schemars(range(min = 1, max = 4294967295u64))]
    pub baud_rate: Option<u32>,
    /// 默认 8
    #[schemars(range(min = 5, max = 8))]
    pub data_bits: Option<u8>,
    /// 默认 none
    pub parity: Option<Parity>,
    /// 默认 1
    #[schemars(range(min = 1, max = 2))]
    pub stop_bits: Option<u8>,
    /// 无调用多少分钟后释放，默认 30
    #[schemars(range(min = 1, max = 4294967295u64))]
    pub idle_timeout_min: Option<u32>,
    /// 收发日志，默认 text
    pub log_mode: Option<Mode>,
    /// 默认取端口绑定
    #[schemars(regex(pattern = r"^[A-Za-z0-9][A-Za-z0-9_-]{0,62}$"))]
    pub profile: Option<String>,
    /// 本会话的用途，单行，显示给其他 Agent 和人
    #[schemars(length(min = 1, max = 200))]
    pub purpose: Option<String>,
    /// 端口已有本服务的会话时直接返回它，串口参数以现有会话为准
    pub attach: Option<bool>,
}
// 用途记录上限：首条保留，其余淘汰最早的追加项
const PURPOSES: usize = 4;
fn purpose_ok(s: &str) -> bool {
    (1..=200).contains(&s.chars().count()) && !s.contains(char::is_control) && !s.trim().is_empty()
}
/// 会话归属提示：打开者与用途记录，不做认证和强制。
#[derive(Default)]
struct Owner {
    opened_by: Option<String>,
    purposes: Vec<String>,
}
impl Owner {
    fn add(&mut self, purpose: Option<String>) {
        if let Some(p) = purpose {
            if self.purposes.len() >= PURPOSES {
                self.purposes.remove(1);
            }
            self.purposes.push(p)
        }
    }
    /// 写入会话信息或错误详情，缺失的字段省略。
    fn fill(&self, v: &mut Value) {
        if !self.purposes.is_empty() {
            v["purpose"] = json!(self.purposes)
        }
        if let Some(by) = &self.opened_by {
            v["opened_by"] = json!(by)
        }
    }
}
#[derive(Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Ending {
    #[default]
    None,
    Cr,
    Lf,
    Crlf,
}
impl Ending {
    pub fn bytes(self) -> &'static [u8] {
        match self {
            Self::None => b"",
            Self::Cr => b"\r",
            Self::Lf => b"\n",
            Self::Crlf => b"\r\n",
        }
    }
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Write {
    /// open 返回的会话 ID
    #[schemars(regex(pattern = r"^s_[0-9a-f]{32}$"))]
    pub session_id: String,
    /// 要发送的数据，按 encoding 解释
    data: String,
    /// data 的编码，默认 utf8
    encoding: Option<Encoding>,
    /// 追加的行尾，默认 none
    line_ending: Option<Ending>,
    /// 写后等待回复，{} 为默认条件
    wait: Option<Wait>,
}
impl Write {
    fn bytes(self, settings: &Settings, deadline: Instant) -> Result<(Vec<u8>, Option<Query>)> {
        let encoding = self.encoding.unwrap_or_default();
        let mut data = encoding.decode(&self.data, "data")?;
        let query = self.wait.map(|w| w.query(Some(encoding))).transpose()?;
        data.extend_from_slice(self.line_ending.unwrap_or_default().bytes());
        if data.is_empty() {
            return Err(Error::field("data"));
        }
        too_large(settings, data.len(), deadline)?;
        Ok((data, query))
    }
}
/// 按波特率估算 len 字节的发送毫秒数。
fn send_ms(settings: &Settings, len: usize) -> u64 {
    (len as u64 * frame_bits(settings) * 1000).div_ceil(settings.baud as u64)
}
/// 按波特率估算发送时间，超过剩余预算或单次上限时返回 WRITE_TOO_LARGE。
pub fn too_large(settings: &Settings, len: usize, deadline: Instant) -> Result<()> {
    let estimate = send_ms(settings, len);
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .as_millis() as u64;
    if len > 65536 || estimate > remaining {
        return Err(
            Error::new("WRITE_TOO_LARGE", "写入字节数或估算时间超过限制")
                .with(json!({"bytes":len,"estimated_ms":estimate,"remaining_ms":remaining})),
        );
    }
    Ok(())
}
fn protocol() -> Error {
    Error::stage("PROTOCOL_ERROR", "channel", "Worker 帧格式或顺序异常")
}
fn heartbeat_timeout() -> Error {
    Error::stage("HEARTBEAT_TIMEOUT", "channel", "Worker 未响应心跳")
}
fn fault(f: Fault, port: &str) -> Error {
    let (code, message) = match f.code {
        Code::PortBusy => ("PORT_BUSY", "端口已被其他程序占用"),
        Code::PortNotFound => ("PORT_NOT_FOUND", "端口不存在"),
        Code::PermissionDenied if f.os_code == Some(5) => (
            "PERMISSION_DENIED",
            "端口可能已被其他程序占用，或当前用户无访问权限",
        ),
        Code::PermissionDenied => ("PERMISSION_DENIED", "当前用户无访问权限"),
        Code::SerialFailed => ("SERIAL_FAILED", "串口读写失败"),
        Code::HeartbeatTimeout => ("HEARTBEAT_TIMEOUT", "Worker 心跳超时"),
        Code::ProtocolError => return protocol(),
        Code::ResourceLimit => ("RESOURCE_LIMIT", "Worker 资源不足"),
    };
    let mut e = Error::stage(code, "channel", message);
    if !port.is_empty() {
        e.details["port"] = json!(port)
    }
    if let Some(os) = f.os_code {
        e.details["os_code"] = json!(os)
    }
    if f.code == Code::PortBusy {
        e.details["owner"] = json!("external")
    }
    if f.code == Code::ResourceLimit {
        e.details["resource"] = json!("worker")
    }
    if f.accepted > 0 {
        e.details["accepted_bytes"] = json!(f.accepted)
    }
    e
}
fn request(seq: &mut Sequence, message: Message) -> Result<Frame> {
    let frame = Frame {
        id: seq.next_id().map_err(|_| protocol())?,
        message,
    };
    seq.request(&frame).map_err(|_| protocol())?;
    Ok(frame)
}
async fn receive(input: &mut tokio::process::ChildStdout) -> Result<Option<Frame>> {
    read_frame(input).await.map_err(|_| protocol())
}
async fn first(
    channel: &mut Channel,
    message: Message,
    port: &str,
    deadline: Instant,
) -> Result<(Sequence, Message)> {
    let mut seq = Sequence::default();
    let frame = request(&mut seq, message)?;
    let io = async {
        write_frame(channel.child.input.as_mut().unwrap(), &frame)
            .await
            .map_err(|_| channel.failure())?;
        let frame = receive(channel.child.output.as_mut().unwrap())
            .await?
            .ok_or_else(|| channel.failure())?;
        seq.response(&frame).map_err(|_| protocol())?;
        if let Message::Fault(f) = frame.message {
            return Err(fault(f, port));
        }
        Ok((seq, frame.message))
    };
    timeout_at(deadline, io)
        .await
        .map_err(|_| Error::timeout("channel"))?
}
async fn end(channel: &mut Channel, deadline: Instant) -> Result<()> {
    channel.child.input.take();
    if timeout_at(deadline, receive(channel.child.output.as_mut().unwrap()))
        .await
        .map_err(|_| Error::timeout("channel"))??
        .is_some()
    {
        return Err(protocol());
    }
    channel.child.finish(deadline).await.map_err(|mut e| {
        e.code = "WORKER_EXITED";
        e.details["stage"] = json!("channel");
        e
    })
}
type Key = (String, String);
#[derive(Default)]
struct Index {
    sessions: HashMap<String, Arc<Session>>,
    ports: HashMap<Key, String>,
}
pub struct Registry {
    pub paths: Paths,
    pub pool: Pool,
    logs: Arc<Logs>,
    index: Mutex<Index>,
    pub stopping: CancellationToken,
    pub started: String,
}
struct Reservation {
    registry: Arc<Registry>,
    key: Key,
    id: String,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        let mut index = self.registry.index.lock().unwrap();
        if index.ports.get(&self.key) == Some(&self.id) {
            index.ports.remove(&self.key);
        }
    }
}
impl Registry {
    pub fn new(paths: Paths, pool: Pool, logs: Logs) -> Arc<Self> {
        Arc::new(Self {
            paths,
            pool,
            logs: Arc::new(logs),
            index: Mutex::default(),
            stopping: CancellationToken::new(),
            started: now(),
        })
    }
    pub async fn host(&self, name: &str) -> Result<Host> {
        if !crate::config::alias(name) {
            return Err(Error::field("host"));
        }
        self.paths
            .hosts()
            .await?
            .remove(name)
            .ok_or_else(|| Error::new("HOST_UNKNOWN", "主机未登记").with(json!({"host":name})))
    }
    pub fn log_usage(&self) -> (u64, u64) {
        self.logs.usage()
    }
    /// 读取端口绑定，格式错误时按配置错误返回。
    pub async fn bindings(&self) -> Result<Vec<profile::Binding>> {
        let paths = self.paths.clone();
        tokio::task::spawn_blocking(move || profile::bindings(&paths))
            .await
            .map_err(|_| Error::stage("INTERNAL_ERROR", "config", "绑定读取任务中断"))?
            .map_err(|e| {
                Error::stage("CONFIG_FAILED", "config", "无法读取或校验 bindings.json")
                    .with(json!({"stage":"config","cause":e.to_string()}))
            })
    }
    /// 读取设备清单，格式错误时按配置错误返回。
    pub async fn devices(&self) -> Result<Vec<Device>> {
        let paths = self.paths.clone();
        tokio::task::spawn_blocking(move || device::load(&paths))
            .await
            .map_err(|_| Error::stage("INTERNAL_ERROR", "config", "设备清单读取任务中断"))?
            .map_err(|e| {
                Error::stage("CONFIG_FAILED", "config", "无法读取或校验 devices.json")
                    .with(json!({"stage":"config","cause":format!("{e:#}")}))
            })
    }
    /// 在主机上枚举端口，每项为带元数据的 list 结果项（不含 busy、profile、device）。
    async fn ports(&self, name: &str, host: &Host, deadline: Instant) -> Result<Vec<Value>> {
        let mut channel = self.pool.open(name, host, deadline).await?;
        let (_, Message::Ports(ports)) = first(&mut channel, Message::List, "", deadline).await?
        else {
            return Err(protocol());
        };
        end(&mut channel, deadline).await?;
        let mut result = std::collections::BTreeMap::new();
        for p in ports {
            let port = host.platform.port(&p.port).map_err(|_| protocol())?;
            let description = (!p.description.is_empty()).then_some(p.description);
            let mut item = json!({"port":port,"description":description});
            if let Some(u) = p.usb {
                let mut usb = json!({"vid":format!("{:04x}",u.vid),"pid":format!("{:04x}",u.pid)});
                for (k, v) in [
                    ("serial", u.serial),
                    ("manufacturer", u.manufacturer),
                    ("product", u.product),
                ] {
                    if !v.is_empty() {
                        usb[k] = json!(v)
                    }
                }
                if let Some(n) = u.interface {
                    usb["interface"] = json!(n)
                }
                item["usb"] = usb
            }
            for (k, v) in [("by_id", p.by_id), ("by_path", p.by_path)] {
                if !v.is_empty() {
                    item[k] = json!(v)
                }
            }
            if !p.location.is_empty() {
                item["location"] = json!(p.location)
            }
            result.insert(port, item);
        }
        Ok(result.into_values().collect())
    }
    pub async fn list(&self, name: String, deadline: Instant) -> Result<Value> {
        let host = self.host(&name).await?;
        let bindings = self.bindings().await?;
        let devices = self.live_devices(&name).await?;
        let mut ports = self.ports(&name, &host, deadline).await?;
        for item in &mut ports {
            let port = item["port"].as_str().unwrap().to_owned();
            let busy = self
                .index
                .lock()
                .unwrap()
                .ports
                .contains_key(&(name.clone(), port.clone()));
            item["busy"] = json!(busy);
            item["profile"] = Value::Null;
            // 恰有一个设备匹配时端口属于该设备；多个设备匹配属于登记冲突，列出名字但不采用
            let all: Vec<&Device> = devices.iter().filter(|d| d.matches(item)).collect();
            let matched = match all[..] {
                [d] => Some(d),
                _ => None,
            };
            item["device"] = json!(matched.map(|d| &d.name));
            if all.len() > 1 {
                item["devices"] = json!(all.iter().map(|d| &d.name).collect::<Vec<_>>());
            }
            // 同一端口同时有设备和绑定时以设备为准
            match (
                matched.and_then(|d| d.profile.clone()),
                profile::bound(&bindings, &name, &host, &port),
            ) {
                (Some(p), _) | (None, Some(Ok(p))) => item["profile"] = json!(p),
                (None, Some(Err(()))) => item["binding_stale"] = json!(true),
                (None, None) => {}
            }
        }
        Ok(json!({"ports":ports}))
    }
    /// 该主机上仍有效（主机未删除、目标标识未变）的设备。
    async fn live_devices(&self, name: &str) -> Result<Vec<Device>> {
        let devices = self.devices().await?;
        if devices.iter().all(|d| d.host != name) {
            return Ok(vec![]);
        }
        let hosts = self.paths.hosts().await?;
        Ok(devices
            .into_iter()
            .filter(|d| d.host == name && !d.stale(&hosts))
            .collect())
    }
    /// 按设备清单解析主机与端口，不打开任何端口。
    async fn resolve(&self, name: &str, deadline: Instant) -> Result<(Device, Host, String)> {
        let unknown = |stale: bool| {
            let mut e = Error::new(
                "DEVICE_UNKNOWN",
                if stale {
                    "设备登记已失效：主机已删除或改登记到另一台机器，由人用 device edit 重新登记"
                } else {
                    "设备未登记：查看 status 的 devices，由人用 device add 登记"
                },
            )
            .with(json!({"device":name}));
            if stale {
                e.details["stale"] = json!(true)
            }
            e
        };
        let d = self
            .devices()
            .await?
            .into_iter()
            .find(|d| d.name == name)
            .ok_or_else(|| unknown(false))?;
        let hosts = self.paths.hosts().await?;
        if d.stale(&hosts) {
            let mut e = unknown(true);
            e.details["host"] = json!(d.host);
            return Err(e);
        }
        let host = hosts[&d.host].clone();
        let items = self.ports(&d.host, &host, deadline).await?;
        let matched: Vec<&Value> = items.iter().filter(|i| d.matches(i)).collect();
        match matched[..] {
            [item] => {
                let port = item["port"].as_str().unwrap().to_owned();
                Ok((d, host, port))
            }
            [] => Err(Error::new(
                "DEVICE_NOT_FOUND",
                "主机上没有与设备匹配的端口：确认设备已连接，或对照 candidates 由人修改登记",
            )
            .with(json!({"device":name,"host":d.host,"match":d.matcher,"candidates":items}))),
            _ => Err(Error::new(
                "DEVICE_AMBIGUOUS",
                "多个端口与设备匹配，未打开任何端口：由人在登记中加 USB 序列号、by_path 或 location 区分",
            )
            .with(json!({"device":name,"host":d.host,"match":d.matcher,"candidates":matched}))),
        }
    }
    /// 并发列出所有已登记主机的串口，按别名排序。单台失败只记在该项的 error 中。
    pub async fn list_all(self: &Arc<Self>, deadline: Instant) -> Result<Value> {
        // 每台主机提前 1 秒截止，让超时的主机以 error 返回，而不是让整次调用超时
        let each = deadline
            .checked_sub(Duration::from_secs(1))
            .unwrap_or(deadline);
        let names: Vec<String> = self.paths.hosts().await?.into_keys().collect();
        let mut joins = tokio::task::JoinSet::new();
        let mut tasks = HashMap::new();
        for (index, name) in names.iter().enumerate() {
            let (r, name) = (self.clone(), name.clone());
            let task = joins.spawn(async move {
                timeout_at(each, r.list(name, each))
                    .await
                    .unwrap_or_else(|_| Err(Error::timeout("channel")))
            });
            tasks.insert(task.id(), index);
        }
        let mut results: Vec<Option<Result<Value>>> = names.iter().map(|_| None).collect();
        while let Some(joined) = joins.join_next_with_id().await {
            // 单台任务异常同样只记在该主机项中
            let (id, result) = match joined {
                Ok((id, r)) => (id, r),
                Err(e) => (
                    e.id(),
                    Err(Error::stage("INTERNAL_ERROR", "channel", "枚举任务异常")),
                ),
            };
            results[tasks[&id]] = Some(result);
        }
        let items: Vec<Value> = names
            .into_iter()
            .zip(results)
            .map(|(host, r)| match r.expect("每个任务都已结束") {
                Ok(v) => json!({"host":host,"ports":v["ports"]}),
                Err(e) => json!({"host":host,"error":e}),
            })
            .collect();
        Ok(json!({"hosts":items}))
    }
    fn reserve(self: &Arc<Self>, key: Key) -> Result<Reservation> {
        let mut index = self.index.lock().unwrap();
        if let Some(id) = index.ports.get(&key) {
            let details = if let Some(session) = index.sessions.get(id) {
                let c = session.core.lock().unwrap();
                let mut v = json!({"owner":"service","session_id":id,"last_call_at":c.last_call,"last_operation":c.op.0});
                c.owner.fill(&mut v);
                v
            } else {
                json!({"owner":"opening"})
            };
            return Err(Error::new("PORT_BUSY", "该端口已被预占或打开").with(details));
        }
        let id = loop {
            let id = format!("s_{}", random::<16>());
            if !index.sessions.contains_key(&id) && !index.ports.values().any(|v| v == &id) {
                break id;
            }
        };
        index.ports.insert(key.clone(), id.clone());
        Ok(Reservation {
            registry: self.clone(),
            key,
            id,
        })
    }
    /// 端口上仍可使用的本服务会话。
    fn existing(&self, host: &str, port: &str) -> Option<Arc<Session>> {
        let index = self.index.lock().unwrap();
        let s = index
            .ports
            .get(&(host.to_owned(), port.to_owned()))
            .and_then(|id| index.sessions.get(id))?;
        let c = s.core.lock().unwrap();
        (c.reason.is_none() && !c.closing).then(|| s.clone())
    }
    /// by 为打开者：MCP 请求的 clientInfo、cli 或 console，取不到时为 None。
    pub async fn open(
        self: &Arc<Self>,
        args: Open,
        deadline: Instant,
        by: Option<String>,
    ) -> Result<Value> {
        // 显式参数先校验，出错时不枚举端口
        if args.purpose.as_deref().is_some_and(|p| !purpose_ok(p)) {
            return Err(Error::field("purpose"));
        }
        if args.baud_rate == Some(0) {
            return Err(Error::field("baud_rate"));
        }
        if args.data_bits.is_some_and(|b| !(5..=8).contains(&b)) {
            return Err(Error::field("data_bits"));
        }
        if args.stop_bits.is_some_and(|b| !(1..=2).contains(&b)) {
            return Err(Error::field("stop_bits"));
        }
        let idle = Duration::from_secs(args.idle_timeout_min.unwrap_or(30) as u64 * 60);
        if idle.is_zero() || Instant::now().checked_add(idle).is_none() {
            return Err(Error::field("idle_timeout_min"));
        }
        let attach = |host: &str, port: &str, purpose: Option<String>, dev: Option<&Device>| {
            // 附着到已有会话：串口参数、日志模式和 profile 以现有会话为准，用途追加到记录
            let s = self.existing(host, port)?;
            let mut c = s.core.lock().unwrap();
            c.owner.add(purpose);
            c.touch();
            let mut v =
                json!({"session_id":s.id,"log_path":s.path,"profile":s.profile,"attached":true});
            if let Some(d) = dev {
                v["device"] = json!(d.name);
                v["host"] = json!(host);
                v["port"] = json!(port);
            }
            Some(v)
        };
        let (host_name, host, port, dev) = match (args.device.as_deref(), &args.host, &args.port) {
            (Some(name), None, None) => {
                if !crate::config::alias(name) {
                    return Err(Error::field("device"));
                }
                let (d, host, port) = self.resolve(name, deadline).await?;
                (d.host.clone(), host, port, Some(d))
            }
            (Some(_), _, _) => {
                let mut e = Error::field("device");
                e.message = "device 与 host、port 互斥".into();
                return Err(e);
            }
            (None, Some(h), Some(p)) => {
                let host = self.host(h).await?;
                let port = host.platform.port(p)?;
                if args.attach == Some(true)
                    && let Some(v) = attach(h, &port, args.purpose.clone(), None)
                {
                    return Ok(v);
                }
                // 该主机登记了设备时枚举一次，端口属于某个设备则按设备的默认参数和 profile 打开
                let devices = self.live_devices(h).await?;
                let dev = if devices.is_empty() {
                    None
                } else {
                    let items = self.ports(h, &host, deadline).await?;
                    let item = items.into_iter().find(|i| i["port"] == port.as_str());
                    let mut found = devices
                        .into_iter()
                        .filter(|d| item.as_ref().is_some_and(|i| d.matches(i)));
                    match (found.next(), found.next()) {
                        (Some(d), None) => Some(d),
                        _ => None,
                    }
                };
                (h.clone(), host, port, dev)
            }
            (None, None, _) => return Err(Error::field("host")),
            (None, Some(_), None) => return Err(Error::field("port")),
        };
        if args.device.is_some()
            && args.attach == Some(true)
            && let Some(v) = attach(&host_name, &port, args.purpose.clone(), dev.as_ref())
        {
            return Ok(v);
        }
        let defaults = dev.as_ref().map(|d| d.serial.clone()).unwrap_or_default();
        let parity = args.parity.or(defaults.parity).unwrap_or_default();
        let settings = Settings {
            port: port.clone(),
            baud: args.baud_rate.or(defaults.baud_rate).unwrap_or(115200),
            bits: args.data_bits.or(defaults.data_bits).unwrap_or(8),
            parity: match parity {
                Parity::None => 0,
                Parity::Odd => 1,
                Parity::Even => 2,
            },
            stop: args.stop_bits.or(defaults.stop_bits).unwrap_or(1),
        };
        if host.platform == Platform::Windows && settings.bits == 5 && settings.stop == 2 {
            return Err(Error::field("stop_bits"));
        }
        // 调用方给出的 profile 优先，其次是设备的 profile，最后是端口绑定；不存在或校验失败时不占用端口
        let profile_name = match args
            .profile
            .or(dev.as_ref().and_then(|d| d.profile.clone()))
        {
            Some(name) => Some(name),
            None => match profile::bound(&self.bindings().await?, &host_name, &host, &port) {
                Some(Ok(name)) => Some(name),
                _ => None,
            },
        };
        if let Some(name) = &profile_name {
            profile::compiled(&self.paths, name).await?;
        }
        let reservation = self.reserve((host_name.clone(), port.clone()))?;
        let id = reservation.id.clone();
        let mut channel = self.pool.open(&host_name, &host, deadline).await?;
        let mode = args.log_mode.or(defaults.log_mode).unwrap_or_default();
        let metadata = json!({
            "host":host_name,"port":port,"session_id":id,"baud_rate":settings.baud,
            "data_bits":settings.bits,"parity":parity,"stop_bits":settings.stop,"log_mode":mode
        });
        let log = self.logs.begin(metadata, mode).await?;
        let seq = match first(
            &mut channel,
            Message::Open(settings.clone()),
            &port,
            deadline,
        )
        .await
        {
            Ok((seq, Message::Opened)) => seq,
            result => {
                let mut e = result.err().unwrap_or_else(protocol);
                channel.child.kill().await;
                if let Some(log) = log
                    && let Err(cleanup) = log.finish(e.clone(), false).await
                {
                    e.details["cleanup"] = json!(cleanup)
                }
                return Err(e);
            }
        };
        let log = log.map(Arc::new);
        let path = log.as_ref().map(|l| l.path.clone());
        let (commands, rx) = mpsc::channel(1);
        let (inputs, input_rx) = mpsc::channel(INPUT_QUEUE);
        let opened = now();
        let capacity = ring_capacity(&settings);
        let device = dev.map(|d| d.name);
        let s = Arc::new(Session {
            id: id.clone(),
            host: host_name.clone(),
            device: device.clone(),
            settings,
            opened: opened.clone(),
            path: path.clone(),
            idle,
            profile: profile_name.clone(),
            log: log.clone(),
            registry: Arc::downgrade(self),
            commands,
            inputs,
            events: broadcast::channel(EVENTS).0,
            operation: Arc::new(Semaphore::new(1)),
            core: Mutex::new(Core {
                ring: Ring::new(capacity),
                last_call: opened,
                active: Instant::now(),
                reason: None,
                closing: false,
                op: ("open", now()),
                learned: None,
                waiting: None,
                observed: vec![],
                observing: 0,
                memory: Memory::default(),
                console: Console::default(),
                owner: Owner {
                    opened_by: by,
                    purposes: args.purpose.into_iter().collect(),
                },
            }),
            changed: watch::channel(()).0,
            closed: watch::channel(None).0,
            release: watch::channel(None).0,
            stop: CancellationToken::new(),
        });
        {
            let mut index = self.index.lock().unwrap();
            if self.stopping.is_cancelled() {
                return Err(Error::stage("SERVICE_STOPPING", "open", "服务正在停止"));
            }
            index.sessions.insert(id.clone(), s.clone());
        }
        tokio::spawn(
            s.clone()
                .drive(channel, seq, rx, input_rx, reservation, log),
        );
        tokio::spawn(s.idle());
        let mut v = json!({"session_id":id,"log_path":path,"profile":profile_name});
        if let Some(d) = device {
            v["device"] = json!(d);
            v["host"] = json!(host_name);
            v["port"] = json!(port);
        }
        Ok(v)
    }
    pub fn get(&self, id: &str) -> Result<Arc<Session>> {
        if !valid_id(id, "s_") {
            return Err(Error::field("session_id"));
        }
        self.index
            .lock()
            .unwrap()
            .sessions
            .get(id)
            .cloned()
            .ok_or_else(|| Error::new("SESSION_NOT_FOUND", "会话不存在"))
    }
    /// 控制台按主机和端口进入：端口已有会话时返回它和 true，忽略本次的串口参数；
    /// 否则按 open 的规则打开。端口处于预占时与 open 相同返回 PORT_BUSY。
    pub async fn open_or_find(
        self: &Arc<Self>,
        args: Open,
        deadline: Instant,
    ) -> Result<(Arc<Session>, bool)> {
        let name = args.host.clone().ok_or_else(|| Error::field("host"))?;
        let host = self.host(&name).await?;
        let port = host
            .platform
            .port(args.port.as_deref().ok_or_else(|| Error::field("port"))?)?;
        let existing = {
            let index = self.index.lock().unwrap();
            index
                .ports
                .get(&(name, port))
                .and_then(|id| index.sessions.get(id))
                .cloned()
        };
        if let Some(s) = existing {
            return Ok((s, true));
        }
        let v = self.open(args, deadline, Some("console".into())).await?;
        Ok((self.get(v["session_id"].as_str().unwrap())?, false))
    }
    /// 未指定会话时：恰有一个 open 会话则返回它，否则返回全部会话的简要信息供用户选择。
    pub fn only_open(&self) -> std::result::Result<Arc<Session>, Vec<Value>> {
        let all: Vec<_> = self
            .index
            .lock()
            .unwrap()
            .sessions
            .values()
            .cloned()
            .collect();
        let open: Vec<_> = all
            .iter()
            .filter(|s| s.core.lock().unwrap().reason.is_none())
            .collect();
        if let [s] = open[..] {
            return Ok(s.clone());
        }
        Err(self.sessions())
    }
    pub fn sessions(&self) -> Vec<Value> {
        let mut all: Vec<_> = self
            .index
            .lock()
            .unwrap()
            .sessions
            .values()
            .cloned()
            .collect();
        all.sort_by(|a, b| (&a.opened, &a.id).cmp(&(&b.opened, &b.id)));
        all.iter().map(|s| s.snapshot()).collect()
    }
    pub async fn shutdown(&self) -> Result<()> {
        self.stopping.cancel();
        let all: Vec<_> = self
            .index
            .lock()
            .unwrap()
            .sessions
            .values()
            .cloned()
            .collect();
        let mut joins = tokio::task::JoinSet::new();
        for s in all {
            joins.spawn(async move { s.close(true, "SERVICE_STOPPING").await });
        }
        let mut result = Ok(());
        while let Some(r) = joins.join_next().await {
            if let Err(e) =
                r.map_err(|_| Error::stage("INTERNAL_ERROR", "shutdown", "关闭任务异常"))?
            {
                result = Err(e)
            }
        }
        self.pool.shutdown().await?;
        result
    }
}
pub(crate) struct Core {
    pub ring: Ring,
    last_call: String,
    active: Instant,
    pub reason: Option<Error>,
    closing: bool,
    /// 最近取得操作许可的操作与时间，SESSION_BUSY 据此说明
    op: (&'static str, String),
    /// 无 profile 时学习到的提示符
    pub learned: Option<String>,
    /// expect 超时后的续等状态，每会话至多一份
    pub waiting: Option<Box<Waiting>>,
    /// 旁观调用超时后的续等状态，与 waiting 分开保存
    pub observed: Vec<Observed>,
    /// 进行中的旁观调用数，期间会话不因空闲到期
    pub observing: usize,
    /// log_mode=off 时的内存快照与标签
    pub memory: Memory,
    /// 人工控制台的附着与仲裁状态
    console: Console,
    /// 打开者与用途记录
    owner: Owner,
}
impl Core {
    pub fn touch(&mut self) {
        self.last_call = now();
        self.active = Instant::now()
    }
}
/// 写入来源：Agent（MCP 或 CLI 工具命令）或某个控制台连接。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Source {
    Agent,
    Console(u64),
}
/// 推送给控制台连接的会话事件。
#[derive(Clone, Debug)]
pub enum Event {
    /// 写入已确认；head 为前 TX_HEAD 字节，total 为实际写入字节数
    Tx {
        by: Source,
        total: usize,
        head: Vec<u8>,
    },
    /// 接管者或附着数变化
    Control {
        takeover: Option<u64>,
        consoles: u32,
    },
    /// Agent 的写入或关闭被控制台仲裁拒绝
    Blocked {
        op: &'static str,
        cause: &'static str,
    },
}
/// 人工控制台的仲裁状态，与接收环共用会话短锁。
#[derive(Default)]
struct Console {
    attached: u32,
    next: u64,
    takeover: Option<u64>,
    last_input: Option<Instant>,
    /// 最近一段未以行结束符收尾的人工输入的开始时刻
    line_open: Option<Instant>,
    /// 已确认的人工写入累计字节数
    tx_total: u64,
}
impl Console {
    /// Agent 写入（close=false）或关闭（close=true）前的检查，返回拒绝原因。
    fn blocks(&self, close: bool) -> Option<(&'static str, Option<Duration>)> {
        if self.takeover.is_some() {
            return Some(("takeover", None));
        }
        let now = Instant::now();
        let typing = [
            self.last_input.map(|t| t + TYPING_QUIET),
            self.line_open.map(|t| t + LINE_OPEN),
        ]
        .into_iter()
        .flatten()
        .filter(|t| *t > now)
        .max();
        if let Some(until) = typing {
            return Some(("typing", Some(until - now)));
        }
        if close && self.attached > 0 {
            return Some(("attached", None));
        }
        None
    }
}
fn console_control(cause: &'static str, retry: Option<Duration>) -> Error {
    let message = match cause {
        "takeover" => "用户已通过控制台接管该会话，未发送任何数据",
        "typing" => "用户正在控制台输入，未发送任何数据，可稍后重试",
        _ => "用户的控制台仍附着在该会话上，未关闭",
    };
    let mut e = Error::new("CONSOLE_CONTROL", message).with(json!({"cause":cause}));
    if let Some(d) = retry {
        e.details["retry_after_ms"] = json!(d.as_millis().max(1) as u64)
    }
    e
}
pub struct Session {
    pub id: String,
    pub host: String,
    /// 打开时解析到的设备名
    pub device: Option<String>,
    pub settings: Settings,
    opened: String,
    pub path: Option<std::path::PathBuf>,
    idle: Duration,
    /// 打开时选定的 profile 名，每次调用按文件现状加载
    pub profile: Option<String>,
    pub log: Option<Arc<Sink>>,
    pub registry: Weak<Registry>,
    pub core: Mutex<Core>,
    operation: Arc<Semaphore>,
    commands: mpsc::Sender<Pending>,
    /// 人工输入队列，不占操作许可，与 commands 共用 drive 循环的单一在途写入
    inputs: mpsc::Sender<Pending>,
    events: broadcast::Sender<Event>,
    pub changed: watch::Sender<()>,
    closed: watch::Sender<Option<Result<()>>>,
    release: watch::Sender<Option<Result<()>>>,
    stop: CancellationToken,
}
struct Pending {
    data: Vec<u8>,
    deadline: Instant,
    by: Source,
    /// Agent 写入持有操作许可，人工输入没有
    permit: Option<OwnedSemaphorePermit>,
    reply: oneshot::Sender<Result<Ack>>,
    start: u64,
    skipped: u64,
    wait: bool,
}
pub struct Ack {
    /// 写入结算前许可随写入保存在 drive 任务中，调用方取消时其他操作仍须等它结算
    pub permit: Option<OwnedSemaphorePermit>,
    pub start: u64,
    skipped: u64,
    time: Instant,
    /// Written 的 Worker 时间戳：首次写调用前的时刻
    pub ts: i64,
}
fn busy(c: &Core) -> Error {
    let mut details = json!({"operation":c.op.0,"since":c.op.1,"last_call_at":c.last_call});
    c.owner.fill(&mut details);
    Error::new("SESSION_BUSY", "会话有操作正在执行").with(details)
}
fn closed(reason: &Error) -> Error {
    Error::new("SESSION_CLOSED", "会话已断开").with(json!({"reason":reason}))
}
pub fn uncertain(id: &str, reason: &Error) -> Error {
    let mut e = Error::new("WRITE_UNCERTAIN", "写入未确认，请勿自动重发")
        .with(json!({"session_id":id,"reason":reason}));
    if let Some(n) = reason.details.get("accepted_bytes") {
        e.details["accepted_bytes"] = n.clone()
    }
    e
}
impl Session {
    /// 会话信息（SessionInfo）。
    pub fn snapshot(&self) -> Value {
        let c = self.core.lock().unwrap();
        let mut v = json!({
            "session_id":self.id,"host":self.host,"port":self.settings.port,
            "state":if c.reason.is_some(){"closed"}else{"open"},
            "opened_at":self.opened,"last_call_at":c.last_call,"last_operation":c.op.0,
            "base_cursor":c.ring.base(),"read_cursor":c.ring.position,"end_cursor":c.ring.end,
            "log_path":self.path,"profile":self.profile
        });
        c.owner.fill(&mut v);
        if let Some(d) = &self.device {
            v["device"] = json!(d)
        }
        if let Some(reason) = &c.reason {
            v["reason"] = json!(reason)
        }
        if let Some(w) = &c.waiting {
            v["pending_expect"] = json!({"call_id":w.call_id})
        }
        if c.observing > 0 {
            v["observers"] = json!(c.observing)
        }
        if c.console.attached > 0 {
            v["consoles"] = json!(c.console.attached)
        }
        if c.console.takeover.is_some() {
            v["control"] = json!("takeover")
        }
        v
    }
    /// 已确认的人工写入累计字节数，调用前后相减得到 console_tx_bytes。
    pub fn console_tx(&self) -> u64 {
        self.core.lock().unwrap().console.tx_total
    }
    /// 控制台仲裁拒绝 Agent 操作时通知各控制台，返回对外错误。
    fn blocked(&self, op: &'static str, cause: &'static str, retry: Option<Duration>) -> Error {
        let _ = self.events.send(Event::Blocked { op, cause });
        console_control(cause, retry)
    }
    /// 取得操作许可并登记操作名，冲突时返回 SESSION_BUSY 和正在执行的操作。
    pub fn permit(&self, op: &'static str) -> Result<OwnedSemaphorePermit> {
        let permit = self.operation.clone().try_acquire_owned();
        let mut c = self.core.lock().unwrap();
        let permit = permit.map_err(|_| busy(&c))?;
        c.op = (op, now());
        Ok(permit)
    }
    pub async fn read(&self, cursor: Option<u64>, args: Wait, start: Instant) -> Result<Value> {
        let query = args.query(None)?;
        let _permit = self.permit("read")?;
        let r = {
            let mut c = self.core.lock().unwrap();
            if c.closing {
                return Err(busy(&c));
            }
            let r = cursor.unwrap_or(c.ring.position);
            if r > c.ring.end {
                return Err(Error::field("cursor"));
            }
            c.touch();
            r
        };
        Ok(self.wait(r, None, start + query.timeout, query).await)
    }
    async fn wait(&self, r: u64, skip: Option<u64>, deadline: Instant, mut query: Query) -> Value {
        let mut changed = self.changed.subscribe();
        loop {
            let wake = {
                let mut c = self.core.lock().unwrap();
                let reason = c.reason.clone();
                match c.ring.poll(&mut query, r, skip, deadline, reason.as_ref()) {
                    Ok(value) => return value,
                    Err(wake) => wake,
                }
            };
            let _ = timeout_at(wake, changed.changed()).await;
        }
    }
    /// 共享写入路径：write、expect、设备状态采集的每一次写入都经过这里。
    /// 写入使续等状态失效；许可随写入交给 drive 任务，确认后随 Ack 交还。
    /// 人工控制台接管或正在输入时拒绝，不发送任何字节。
    pub async fn submit(
        &self,
        data: Vec<u8>,
        deadline: Instant,
        permit: OwnedSemaphorePermit,
        wait: bool,
    ) -> Result<Ack> {
        let (reply, response) = oneshot::channel();
        {
            let mut c = self.core.lock().unwrap();
            if c.closing {
                return Err(busy(&c));
            }
            if let Some(e) = &c.reason {
                return Err(closed(e));
            }
            if let Some((cause, retry)) = c.console.blocks(false) {
                let op = c.op.0;
                drop(c);
                return Err(self.blocked(op, cause, retry));
            }
            c.waiting = None;
            self.commands
                .try_send(Pending {
                    data,
                    deadline,
                    by: Source::Agent,
                    permit: Some(permit),
                    reply,
                    start: 0,
                    skipped: 0,
                    wait,
                })
                .map_err(|_| Error::stage("WORKER_EXITED", "channel", "写通道不可用"))?;
            c.touch();
        }
        response
            .await
            .map_err(|_| uncertain(&self.id, &protocol()))?
    }
    pub fn closed_error(&self) -> Option<Error> {
        self.core.lock().unwrap().reason.as_ref().map(closed)
    }
    /// 写入会话日志的 mark 记录。日志故障由 drive 任务发现并关闭会话，这里不重复报告。
    pub fn mark(&self, v: Value) {
        if let Some(log) = &self.log {
            let _ = log.mark(v);
        }
    }
    pub async fn write(&self, args: Write, deadline: Instant) -> Result<Value> {
        let (data, query) = args.bytes(&self.settings, deadline)?;
        let count = data.len();
        let permit = self.permit("write")?;
        let ack = self.submit(data, deadline, permit, query.is_some()).await?;
        if let Some(query) = query {
            Ok(self
                .wait(
                    ack.start,
                    Some(ack.skipped),
                    deadline.min(ack.time + query.timeout),
                    query,
                )
                .await)
        } else {
            Ok(json!({"written_bytes":count}))
        }
    }
    async fn idle(self: Arc<Self>) {
        loop {
            let when = {
                let c = self.core.lock().unwrap();
                if c.closing {
                    return;
                }
                // 有控制台附着或旁观调用时不到期；最后一个结束时 active 更新为结束时刻
                if c.console.attached > 0 || c.observing > 0 {
                    Instant::now() + self.idle
                } else {
                    c.active + self.idle
                }
            };
            tokio::select! {_=sleep_until(when)=>{},_=self.stop.cancelled()=>return}
            let permit = self.operation.clone().acquire_owned().await.unwrap();
            let expired = {
                let mut c = self.core.lock().unwrap();
                c.op = ("close", now());
                c.console.attached == 0
                    && c.observing == 0
                    && c.active + self.idle <= Instant::now()
            };
            if expired {
                self.begin_close("IDLE_TIMEOUT");
                drop(permit);
                return;
            }
        }
    }
    fn begin_close(self: &Arc<Self>, code: &'static str) {
        let mut c = self.core.lock().unwrap();
        if c.closing {
            return;
        }
        c.closing = true;
        c.op = ("close", now());
        c.waiting = None;
        c.reason.get_or_insert_with(|| {
            Error::new(
                code,
                match code {
                    "IDLE_TIMEOUT" => "会话空闲到期",
                    "SERVICE_STOPPING" => "服务停止",
                    _ => "用户关闭",
                },
            )
        });
        self.stop.cancel();
        self.changed.send_replace(());
        let session = self.clone();
        tokio::spawn(async move {
            let mut done = session.closed.subscribe();
            let mut result = done
                .wait_for(Option::is_some)
                .await
                .unwrap()
                .clone()
                .unwrap();
            let _permit = session.operation.clone().acquire_owned().await.unwrap();
            if let Some(registry) = session.registry.upgrade() {
                registry.index.lock().unwrap().sessions.remove(&session.id);
            }
            if let Err(e) = &mut result {
                e.details["released"] = json!(true)
            }
            session.release.send_replace(Some(result));
        });
    }
    pub async fn close(self: &Arc<Self>, force: bool, code: &'static str) -> Result<Value> {
        let permit = if force {
            None
        } else {
            Some(self.permit("close")?)
        };
        {
            let c = self.core.lock().unwrap();
            if !force && c.closing {
                return Err(busy(&c));
            }
            // 普通关闭不能释放用户仍在使用的控制台会话；管理关闭和停机不受限
            if !force && let Some((cause, retry)) = c.console.blocks(true) {
                drop(c);
                return Err(self.blocked("close", cause, retry));
            }
        }
        self.begin_close(code);
        drop(permit);
        let mut done = self.release.subscribe();
        done.wait_for(Option::is_some)
            .await
            .unwrap()
            .clone()
            .unwrap()?;
        Ok(json!({"session_id":self.id,"state":"closed"}))
    }
}

/// 控制台对会话的一次附着（0014 §3）。Drop 时释放本连接的接管，
/// 最后一个附着断开时从断开时刻重新开始空闲计时。
pub struct Attachment {
    pub session: Arc<Session>,
    pub id: u64,
}
impl Session {
    pub fn attach(self: &Arc<Self>) -> Result<Attachment> {
        let mut c = self.core.lock().unwrap();
        if c.closing {
            return Err(busy(&c));
        }
        c.console.attached += 1;
        c.console.next += 1;
        let id = c.console.next;
        let _ = self.events.send(Event::Control {
            takeover: c.console.takeover,
            consoles: c.console.attached,
        });
        Ok(Attachment {
            session: self.clone(),
            id,
        })
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }
    /// drive 任务结束（通道与日志已收尾）后变为 Some，此后接收环不再增长。
    pub fn finished(&self) -> watch::Receiver<Option<Result<()>>> {
        self.closed.subscribe()
    }
    pub fn idle_minutes(&self) -> u64 {
        self.idle.as_secs() / 60
    }
}
impl Attachment {
    /// 从 from 起复制至多 max 字节，不移动共享读位置。from 早于最早可读位置时从该位置开始。
    /// 返回实际起点、数据和当前接收尾。
    pub fn peek(&self, from: u64, max: usize) -> (u64, Vec<u8>, u64) {
        let c = self.session.core.lock().unwrap();
        let start = from.clamp(c.ring.base(), c.ring.end);
        (start, c.ring.copy(start, max), c.ring.end)
    }
    /// 取得接管；已由其他控制台接管时返回其序号。
    pub fn takeover(&self) -> std::result::Result<(), u64> {
        let mut c = self.session.core.lock().unwrap();
        match c.console.takeover {
            Some(other) if other != self.id => return Err(other),
            _ => c.console.takeover = Some(self.id),
        }
        let _ = self.session.events.send(Event::Control {
            takeover: c.console.takeover,
            consoles: c.console.attached,
        });
        Ok(())
    }
    pub fn release(&self) {
        let mut c = self.session.core.lock().unwrap();
        if c.console.takeover == Some(self.id) {
            c.console.takeover = None;
            let _ = self.session.events.send(Event::Control {
                takeover: None,
                consoles: c.console.attached,
            });
        }
    }
    /// 提交一块人工输入并返回确认接收端。队列满时等待，背压到控制台连接。
    /// 其他控制台接管期间拒绝；会话正在关闭或已断开时拒绝。
    pub async fn input(&self, data: Vec<u8>) -> Result<oneshot::Receiver<Result<Ack>>> {
        if data.is_empty() || data.len() > INPUT_MAX {
            return Err(Error::field("input"));
        }
        let s = &self.session;
        {
            let mut c = s.core.lock().unwrap();
            if c.closing {
                return Err(busy(&c));
            }
            if let Some(e) = &c.reason {
                return Err(closed(e));
            }
            if let Some(other) = c.console.takeover
                && other != self.id
            {
                let mut e = console_control("takeover", None);
                e.message = "其他控制台已接管该会话，未发送".into();
                e.details["console"] = json!(other);
                return Err(e);
            }
            // 提交时即更新输入状态，Agent 的下一次写入立即看到
            let now = Instant::now();
            c.console.last_input = Some(now);
            if matches!(data.last(), Some(b'\r' | b'\n' | 3 | 4)) {
                c.console.line_open = None
            } else {
                c.console.line_open.get_or_insert(now);
            }
        }
        let (reply, response) = oneshot::channel();
        s.inputs
            .send(Pending {
                data,
                // 出队时按长度重新计算
                deadline: Instant::now(),
                by: Source::Console(self.id),
                permit: None,
                reply,
                start: 0,
                skipped: 0,
                wait: false,
            })
            .await
            // 队列在会话断开时关闭，报告断开原因而不是通道故障
            .map_err(|_| {
                s.closed_error()
                    .unwrap_or_else(|| Error::stage("WORKER_EXITED", "channel", "写通道不可用"))
            })?;
        Ok(response)
    }
}
impl Drop for Attachment {
    fn drop(&mut self) {
        let s = &self.session;
        let mut c = s.core.lock().unwrap();
        c.console.attached -= 1;
        if c.console.takeover == Some(self.id) {
            c.console.takeover = None
        }
        if c.console.attached == 0 {
            c.active = Instant::now()
        }
        let _ = s.events.send(Event::Control {
            takeover: c.console.takeover,
            consoles: c.console.attached,
        });
    }
}

impl Session {
    async fn drive(
        self: Arc<Self>,
        mut channel: Channel,
        mut seq: Sequence,
        mut commands: mpsc::Receiver<Pending>,
        mut inputs: mpsc::Receiver<Pending>,
        reservation: Reservation,
        log: Option<Arc<Sink>>,
    ) {
        let mut input = channel.child.input.take().unwrap();
        let mut output = channel.child.output.take().unwrap();
        let (frames, mut incoming) = mpsc::channel(8);
        let (outgoing, mut requests) = mpsc::channel::<Frame>(4);
        let reader = tokio::spawn(async move {
            loop {
                let frame = receive(&mut output).await;
                let done = !matches!(frame, Ok(Some(_)));
                if frames.send((Instant::now(), frame)).await.is_err() || done {
                    break;
                }
            }
        });
        let writer = tokio::spawn(async move {
            while let Some(frame) = requests.recv().await {
                if write_frame(&mut input, &frame).await.is_err() {
                    break;
                }
            }
        });
        let mut pending: Option<Pending> = None;
        let mut pings = std::collections::VecDeque::new();
        let mut tick = Instant::now() + PING_INTERVAL;
        let mut closing = None;
        let mut stopped = false;
        let mut log_done = log.as_ref().map(|l| l.done.clone());
        let mut ended = false;
        let mut before_stop = None;
        let io: Result<()> = async {
            loop {
                if self.stop.is_cancelled() {
                    before_stop.get_or_insert(incoming.len());
                }
                if stopped && pending.is_none() && closing.is_none() {
                    closing=Some(Instant::now()+BUDGET);
                    outgoing.try_send(request(&mut seq,Message::Close)?).map_err(|_|channel.failure())?;
                }
                let ping_deadline=pings.front().map(|&(_,t)|t+HEARTBEAT_TIMEOUT);
                let deadline=closing.or_else(||pending.as_ref().map(|p|p.deadline));
                // 先结算截止前已读完的帧，持续 Rx 时仍按节拍发送心跳。
                let buffered=!incoming.is_empty();
                let (at, frame)=tokio::select!{
                    biased;
                    _ = sleep_until(deadline.unwrap_or(tick)), if !buffered && deadline.is_some() => {
                        return Err(Error::timeout("channel"))
                    }
                    _ = self.stop.cancelled(), if !stopped && before_stop.unwrap_or(0)==0 => {
                        stopped=true;
                        let reason=self.core.lock().unwrap().reason.clone().unwrap();
                        if pending.is_some() && reason.code!="SERVICE_STOPPING" {
                            return Err(reason)
                        }
                        continue
                    }
                    _ = async {if let Some(rx)=&mut log_done{let _=rx.changed().await;}}, if log_done.is_some() => {
                        return Err(log_done.as_ref().unwrap().borrow().clone().and_then(Result::err)
                            .unwrap_or_else(||Error::stage("LOG_FAILED","write","日志任务已退出")))
                    }
                    _ = sleep_until(ping_deadline.unwrap_or(tick)), if !buffered && closing.is_none() && ping_deadline.is_some() => {
                        return Err(heartbeat_timeout())
                    }
                    _ = sleep_until(tick), if closing.is_none() && pings.len()<MAX_PINGS => {
                        let frame=request(&mut seq,Message::Ping)?;
                        pings.push_back((frame.id,tick));
                        tick+=PING_INTERVAL;
                        outgoing.try_send(frame).map_err(|_|channel.failure())?;
                        continue
                    }
                    // Agent 写入优先于排队的人工输入；两者共用唯一的在途写入槽
                    Some(mut p) = async {
                        tokio::select!{
                            biased;
                            Some(p) = commands.recv() => Some(p),
                            Some(p) = inputs.recv() => Some(p),
                            else => None
                        }
                    }, if pending.is_none() && !self.stop.is_cancelled() => {
                        if p.reply.is_closed(){continue}
                        // 人工输入在队列中等待不占确认时间，出队时才开始计时
                        if matches!(p.by,Source::Console(_)){
                            p.deadline=Instant::now()+INPUT_MARGIN+Duration::from_millis(send_ms(&self.settings,p.data.len()));
                        }
                        if Instant::now()>=p.deadline {
                            let _=p.reply.send(Err(Error::timeout("channel")));
                            continue
                        }
                        let frame=request(&mut seq,Message::Write(p.data.clone()))?;
                        let core=self.core.lock().unwrap();
                        p.start=core.ring.end;
                        p.skipped=p.start-core.ring.position;
                        if outgoing.try_send(frame).is_err(){
                            let e=channel.failure();
                            let _=p.reply.send(Err(e.clone()));
                            return Err(e)
                        }
                        pending=Some(p);
                        continue
                    }
                    item = incoming.recv() => item.ok_or_else(protocol)?,
                    e = channel.disconnected() => return Err(e),
                    _ = outgoing.closed() => return Err(channel.failure())
                };
                if let Some(count)=&mut before_stop{*count=count.saturating_sub(1)}
                if deadline.is_some_and(|end|at>end){return Err(Error::timeout("channel"))}
                if closing.is_none()&&ping_deadline.is_some_and(|end|at>end){return Err(heartbeat_timeout())}
                let Some(frame)=frame? else{
                    if !ended{return Err(channel.failure())}
                    return Ok(())
                };
                seq.response(&frame).map_err(|_|protocol())?;
                match frame.message{
                    Message::Pong=>pings.retain(|(id,_)|*id!=frame.id),
                    Message::Rx{ts,data}=>{
                        self.core.lock().unwrap().ring.push(&data,ts)?;
                        self.changed.send_replace(());
                        if let Some(log)=&log{log.append(false,ts,data)?}
                    }
                    Message::Written{ts,accepted}=>{
                        let p=pending.take().ok_or_else(protocol)?;
                        let ack=Ack{permit:p.permit,start:p.start,skipped:p.skipped,time:at,ts};
                        let head=p.data[..p.data.len().min(TX_HEAD)].to_vec();
                        let total=p.data.len();
                        let by_console=matches!(p.by,Source::Console(_));
                        if let Some(log)=&log&&let Err(mut e)=log.append_tx(by_console,ts,p.data){
                            e.details["written_bytes"]=json!(accepted);
                            self.core.lock().unwrap().reason=Some(e.clone());
                            let _=p.reply.send(if p.wait{Ok(ack)}else{Err(e.clone())});
                            return Err(e)
                        }
                        if by_console{self.core.lock().unwrap().console.tx_total+=total as u64}
                        let _=self.events.send(Event::Tx{by:p.by,total,head});
                        let _=p.reply.send(Ok(ack));
                    }
                    Message::Fault(f)=>return Err(fault(f,&self.settings.port)),
                    Message::Closed=>ended=true,
                    _=>return Err(protocol())
                }
            }
        }
        .await;
        commands.close();
        inputs.close();
        let mut reason = io
            .as_ref()
            .err()
            .cloned()
            .or_else(|| self.core.lock().unwrap().reason.clone())
            .unwrap_or_else(protocol);
        self.core.lock().unwrap().reason = Some(reason.clone());
        self.changed.send_replace(());
        if let Some(p) = pending {
            let _ = p.reply.send(Err(uncertain(&self.id, &reason)));
        }
        while let Ok(p) = commands.try_recv().or_else(|_| inputs.try_recv()) {
            let _ = p.reply.send(Err(closed(&reason)));
        }
        reader.abort();
        writer.abort();
        let _ = tokio::join!(reader, writer);
        let mut result = if io.is_ok() {
            channel.child.finish(closing.unwrap()).await
        } else {
            channel.child.kill().await;
            if closing.is_some() { io } else { Ok(()) }
        };
        drop(channel);
        drop(reservation);
        if let Err(e) = &result {
            reason = e.clone()
        }
        if let Some(log) = log
            && let Err(mut e) = log.finish(reason.clone(), true).await
        {
            if reason.code != "LOG_FAILED" {
                e.details["reason"] = json!(reason)
            }
            reason = e.clone();
            result = Err(e);
        }
        self.core.lock().unwrap().reason = Some(reason);
        self.closed.send_replace(Some(result));
    }
}

#[cfg(test)]
mod capacity_tests {
    use super::*;

    fn settings(baud: u32, bits: u8, parity: u8, stop: u8) -> Settings {
        Settings {
            port: "/dev/ttyUSB0".into(),
            baud,
            bits,
            parity,
            stop,
        }
    }
    #[test]
    fn ring_keeps_two_minutes_within_bounds() {
        for (s, expected) in [
            // 低速设备取下限
            (settings(9600, 8, 0, 1), RING_MIN),
            // 115200 8N1 每秒 11520 字节，保留 120 秒
            (settings(115200, 8, 0, 1), 11520 * 120),
            // 校验位和 2 个停止位使每字符 12 位
            (settings(115200, 8, 2, 2), 9600 * 120),
            (settings(921600, 8, 0, 1), 92160 * 120),
            // 超高速取上限
            (settings(3_000_000, 8, 0, 1), RING_MAX),
            (settings(u32::MAX, 5, 0, 1), RING_MAX),
        ] {
            assert_eq!(ring_capacity(&s), expected, "baud {}", s.baud);
        }
        assert_eq!(MAX_PINGS, 3);
    }
}
