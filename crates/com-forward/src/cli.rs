use crate::{
    call,
    config::{Auth, Host, Paths, Platform},
    credentials, device, http, install, profile, random, terminal, valid_id,
};
use anyhow::{Context, Result, ensure};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use serde_json::json;
use std::{env, path::PathBuf};

#[derive(Parser)]
#[command(
    version,
    about = "远程串口 MCP 用户服务。status、list、open、read、write、expect、close 与同名 MCP 工具相同，其余为管理命令"
)]
struct Cli {
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    Install {
        /// 仅在未安装或已安装版本较旧且没有打开的会话时安装，供插件会话钩子调用
        #[arg(long)]
        auto: bool,
    },
    Uninstall,
    Serve,
    #[command(hide = true)]
    McpHeaders,
    Restart,
    Stop,
    #[command(subcommand)]
    Host(Hosts),
    /// 设备配置（提示符、告警、状态命令）与端口绑定
    #[command(subcommand)]
    Profile(Profiles),
    /// 设备清单：按 USB 序列号、链接名或位置给板子起名，open 用 device 打开
    #[command(subcommand)]
    Device(Devices),
    #[command(subcommand)]
    Session(Sessions),
    #[command(subcommand)]
    Config(Settings),
    Console(terminal::Console),
}
#[derive(Subcommand)]
enum Profiles {
    /// 列出内置与已登记的 profile 及端口绑定
    List,
    /// 显示 profile 内容
    Show { name: String },
    /// 校验 profile 文件，不登记
    Check { file: PathBuf },
    /// 登记 profile 文件
    Add {
        file: PathBuf,
        /// 替换同名 profile
        #[arg(long)]
        replace: bool,
    },
    /// 删除 profile，仍有绑定时拒绝
    Remove { name: String },
    /// 把主机端口绑定到 profile，打开该端口时默认使用
    Bind {
        host: String,
        port: String,
        name: String,
    },
    /// 解除端口绑定
    Unbind { host: String, port: String },
}
#[derive(Subcommand)]
enum Devices {
    /// 列出已登记的设备
    List,
    /// 显示设备登记内容
    Show { name: String },
    /// 登记设备
    Add(DeviceArgs),
    /// 修改设备：给出任一匹配条件时整体替换匹配条件，其余参数逐项替换
    Edit {
        #[command(flatten)]
        args: DeviceArgs,
        /// 清除的字段，可重复
        #[arg(long, value_enum)]
        unset: Vec<Unset>,
    },
    /// 删除设备
    Remove { name: String },
    /// 经本机服务枚举主机端口，显示当前匹配到的端口，用于登记后检查
    Resolve { name: String },
    /// 为每条端口绑定生成按端口名匹配的设备，不删除原绑定
    ImportBindings,
}
#[derive(Args)]
struct DeviceArgs {
    /// 设备名，规则同主机别名
    name: String,
    /// 主机别名（add 必填）
    #[arg(long)]
    host: Option<String>,
    /// USB 厂商 ID，4 位十六进制
    #[arg(long)]
    usb_vid: Option<String>,
    /// USB 产品 ID，4 位十六进制
    #[arg(long)]
    usb_pid: Option<String>,
    /// USB 序列号
    #[arg(long)]
    usb_serial: Option<String>,
    /// USB 接口号，多口芯片区分各口
    #[arg(long)]
    usb_interface: Option<u8>,
    /// Linux /dev/serial/by-id 下的链接名
    #[arg(long)]
    by_id: Option<String>,
    /// Linux /dev/serial/by-path 下的链接名，换 USB 插口后失效
    #[arg(long)]
    by_path: Option<String>,
    /// USB 物理位置，如 1-1.3，换 USB 插口后失效
    #[arg(long)]
    location: Option<String>,
    /// 端口名，最弱的匹配方式
    #[arg(long)]
    port: Option<String>,
    #[arg(long)]
    profile: Option<String>,
    /// 给人和 Agent 看的说明，不超过 200 字符
    #[arg(long)]
    description: Option<String>,
    #[arg(long)]
    baud_rate: Option<u32>,
    #[arg(long)]
    data_bits: Option<u8>,
    #[arg(long, value_parser = ["none", "odd", "even"])]
    parity: Option<String>,
    #[arg(long)]
    stop_bits: Option<u8>,
    #[arg(long, value_parser = ["text", "binary", "off"])]
    log_mode: Option<String>,
}
#[derive(Clone, Copy, ValueEnum, PartialEq)]
enum Unset {
    Profile,
    Description,
    BaudRate,
    DataBits,
    Parity,
    StopBits,
    LogMode,
}
#[derive(Subcommand)]
enum Settings {
    /// 显示生效的服务设置及来源
    Show,
    /// 修改服务设置，重启服务后生效
    Set {
        /// 会话日志总限额（MiB）
        #[arg(long)]
        log_quota_mib: u64,
    },
}
#[derive(Subcommand)]
enum Sessions {
    /// 管理员强制关闭会话（普通关闭用 close）
    Close { session_id: String },
}
#[derive(Subcommand)]
enum Hosts {
    List,
    Add(Add),
    Remove { alias: String },
}
#[derive(Args)]
struct Add {
    alias: String,
    #[arg(long)]
    address: String,
    #[arg(long)]
    user: String,
    #[arg(long, default_value_t = 22)]
    port: u16,
    #[arg(long)]
    platform: Platform,
    #[arg(long)]
    auth: Method,
    #[arg(long, required_if_eq("auth", "key"))]
    identity_file: Option<PathBuf>,
}
#[derive(Clone, Copy, ValueEnum, PartialEq)]
enum Method {
    Password,
    Agent,
    Key,
}

pub fn run() -> Result<()> {
    let entry = PathBuf::from(env::args_os().next().context("缺少程序路径")?);
    let name = entry.file_name().and_then(|s| s.to_str());
    if matches!(name, Some("com-forward-askpass" | "com-forward-enroll")) {
        return credentials::askpass(&entry, name == Some("com-forward-enroll"))
            .map_err(|_| anyhow::anyhow!("COM_FORWARD_AUTH_FAILED"));
    }
    let matches = command().get_matches();
    if let Some((name, sub)) = matches.subcommand()
        && call::is_tool(name)
    {
        std::process::exit(call::run(Paths::load(), name, sub));
    }
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let paths = Paths::load()?;
    match cli.command {
        Action::Serve => http::serve(paths),
        Action::Console(args) => std::process::exit(terminal::run(&paths, args)),
        Action::McpHeaders => install::mcp_headers(&paths),
        Action::Install { auto } => install::install(&paths, auto),
        Action::Uninstall => install::uninstall(&paths),
        Action::Restart => install::lifecycle(&paths, "restart"),
        Action::Stop => install::lifecycle(&paths, "stop"),
        Action::Config(Settings::Show) => {
            let (service, from_file) = paths.service()?;
            let source = if service.log_quota_mib.is_some() {
                "service.json"
            } else {
                "默认"
            };
            println!("log_quota_mib\t{}\t{source}", service.log_quota_mib());
            if !from_file {
                println!("未找到 {}", paths.service_file().display());
            }
            Ok(())
        }
        Action::Config(Settings::Set { log_quota_mib }) => {
            let service = paths.update_service(|s| s.log_quota_mib = Some(log_quota_mib))?;
            println!(
                "已保存 log_quota_mib={}，执行 com-forward restart 后生效",
                service.log_quota_mib()
            );
            Ok(())
        }
        Action::Host(hosts) => match hosts {
            Hosts::List => {
                for (alias, h) in paths.snapshot()?.hosts {
                    println!(
                        "{alias}\t{}\t{}\t{}\t{}\t{}",
                        h.platform.name(),
                        h.address,
                        h.port,
                        h.user,
                        h.auth.kind()
                    )
                }
                Ok(())
            }
            Hosts::Remove { alias } => credentials::remove(&paths, &alias),
            Hosts::Add(args) => {
                ensure!(
                    args.auth == Method::Key || args.identity_file.is_none(),
                    "仅 key 认证可指定 --identity-file"
                );
                let auth = match args.auth {
                    Method::Key => {
                        let identity_file = args.identity_file.unwrap().canonicalize()?;
                        ensure!(identity_file.is_file(), "私钥路径必须为普通文件");
                        Auth::Key { identity_file }
                    }
                    Method::Agent => Auth::Agent {},
                    Method::Password => Auth::Password {
                        credential_ref: format!("cf_{}", random::<16>()),
                    },
                };
                credentials::add(
                    &paths,
                    args.alias,
                    Host {
                        address: args.address,
                        user: args.user,
                        port: args.port,
                        platform: args.platform,
                        auth,
                    },
                )
            }
        },
        Action::Profile(p) => profiles(&paths, p),
        Action::Device(d) => devices(&paths, d),
        Action::Session(Sessions::Close { session_id }) => {
            ensure!(valid_id(&session_id, "s_"), "会话 ID 格式错误");
            let response = install::admin(&paths, &format!("sessions/{session_id}/close"))
                .context("请检查 systemctl --user status com-forward.service")?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
    }
}
/// 管理命令加上由工具定义生成的七个工具命令。
fn command() -> clap::Command {
    Cli::command().subcommands(call::commands())
}
impl DeviceArgs {
    /// 给出任一匹配参数时返回新的匹配条件。
    fn matcher(&self) -> Option<device::Match> {
        let usb = (self.usb_vid.is_some()
            || self.usb_pid.is_some()
            || self.usb_serial.is_some()
            || self.usb_interface.is_some())
        .then(|| device::UsbMatch {
            vid: self.usb_vid.clone(),
            pid: self.usb_pid.clone(),
            serial: self.usb_serial.clone(),
            interface: self.usb_interface,
        });
        let m = device::Match {
            usb,
            by_id: self.by_id.clone(),
            by_path: self.by_path.clone(),
            location: self.location.clone(),
            port: self.port.clone(),
        };
        (m != device::Match::default()).then_some(m)
    }
    fn apply(&self, d: &mut device::Device) -> Result<()> {
        if let Some(m) = self.matcher() {
            d.matcher = m
        }
        if let Some(h) = &self.host {
            d.host = h.clone()
        }
        if let Some(p) = &self.profile {
            d.profile = Some(p.clone())
        }
        if let Some(t) = &self.description {
            d.description = Some(t.clone())
        }
        let s = &mut d.serial;
        s.baud_rate = self.baud_rate.or(s.baud_rate);
        s.data_bits = self.data_bits.or(s.data_bits);
        s.stop_bits = self.stop_bits.or(s.stop_bits);
        if let Some(p) = &self.parity {
            s.parity = Some(serde_json::from_value(json!(p))?)
        }
        if let Some(m) = &self.log_mode {
            s.log_mode = Some(serde_json::from_value(json!(m))?)
        }
        Ok(())
    }
}
fn registered((d, warnings): (device::Device, Vec<String>)) {
    println!("已登记\t{}\t{}", d.name, d.host);
    for w in warnings {
        eprintln!("提示：{w}")
    }
}
fn devices(paths: &Paths, action: Devices) -> Result<()> {
    match action {
        Devices::List => {
            let hosts = paths.snapshot()?.hosts;
            for d in device::load(paths)? {
                let note = if d.stale(&hosts) {
                    "\t失效，需用 device edit 重新登记"
                } else {
                    ""
                };
                println!(
                    "{}\t{}\t{}\t{}\t{}{note}",
                    d.name,
                    d.host,
                    serde_json::to_string(&d.matcher)?,
                    d.profile.as_deref().unwrap_or("-"),
                    d.description.as_deref().unwrap_or("")
                );
            }
        }
        Devices::Show { name } => {
            println!(
                "{}",
                serde_json::to_string_pretty(&device::get(paths, &name)?)?
            )
        }
        Devices::Add(args) => {
            let host = args.host.clone().context("登记设备须给出 --host")?;
            let mut d = device::Device {
                name: args.name.clone(),
                host,
                target: String::new(),
                matcher: device::Match::default(),
                profile: None,
                serial: device::Serial::default(),
                description: None,
            };
            args.apply(&mut d)?;
            registered(device::add(paths, d)?)
        }
        Devices::Edit { args, unset } => registered(device::edit(paths, &args.name, |d| {
            for u in unset {
                match u {
                    Unset::Profile => d.profile = None,
                    Unset::Description => d.description = None,
                    Unset::BaudRate => d.serial.baud_rate = None,
                    Unset::DataBits => d.serial.data_bits = None,
                    Unset::Parity => d.serial.parity = None,
                    Unset::StopBits => d.serial.stop_bits = None,
                    Unset::LogMode => d.serial.log_mode = None,
                }
            }
            args.apply(d)
        })?),
        Devices::Remove { name } => {
            device::remove(paths, &name)?;
            println!("已删除\t{name}");
        }
        Devices::Resolve { name } => resolve(paths, &name)?,
        Devices::ImportBindings => {
            for line in device::import_bindings(paths)? {
                println!("{line}")
            }
            println!(
                "原绑定保留；按端口名匹配最弱，建议逐个用 device edit 改为 USB 序列号或 by_id"
            );
        }
    }
    Ok(())
}
/// 经本机服务的 list 枚举主机端口，打印匹配到的端口；不在 CLI 里直连 SSH。
fn resolve(paths: &Paths, name: &str) -> Result<()> {
    let d = device::get(paths, name)?;
    ensure!(
        !d.stale(&paths.snapshot()?.hosts),
        "设备 {name} 的登记已失效：主机已删除或改登记到另一台机器，用 device edit 重新登记"
    );
    let out = call::invoke(&call::local(paths)?, "list", json!({"host":d.host}));
    let text = out.stdout.unwrap_or_default();
    ensure!(out.code == 0, "枚举失败：{text}{}", out.stderr);
    let list: serde_json::Value = serde_json::from_str(&text)?;
    let ports = list["ports"].as_array().cloned().unwrap_or_default();
    let matched: Vec<_> = ports.iter().filter(|p| d.matches(p)).collect();
    match matched[..] {
        [one] => println!("{}", serde_json::to_string_pretty(one)?),
        [] => {
            for p in &ports {
                eprintln!("{p}")
            }
            anyhow::bail!("{} 上没有与 {name} 匹配的端口，以上为候选端口", d.host)
        }
        _ => {
            for p in &matched {
                println!("{p}")
            }
            anyhow::bail!(
                "多个端口与 {name} 匹配，open 会返回 DEVICE_AMBIGUOUS；加 USB 序列号、by_path 或 location 区分"
            )
        }
    }
    for w in d.warnings() {
        eprintln!("提示：{w}")
    }
    Ok(())
}
fn profiles(paths: &Paths, action: Profiles) -> Result<()> {
    match action {
        Profiles::List => {
            for p in profile::all(paths)? {
                println!("{}\t{}\t{}", p.name, p.digest(), p.description);
            }
            let hosts = paths.snapshot()?.hosts;
            let bindings = profile::bindings(paths)?;
            for b in &bindings {
                let stale = hosts
                    .get(&b.host)
                    .is_none_or(|h| h.target(&b.host) != b.target);
                let note = if stale {
                    "\t失效，需重新 bind"
                } else {
                    ""
                };
                println!("bind\t{}\t{}\t{}{note}", b.host, b.port, b.profile);
            }
            if !bindings.is_empty() {
                eprintln!(
                    "提示：同一端口同时有设备和绑定时以设备为准。端口名会随插拔变化，可用 com-forward device import-bindings 迁移为设备清单，再改用 USB 序列号或 by_id 匹配"
                );
            }
        }
        Profiles::Show { name } => {
            let p = if name == profile::builtin().name {
                profile::builtin()
            } else {
                profile::load(paths, &name)?.with_context(|| format!("profile {name} 不存在"))?
            };
            println!("{}", serde_json::to_string_pretty(&p)?);
            eprintln!("digest {}", p.digest());
        }
        Profiles::Check { file } => {
            let p = profile::check(&file)?;
            println!("有效\t{}\t{}", p.name, p.digest());
        }
        Profiles::Add { file, replace } => {
            let p = profile::add(paths, &file, replace)?;
            println!("已登记\t{}\t{}", p.name, p.digest());
        }
        Profiles::Remove { name } => {
            profile::remove(paths, &name)?;
            println!("已删除\t{name}");
        }
        Profiles::Bind { host, port, name } => {
            let b = profile::bind(paths, &host, &port, &name)?;
            println!("已绑定\t{}\t{}\t{}", b.host, b.port, b.profile);
        }
        Profiles::Unbind { host, port } => {
            profile::unbind(paths, &host, &port)?;
            println!("已解除\t{host}\t{port}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn help_lists_tool_commands() {
        // C1：工具命令恰为七个，其余是只在 CLI 提供的管理命令
        let names: Vec<_> = super::command()
            .get_subcommands()
            .filter(|c| !c.is_hide_set())
            .map(|c| c.get_name().to_owned())
            .collect();
        assert_eq!(
            names,
            [
                "install",
                "uninstall",
                "serve",
                "restart",
                "stop",
                "host",
                "profile",
                "device",
                "session",
                "config",
                "console",
                "status",
                "list",
                "open",
                "read",
                "write",
                "expect",
                "close"
            ]
        );
        super::command().debug_assert();
    }
    #[test]
    fn device_args() {
        use super::*;
        let cli = Cli::try_parse_from([
            "com-forward",
            "device",
            "add",
            "dut-a",
            "--host",
            "lab",
            "--usb-serial",
            "A50285BI",
            "--profile",
            "tplink-ash",
            "--description",
            "AX3000 样机 #1",
            "--baud-rate",
            "115200",
            "--parity",
            "even",
        ])
        .unwrap();
        let Action::Device(Devices::Add(args)) = cli.command else {
            panic!()
        };
        let mut d = device::Device {
            name: args.name.clone(),
            host: "lab".into(),
            target: String::new(),
            matcher: device::Match::default(),
            profile: None,
            serial: device::Serial::default(),
            description: None,
        };
        args.apply(&mut d).unwrap();
        assert_eq!(d.matcher.usb.unwrap().serial.as_deref(), Some("A50285BI"));
        assert_eq!(
            (d.profile.as_deref(), d.serial.baud_rate, d.serial.parity),
            (
                Some("tplink-ash"),
                Some(115200),
                Some(crate::session::Parity::Even)
            )
        );
        // edit 不给匹配参数时保留原条件
        let cli = Cli::try_parse_from([
            "com-forward",
            "device",
            "edit",
            "dut-a",
            "--unset",
            "profile",
        ])
        .unwrap();
        let Action::Device(Devices::Edit { args, unset }) = cli.command else {
            panic!()
        };
        assert!(args.matcher().is_none() && unset == [Unset::Profile]);
    }
}
