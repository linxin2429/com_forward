use crate::{
    Error,
    config::{self, Host, Paths},
    expect::{MAX_RULES, Rule},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs, path::PathBuf, time::Duration};

const MAX_SIZE: u64 = 256 << 10;
const MAX_PROFILES: usize = 64;
const BUILTIN: &str = "linux-sh";

#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LineEnding {
    #[default]
    Cr,
    Lf,
    Crlf,
}
impl LineEnding {
    pub fn bytes(self) -> &'static [u8] {
        match self {
            Self::Cr => b"\r",
            Self::Lf => b"\n",
            Self::Crlf => b"\r\n",
        }
    }
}
#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Shell {
    Posix,
    #[default]
    None,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub state: String,
    pub pattern: String,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Named {
    Text,
    Lines,
    Kv,
    Meminfo,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableParser {
    pub table: TableSpec,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegexParser {
    pub regex: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Parser {
    Named(Named),
    Table(TableParser),
    Regex(RegexParser),
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub key: String,
    pub command: String,
    pub parser: Parser,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub summary: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volatile: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redact: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reject: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<usize>,
}
impl Item {
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.unwrap_or(5000))
    }
    pub fn limit(&self) -> usize {
        self.max_output_bytes.unwrap_or(16384)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusSpec {
    #[serde(default)]
    pub interrupt_on_timeout: bool,
    pub items: Vec<Item>,
}
/// 设备配置，由人用 CLI 登记，Agent 只能选择。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub schema: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default)]
    pub line_ending: LineEnding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<State>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub noise: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alerts: Vec<String>,
    #[serde(default)]
    pub shell: Shell,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusSpec>,
}
fn rules(list: &[String], field: &str, max: usize) -> Result<Vec<Rule>> {
    ensure!(list.len() <= max, "{field} 至多 {max} 条");
    list.iter()
        .enumerate()
        .map(|(i, s)| {
            Rule::profile(s, &format!("{field}[{i}]"))
                .map_err(|_| anyhow::anyhow!("{field}[{i}] 不是有效正则或超出规模限制"))
        })
        .collect()
}
fn one(s: &Option<String>, field: &str) -> Result<Option<Rule>> {
    s.as_ref()
        .map(|s| {
            Rule::profile(s, field)
                .map_err(|_| anyhow::anyhow!("{field} 不是有效正则或超出规模限制"))
        })
        .transpose()
}
fn pointer(s: &str) -> bool {
    s.starts_with('/') || s.starts_with("*/")
}
/// 编译后的 profile，每次调用按文件现状加载。
#[derive(Clone, Debug)]
pub struct Compiled {
    pub name: String,
    pub digest: String,
    pub prompt: Option<Rule>,
    pub continuation: Option<Rule>,
    pub states: Vec<(String, Rule)>,
    pub noise: Vec<Rule>,
    pub alerts: Vec<Rule>,
    pub posix: bool,
    pub ending: &'static [u8],
    pub interrupt: Vec<u8>,
    pub settle: Duration,
    pub ready_timeout: Duration,
    pub status: Option<StatusSpec>,
}
impl Profile {
    pub fn digest(&self) -> String {
        // serde_json 的对象按键排序，序列化结果即规范化 JSON
        let data = serde_json::to_vec(&serde_json::to_value(self).unwrap()).unwrap();
        hex::encode(Sha256::digest(data))[..16].to_owned()
    }
    pub fn compile(&self) -> Result<Compiled> {
        ensure!(self.schema == 1, "不支持的 profile 版本");
        ensure!(config::alias(&self.name), "name 须符合主机别名规则");
        ensure!(self.description.chars().count() <= 256, "description 过长");
        let states = {
            ensure!(self.states.len() <= 16, "states 至多 16 项");
            let mut names = BTreeSet::new();
            self.states
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    ensure!(
                        config::alias(&s.state)
                            && names.insert(&s.state)
                            && !matches!(s.state.as_str(), "continuation" | "busy" | "unknown"),
                        "states[{i}].state 无效或重复"
                    );
                    Ok((
                        s.state.clone(),
                        one(&Some(s.pattern.clone()), &format!("states[{i}].pattern"))?.unwrap(),
                    ))
                })
                .collect::<Result<Vec<_>>>()?
        };
        let interrupt = match &self.interrupt {
            None => vec![3],
            Some(s) => hex::decode(s)
                .ok()
                .filter(|b| (1..=16).contains(&b.len()))
                .context("interrupt 须为 1～16 字节的十六进制")?,
        };
        let settle = self.settle_ms.unwrap_or(100);
        ensure!(
            (10..=5000).contains(&settle),
            "settle_ms 须在 10～5000 之间"
        );
        let ready = self.ready_timeout_ms.unwrap_or(1500);
        ensure!(
            (100..=30000).contains(&ready),
            "ready_timeout_ms 须在 100～30000 之间"
        );
        if let Some(status) = &self.status {
            ensure!(
                (1..=32).contains(&status.items.len()),
                "status.items 须为 1～32 项"
            );
            let mut keys = BTreeSet::new();
            for (i, item) in status.items.iter().enumerate() {
                let at = format!("status.items[{i}]");
                let key = &item.key;
                ensure!(
                    (1..=64).contains(&key.len())
                        && key.as_bytes()[0].is_ascii_lowercase()
                        && key.bytes().all(|b| b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || matches!(b, b'_' | b'.'))
                        && keys.insert(key),
                    "{at}.key 无效或重复"
                );
                ensure!(
                    (1..=1024).contains(&item.command.len())
                        && !item.command.contains(['\r', '\n']),
                    "{at}.command 须为 1～1024 字节且不含 CR、LF"
                );
                ensure!(
                    item.timeout_ms.is_none_or(|t| (1..=30000).contains(&t)),
                    "{at}.timeout_ms 须在 1～30000 之间"
                );
                ensure!(
                    item.max_output_bytes
                        .is_none_or(|n| (1..=262144).contains(&n)),
                    "{at}.max_output_bytes 须在 1～262144 之间"
                );
                ensure!(
                    item.summary
                        .iter()
                        .chain(&item.volatile)
                        .all(|p| pointer(p)),
                    "{at} 的 summary、volatile 须为 JSON Pointer"
                );
                rules(&item.redact, &format!("{at}.redact"), 8)?;
                rules(&item.reject, &format!("{at}.reject"), 8)?;
                match &item.parser {
                    Parser::Regex(r) => {
                        Rule::profile(&r.regex, "regex")
                            .map_err(|_| anyhow::anyhow!("{at}.parser.regex 无效"))?;
                    }
                    Parser::Table(t) => ensure!(
                        t.table.key.as_ref().is_none_or(|k| !k.is_empty()),
                        "{at}.parser.table.key 不能为空"
                    ),
                    Parser::Named(_) => {}
                }
            }
        }
        Ok(Compiled {
            name: self.name.clone(),
            digest: self.digest(),
            prompt: one(&self.prompt, "prompt")?,
            continuation: one(&self.continuation, "continuation")?,
            states,
            noise: rules(&self.noise, "noise", MAX_RULES)?,
            alerts: rules(&self.alerts, "alerts", 16)?,
            posix: self.shell == Shell::Posix,
            ending: self.line_ending.bytes(),
            interrupt,
            settle: Duration::from_millis(settle),
            ready_timeout: Duration::from_millis(ready),
            status: self.status.clone(),
        })
    }
}
/// 内置 profile。
pub fn builtin() -> Profile {
    let item = |key: &str, command: &str, parser: Value, extra: Value| -> Item {
        let mut v = json!({"key":key,"command":command,"parser":parser});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(v).unwrap()
    };
    Profile {
        schema: 1,
        name: BUILTIN.into(),
        description: "通用 Linux shell（内置）".into(),
        line_ending: LineEnding::Cr,
        prompt: Some("[#$] $".into()),
        continuation: Some("^> $".into()),
        states: vec![
            State {
                state: "login".into(),
                pattern: r"(?i)(login|username)\s*: ?$".into(),
            },
            State {
                state: "password".into(),
                pattern: r"(?i)password\s*: ?$".into(),
            },
            State {
                state: "bootloader".into(),
                pattern: r"^(=>|ath>|U-Boot>) ?$".into(),
            },
        ],
        noise: vec![],
        alerts: vec![
            "Kernel panic".into(),
            r"(?i)\boops\b".into(),
            "Unable to handle kernel".into(),
            "segfault at".into(),
        ],
        shell: Shell::Posix,
        interrupt: None,
        settle_ms: None,
        ready_timeout_ms: None,
        status: Some(StatusSpec {
            interrupt_on_timeout: false,
            items: vec![
                item("uname", "uname -a", json!("text"), json!({})),
                item("version", "cat /proc/version", json!("text"), json!({})),
                item(
                    "uptime",
                    "cat /proc/uptime",
                    json!({"regex":r"^(?P<up>[0-9.]+) (?P<idle>[0-9.]+)"}),
                    json!({"volatile":["/up","/idle"]}),
                ),
                item(
                    "memory",
                    "cat /proc/meminfo",
                    json!("meminfo"),
                    json!({"summary":["/MemTotal","/MemAvailable"],"volatile":["/MemFree","/MemAvailable","/Cached","/Buffers","/Active","/Inactive","/Active(anon)","/Inactive(anon)","/Active(file)","/Inactive(file)","/AnonPages","/Mapped","/Shmem","/Slab","/SReclaimable","/SUnreclaim","/KernelStack","/PageTables","/Committed_AS","/Dirty","/Writeback","/KReclaimable","/Percpu","/VmallocUsed"]}),
                ),
                item(
                    "loadavg",
                    "cat /proc/loadavg",
                    json!({"regex":r"^(?P<load1>\S+) (?P<load5>\S+) (?P<load15>\S+) (?P<running>\d+)/(?P<total>\d+)"}),
                    json!({"volatile":["/load1","/load5","/load15","/running","/total"]}),
                ),
                item(
                    "processes",
                    "ps",
                    json!({"table":{"key":"COMMAND"}}),
                    json!({"volatile":["*/PID","*/VSZ","*/STAT","*/RSS","*/TIME","*/%CPU","*/%MEM","*/TTY","*/START"],"max_output_bytes":65536}),
                ),
            ],
        }),
    }
}

impl Paths {
    pub fn profiles(&self) -> PathBuf {
        self.config.join("profiles")
    }
    pub fn bindings_file(&self) -> PathBuf {
        self.config.join("bindings.json")
    }
}
fn read(path: &std::path::Path) -> Result<Profile> {
    config::check(path, false)?;
    ensure!(path.metadata()?.len() <= MAX_SIZE, "profile 超过 256 KiB");
    serde_json::from_slice(&fs::read(path)?)
        .map_err(|e| anyhow::anyhow!("{} 格式错误：{e}", path.display()))
}
/// 按名称读取 profile，不存在时为 None。
pub fn load(paths: &Paths, name: &str) -> Result<Option<Profile>> {
    if name == BUILTIN {
        return Ok(Some(builtin()));
    }
    ensure!(config::alias(name), "profile 名称无效");
    let path = paths.profiles().join(format!("{name}.json"));
    if !path.try_exists()? {
        return Ok(None);
    }
    let p = read(&path)?;
    ensure!(p.name == name, "文件名与 name 不一致");
    Ok(Some(p))
}
/// 内置与用户 profile，按名称排序。
pub fn all(paths: &Paths) -> Result<Vec<Profile>> {
    let mut list = vec![builtin()];
    let dir = paths.profiles();
    if dir.try_exists()? {
        config::check(&dir, true)?;
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let Some(name) = path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_suffix(".json"))
            else {
                continue;
            };
            if let Some(p) = load(paths, name)? {
                list.push(p)
            }
        }
    }
    list.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(list)
}

/// status 总览中的 profile 列表；单个文件损坏时只标注该项，不影响其他项。
pub fn summary(paths: &Paths) -> Vec<Value> {
    let mut list = vec![json!({"name":BUILTIN,"description":builtin().description})];
    let dir = paths.profiles();
    let Ok(entries) = fs::read_dir(&dir) else {
        return list;
    };
    if config::check(&dir, true).is_err() {
        list.push(json!({"name":null,"error":"profiles 目录权限异常"}));
        return list;
    }
    let mut users = vec![];
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_suffix(".json"))
        else {
            continue;
        };
        users.push(
            match load(paths, name).and_then(|p| {
                let p = p.context("已删除")?;
                p.compile()?;
                Ok(p)
            }) {
                Ok(p) => json!({"name":p.name,"description":p.description}),
                Err(e) => json!({"name":name,"error":e.to_string()}),
            },
        );
    }
    users.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    list.extend(users);
    list
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub host: String,
    pub target: String,
    pub port: String,
    pub profile: String,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bindings {
    pub schema: u32,
    pub bindings: Vec<Binding>,
}
pub fn bindings(paths: &Paths) -> Result<Vec<Binding>> {
    let path = paths.bindings_file();
    if !path.try_exists()? {
        return Ok(vec![]);
    }
    config::check(&path, false)?;
    let b: Bindings =
        serde_json::from_slice(&fs::read(&path)?).context("bindings.json 格式错误")?;
    ensure!(b.schema == 1, "不支持的绑定版本");
    Ok(b.bindings)
}
/// 端口绑定的 profile：Some(Ok(name)) 有效，Some(Err(())) 主机已改为另一台设备。
pub fn bound(
    list: &[Binding],
    alias: &str,
    host: &Host,
    port: &str,
) -> Option<std::result::Result<String, ()>> {
    let b = list.iter().find(|b| b.host == alias && b.port == port)?;
    Some(if b.target == host.target(alias) {
        Ok(b.profile.clone())
    } else {
        Err(())
    })
}

/// 服务端加载并编译 profile，失败返回 PROFILE_UNKNOWN。
pub async fn compiled(paths: &Paths, name: &str) -> crate::Result<Compiled> {
    let paths = paths.clone();
    let owned = name.to_owned();
    let unknown = |stage: &str, e: String| {
        Error::new("PROFILE_UNKNOWN", "profile 不存在或校验失败")
            .with(json!({"profile":name,"stage":stage,"cause":e}))
    };
    let loaded = tokio::task::spawn_blocking(move || load(&paths, &owned))
        .await
        .map_err(|_| Error::stage("INTERNAL_ERROR", "profile", "profile 读取任务中断"))?
        .map_err(|e| unknown("load", e.to_string()))?
        .ok_or_else(|| unknown("load", "未登记".into()))?;
    loaded
        .compile()
        .map_err(|e| unknown("validate", e.to_string()))
}

fn write_json(path: &std::path::Path, v: &impl Serialize) -> Result<()> {
    let mut data = serde_json::to_vec_pretty(v)?;
    data.push(b'\n');
    config::replace(path, &data, &mut false)
}
fn save_bindings(paths: &Paths, list: Vec<Binding>) -> Result<()> {
    write_json(
        &paths.bindings_file(),
        &Bindings {
            schema: 1,
            bindings: list,
        },
    )
}
/// 校验 profile 文件，返回其内容与 digest。
pub fn check(file: &std::path::Path) -> Result<Profile> {
    ensure!(file.metadata()?.len() <= MAX_SIZE, "profile 超过 256 KiB");
    let p: Profile =
        serde_json::from_slice(&fs::read(file)?).map_err(|e| anyhow::anyhow!("格式错误：{e}"))?;
    p.compile()?;
    ensure!(p.name != BUILTIN, "不得与内置 profile 同名");
    Ok(p)
}
pub fn add(paths: &Paths, file: &std::path::Path, replace: bool) -> Result<Profile> {
    let p = check(file)?;
    let _lock = paths.lock()?;
    config::directory(&paths.profiles())?;
    let path = paths.profiles().join(format!("{}.json", p.name));
    let exists = path.try_exists()?;
    ensure!(
        replace || !exists,
        "profile {} 已存在，替换请加 --replace",
        p.name
    );
    if !exists {
        ensure!(
            all(paths)?.len() <= MAX_PROFILES,
            "profile 至多 {MAX_PROFILES} 个"
        );
    }
    write_json(&path, &p)?;
    Ok(p)
}
pub fn remove(paths: &Paths, name: &str) -> Result<()> {
    ensure!(name != BUILTIN, "不能删除内置 profile");
    let _lock = paths.lock()?;
    ensure!(load(paths, name)?.is_some(), "profile {name} 不存在");
    let users: Vec<_> = bindings(paths)?
        .into_iter()
        .filter(|b| b.profile == name)
        .map(|b| format!("{} {}", b.host, b.port))
        .collect();
    ensure!(users.is_empty(), "profile 仍被绑定：{}", users.join("、"));
    let devices: Vec<_> = crate::device::load(paths)?
        .into_iter()
        .filter(|d| d.profile.as_deref() == Some(name))
        .map(|d| d.name)
        .collect();
    ensure!(
        devices.is_empty(),
        "profile 仍被设备使用：{}",
        devices.join("、")
    );
    fs::remove_file(paths.profiles().join(format!("{name}.json")))?;
    Ok(())
}
pub fn bind(paths: &Paths, alias: &str, port: &str, name: &str) -> Result<Binding> {
    let _lock = paths.lock()?;
    let catalog = paths.snapshot()?;
    let Some(host) = catalog.hosts.get(alias) else {
        bail!("主机 {alias} 未登记")
    };
    let port = host
        .platform
        .port(port)
        .map_err(|_| anyhow::anyhow!("端口名无效"))?;
    let Some(p) = load(paths, name)? else {
        bail!("profile {name} 不存在")
    };
    p.compile()?;
    let mut list = bindings(paths)?;
    list.retain(|b| !(b.host == alias && b.port == port));
    let b = Binding {
        host: alias.into(),
        target: host.target(alias),
        port,
        profile: name.into(),
    };
    list.push(b.clone());
    save_bindings(paths, list)?;
    Ok(b)
}
pub fn unbind(paths: &Paths, alias: &str, port: &str) -> Result<()> {
    let _lock = paths.lock()?;
    let mut list = bindings(paths)?;
    let before = list.len();
    // 主机仍登记时按平台规范名精确匹配（Linux 区分大小写）；主机已删除时无从得知平台，按不区分大小写匹配
    let canonical = paths
        .snapshot()?
        .hosts
        .get(alias)
        .and_then(|h| h.platform.port(port).ok());
    list.retain(|b| {
        let same = match &canonical {
            Some(p) => b.port == *p,
            None => b.port == port || b.port.eq_ignore_ascii_case(port),
        };
        !(b.host == alias && same)
    });
    ensure!(list.len() < before, "{alias} {port} 没有绑定");
    save_bindings(paths, list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn paths(root: &std::path::Path) -> Paths {
        let p = Paths {
            home: root.into(),
            config: root.join("c"),
            data: root.join("d"),
            run: root.join("r"),
            logs: root.join("s/logs"),
            unit: root.join("unit"),
        };
        config::directory(&p.config).unwrap();
        let host = json!({"platform":"linux-x64","address":"192.0.2.1","user":"u","port":22,"auth":{"kind":"agent"}});
        let file = p.config.join("hosts.json");
        fs::write(&file, json!({"schema":1,"hosts":{"lab":host}}).to_string()).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        p
    }
    fn file(root: &std::path::Path, v: Value) -> PathBuf {
        let path = root.join(format!("in-{}.json", crate::random::<4>()));
        fs::write(&path, v.to_string()).unwrap();
        path
    }
    #[test]
    fn builtin_compiles_and_digest_is_stable() {
        let c = builtin().compile().unwrap();
        assert!(c.posix && c.prompt.is_some());
        assert_eq!(c.digest.len(), 16);
        let round: Profile =
            serde_json::from_value(serde_json::to_value(builtin()).unwrap()).unwrap();
        assert_eq!(round.digest(), c.digest);
    }
    #[test]
    fn cli_transactions() {
        // R1：非法 profile、同名内置、并发 add、仍被绑定时删除、绑定不存在的 profile、名为 bindings 的 profile
        let root = tempfile::tempdir().unwrap();
        let p = paths(root.path());
        let base = json!({"schema":1,"name":"ash","prompt":"[#$] $","shell":"posix"});
        for bad in [
            json!({"schema":1,"name":"ash","prompt":"("}),
            json!({"schema":1,"name":"ash","unknown":1}),
            json!({"schema":1,"name":"linux-sh"}),
            json!({"schema":1,"name":"ash","status":{"items":[{"key":"A","command":"x","parser":"text"}]}}),
            json!({"schema":1,"name":"ash","status":{"items":[{"key":"a","command":"x","parser":{"table":{},"x":1}}]}}),
        ] {
            assert!(
                add(&p, &file(root.path(), bad.clone()), false).is_err(),
                "{bad}"
            );
        }
        assert!(!p.profiles().join("ash.json").exists());
        let threads: Vec<_> = (0..4)
            .map(|i| {
                let p = p.clone();
                let mut v = base.clone();
                v["description"] = json!(format!("v{i}"));
                let f = file(root.path(), v);
                std::thread::spawn(move || add(&p, &f, true).unwrap())
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let saved = load(&p, "ash").unwrap().unwrap();
        assert!(saved.description.starts_with('v'));
        config::check(&p.profiles().join("ash.json"), false).unwrap();
        assert!(add(&p, &file(root.path(), base.clone()), false).is_err());
        assert!(bind(&p, "lab", "/dev/ttyUSB0", "missing").is_err());
        let b = bind(&p, "lab", "/dev/ttyUSB0", "ash").unwrap();
        assert_eq!(b.target.len(), 64);
        let mut named = base.clone();
        named["name"] = json!("bindings");
        add(&p, &file(root.path(), named), false).unwrap();
        assert_eq!(bindings(&p).unwrap(), vec![b.clone()]);
        assert!(
            remove(&p, "ash")
                .unwrap_err()
                .to_string()
                .contains("lab /dev/ttyUSB0")
        );
        remove(&p, "bindings").unwrap();
        let catalog = p.snapshot().unwrap();
        let host = &catalog.hosts["lab"];
        assert_eq!(
            bound(&bindings(&p).unwrap(), "lab", host, "/dev/ttyUSB0"),
            Some(Ok("ash".into()))
        );
        // 同名别名登记到另一地址后绑定失效
        let mut moved = host.clone();
        moved.address = "192.0.2.2".into();
        assert_eq!(
            bound(&bindings(&p).unwrap(), "lab", &moved, "/dev/ttyUSB0"),
            Some(Err(()))
        );
        // Linux 端口名区分大小写：只解除完全相同的端口，大小写不同的不存在时报错
        bind(&p, "lab", "/dev/ttyusb0", "ash").unwrap();
        assert!(unbind(&p, "lab", "/dev/TTYUSB0").is_err());
        unbind(&p, "lab", "/dev/ttyUSB0").unwrap();
        let left = bindings(&p).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].port, "/dev/ttyusb0");
        unbind(&p, "lab", "/dev/ttyusb0").unwrap();
        remove(&p, "ash").unwrap();
        assert_eq!(all(&p).unwrap().len(), 1);
    }
}
