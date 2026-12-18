//! 设备清单（0015 REQ-03）：按 USB 序列号、链接名或位置给板子起名，打开时按端口元数据解析。
use crate::{
    config::{self, Host, Paths},
    log::Mode,
    profile,
    session::Parity,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::PathBuf};

pub const MAX_DEVICES: usize = 256;

/// USB 条件：给出的各项都须相同。vid、pid 为 4 位小写十六进制。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UsbMatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interface: Option<u8>,
}
/// 匹配条件：给出的各项同时满足才算匹配。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Match {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb: Option<UsbMatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
}
/// 默认串口参数，调用方显式传入的参数优先。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Serial {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baud_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_bits: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parity: Option<Parity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_bits: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_mode: Option<Mode>,
}
impl Serial {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub name: String,
    pub host: String,
    /// 登记时主机的目标标识，主机改登记到另一台机器后设备失效
    pub target: String,
    #[serde(rename = "match")]
    pub matcher: Match,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Serial::is_empty")]
    pub serial: Serial,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema: u32,
    devices: Vec<Device>,
}

impl Paths {
    pub fn devices_file(&self) -> PathBuf {
        self.config.join("devices.json")
    }
}

fn text(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.chars().count()) && !s.contains(char::is_control) && s.trim() == s
}
fn hex4(s: &str) -> Option<String> {
    (s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| s.to_ascii_lowercase())
}
impl Device {
    /// 校验并规范化：vid、pid 转小写，端口名按主机平台规范化。
    pub fn check(&mut self, host: Option<&Host>) -> Result<()> {
        ensure!(
            config::alias(&self.name),
            "设备名 {} 无效：规则同主机别名",
            self.name
        );
        ensure!(config::alias(&self.host), "主机别名 {} 无效", self.host);
        ensure!(
            self.target.len() == 64 && self.target.bytes().all(|b| b.is_ascii_hexdigit()),
            "目标标识无效"
        );
        let m = &mut self.matcher;
        ensure!(
            m != &Match::default(),
            "至少给出一种匹配条件：usb、by_id、by_path、location 或 port"
        );
        if let Some(u) = &mut m.usb {
            ensure!(
                u != &UsbMatch::default(),
                "usb 条件至少给出 vid、pid、serial 之一"
            );
            ensure!(
                u.vid.is_some() || u.pid.is_some() || u.serial.is_some(),
                "usb 条件至少给出 vid、pid、serial 之一"
            );
            for (name, v) in [("vid", &mut u.vid), ("pid", &mut u.pid)] {
                if let Some(s) = v {
                    *s = hex4(s).with_context(|| format!("usb.{name} 须为 4 位十六进制"))?;
                }
            }
            if let Some(s) = &u.serial {
                ensure!(text(s, 255), "usb.serial 无效");
            }
        }
        for (name, v) in [
            ("by_id", &m.by_id),
            ("by_path", &m.by_path),
            ("location", &m.location),
        ] {
            if let Some(s) = v {
                ensure!(
                    text(s, 255) && !s.contains('/'),
                    "{name} 无效：只写链接名或位置，不含目录"
                );
            }
        }
        if let (Some(p), Some(host)) = (&mut m.port, host) {
            *p = host
                .platform
                .port(p)
                .map_err(|_| anyhow::anyhow!("端口名 {p} 无效"))?;
        }
        if let Some(p) = &self.profile {
            ensure!(config::alias(p), "profile 名 {p} 无效");
        }
        if let Some(d) = &self.description {
            ensure!(text(d, 200), "description 须为 1～200 字符的单行文本");
        }
        let s = &self.serial;
        ensure!(s.baud_rate != Some(0), "baud_rate 须大于 0");
        ensure!(
            s.data_bits.is_none_or(|b| (5..=8).contains(&b)),
            "data_bits 须为 5～8"
        );
        ensure!(
            s.stop_bits.is_none_or(|b| (1..=2).contains(&b)),
            "stop_bits 须为 1 或 2"
        );
        Ok(())
    }
    /// 主机已删除或改登记到另一台机器。
    pub fn stale(&self, hosts: &BTreeMap<String, Host>) -> bool {
        hosts
            .get(&self.host)
            .is_none_or(|h| h.target(&self.host) != self.target)
    }
    /// 端口元数据（list 结果的一项）是否满足全部条件。
    pub fn matches(&self, item: &Value) -> bool {
        let m = &self.matcher;
        let same = |key: &str, want: &Option<String>| {
            want.as_ref()
                .is_none_or(|w| item[key].as_str() == Some(w.as_str()))
        };
        let linked = |key: &str, want: &Option<String>| {
            want.as_ref().is_none_or(|w| {
                item[key]
                    .as_array()
                    .is_some_and(|l| l.iter().any(|v| v == w.as_str()))
            })
        };
        let usb = m.usb.as_ref().is_none_or(|u| {
            let got = &item["usb"];
            got.is_object()
                && [("vid", &u.vid), ("pid", &u.pid), ("serial", &u.serial)]
                    .iter()
                    .all(|(k, w)| {
                        w.as_ref()
                            .is_none_or(|w| got[*k].as_str() == Some(w.as_str()))
                    })
                && u.interface
                    .is_none_or(|n| got["interface"].as_u64() == Some(n as u64))
        });
        usb && same("port", &m.port)
            && same("location", &m.location)
            && linked("by_id", &m.by_id)
            && linked("by_path", &m.by_path)
    }
    /// 登记时的提示：匹配条件较弱、换口或重新枚举后可能失效的情况。
    pub fn warnings(&self) -> Vec<String> {
        let m = &self.matcher;
        let mut out = vec![];
        if m.usb.is_none() && m.by_id.is_none() && m.by_path.is_none() && m.location.is_none() {
            out.push("只按端口名匹配：端口名随插拔顺序变化时会认错设备，建议改用 USB 序列号、by_id 或 by_path".into());
        }
        if let Some(u) = &m.usb
            && u.serial.is_none()
        {
            out.push(if m.by_path.is_some() || m.location.is_some() {
                "USB 条件没有序列号，靠 by_path 或 location 区分：换到别的 USB 插口后会失效，需要重新登记".into()
            } else {
                "USB 条件没有序列号（如 CH340）：插上两块相同型号时无法区分，可加 by_path 或 location，但换口后会失效".into()
            });
        }
        out
    }
    /// status 总览中的一项。
    pub fn summary(&self, hosts: &BTreeMap<String, Host>) -> Value {
        let mut v = json!({"name":self.name,"host":self.host,"description":self.description,"profile":self.profile});
        if self.stale(hosts) {
            v["stale"] = json!(true)
        }
        v
    }
}

pub fn load(paths: &Paths) -> Result<Vec<Device>> {
    let path = paths.devices_file();
    if !path.try_exists()? {
        return Ok(vec![]);
    }
    config::check(&path, false)?;
    let f: File = serde_json::from_slice(&fs::read(&path)?).context("devices.json 格式错误")?;
    ensure!(f.schema == 1, "不支持的设备清单版本");
    ensure!(f.devices.len() <= MAX_DEVICES, "设备至多 {MAX_DEVICES} 个");
    let mut seen = std::collections::BTreeSet::new();
    let mut devices = f.devices;
    for d in &mut devices {
        d.check(None)
            .with_context(|| format!("设备 {} 校验失败", d.name))?;
        ensure!(seen.insert(d.name.clone()), "设备 {} 重复", d.name);
    }
    Ok(devices)
}
fn save(paths: &Paths, devices: Vec<Device>) -> Result<()> {
    let mut data = serde_json::to_vec_pretty(&File { schema: 1, devices })?;
    data.push(b'\n');
    config::replace(&paths.devices_file(), &data, &mut false)
}
/// 登记设备：记录主机的目标标识，profile 须已登记。返回登记后的设备与提示。
pub fn add(paths: &Paths, d: Device) -> Result<(Device, Vec<String>)> {
    let _lock = paths.lock()?;
    let list = load(paths)?;
    ensure!(
        list.iter().all(|x| x.name != d.name),
        "设备 {} 已存在，修改请用 device edit",
        d.name
    );
    store(paths, list, d)
}
/// 在同一把锁内读取、修改并保存设备，重新记录主机的目标标识。
pub fn edit(
    paths: &Paths,
    name: &str,
    change: impl FnOnce(&mut Device) -> Result<()>,
) -> Result<(Device, Vec<String>)> {
    let _lock = paths.lock()?;
    let mut list = load(paths)?;
    let i = list
        .iter()
        .position(|d| d.name == name)
        .with_context(|| format!("设备 {name} 不存在"))?;
    let mut d = list.remove(i);
    change(&mut d)?;
    store(paths, list, d)
}
fn store(paths: &Paths, mut list: Vec<Device>, mut d: Device) -> Result<(Device, Vec<String>)> {
    let catalog = paths.snapshot()?;
    let Some(host) = catalog.hosts.get(&d.host) else {
        bail!("主机 {} 未登记", d.host)
    };
    d.target = host.target(&d.host);
    d.check(Some(host))?;
    if let Some(name) = &d.profile
        && name != &profile::builtin().name
    {
        let p = profile::load(paths, name)?.with_context(|| format!("profile {name} 不存在"))?;
        p.compile()?;
    }
    ensure!(list.len() < MAX_DEVICES, "设备至多 {MAX_DEVICES} 个");
    list.push(d.clone());
    list.sort_by(|a, b| a.name.cmp(&b.name));
    save(paths, list)?;
    let warnings = d.warnings();
    Ok((d, warnings))
}
pub fn get(paths: &Paths, name: &str) -> Result<Device> {
    load(paths)?
        .into_iter()
        .find(|d| d.name == name)
        .with_context(|| format!("设备 {name} 不存在"))
}
pub fn remove(paths: &Paths, name: &str) -> Result<()> {
    let _lock = paths.lock()?;
    let mut list = load(paths)?;
    let before = list.len();
    list.retain(|d| d.name != name);
    ensure!(list.len() < before, "设备 {name} 不存在");
    save(paths, list)
}
/// 为每条端口绑定生成按端口名匹配的设备，不删除原绑定。返回每条绑定的处理结果。
pub fn import_bindings(paths: &Paths) -> Result<Vec<String>> {
    let _lock = paths.lock()?;
    let hosts = paths.snapshot()?.hosts;
    let mut list = load(paths)?;
    let mut out = vec![];
    for b in profile::bindings(paths)? {
        let base = b.port.rsplit(['/', '\\']).next().unwrap_or(&b.port);
        let name: String = format!("{}-{base}", b.host)
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .take(63)
            .collect();
        if list.iter().any(|d| d.name == name) {
            out.push(format!("跳过\t{}\t{}\t设备 {name} 已存在", b.host, b.port));
            continue;
        }
        if list
            .iter()
            .any(|d| d.host == b.host && d.matcher.port.as_deref() == Some(&b.port))
        {
            out.push(format!(
                "跳过\t{}\t{}\t已有按该端口匹配的设备",
                b.host, b.port
            ));
            continue;
        }
        ensure!(list.len() < MAX_DEVICES, "设备至多 {MAX_DEVICES} 个");
        let mut d = Device {
            name: name.clone(),
            host: b.host.clone(),
            // 保留绑定时的目标标识：绑定已失效时设备同样显示失效
            target: b.target.clone(),
            matcher: Match {
                port: Some(b.port.clone()),
                ..Match::default()
            },
            profile: Some(b.profile.clone()),
            serial: Serial::default(),
            description: None,
        };
        d.check(hosts.get(&b.host))?;
        let note = if d.stale(&hosts) {
            "\t失效，需重新登记"
        } else {
            ""
        };
        out.push(format!("已导入\t{name}\t{}\t{}{note}", b.host, b.port));
        list.push(d);
    }
    list.sort_by(|a, b| a.name.cmp(&b.name));
    save(paths, list)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn device(m: Match) -> Device {
        Device {
            name: "dut-a".into(),
            host: "lab".into(),
            target: "0".repeat(64),
            matcher: m,
            profile: None,
            serial: Serial::default(),
            description: None,
        }
    }
    #[test]
    fn matching_and_warnings() {
        let item = json!({"port":"/dev/ttyUSB1","usb":{"vid":"0403","pid":"6001","serial":"A1","interface":0},"by_id":["usb-FTDI_A1-if00-port0"],"location":"1-2"});
        let usb = |vid: &str, serial: Option<&str>| Match {
            usb: Some(UsbMatch {
                vid: Some(vid.into()),
                serial: serial.map(Into::into),
                ..UsbMatch::default()
            }),
            ..Match::default()
        };
        assert!(device(usb("0403", Some("A1"))).matches(&item));
        assert!(!device(usb("0403", Some("A2"))).matches(&item));
        assert!(!device(usb("0403", None)).matches(&json!({"port":"COM4"})));
        let mut m = usb("0403", None);
        m.usb.as_mut().unwrap().interface = Some(1);
        assert!(!device(m).matches(&item), "接口号不同");
        let both = Match {
            by_id: Some("usb-FTDI_A1-if00-port0".into()),
            location: Some("1-3".into()),
            ..Match::default()
        };
        assert!(!device(both).matches(&item), "各项须同时满足");
        let port = Match {
            port: Some("/dev/ttyUSB1".into()),
            ..Match::default()
        };
        assert!(device(port.clone()).matches(&item));
        assert!(device(port).warnings()[0].contains("端口名"));
        assert!(device(usb("0403", None)).warnings()[0].contains("CH340"));
        assert!(device(usb("0403", Some("A1"))).warnings().is_empty());
        // 规范化与校验
        let mut d = device(usb("04A3", None));
        d.check(None).unwrap();
        assert_eq!(d.matcher.usb.unwrap().vid.as_deref(), Some("04a3"));
        for bad in [
            Match::default(),
            Match {
                usb: Some(UsbMatch::default()),
                ..Match::default()
            },
            usb("403", None),
            Match {
                by_path: Some("/dev/serial/by-path/x".into()),
                ..Match::default()
            },
        ] {
            assert!(device(bad.clone()).check(None).is_err(), "{bad:?}");
        }
        let mut long = device(usb("0403", None));
        long.description = Some("x".repeat(201));
        assert!(long.check(None).is_err());
    }
}
