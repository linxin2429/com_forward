use crate::{
    call,
    config::{Auth, Host, Paths, Platform},
    credentials, http, install, profile, random, terminal, valid_id,
};
use anyhow::{Context, Result, ensure};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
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
fn profiles(paths: &Paths, action: Profiles) -> Result<()> {
    match action {
        Profiles::List => {
            for p in profile::all(paths)? {
                println!("{}\t{}\t{}", p.name, p.digest(), p.description);
            }
            let hosts = paths.snapshot()?.hosts;
            for b in profile::bindings(paths)? {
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
}
