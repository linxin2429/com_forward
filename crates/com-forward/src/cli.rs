use crate::{
    config::{Auth, Host, Paths, Platform},
    credentials, http, install, random, valid_id,
};
use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::{env, path::PathBuf};

#[derive(Parser)]
#[command(version, about = "管理远程串口 MCP 用户服务")]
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
    Status,
    Restart,
    Stop,
    #[command(subcommand)]
    Host(Hosts),
    #[command(subcommand)]
    Session(Sessions),
    #[command(subcommand)]
    Config(Settings),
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
    List,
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
    let cli = Cli::parse();
    let paths = Paths::load()?;
    match cli.command {
        Action::Serve => http::serve(paths),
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
        action => {
            let path = match action {
                Action::Status => "status".into(),
                Action::Session(Sessions::List) => "sessions".into(),
                Action::Session(Sessions::Close { session_id }) => {
                    ensure!(valid_id(&session_id, "s_"), "会话 ID 格式错误");
                    format!("sessions/{session_id}/close")
                }
                _ => unreachable!(),
            };
            let response = install::admin(&paths, &path)
                .context("请检查 systemctl --user status com-forward.service")?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
    }
}
