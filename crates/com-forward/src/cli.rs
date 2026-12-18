use crate::{
    call,
    config::{Auth, Host, Paths, Platform},
    credentials, device, http, install, profile, random, terminal, valid_id,
};
use anyhow::{Context, Result, ensure};
use clap::{
    Arg, ArgAction, Args, Command, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum,
};
use serde_json::{Value, json};
use std::{env, path::PathBuf};

#[derive(Parser)]
#[command(
    version,
    about = "远程串口 MCP 用户服务：经 SSH 访问已登记主机上的串口"
)]
struct Cli {
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// 安装或升级本机用户服务（systemd --user），在解压后的发布包目录中运行
    #[command(
        after_help = "示例:\n  ./com-forward-0.2.0-linux-x64/com-forward install\n\n\
升级会停止服务并结束现有串口会话。保留已有配置、信任、Token 和日志，成功后删除本机旧版本的发布目录。"
    )]
    Install {
        /// 仅在未安装或已安装版本较旧且没有打开的会话时安装，供插件会话钩子调用
        #[arg(long)]
        auto: bool,
    },
    /// 卸载服务与程序，保留主机登记、凭据、信任、Token、日志和远端 Worker
    #[command(after_help = "要同时清除主机凭据，先对每台主机执行 com-forward host remove <别名>。")]
    Uninstall,
    /// 前台运行服务主进程，由 systemd 调用，不要手动执行
    #[command(hide = true)]
    Serve,
    #[command(hide = true)]
    McpHeaders,
    /// 重启服务（结束所有串口会话），修改 config 或升级后使用
    Restart,
    /// 停止服务（结束所有串口会话）
    Stop,
    /// 远端主机登记：添加、列出、删除
    #[command(subcommand)]
    Host(Hosts),
    /// 设备配置（提示符、告警、状态命令）与端口绑定
    #[command(subcommand)]
    Profile(Profiles),
    /// 设备清单：按 USB 序列号、链接名或位置给板子起名，open 用 device 打开
    #[command(subcommand)]
    Device(Devices),
    /// 会话管理：列出会话、强制关闭会话
    #[command(subcommand)]
    Session(Sessions),
    /// 服务设置：查看、修改
    #[command(subcommand)]
    Config(Settings),
    #[command(after_help = "示例:\n  \
# 只有一个打开的会话时直接附着\n  com-forward console\n  \
# 附着到指定会话，只看不写\n  com-forward console s_0123456789abcdef0123456789abcdef --read-only\n  \
# 端口已有会话时附着，否则按 9600 波特打开\n  com-forward console --host lab --port COM4 --baud-rate 9600\n\n\
按键: 转义键（默认 Ctrl-]）后按 q 断开，t 接管或释放，w 切换只读，x 切换显示 Agent 发送内容，? 查看帮助。\n\
退出码: 0 用户断开，1 连接或附着失败，2 需要指定会话，3 会话结束。")]
    Console(terminal::Console),
}
#[derive(Subcommand)]
enum Profiles {
    /// 列出内置与已登记的 profile 及端口绑定
    List,
    /// 显示 profile 内容（JSON）
    #[command(after_help = "示例:\n  com-forward profile show linux-sh")]
    Show {
        /// profile 名称，见 com-forward profile list
        name: String,
    },
    /// 校验 profile 文件，不登记
    Check {
        /// profile JSON 文件路径
        file: PathBuf,
    },
    /// 登记 profile 文件，登记名取文件中的 name 字段
    #[command(
        after_help = "示例:\n  com-forward profile add ./openwrt.json\n  com-forward profile add ./openwrt.json --replace"
    )]
    Add {
        /// profile JSON 文件路径，可先用 profile check 校验
        file: PathBuf,
        /// 替换同名 profile
        #[arg(long)]
        replace: bool,
    },
    /// 删除 profile，仍有绑定时拒绝
    Remove {
        /// profile 名称
        name: String,
    },
    /// 把主机端口绑定到 profile，打开该端口时默认使用
    #[command(
        after_help = "示例:\n  com-forward profile bind lab COM4 openwrt\n  com-forward profile bind lab /dev/ttyUSB0 linux-sh"
    )]
    Bind {
        /// 主机别名，见 com-forward host list
        host: String,
        /// 串口名，见 com-forward list --host <别名>
        port: String,
        /// profile 名称，见 com-forward profile list
        name: String,
    },
    /// 解除端口绑定
    #[command(after_help = "示例:\n  com-forward profile unbind lab COM4")]
    Unbind {
        /// 主机别名
        host: String,
        /// 串口名
        port: String,
    },
}
#[derive(Subcommand)]
#[command(after_help = "示例:\n  \
# 先看端口的 USB 序列号等信息\n  com-forward list --host lab\n  \
com-forward device add dut-a --host lab --usb-vid 0403 --usb-pid 6001 --usb-serial A10K3XYZ --profile openwrt\n  \
com-forward device resolve dut-a\n  \
com-forward open --device dut-a --purpose '复现 WAN 断线'")]
enum Devices {
    /// 列出已登记的设备
    List,
    /// 显示设备登记内容（JSON）
    Show {
        /// 设备名，见 com-forward device list
        name: String,
    },
    /// 登记设备，匹配条件较弱时给出提示
    #[command(after_help = "示例:\n  \
com-forward device add dut-a --host lab --usb-vid 0403 --usb-pid 6001 --usb-serial A10K3XYZ --profile openwrt\n  \
com-forward device add dut-b --host lab --by-id usb-FTDI_FT232R_A10K3XYZ-if00-port0 --baud-rate 57600")]
    Add(DeviceArgs),
    /// 修改设备：给出任一匹配条件时整体替换匹配条件，其余参数逐项替换
    #[command(after_help = "示例:\n  \
com-forward device edit dut-a --baud-rate 9600\n  \
com-forward device edit dut-a --unset profile")]
    Edit {
        #[command(flatten)]
        args: DeviceArgs,
        /// 清除的字段，可重复
        #[arg(long, value_enum)]
        unset: Vec<Unset>,
    },
    /// 删除设备
    Remove {
        /// 设备名
        name: String,
    },
    /// 经本机服务枚举主机端口，显示当前匹配到的端口，用于登记后检查
    Resolve {
        /// 设备名
        name: String,
    },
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
    /// 打开时默认使用的 profile，优先于端口绑定
    #[arg(long)]
    profile: Option<String>,
    /// 给人和 Agent 看的说明，不超过 200 字符
    #[arg(long)]
    description: Option<String>,
    /// 默认波特率，open 显式传入时以参数为准
    #[arg(long)]
    baud_rate: Option<u32>,
    /// 默认数据位，5～8
    #[arg(long)]
    data_bits: Option<u8>,
    /// 默认校验位
    #[arg(long, value_parser = ["none", "odd", "even"])]
    parity: Option<String>,
    /// 默认停止位，1 或 2
    #[arg(long)]
    stop_bits: Option<u8>,
    /// 默认日志模式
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
    /// 修改服务设置，执行 com-forward restart 后生效
    #[command(
        after_help = "示例:\n  com-forward config set --log-quota-mib 2048\n  com-forward restart"
    )]
    Set {
        /// 所有会话日志合计上限（MiB），超出时删除最早结束的会话日志
        #[arg(long, value_name = "MiB")]
        log_quota_mib: u64,
    },
}
#[derive(Subcommand)]
#[command(after_help = "普通关闭用 com-forward close --session-id <会话 ID>。")]
enum Sessions {
    /// 列出服务中的会话，不接触设备、不续期
    List,
    /// 管理员强制关闭会话：不等待进行中的操作，不受控制台附着或接管限制
    #[command(
        after_help = "示例:\n  com-forward session list\n  com-forward session close s_0123456789abcdef0123456789abcdef"
    )]
    Close {
        /// 会话 ID（s_ 加 32 位小写十六进制），见 com-forward session list
        session_id: String,
    },
}
#[derive(Subcommand)]
enum Hosts {
    /// 列出已登记主机，不连接主机
    List,
    /// 登记一台主机：校验参数、连接检查通过后保存
    #[command(after_help = "示例:\n  \
com-forward host add lab --address 192.0.2.10 --user example --platform linux-x64 \\\n      \
--auth key --identity-file ~/.ssh/lab_ed25519\n  \
com-forward host add win-pc --address 192.0.2.20 --user tester --platform windows-x64 --auth password\n\n\
首次连接会显示主机指纹，请通过可信渠道核对。登记后用 com-forward list --host <别名> 验证串口枚举。")]
    Add(Add),
    /// 删除主机登记及其密码凭据，保留 known_hosts 和用户私钥文件
    Remove {
        /// 主机别名
        alias: String,
    },
}
#[derive(Args)]
struct Add {
    /// 主机别名，字母或数字开头，可含字母、数字、_、-，最长 63 个字符
    alias: String,
    /// IPv4、IPv6（不带方括号）或 DNS 主机名
    #[arg(long)]
    address: String,
    /// SSH 用户名
    #[arg(long)]
    user: String,
    /// SSH 端口
    #[arg(long, default_value_t = 22)]
    port: u16,
    /// 远端平台，决定部署的 Worker 和串口名格式（COM4 或 /dev/ttyUSB0）
    #[arg(long)]
    platform: Platform,
    /// 认证方式：password 在终端输入密码并存入 Secret Service；agent 使用 SSH_AUTH_SOCK；key 使用 --identity-file 私钥
    #[arg(long)]
    auth: Method,
    /// 私钥路径，--auth key 时必填，须可非交互使用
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
                let hosts = paths.snapshot()?.hosts;
                if hosts.is_empty() {
                    eprintln!("没有登记的主机，用 com-forward host add 登记");
                    return Ok(());
                }
                let rows = hosts.into_iter().map(|(alias, h)| {
                    vec![
                        alias,
                        h.platform.name().to_owned(),
                        h.address,
                        h.port.to_string(),
                        h.user,
                        h.auth.kind().to_owned(),
                    ]
                });
                table(&["别名", "平台", "地址", "端口", "用户", "认证"], rows);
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
        Action::Session(Sessions::List) => {
            let response = install::admin(&paths, "sessions").context(UNIT_HINT)?;
            let sessions = response["sessions"].as_array().cloned().unwrap_or_default();
            if sessions.is_empty() {
                eprintln!("没有会话，用 com-forward open 或 com-forward console 打开串口");
                return Ok(());
            }
            table(
                &[
                    "会话 ID",
                    "主机",
                    "端口",
                    "状态",
                    "profile",
                    "打开时间",
                    "最近调用",
                    "备注",
                ],
                sessions.iter().map(session_row),
            );
            Ok(())
        }
        Action::Session(Sessions::Close { session_id }) => {
            ensure!(
                valid_id(&session_id, "s_"),
                "会话 ID 格式错误，应为 s_ 加 32 位小写十六进制，可用 com-forward session list 查看"
            );
            let response = install::admin(&paths, &format!("sessions/{session_id}/close"))
                .context(UNIT_HINT)?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
    }
}
const UNIT_HINT: &str = "请检查 systemctl --user status com-forward.service";
/// 会话列表的一行，备注汇总关闭原因、待续等的执行和控制台状态。
fn session_row(s: &Value) -> Vec<String> {
    let text = |v: &Value| v.as_str().unwrap_or("-").to_owned();
    let mut notes = vec![];
    if let Some(code) = s["reason"]["code"].as_str() {
        notes.push(code.to_owned());
    }
    if let Some(id) = s["pending_expect"]["call_id"].as_str() {
        notes.push(format!("待续等 {id}"));
    }
    if let Some(n) = s["consoles"].as_u64() {
        notes.push(format!("控制台 {n}"));
    }
    if s["control"] == "takeover" {
        notes.push("已接管".into());
    }
    vec![
        text(&s["session_id"]),
        text(&s["host"]),
        text(&s["port"]),
        text(&s["state"]),
        text(&s["profile"]),
        text(&s["opened_at"]),
        text(&s["last_call_at"]),
        if notes.is_empty() {
            "-".into()
        } else {
            notes.join("，")
        },
    ]
}
/// 终端显示宽度：东亚宽字符按 2 列计。
fn width(s: &str) -> usize {
    s.chars()
        .map(|c| match c as u32 {
            0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6 => 2,
            _ => 1,
        })
        .sum()
}
/// 带表头的对齐表格，列间两个空格，最后一列不补空格。
fn table(header: &[&str], rows: impl IntoIterator<Item = Vec<String>>) {
    print!("{}", render(header, rows));
}
fn render(header: &[&str], rows: impl IntoIterator<Item = Vec<String>>) -> String {
    let mut all = vec![header.iter().map(|s| s.to_string()).collect::<Vec<_>>()];
    all.extend(rows);
    let mut widths = vec![0; header.len()];
    for row in &all {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(width(cell));
        }
    }
    let mut out = String::new();
    for row in all {
        let last = row.len() - 1;
        for (i, cell) in row.iter().enumerate() {
            out.push_str(cell);
            if i < last {
                out.push_str(&" ".repeat(widths[i] - width(cell) + 2));
            }
        }
        out.push('\n');
    }
    out
}
/// 管理命令加上由工具定义生成的七个工具命令，帮助文本本地化，顶层按用途分组。
fn command() -> Command {
    let cmd = Cli::command().subcommands(call::commands());
    let template = overview(&cmd);
    localize(cmd, true)
        .help_template(template)
        .disable_version_flag(true)
        .arg(
            Arg::new("version")
                .short('V')
                .long("version")
                .action(ArgAction::Version)
                .help("显示版本"),
        )
}
const TEMPLATE: &str = "{about-with-newline}\n用法: {usage}\n\n{all-args}{after-help}";
/// 递归设置中文标题和 -h/--help 说明。子命令组不再生成 help 子命令，
/// 改用 `com-forward help <命令> <子命令>` 或 `<子命令> --help`。
fn localize(cmd: Command, root: bool) -> Command {
    let names: Vec<String> = cmd
        .get_subcommands()
        .map(|c| c.get_name().to_owned())
        .collect();
    // 自定义标题下 clap 按 display_order 再按名称排序，位置参数须按定义顺序编号
    let mut index = 0;
    let mut cmd = cmd
        .help_template(TEMPLATE)
        .subcommand_help_heading("命令")
        .subcommand_value_name("命令")
        .disable_help_subcommand(!root)
        .mut_args(|a| {
            let a = if a.is_positional() {
                index += 1;
                a.display_order(index)
            } else {
                a
            };
            localize_arg(a)
        })
        .disable_help_flag(true)
        .arg(
            Arg::new("help")
                .short('h')
                .long("help")
                .action(ArgAction::Help)
                .help("显示帮助")
                .help_heading("选项")
                .display_order(usize::MAX),
        );
    for name in names {
        cmd = cmd.mut_subcommand(name, |c| localize(c, false));
    }
    cmd
}
/// 参数分到“参数”“选项”标题下，默认值和可选值改为中文写进说明。
fn localize_arg(a: Arg) -> Arg {
    let heading = if a.is_positional() {
        "参数"
    } else {
        "选项"
    };
    let mut a = a.help_heading(heading);
    // 布尔开关等不取值的参数没有可选值和有意义的默认值
    if !a.get_action().takes_values() {
        return a;
    }
    let mut extra = vec![];
    if !a.is_hide_possible_values_set() {
        let values: Vec<String> = a
            .get_possible_values()
            .iter()
            .filter(|v| !v.is_hide_set())
            .map(|v| v.get_name().to_owned())
            .collect();
        if !values.is_empty() {
            extra.push(format!("取值 {}", values.join("、")));
            a = a.hide_possible_values(true);
        }
    }
    if !a.is_hide_default_value_set() {
        let defaults: Vec<String> = a
            .get_default_values()
            .iter()
            .map(|v| v.to_string_lossy().into_owned())
            .collect();
        if !defaults.is_empty() {
            extra.push(format!("默认 {}", defaults.join("、")));
            a = a.hide_default_value(true);
        }
    }
    if extra.is_empty() {
        return a;
    }
    let help = a.get_help().map(|h| h.to_string()).unwrap_or_default();
    let mut parts: Vec<String> = (!help.is_empty()).then_some(help).into_iter().collect();
    // 说明里已写明默认值的不重复
    if parts.first().is_some_and(|h| h.contains("默认")) {
        extra.retain(|e| !e.starts_with("默认"));
    }
    parts.extend(extra);
    a.help(parts.join("。"))
}
/// 顶层帮助模板：工具命令与管理命令分组列出，附常用流程。
fn overview(cmd: &Command) -> String {
    let visible: Vec<&Command> = cmd.get_subcommands().filter(|c| !c.is_hide_set()).collect();
    let width = visible
        .iter()
        .map(|c| c.get_name().len())
        .max()
        .unwrap_or(0);
    let line = |name: &str, about: &str| format!("  {name:<width$}  {about}\n");
    let (mut tools, mut admin) = (String::new(), String::new());
    for c in &visible {
        let name = c.get_name();
        if call::is_tool(name) {
            tools.push_str(&line(name, &call::summary(name)));
        } else {
            let about = c.get_about().map(|s| s.to_string()).unwrap_or_default();
            admin.push_str(&line(name, &about));
        }
    }
    admin.push_str(&line(
        "help",
        "显示命令帮助，如 com-forward help session list",
    ));
    let flow = [
        "# 登记主机（只需一次）",
        "com-forward host add lab --address 192.0.2.10 --user example --platform linux-x64 --auth agent",
        "# 列出所有主机的串口",
        "com-forward list",
        "# 打开串口，记下返回的 session_id",
        "com-forward open --host lab --port COM4",
        "# 执行命令、在终端中实时查看和输入、关闭",
        "com-forward expect --session-id $SID --command 'uname -a'",
        "com-forward console $SID",
        "com-forward close --session-id $SID",
    ]
    .map(|l| format!("  {l}\n"))
    .concat();
    format!(
        "{{about-with-newline}}\n用法: {{usage}}\n\n\
         工具命令（与同名 MCP 工具相同，结果 JSON 写到 stdout）:\n{tools}\n\
         管理命令:\n{admin}\n\
         选项:\n{{options}}\n\n\
         常用流程:\n{flow}\n\
         用 com-forward <命令> --help 或 com-forward help <命令> 查看参数说明和示例。"
    )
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
            let all = device::load(paths)?;
            if all.is_empty() {
                eprintln!("没有登记的设备，用 com-forward device add 登记");
                return Ok(());
            }
            let mut rows = vec![];
            for d in all {
                let state = if d.stale(&hosts) {
                    "失效，需用 device edit 重新登记"
                } else {
                    "有效"
                };
                rows.push(vec![
                    d.name.clone(),
                    d.host.clone(),
                    serde_json::to_string(&d.matcher)?,
                    d.profile.clone().unwrap_or_else(|| "-".into()),
                    state.into(),
                    d.description.clone().unwrap_or_default(),
                ]);
            }
            table(
                &["设备", "主机", "匹配条件", "profile", "状态", "说明"],
                rows,
            );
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
            let rows = profile::all(paths)?
                .into_iter()
                .map(|p| vec![p.name.clone(), p.digest(), p.description]);
            table(&["profile", "digest", "说明"], rows);
            let bindings = profile::bindings(paths)?;
            if bindings.is_empty() {
                eprintln!("\n没有端口绑定，用 com-forward profile bind 绑定");
                return Ok(());
            }
            let hosts = paths.snapshot()?.hosts;
            let rows = bindings.into_iter().map(|b| {
                let stale = hosts
                    .get(&b.host)
                    .is_none_or(|h| h.target(&b.host) != b.target);
                let state = if stale {
                    "失效，需重新 bind"
                } else {
                    "有效"
                };
                vec![b.host, b.port, b.profile, state.into()]
            });
            println!();
            table(&["绑定主机", "端口", "profile", "状态"], rows);
            eprintln!(
                "\n提示：同一端口同时有设备和绑定时以设备为准。端口名会随插拔变化，可用 com-forward device import-bindings 迁移为设备清单，再改用 USB 序列号或 by_id 匹配"
            );
        }
        Profiles::Show { name } => {
            let p = profile::load(paths, &name)?.with_context(|| {
                format!("profile {name} 不存在，可用 com-forward profile list 查看")
            })?;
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
    use super::*;

    /// 递归渲染每个命令的帮助，返回 (命令路径, 帮助文本)。
    fn walk(cmd: &mut Command, path: &str, out: &mut Vec<(String, String)>) {
        out.push((path.to_owned(), cmd.render_long_help().to_string()));
        out.push((path.to_owned(), cmd.render_help().to_string()));
        for sub in cmd.get_subcommands_mut() {
            let path = format!("{path} {}", sub.get_name());
            walk(sub, &path, out);
        }
    }

    #[test]
    fn every_command_and_argument_is_documented() {
        let mut cmd = command();
        cmd.build();
        let mut helps = vec![];
        walk(&mut cmd, "com-forward", &mut helps);
        // clap 内置的 help 子命令及其内部复制的命令树只用于路径查找，自身帮助无法本地化
        let builtin = |p: &str| p == "com-forward help" || p.starts_with("com-forward help ");
        for (path, text) in helps.iter().filter(|(p, _)| !builtin(p)) {
            // 帮助标题已本地化，clap 默认英文提示不应出现
            for english in [
                "Usage:",
                "Options:",
                "Arguments:",
                "Commands:",
                "Print help",
                "[default:",
                "[possible values:",
            ] {
                assert!(!text.contains(english), "{path} 含 {english}\n{text}");
            }
        }
        fn check(cmd: &Command, path: &str) {
            if cmd.is_hide_set() || path == "com-forward help" {
                return;
            }
            assert!(cmd.get_about().is_some(), "{path} 缺少说明");
            for a in cmd.get_arguments().filter(|a| !a.is_hide_set()) {
                let help = a.get_help().map(|h| h.to_string()).unwrap_or_default();
                // 只有取值约束、没有字段描述的不算有说明
                let bare = ["取值", "范围", "最小", "最大", "必填"]
                    .iter()
                    .any(|p| help.split('。').all(|s| s.starts_with(p) || s.is_empty()));
                assert!(
                    !help.is_empty() && !bare,
                    "{path} --{} 缺少说明：{help}",
                    a.get_id()
                );
            }
            for sub in cmd.get_subcommands() {
                check(sub, &format!("{path} {}", sub.get_name()));
            }
        }
        check(&cmd, "com-forward");
    }

    #[test]
    fn overview_groups_every_command() {
        let cmd = command();
        let text = overview(&cmd);
        let (tools, admin) = text.split_once("管理命令:").unwrap();
        for c in cmd.get_subcommands() {
            let name = c.get_name();
            let line = format!("\n  {name} ");
            if c.is_hide_set() {
                assert!(!text.contains(&line), "{name} 应隐藏");
            } else if call::is_tool(name) {
                assert!(tools.contains(&line) && !admin.contains(&line), "{name}");
            } else {
                assert!(admin.contains(&line) && !tools.contains(&line), "{name}");
            }
        }
        // 顶层 help 子命令可查看嵌套子命令的帮助，子命令组不再生成英文的 help 子命令
        let err = command()
            .try_get_matches_from(["com-forward", "help", "session", "list"])
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
        assert!(err.to_string().contains("列出服务中的会话"));
        assert!(
            command()
                .find_subcommand("session")
                .unwrap()
                .find_subcommand("help")
                .is_none()
        );
        // 位置参数按定义顺序显示
        let err = command()
            .try_get_matches_from(["com-forward", "profile", "bind", "--help"])
            .unwrap_err()
            .to_string();
        let pos = |s: &str| err.find(s).unwrap();
        assert!(
            pos("<HOST>  ") < pos("<PORT>  ") && pos("<PORT>  ") < pos("<NAME>  "),
            "{err}"
        );
    }

    #[test]
    fn tables_align_wide_characters() {
        let text = render(
            &["别名", "用户"],
            [
                vec!["a".into(), "邓".into()],
                vec!["long-name".into(), "x".into()],
            ],
        );
        assert_eq!(text, "别名       用户\na          邓\nlong-name  x\n");
        let row = session_row(&serde_json::json!({
            "session_id":"s_1","host":"lab","port":"COM4","state":"closed","profile":null,
            "opened_at":"t0","last_call_at":"t1","reason":{"code":"IDLE_TIMEOUT"},
            "pending_expect":{"call_id":"x_1"},"consoles":2,"control":"takeover"
        }));
        assert_eq!(
            row,
            [
                "s_1",
                "lab",
                "COM4",
                "closed",
                "-",
                "t0",
                "t1",
                "IDLE_TIMEOUT，待续等 x_1，控制台 2，已接管"
            ]
        );
    }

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
