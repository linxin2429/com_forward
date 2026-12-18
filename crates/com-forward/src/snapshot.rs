use crate::{
    Error, Result,
    config::{self, Paths},
    exec::{Plan, Run},
    expect::{self, End, Rule},
    now,
    profile::{self, Item, Named, Parser},
    random,
    session::{BUDGET, Session},
    valid_id,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::Instant;

const MAX_FILES: usize = 1000;
const MAX_BYTES: u64 = 64 << 20;
const MEMORY_MAX: usize = 16;
/// structuredContent 的上限；rmcp 同时携带文本副本，整个响应约为两倍
const RESPONSE_MAX: usize = 30 << 10;
const MAX_CHANGES: usize = 50;
const PARSED_MAX: usize = 256 << 10;

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Detail {
    Summary,
    Full,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Status {
    /// 给出时采集设备状态，其余参数只在此时有效
    #[schemars(regex(pattern = r"^s_[0-9a-f]{32}$"))]
    pub session_id: Option<String>,
    /// 只采集这些项，默认全部
    pub items: Option<Vec<String>>,
    /// 给本次快照打标签
    #[schemars(regex(pattern = r"^[A-Za-z0-9_.-]{1,64}$"))]
    pub label: Option<String>,
    /// previous、标签或 snapshot_id，只返回差异
    pub baseline: Option<String>,
    /// 对比详略，默认 summary
    pub detail: Option<Detail>,
    /// 临时 profile，通常不填
    pub profile: Option<String>,
}
impl Status {
    /// 不带 session_id 时不接受其余参数。
    pub fn overview_only(&self) -> Result<()> {
        for (name, set) in [
            ("items", self.items.is_some()),
            ("label", self.label.is_some()),
            ("baseline", self.baseline.is_some()),
            ("detail", self.detail.is_some()),
            ("profile", self.profile.is_some()),
        ] {
            if set {
                let mut e = Error::field(name);
                e.message = "该参数只在带 session_id 时有效".into();
                return Err(e);
            }
        }
        Ok(())
    }
}
fn label_ok(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// log_mode=off 时只在内存中保存的快照与标签，会话释放即删除。
#[derive(Default)]
pub struct Memory {
    snapshots: VecDeque<(String, Value)>,
    labels: HashMap<String, String>,
    previous: Option<String>,
}
impl Memory {
    fn find(&self, which: &str) -> Option<(String, Value)> {
        let id = match which {
            "previous" => self.previous.clone()?,
            s if valid_id(s, "snap_") => s.to_owned(),
            s => self.labels.get(s)?.clone(),
        };
        self.snapshots.iter().find(|(i, _)| *i == id).cloned()
    }
    fn save(&mut self, id: &str, v: Value, label: Option<&str>) {
        if self.snapshots.len() >= MEMORY_MAX {
            self.snapshots.pop_front();
        }
        self.snapshots.push_back((id.into(), v));
        self.previous = Some(id.into());
        if let Some(l) = label {
            self.labels.insert(l.into(), id.into());
        }
    }
}

impl Paths {
    pub fn snapshots(&self) -> PathBuf {
        self.logs.with_file_name("snapshots")
    }
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    labels: BTreeMap<String, String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    schema: u32,
    entries: BTreeMap<String, Entry>,
}
fn read_index(dir: &Path) -> anyhow::Result<Index> {
    let path = dir.join("index.json");
    if !path.try_exists()? {
        return Ok(Index {
            schema: 1,
            entries: BTreeMap::new(),
        });
    }
    config::check(&path, false)?;
    let index: Index = serde_json::from_slice(&fs::read(&path)?)?;
    anyhow::ensure!(index.schema == 1, "不支持的快照索引版本");
    Ok(index)
}
fn file_id(name: &str) -> Option<&str> {
    name.strip_suffix(".json")
        .filter(|id| valid_id(id, "snap_"))
}
fn load_file(dir: &Path, id: &str) -> anyhow::Result<Option<Value>> {
    let path = dir.join(format!("{id}.json"));
    if !path.try_exists()? {
        return Ok(None);
    }
    config::check(&path, false)?;
    Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
}
/// 按标签、previous 或 snapshot_id 从文件读取基线。
fn find_file(paths: &Paths, key: &str, which: &str) -> anyhow::Result<Option<(String, Value)>> {
    let dir = paths.snapshots();
    if !dir.try_exists()? {
        return Ok(None);
    }
    config::check(&dir, true)?;
    let id = if valid_id(which, "snap_") {
        which.to_owned()
    } else {
        let index = read_index(&dir)?;
        let Some(entry) = index.entries.get(key) else {
            return Ok(None);
        };
        match if which == "previous" {
            entry.previous.clone()
        } else {
            entry.labels.get(which).cloned()
        } {
            Some(id) => id,
            None => return Ok(None),
        }
    };
    Ok(load_file(&dir, &id)?.map(|v| (id, v)))
}
struct SaveError {
    stage: &'static str,
    path: PathBuf,
    cause: String,
}
impl SaveError {
    fn json(&self) -> Value {
        json!({"code":"SNAPSHOT_SAVE_FAILED","message":"快照保存失败，结果本身可用，该快照不可作为基线","details":{"stage":self.stage,"path":self.path,"cause":self.cause}})
    }
}
fn stage<E: std::fmt::Display>(stage: &'static str, path: &Path) -> impl Fn(E) -> SaveError {
    let path = path.to_owned();
    move |e| SaveError {
        stage,
        path: path.clone(),
        cause: e.to_string(),
    }
}
/// 先按配额清理最旧的受管文件，再用临时文件加原子改名写入。不跟随链接，非受管文件不删除。
fn save_file(paths: &Paths, id: &str, data: &[u8]) -> std::result::Result<PathBuf, SaveError> {
    let dir = paths.snapshots();
    config::directory(dir.parent().unwrap()).map_err(stage("create", &dir))?;
    config::directory(&dir).map_err(stage("create", &dir))?;
    let mut files = vec![];
    for entry in fs::read_dir(&dir).map_err(stage("cleanup", &dir))? {
        let path = entry.map_err(stage("cleanup", &dir))?.path();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if file_id(name).is_none() || config::check(&path, false).is_err() {
            continue;
        }
        let m = path.symlink_metadata().map_err(stage("cleanup", &path))?;
        files.push((
            m.modified().map_err(stage("cleanup", &path))?,
            m.len(),
            path,
        ));
    }
    files.sort();
    let mut bytes: u64 = files.iter().map(|f| f.1).sum();
    let mut files = VecDeque::from(files);
    while files.len() + 1 > MAX_FILES || bytes + data.len() as u64 > MAX_BYTES {
        let Some((_, size, old)) = files.pop_front() else {
            return Err(SaveError {
                stage: "quota",
                path: dir,
                cause: "单个快照超过配额".into(),
            });
        };
        fs::remove_file(&old).map_err(stage("cleanup", &old))?;
        bytes -= size;
    }
    let path = dir.join(format!("{id}.json"));
    let mut temp = tempfile::NamedTempFile::new_in(&dir).map_err(stage("write", &dir))?;
    temp.write_all(data).map_err(stage("write", &path))?;
    temp.as_file().sync_all().map_err(stage("write", &path))?;
    temp.persist(&path)
        .map_err(|e| stage("rename", &path)(e.error))?;
    fs::File::open(&dir)
        .and_then(|d| d.sync_all())
        .map_err(stage("rename", &dir))?;
    Ok(path)
}
/// 文件改名成功后再更新 previous 和标签。
fn commit_index(paths: &Paths, key: &str, id: &str, label: Option<&str>) -> anyhow::Result<()> {
    let dir = paths.snapshots();
    let lock = config::lock_file(&dir.join("index.lock"))?;
    lock.lock()?;
    let mut index = read_index(&dir)?;
    let entry = index.entries.entry(key.into()).or_default();
    entry.previous = Some(id.into());
    if let Some(l) = label {
        entry.labels.insert(l.into(), id.into());
    }
    let mut data = serde_json::to_vec_pretty(&index)?;
    data.push(b'\n');
    config::replace(&dir.join("index.json"), &data, &mut false)
}

/// 解析脱敏后的文本，失败时返回原因。
fn parse(parser: &Parser, text: &str) -> std::result::Result<Value, String> {
    let lines = || {
        text.lines()
            .map(str::trim_end)
            .filter(|l| !l.trim().is_empty())
    };
    let v = match parser {
        Parser::Named(Named::Text) => json!(text),
        Parser::Named(Named::Lines) => json!(lines().collect::<Vec<_>>()),
        Parser::Named(Named::Kv) => {
            let mut map = Map::new();
            for line in lines() {
                let line = line.trim();
                let at = [
                    line.find('=').map(|i| (i, 1)),
                    line.find(": ").map(|i| (i, 2)),
                ]
                .into_iter()
                .flatten()
                .min();
                let Some((i, n)) = at else { continue };
                let key = line[..i].trim();
                let mut value = line[i + n..].trim();
                for q in ['\'', '"'] {
                    if value.len() >= 2 && value.starts_with(q) && value.ends_with(q) {
                        value = &value[1..value.len() - 1]
                    }
                }
                match map.get_mut(key) {
                    Some(Value::Array(a)) => a.push(json!(value)),
                    Some(old) => *old = json!([old.clone(), value]),
                    None => {
                        map.insert(key.into(), json!(value));
                    }
                }
            }
            if map.is_empty() {
                return Err("没有键值行".into());
            }
            Value::Object(map)
        }
        Parser::Named(Named::Meminfo) => {
            let mut map = Map::new();
            for line in lines() {
                if let Some((k, v)) = line.split_once(':')
                    && let Some(n) = v
                        .split_whitespace()
                        .next()
                        .and_then(|n| n.parse::<u64>().ok())
                {
                    map.insert(k.trim().into(), json!(n));
                }
            }
            if map.is_empty() {
                return Err("没有 meminfo 行".into());
            }
            Value::Object(map)
        }
        Parser::Table(t) => {
            let mut all = lines();
            let columns: Vec<&str> = all.next().ok_or("没有表头")?.split_whitespace().collect();
            if let Some(k) = &t.table.key
                && !columns.contains(&k.as_str())
            {
                return Err(format!("表头中没有列 {k}"));
            }
            let rows: Vec<Vec<String>> = all
                .map(|line| {
                    let mut cells = vec![];
                    let mut rest = line.trim_start();
                    while cells.len() + 1 < columns.len() && !rest.is_empty() {
                        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                        cells.push(rest[..end].to_owned());
                        rest = rest[end..].trim_start();
                    }
                    cells.push(rest.trim_end().to_owned());
                    cells.resize(columns.len(), String::new());
                    cells
                })
                .collect();
            json!({"columns":columns,"rows":rows})
        }
        Parser::Regex(r) => {
            let re = expect::regex(&r.regex, "regex").map_err(|_| "正则无效")?;
            let object = |c: regex::Captures| {
                let mut o = Map::new();
                for name in re.capture_names().flatten() {
                    if let Some(m) = c.name(name) {
                        let s = m.as_str();
                        let v = s
                            .parse::<i64>()
                            .map(|n| json!(n))
                            .or_else(|_| s.parse::<f64>().map(|n| json!(n)))
                            .unwrap_or_else(|_| json!(s));
                        o.insert(name.into(), v);
                    }
                }
                Value::Object(o)
            };
            if r.all {
                json!(re.captures_iter(text).map(object).collect::<Vec<_>>())
            } else {
                object(re.captures(text).ok_or("没有匹配")?)
            }
        }
    };
    if serde_json::to_vec(&v).unwrap().len() > PARSED_MAX {
        return Err("解析结果超过 256 KiB".into());
    }
    Ok(v)
}
fn is_table(parser: &Parser) -> bool {
    matches!(parser, Parser::Table(_))
}
/// 默认摘要。
fn brief(item: &Item, v: &Value) -> Value {
    match (&item.parser, v) {
        (Parser::Table(_), _) => {
            let n = v["rows"].as_array().map_or(0, Vec::len);
            if n <= 20 {
                v.clone()
            } else {
                json!({"rows":n})
            }
        }
        (_, Value::String(s)) => json!({"value":s.chars().take(256).collect::<String>()}),
        (_, Value::Array(a)) if a.len() <= 8 => json!({"value":a}),
        (_, Value::Array(a)) => json!({"value":{"count":a.len(),"head":&a[..8]}}),
        (_, Value::Object(o)) => {
            let picked: Map<String, Value> = if item.summary.is_empty() {
                o.iter()
                    .take(8)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            } else {
                item.summary
                    .iter()
                    .filter_map(|p| {
                        v.pointer(p)
                            .map(|x| (p.trim_start_matches('/').to_owned(), x.clone()))
                    })
                    .collect()
            };
            json!({"value":picked})
        }
        _ => json!({"value":v}),
    }
}

fn escape(s: &str) -> String {
    s.replace('~', "~0").replace('/', "~1")
}
struct Differ<'a> {
    key: &'a str,
    volatile: Vec<Vec<String>>,
    changes: &'a mut Vec<Value>,
    omitted: &'a mut usize,
    count: usize,
}
impl Differ<'_> {
    fn volatile(&self, path: &[String]) -> bool {
        self.volatile
            .iter()
            .any(|p| p.len() <= path.len() && p.iter().zip(path).all(|(a, b)| a == "*" || a == b))
    }
    fn push(&mut self, path: &[String], mut change: Value) {
        self.count += 1;
        if self.changes.len() >= MAX_CHANGES {
            *self.omitted += 1;
            return;
        }
        let pointer: String = path.iter().map(|s| format!("/{}", escape(s))).collect();
        change["key"] = json!(self.key);
        change["path"] = json!(if pointer.is_empty() {
            "/".into()
        } else {
            pointer
        });
        self.changes.push(change)
    }
    fn value(&mut self, path: &mut Vec<String>, a: &Value, b: &Value) {
        if self.volatile(path) {
            return;
        }
        match (a, b) {
            (Value::Object(x), Value::Object(y)) => {
                let keys: std::collections::BTreeSet<_> = x.keys().chain(y.keys()).collect();
                for k in keys {
                    path.push(k.clone());
                    match (x.get(k), y.get(k)) {
                        (Some(a), Some(b)) => self.value(path, a, b),
                        (Some(_), None) if !self.volatile(path) => {
                            self.push(path, json!({"change":"removed"}))
                        }
                        (None, Some(_)) if !self.volatile(path) => {
                            self.push(path, json!({"change":"added"}))
                        }
                        _ => {}
                    }
                    path.pop();
                }
            }
            (Value::Array(x), Value::Array(y)) => {
                for i in 0..x.len().max(y.len()) {
                    path.push(i.to_string());
                    match (x.get(i), y.get(i)) {
                        (Some(a), Some(b)) => self.value(path, a, b),
                        (Some(_), None) => self.push(path, json!({"change":"removed"})),
                        (None, Some(_)) => self.push(path, json!({"change":"added"})),
                        _ => {}
                    }
                    path.pop();
                }
            }
            _ if a == b => {}
            _ => {
                let mut c = json!({"before":a,"after":b});
                if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
                    c["delta"] = json!(y - x)
                } else if let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) {
                    c["delta"] = json!(y - x)
                }
                self.push(path, c)
            }
        }
    }
    /// 表格按 key 列逐行比较，同一 key 的多行按出现顺序配对，行数变化单独报告。
    fn table(&mut self, a: &Value, b: &Value, key: Option<&str>) {
        let rows = |v: &Value| -> Vec<(String, Value)> {
            let columns: Vec<String> = v["columns"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c.as_str().map(str::to_owned))
                .collect();
            let at = key.and_then(|k| columns.iter().position(|c| c == k));
            v["rows"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .map(|(i, row)| {
                    let cells = row.as_array().cloned().unwrap_or_default();
                    let object: Map<String, Value> =
                        columns.iter().cloned().zip(cells.iter().cloned()).collect();
                    let k = at
                        .and_then(|j| cells.get(j)?.as_str().map(str::to_owned))
                        .unwrap_or_else(|| i.to_string());
                    (k, Value::Object(object))
                })
                .collect()
        };
        let group = |list: Vec<(String, Value)>| {
            let mut m: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for (k, v) in list {
                m.entry(k).or_default().push(v)
            }
            m
        };
        let (x, y) = (group(rows(a)), group(rows(b)));
        let keys: std::collections::BTreeSet<_> = x.keys().chain(y.keys()).cloned().collect();
        for k in keys {
            let mut path = vec![k.clone()];
            let (ra, rb) = (
                x.get(&k).map_or(&[][..], Vec::as_slice),
                y.get(&k).map_or(&[][..], Vec::as_slice),
            );
            match (ra.len(), rb.len()) {
                (0, _) => self.push(&path, json!({"change":"added"})),
                (_, 0) => self.push(&path, json!({"change":"removed"})),
                (n, m) => {
                    if n != m {
                        self.push(&path, json!({"change":"count","before":n,"after":m}))
                    }
                    for (a, b) in ra.iter().zip(rb) {
                        self.value(&mut path, a, b)
                    }
                }
            }
        }
    }
}

struct Outcome {
    key: String,
    status: &'static str,
    reason: Option<&'static str>,
    value: Option<Value>,
    exit_code: Option<u16>,
    failed_checks: Vec<Value>,
    output: Option<String>,
    error: Option<String>,
}
impl Outcome {
    fn skipped(key: &str, reason: &'static str) -> Self {
        Self {
            key: key.into(),
            status: "skipped",
            reason: Some(reason),
            value: None,
            exit_code: None,
            failed_checks: vec![],
            output: None,
            error: None,
        }
    }
    /// 非 ok 项给出状态、退出码、失败检查和脱敏输出尾部。
    fn failure(&self) -> Value {
        let mut v = json!({"status":self.status});
        if let Some(r) = self.reason {
            v["reason"] = json!(r)
        }
        if let Some(c) = self.exit_code {
            v["exit_code"] = json!(c)
        }
        if !self.failed_checks.is_empty() {
            v["failed_checks"] = json!(self.failed_checks)
        }
        if let Some(e) = &self.error {
            v["error"] = json!(e)
        }
        if let Some(out) = &self.output {
            let from = out.len().saturating_sub(1024);
            let from = (from..=out.len())
                .find(|&i| out.is_char_boundary(i))
                .unwrap();
            v["output"] = json!(&out[from..])
        }
        v
    }
    fn stored(&self) -> Value {
        let mut v = self.failure();
        if let Some(value) = &self.value {
            v["value"] = value.clone()
        }
        if self.status == "parse_failed"
            && let Some(out) = &self.output
        {
            v["output"] = json!(out)
        }
        v
    }
}
fn redact(item: &Item, text: &str) -> String {
    let mut out = text.to_owned();
    for (i, p) in item.redact.iter().enumerate() {
        if let Ok(re) = expect::regex(p, &format!("redact[{i}]")) {
            out = re.replace_all(&out, "***").into_owned()
        }
    }
    out
}
fn size(v: &Value) -> usize {
    serde_json::to_vec(v).unwrap().len()
}
/// 按最终序列化大小裁剪：先截短 changes 的前后值，再依次把最大的项降为 truncated。
fn fit(r: &mut Value) -> bool {
    if size(r) <= RESPONSE_MAX {
        return false;
    }
    if let Some(changes) = r["changes"].as_array_mut() {
        for c in changes {
            for side in ["before", "after"] {
                if let Some(v) = c.get_mut(side) {
                    let text = match &*v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    if text.len() > 256 {
                        *v = json!(expect::clip(&text, 256))
                    }
                }
            }
        }
    }
    while size(r) > RESPONSE_MAX {
        let Some(items) = r["items"].as_object_mut() else {
            break;
        };
        let Some(key) = items
            .iter()
            .filter(|(_, v)| v.get("truncated").is_none())
            .max_by_key(|(_, v)| size(v))
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        items.insert(key, json!({"truncated":true}));
    }
    while size(r) > RESPONSE_MAX && r["changes"].as_array().is_some_and(|c| !c.is_empty()) {
        r["changes"].as_array_mut().unwrap().pop();
        r["changes_omitted"] = json!(r["changes_omitted"].as_u64().unwrap_or(0) + 1);
    }
    true
}

impl Session {
    /// 带 session_id 的 status：按 profile 采集设备状态快照（0013 §5）。
    pub async fn status(&self, a: Status, start: Instant) -> Result<Value> {
        let deadline = start + BUDGET;
        if let Some(l) = &a.label
            && !label_ok(l)
        {
            return Err(Error::field("label"));
        }
        if let Some(b) = &a.baseline
            && b != "previous"
            && !valid_id(b, "snap_")
            && !label_ok(b)
        {
            return Err(Error::field("baseline"));
        }
        let registry = self
            .registry
            .upgrade()
            .ok_or_else(|| Error::stage("SERVICE_STOPPING", "shutdown", "服务正在停止"))?;
        let paths = registry.paths.clone();
        let name = a.profile.clone().or_else(|| self.profile.clone());
        let compiled = match &name {
            Some(n) => Some(profile::compiled(&paths, n).await?),
            None => None,
        };
        let Some((compiled, spec)) = compiled.and_then(|c| c.status.clone().map(|s| (c, s))) else {
            let mut e = Error::field("session_id");
            e.message = "会话未绑定含状态命令的 profile，不采集设备状态；可在 open 时指定 profile，或由人绑定".into();
            return Err(e);
        };
        let items: Vec<Item> = match &a.items {
            None => spec.items.clone(),
            Some(keys) => {
                if keys.is_empty() {
                    return Err(Error::field("items"));
                }
                let mut picked = vec![];
                for (i, k) in keys.iter().enumerate() {
                    let item = spec
                        .items
                        .iter()
                        .find(|it| &it.key == k)
                        .ok_or_else(|| Error::field(format!("items[{i}]")))?;
                    if !picked.iter().any(|p: &Item| p.key == *k) {
                        picked.push(item.clone())
                    }
                }
                picked
            }
        };
        let host = registry.host(&self.host).await?;
        let target = host.target(&self.host);
        let key = format!("{target}|{}|{}", self.settings.port, compiled.name);
        let memory_only = self.path.is_none();
        // 先固定基线，之后的保存不影响本次对比
        let baseline = match &a.baseline {
            None => None,
            Some(which) => {
                let found = if memory_only {
                    self.core.lock().unwrap().memory.find(which)
                } else {
                    let (paths, key, which) = (paths.clone(), key.clone(), which.clone());
                    tokio::task::spawn_blocking(move || find_file(&paths, &key, &which))
                        .await
                        .map_err(|_| {
                            Error::stage("INTERNAL_ERROR", "snapshot", "快照读取任务中断")
                        })?
                        .ok()
                        .flatten()
                };
                Some(found.ok_or_else(|| {
                    Error::new(
                        "SNAPSHOT_NOT_FOUND",
                        "基线不存在、已清理或标签无效，请重新做基线",
                    )
                    .with(json!({"baseline":which}))
                })?)
            }
        };
        let permit = self.permit("status")?;
        if let Some(e) = self.closed_error() {
            return Err(e);
        }
        self.core.lock().unwrap().waiting = None;
        let learned = self.core.lock().unwrap().learned.clone();
        let mut plan = Plan::new(
            Some(&compiled),
            None,
            learned.as_deref(),
            [("until", &[]), ("expect", &[]), ("reject", &[])],
        )?;
        let mut run = Run::new(self, "status", deadline, permit);
        let snapshot_id = format!("snap_{}", random::<16>());
        run.call_id = snapshot_id.clone();
        let mut outcomes: Vec<Outcome> = vec![];
        let mut stop: Option<&'static str> = None;
        let mut failure = None;
        for item in &items {
            if let Some(reason) = stop {
                outcomes.push(Outcome::skipped(&item.key, reason));
                continue;
            }
            if deadline.saturating_duration_since(Instant::now()) < item.timeout() {
                stop = Some("budget");
                outcomes.push(Outcome::skipped(&item.key, "budget"));
                continue;
            }
            run.mark("begin", json!({"item":item.key}));
            let result = self
                .item(&mut run, &mut plan, item, spec.interrupt_on_timeout)
                .await;
            match result {
                Ok((outcome, next_stop)) => {
                    run.mark("end", json!({"item":item.key,"status":outcome.status}));
                    run.completed.push(json!(outcome.status == "ok"));
                    outcomes.push(outcome);
                    stop = next_stop;
                }
                Err(e) if e.code == "DEVICE_NOT_READY" && !run.sent => {
                    run.mark("end", json!({"item":item.key,"error":e.code}));
                    return Err(e);
                }
                Err(e) => {
                    run.mark("end", json!({"item":item.key,"error":e.code}));
                    failure = Some(e);
                    for rest in items.iter().skip(outcomes.len()) {
                        outcomes.push(Outcome::skipped(&rest.key, "write_uncertain"))
                    }
                    break;
                }
            }
        }
        let complete = outcomes.iter().all(|o| o.status == "ok");
        let detail = a.detail.unwrap_or(Detail::Summary);
        // 对比只比较双方都为 ok 的项
        let mut changes = vec![];
        let mut omitted = 0;
        let mut unchanged = vec![];
        let mut changed = std::collections::BTreeSet::new();
        if let Some((_, base)) = &baseline {
            for (o, item) in outcomes.iter().zip(&items) {
                let (Some(after), Some(before)) = (&o.value, base["items"][&o.key].get("value"))
                else {
                    continue;
                };
                if base["items"][&o.key]["status"] != "ok" || o.status != "ok" {
                    continue;
                }
                let mut d = Differ {
                    key: &o.key,
                    // `/a/b` 与 `*/b` 两种写法，后者首段 `*` 匹配表格任意行
                    volatile: item
                        .volatile
                        .iter()
                        .map(|p| {
                            p.strip_prefix('/')
                                .unwrap_or(p)
                                .split('/')
                                .map(|s| s.replace("~1", "/").replace("~0", "~"))
                                .collect()
                        })
                        .collect(),
                    changes: &mut changes,
                    omitted: &mut omitted,
                    count: 0,
                };
                if is_table(&item.parser) {
                    let k = match &item.parser {
                        Parser::Table(t) => t.table.key.clone(),
                        _ => None,
                    };
                    d.table(before, after, k.as_deref());
                } else {
                    d.value(&mut vec![], before, after);
                }
                if d.count == 0 {
                    unchanged.push(o.key.clone())
                } else {
                    changed.insert(o.key.clone());
                }
            }
        }
        let stored: Map<String, Value> = outcomes
            .iter()
            .map(|o| (o.key.clone(), o.stored()))
            .collect();
        let full = json!({
            "schema":1,"snapshot_id":snapshot_id,"taken_at":now(),"host":self.host,"port":self.settings.port,
            "target":target,"session_id":self.id,"profile":compiled.name,"profile_digest":compiled.digest,
            "label":a.label,"complete":complete && failure.is_none(),"items":stored
        });
        // 保存：文件写入在阻塞线程完成，索引提交随后在当前任务内同步完成，取消时不会只更新一半
        let mut path = None;
        let mut save_error = None;
        if memory_only {
            self.core
                .lock()
                .unwrap()
                .memory
                .save(&snapshot_id, full.clone(), a.label.as_deref());
        } else {
            let data = serde_json::to_vec(&full).unwrap();
            let (p, id) = (paths.clone(), snapshot_id.clone());
            match tokio::task::spawn_blocking(move || save_file(&p, &id, &data)).await {
                Ok(Ok(saved)) => match commit_index(&paths, &key, &snapshot_id, a.label.as_deref())
                {
                    Ok(()) => path = Some(saved),
                    Err(e) => {
                        save_error = Some(
                            SaveError {
                                stage: "index",
                                path: paths.snapshots().join("index.json"),
                                cause: e.to_string(),
                            }
                            .json(),
                        )
                    }
                },
                Ok(Err(e)) => save_error = Some(e.json()),
                Err(_) => {
                    save_error = Some(
                        json!({"code":"SNAPSHOT_SAVE_FAILED","message":"快照保存任务中断","details":{"stage":"write"}}),
                    )
                }
            }
        }
        run.commit(None);
        if let Some(mut e) = failure {
            e.details["snapshot_id"] = json!(snapshot_id);
            return Err(e);
        }
        let ok_count = outcomes.iter().filter(|o| o.status == "ok").count();
        let mut summary = format!("{ok_count}/{} 项成功", outcomes.len());
        if let Some((id, base)) = &baseline {
            let named = a.baseline.as_deref().unwrap_or(id);
            summary.push_str(&format!(
                "，与 {named} 相比 {} 处变化",
                changes.len() + omitted
            ));
            if base["profile_digest"] != json!(compiled.digest) {
                summary.push_str("（两次快照的 profile 定义不同）")
            }
        }
        let failed: Vec<String> = outcomes
            .iter()
            .filter(|o| o.status != "ok")
            .map(|o| format!("{}({})", o.key, o.reason.unwrap_or(o.status)))
            .collect();
        if !failed.is_empty() {
            summary.push_str(&format!("；未成功：{}", failed.join("、")))
        }
        let mut shown = Map::new();
        for (o, item) in outcomes.iter().zip(&items) {
            let v = match &o.value {
                Some(_) if baseline.is_some() => continue,
                Some(v) if detail == Detail::Full => {
                    if is_table(&item.parser) {
                        v.clone()
                    } else {
                        json!({"value":v})
                    }
                }
                Some(v) => brief(item, v),
                None => o.failure(),
            };
            shown.insert(o.key.clone(), v);
        }
        let mut r = json!({
            "ok":complete,"snapshot_id":snapshot_id,"complete":complete,"summary":summary,
            "items":shown,"profile":compiled.name,"profile_digest":compiled.digest,"session":self.snapshot()
        });
        if let Some(l) = &a.label {
            r["label"] = json!(l)
        }
        if let Some((id, _)) = &baseline {
            r["baseline"] = json!(id);
            r["changes"] = json!(changes);
            if omitted > 0 {
                r["changes_omitted"] = json!(omitted)
            }
            r["unchanged"] = json!(unchanged);
        }
        if let Some(p) = &path {
            r["path"] = json!(p)
        }
        if let Some(e) = save_error {
            r["save_error"] = e
        }
        if fit(&mut r) {
            let to = path
                .as_ref()
                .map_or("本次调用用 detail=full 取得的结果".into(), |p| {
                    p.display().to_string()
                });
            r["summary"] = json!(format!(
                "{}；响应超过上限，部分内容已省略，完整结果见 {to}",
                r["summary"].as_str().unwrap()
            ));
        }
        let _ = changed;
        Ok(r)
    }

    /// 执行一项状态命令；返回结果与之后各项的跳过原因。
    async fn item(
        &self,
        run: &mut Run<'_>,
        plan: &mut Plan,
        item: &Item,
        interrupt: bool,
    ) -> Result<(Outcome, Option<&'static str>)> {
        if let Err(details) = run.ready(plan).await? {
            if !run.sent {
                return Err(Error::new("DEVICE_NOT_READY", "设备未就绪，未发送命令").with(details));
            }
            return Ok((Outcome::skipped(&item.key, "not_ready"), Some("not_ready")));
        }
        plan.rules.reject = item
            .reject
            .iter()
            .enumerate()
            .map(|(i, s)| Rule::profile(s, &format!("reject[{i}]")))
            .collect::<Result<Vec<_>>>()?;
        let item_deadline = run.deadline.min(Instant::now() + item.timeout());
        let (step, _) = run
            .command(
                plan,
                &item.command,
                json!(item.key),
                item.limit(),
                item_deadline,
            )
            .await?;
        let mut o = Outcome {
            key: item.key.clone(),
            status: "failed",
            reason: None,
            value: None,
            exit_code: step.exit_code,
            failed_checks: step.failed_checks(&plan.rules),
            output: None,
            error: None,
        };
        // 超出上限时不保留文本，避免截断位置切开敏感字段
        let text = (!step.out.exceeded())
            .then(|| step.out.full())
            .flatten()
            .map(|t| redact(item, &t));
        let mut stop = None;
        if step.out.exceeded() {
            o.status = "too_large";
        } else if step.end == Some(End::Timeout) {
            o.status = "timeout";
            o.output = text;
            if interrupt {
                let at = run
                    .write(plan.interrupt.clone(), json!("interrupt"), false)
                    .await?;
                run.pos = at;
                let mut rules = plan.rules.clone();
                rules.reject.clear();
                let mut confirm = expect::Step::new(&rules, None, None, 4096, Instant::now());
                let until = run.deadline.min(Instant::now() + Duration::from_secs(3));
                self.scan(&mut confirm, &rules, &mut run.pos, until).await;
                if confirm.end != Some(End::Prompt) {
                    stop = Some("device_busy")
                }
            } else {
                stop = Some("device_busy")
            }
        } else if step.end == Some(End::Closed) {
            o.output = text;
            stop = Some("closed");
        } else if step.ok(&plan.rules) {
            let text = text.unwrap_or_default();
            match parse(&item.parser, &text) {
                Ok(v) => {
                    o.status = "ok";
                    o.value = Some(v)
                }
                Err(e) => {
                    o.status = "parse_failed";
                    o.error = Some(e);
                    o.output = Some(text);
                }
            }
        } else {
            o.output = text;
        }
        Ok((o, stop))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn item(v: Value) -> Item {
        serde_json::from_value(v).unwrap()
    }
    #[test]
    fn parsers() {
        let kv = parse(
            &item(json!({"key":"a","command":"x","parser":"kv"})).parser,
            "a='1'\nb: two\na=3\nnoise\n",
        )
        .unwrap();
        assert_eq!(kv, json!({"a":["1","3"],"b":"two"}));
        let mem = parse(
            &item(json!({"key":"a","command":"x","parser":"meminfo"})).parser,
            "MemTotal:  249856 kB\nMemFree: 100 kB\n",
        )
        .unwrap();
        assert_eq!(mem, json!({"MemTotal":249856,"MemFree":100}));
        let t = item(json!({"key":"a","command":"x","parser":{"table":{"key":"COMMAND"}}}));
        let ps = parse(
            &t.parser,
            "  PID USER       VSZ STAT COMMAND\n    1 root      1234 S    /sbin/procd -h\n",
        )
        .unwrap();
        assert_eq!(
            ps,
            json!({"columns":["PID","USER","VSZ","STAT","COMMAND"],"rows":[["1","root","1234","S","/sbin/procd -h"]]})
        );
        assert!(
            parse(
                &item(json!({"key":"a","command":"x","parser":{"table":{"key":"CMD"}}})).parser,
                "PID COMMAND\n1 x\n"
            )
            .is_err()
        );
        let re = parse(&item(json!({"key":"a","command":"x","parser":{"regex":"^(?P<up>[0-9.]+) (?P<idle>[0-9.]+)"}})).parser, "12.5 30.25\n").unwrap();
        assert_eq!(re, json!({"up":12.5,"idle":30.25}));
    }
    #[test]
    fn diff_tables_and_volatile() {
        let mut changes = vec![];
        let mut omitted = 0;
        let mut d = Differ {
            key: "processes",
            volatile: vec![vec!["*".into(), "PID".into()]],
            changes: &mut changes,
            omitted: &mut omitted,
            count: 0,
        };
        let a = json!({"columns":["PID","COMMAND"],"rows":[["1","init"],["20","httpd"],["30","sh"],["31","sh"]]});
        let b = json!({"columns":["PID","COMMAND"],"rows":[["2","init"],["32","sh"],["40","new"]]});
        d.table(&a, &b, Some("COMMAND"));
        assert_eq!(
            changes,
            vec![
                json!({"key":"processes","path":"/httpd","change":"removed"}),
                json!({"key":"processes","path":"/new","change":"added"}),
                json!({"key":"processes","path":"/sh","change":"count","before":2,"after":1}),
            ]
        );
        let mut changes = vec![];
        let mut d = Differ {
            key: "memory",
            volatile: vec![vec!["MemFree".into()]],
            changes: &mut changes,
            omitted: &mut omitted,
            count: 0,
        };
        d.value(
            &mut vec![],
            &json!({"MemFree":1,"MemAvailable":51200,"a/b":1}),
            &json!({"MemFree":2,"MemAvailable":40960}),
        );
        assert_eq!(
            changes,
            vec![
                json!({"key":"memory","path":"/MemAvailable","before":51200,"after":40960,"delta":-10240}),
                json!({"key":"memory","path":"/a~1b","change":"removed"})
            ]
        );
    }
    #[test]
    fn response_fits() {
        // N8：两个各含 16 KiB 前后值的 changes 与 detail=full
        let big = "x".repeat(16 << 10);
        let mut r = json!({"summary":"s","items":{"a":{"value":big.clone()},"b":{"value":big.clone()}},"changes":[{"key":"a","path":"/","before":big.clone(),"after":big.clone()},{"key":"b","path":"/","before":big.clone(),"after":big}]});
        assert!(fit(&mut r));
        assert!(size(&r) <= RESPONSE_MAX);
        assert_eq!(r["changes"][0]["before"].as_str().unwrap().len(), 256);
    }
}
