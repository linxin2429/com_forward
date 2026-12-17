use crate::{
    config::{self, Paths, Platform},
    http::ADDRESS,
    random,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, Permissions},
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const UNIT: &str = "com-forward.service";
const ENTRIES: [&str; 2] = ["com-forward", "com-forward-askpass"];
const FILES: [&str; 4] = [
    "com-forward",
    "manifest.json",
    "workers/linux-x64/com-forward-worker",
    "workers/windows-x64/com-forward-worker.exe",
];
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: String,
    protocol: u16,
    workers: Workers,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Workers {
    #[serde(rename = "linux-x64")]
    linux: String,
    #[serde(rename = "windows-x64")]
    windows: String,
}
fn hash(path: &Path) -> Result<[u8; 32]> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "非普通文件 {}",
        path.display()
    );
    let mut digest = Sha256::new();
    let mut file = File::open(path)?;
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    Ok(digest.finalize().into())
}
pub fn verify(root: &Path) -> Result<HashMap<String, [u8; 32]>> {
    let manifest: Manifest = serde_json::from_reader(File::open(root.join("manifest.json"))?)?;
    ensure!(
        manifest.version == VERSION && manifest.protocol == com_forward_protocol::VERSION,
        "发布版本或协议不符"
    );
    let mut hashes = HashMap::new();
    for (platform, expected) in [
        (Platform::Linux, manifest.workers.linux),
        (Platform::Windows, manifest.workers.windows),
    ] {
        let digest = hash(
            &root
                .join("workers")
                .join(platform.name())
                .join(platform.filename()),
        )?;
        ensure!(
            hex::encode(digest) == expected,
            "{} Worker 摘要错误",
            platform.name()
        );
        hashes.insert(platform.name().to_string(), digest);
    }
    Ok(hashes)
}
fn system(args: &[&str]) -> Result<String> {
    let out = Command::new("/usr/bin/systemctl")
        .arg("--user")
        .args(args)
        .output()?;
    ensure!(
        out.status.success(),
        "systemctl --user {} 失败，请查看 journalctl --user -u {UNIT} -n 100",
        args.join(" ")
    );
    Ok(String::from_utf8(out.stdout)?.trim().into())
}
fn property(field: &str) -> Result<String> {
    system(&["show", UNIT, "-p", field, "--value"])
}
fn managed(paths: &Paths) -> Result<PathBuf> {
    config::check(&paths.data, true)?;
    config::check(&paths.unit, false)?;
    ensure!(
        fs::read_to_string(&paths.unit)? == unit(paths)?,
        "未知同名用户 unit"
    );
    let current = paths.data.join("current");
    let version = current.read_link()?;
    ensure!(
        version.parent() == Some(&paths.data.join("releases")),
        "current 指向非受管目录"
    );
    config::check(&version, true)?;
    for name in ENTRIES {
        ensure!(
            paths.bin().join(name).read_link()? == current.join("com-forward"),
            "未知入口 {name}"
        )
    }
    Ok(version)
}
fn owner(paths: &Paths) -> Result<u32> {
    let version = managed(paths)?;
    let pid = property("MainPID")?.parse::<u32>()?;
    ensure!(
        pid != 0
            && Path::new(&format!("/proc/{pid}/exe")).read_link()? == version.join("com-forward"),
        "用户服务未运行或 PID 不匹配"
    );
    let addr = format!("0100007F:{:04X}", 17836);
    let tcp = fs::read_to_string("/proc/net/tcp")?;
    let mut inodes = tcp.lines().filter_map(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        (fields.get(1) == Some(&addr.as_str()) && fields.get(3) == Some(&"0A")).then(|| fields[9])
    });
    let inode = inodes.next().context("服务尚未监听")?;
    ensure!(inodes.next().is_none(), "多个进程监听 {ADDRESS}");
    let socket = PathBuf::from(format!("socket:[{inode}]"));
    for fd in fs::read_dir(format!("/proc/{pid}/fd"))? {
        if fd?.path().read_link().is_ok_and(|p| p == socket) {
            return Ok(pid);
        }
    }
    bail!("监听套接字不属于用户服务")
}
pub fn mcp_headers(paths: &Paths) -> Result<()> {
    // 只允许通过客户端捕获的管道传递认证头，避免误写到终端或普通文件。
    let output = fs::metadata("/proc/self/fd/1")?.file_type();
    ensure!(output.is_fifo() || output.is_socket(), "需要客户端输出管道");
    owner(paths)?;
    let token = paths.token()?;
    writeln!(
        std::io::stdout().lock(),
        r#"{{"Authorization":"Bearer {token}"}}"#
    )?;
    Ok(())
}
pub fn admin(paths: &Paths, route: &str) -> Result<Value> {
    let mut stream = TcpStream::connect_timeout(&ADDRESS.parse()?, Duration::from_secs(2))?;
    let pid = owner(paths)?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let (method, body) = if route.ends_with("/close") {
        ("POST", "{}")
    } else {
        ("GET", "")
    };
    write!(
        stream,
        "{method} /admin/v1/{route} HTTP/1.1\r\nHost: {ADDRESS}\r\nConnection: close\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        paths.token()?,
        body.len()
    )?;
    let mut response = String::new();
    stream.take(16 << 20).read_to_string(&mut response)?;
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .context("管理 HTTP 响应不完整")?;
    let v: Value = serde_json::from_str(body)?;
    ensure!(headers.starts_with("HTTP/1.1 200 "), "管理操作失败 {v}");
    if route == "status" {
        ensure!(v["pid"] == pid, "管理 PID 不匹配")
    }
    Ok(v)
}
fn ready(paths: &Paths) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match owner(paths) {
            Ok(_) => break,
            Err(e) if Instant::now() >= deadline || property("ActiveState")? == "failed" => {
                return Err(e);
            }
            Err(_) => std::thread::sleep(Duration::from_millis(150)),
        }
    }
    ensure!(
        admin(paths, "status")?["version"] == VERSION,
        "服务版本不匹配"
    );
    Ok(())
}
fn unit(paths: &Paths) -> Result<String> {
    let path = paths.data.join("current/com-forward");
    let program = path
        .to_str()
        .context("安装路径编码无效")?
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    Ok(include_str!("../../../packaging/com-forward.service").replace("@PROGRAM@", &program))
}
fn mkdir(path: &Path) -> Result<()> {
    let mut current = PathBuf::new();
    for part in path.components() {
        current.push(part);
        if !current.try_exists()? {
            config::directory(&current)?;
        }
        ensure!(
            current.symlink_metadata()?.is_dir(),
            "目录不能为符号链接 {}",
            current.display()
        );
    }
    Ok(())
}
fn initialize(paths: &Paths) -> Result<()> {
    for dir in [
        &paths.config,
        &paths.data,
        &paths.logs,
        &paths.bin(),
        paths.unit.parent().unwrap(),
    ] {
        mkdir(dir)?;
    }
    for dir in [
        &paths.config,
        &paths.data,
        &paths.data.join("releases"),
        paths.logs.parent().unwrap(),
        &paths.logs,
        &paths.run,
    ] {
        config::directory(dir)?;
    }
    let _lock = paths.lock()?;
    for (name, contents) in [
        ("hosts.json", "{\"schema\":1,\"hosts\":{}}\n".into()),
        ("known_hosts", String::new()),
        ("token", format!("{}\n", random::<32>())),
    ] {
        let path = paths.config.join(name);
        if !path.try_exists()? {
            let mut file = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
        }
        config::check(&path, false)?;
    }
    paths.token()?;
    paths.snapshot()?;
    Ok(())
}
fn switch(paths: &Paths, version: &Path) -> Result<()> {
    let target = paths.data.join("current");
    let staging = tempfile::tempdir_in(&paths.data)?;
    let link = staging.path().join("current");
    symlink(version, &link)?;
    fs::rename(link, target)?;
    Ok(())
}
fn stage(paths: &Paths, source: &Path) -> Result<PathBuf> {
    let releases = paths.data.join("releases");
    let target = releases.join(VERSION);
    if target.try_exists()? {
        config::check(&target, true)?;
        for file in FILES {
            ensure!(
                hash(&source.join(file))? == hash(&target.join(file))?,
                "同版本文件内容不同 {file}"
            )
        }
        return Ok(target);
    }
    let temp = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(releases)?;
    for file in FILES {
        let path = temp.path().join(file);
        mkdir(path.parent().unwrap())?;
        fs::copy(source.join(file), &path)?;
        fs::set_permissions(
            &path,
            Permissions::from_mode(if file == "com-forward" { 0o700 } else { 0o600 }),
        )?;
    }
    verify(temp.path())?;
    fs::rename(temp.path(), &target)?;
    Ok(target)
}
fn preflight(paths: &Paths) -> Result<Option<PathBuf>> {
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "仅支持 Linux x64 服务"
    );
    let ssh = Command::new("/usr/bin/ssh").arg("-V").output()?;
    let version = String::from_utf8(ssh.stderr)?;
    let (major, minor) = version
        .strip_prefix("OpenSSH_")
        .and_then(|s| s.split_once('.'))
        .context("无法识别 OpenSSH 版本")?;
    ensure!(
        ssh.status.success()
            && (
                major.parse::<u32>()?,
                minor
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .unwrap()
                    .parse::<u32>()?
            ) >= (8, 4)
            && Path::new("/usr/bin/sftp").is_file(),
        "需要 OpenSSH 8.4 或更新版本和 sftp"
    );
    system(&["show", "-p", "Version", "--value"])?;
    let old = if paths.unit.try_exists()? {
        Some(managed(paths)?)
    } else {
        for p in [
            paths.bin().join(ENTRIES[0]),
            paths.bin().join(ENTRIES[1]),
            paths.data.join("current"),
            paths.unit.clone(),
        ] {
            ensure!(
                matches!(p.symlink_metadata(),Err(e) if e.kind()==std::io::ErrorKind::NotFound),
                "已存在未知文件 {}",
                p.display()
            )
        }
        ensure!(
            property("FragmentPath")?.is_empty(),
            "已有同名 systemd unit"
        );
        None
    };
    if old.is_some() && property("ActiveState")? == "active" {
        owner(paths)?;
    } else {
        drop(TcpListener::bind(ADDRESS).context("127.0.0.1:17836 无法绑定，请检查 ss -ltnp")?);
    }
    Ok(old)
}
pub fn install(paths: &Paths) -> Result<()> {
    let source = std::env::current_exe()?.parent().unwrap().to_owned();
    verify(&source)?;
    let old = preflight(paths)?;
    let active = old.is_some() && property("ActiveState")? == "active";
    let enabled = old.is_some() && property("UnitFileState")? == "enabled";
    initialize(paths)?;
    let version = stage(paths, &source)?;
    if active {
        eprintln!("升级将结束现有串口会话");
        system(&["stop", UNIT])?;
    }
    let mut links = vec![];
    let mut switched = false;
    let mut published = false;
    let result: Result<()> = (|| {
        switch(paths, &version)?;
        switched = true;
        if old.is_none() {
            for name in ENTRIES {
                let link = paths.bin().join(name);
                symlink(paths.data.join("current/com-forward"), &link)?;
                links.push(link)
            }
        }
        config::replace(&paths.unit, unit(paths)?.as_bytes(), &mut published)?;
        system(&["daemon-reload"])?;
        system(&["enable", "--now", UNIT])?;
        ready(paths)
    })();
    if let Err(e) = result {
        let restore: Result<()> = (|| {
            if published {
                system(if enabled {
                    &["stop", UNIT]
                } else {
                    &["disable", "--now", UNIT]
                })?;
            }
            if let Some(old) = old {
                switch(paths, &old)?;
            } else {
                if published {
                    fs::remove_file(&paths.unit)?;
                }
                for link in links {
                    fs::remove_file(link)?;
                }
                if switched {
                    fs::remove_file(paths.data.join("current"))?;
                }
            }
            system(&["daemon-reload"])?;
            if active {
                system(&["start", UNIT])?;
            }
            Ok(())
        })();
        if let Err(recovery) = restore {
            bail!("安装失败 {e:#}，恢复失败 {recovery:#}")
        }
        bail!("安装失败 {e:#}，已恢复入口。请检查 journalctl --user -u {UNIT}")
    }
    println!(
        "MCP http://{ADDRESS}/mcp\nToken 文件 {}\n请按仓库 README 安装 Codex 或 Claude Code 插件 com-forward@com-forward-local",
        paths.config.join("token").display()
    );
    Ok(())
}
pub fn lifecycle(paths: &Paths, action: &str) -> Result<()> {
    managed(paths)?;
    system(&[action, UNIT])?;
    if action == "restart" {
        ready(paths)
    } else {
        ensure!(property("ActiveState")? == "inactive", "服务未停止");
        Ok(())
    }
}
pub fn uninstall(paths: &Paths) -> Result<()> {
    managed(paths)?;
    let releases = paths.data.join("releases");
    config::check(&releases, true)?;
    let mut dirs = vec![];
    for item in fs::read_dir(&releases)? {
        let dir = item?.path();
        config::check(&dir, true)?;
        let m: Manifest = serde_json::from_reader(File::open(dir.join("manifest.json"))?)?;
        ensure!(dir.file_name() == Some(m.version.as_ref()), "未知版本目录");
        for path in ["workers", "workers/linux-x64", "workers/windows-x64"] {
            config::check(&dir.join(path), true)?;
        }
        for f in FILES {
            ensure!(dir.join(f).symlink_metadata()?.is_file(), "发布文件异常")
        }
        dirs.push(dir)
    }
    system(&["disable", "--now", UNIT])?;
    fs::remove_file(&paths.unit)?;
    system(&["daemon-reload"])?;
    for name in ENTRIES {
        fs::remove_file(paths.bin().join(name))?;
    }
    fs::remove_file(paths.data.join("current"))?;
    for dir in dirs {
        for file in FILES {
            fs::remove_file(dir.join(file))?;
        }
        for name in ["workers/windows-x64", "workers/linux-x64", "workers", ""] {
            fs::remove_dir(dir.join(name))?;
        }
    }
    println!(
        "已保留配置、信任和 Token {}，日志 {}，Secret Service 凭据和远端 Worker",
        paths.config.display(),
        paths.logs.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Auth, Host};
    use serde_json::json;

    fn fixture(root: &Path) -> Paths {
        let home = root.join("home with spaces %$");
        Paths {
            config: home.join("cfg/com-forward"),
            data: home.join("share/com-forward"),
            run: root.join("run"),
            logs: home.join("state/com-forward/logs"),
            unit: home.join("cfg/systemd/user/com-forward.service"),
            home,
        }
    }
    #[test]
    fn layout_and_integrity() {
        let dir = tempfile::tempdir().unwrap();
        let paths = fixture(dir.path());
        initialize(&paths).unwrap();
        let token = paths.token().unwrap();
        initialize(&paths).unwrap();
        assert_eq!(token, paths.token().unwrap());
        assert!(unit(&paths).unwrap().contains("spaces %%$$"));
        let source = dir.path().join("dist");
        for file in FILES {
            let path = source.join(file);
            mkdir(path.parent().unwrap()).unwrap();
            fs::write(path, b"synthetic").unwrap();
        }
        let digest = hex::encode(Sha256::digest(b"synthetic"));
        fs::write(source.join("manifest.json"),json!({"version":VERSION,"protocol":1,"workers":{"linux-x64":digest,"windows-x64":digest}}).to_string()).unwrap();
        let release = stage(&paths, &source).unwrap();
        assert_eq!(verify(&release).unwrap().len(), 2);
        switch(&paths, &release).unwrap();
        for name in ENTRIES {
            symlink(
                paths.data.join("current/com-forward"),
                paths.bin().join(name),
            )
            .unwrap();
        }
        config::replace(&paths.unit, unit(&paths).unwrap().as_bytes(), &mut false).unwrap();
        assert_eq!(managed(&paths).unwrap(), release);
        assert_eq!(
            release
                .join("com-forward")
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        fs::write(source.join(FILES[2]), b"tampered").unwrap();
        assert!(stage(&paths, &source).is_err());
        assert!(verify(&source).is_err());
        assert!(verify(&release).is_ok());
    }
    #[test]
    fn transactions_and_invalid_config() {
        let dir = tempfile::tempdir().unwrap();
        let paths = fixture(dir.path());
        initialize(&paths).unwrap();
        let file = paths.config.join("hosts.json");
        std::thread::scope(|scope| {
            for alias in ["linux", "windows"] {
                scope.spawn(|| {
                    let _lock = paths.lock().unwrap();
                    let mut catalog = paths.snapshot().unwrap();
                    catalog.hosts.insert(
                        alias.to_string(),
                        Host {
                            user: "test user".into(),
                            address: "::1".into(),
                            port: 22,
                            auth: Auth::Agent {},
                            platform: Platform::Linux,
                        },
                    );
                    config::replace(&file, &serde_json::to_vec(&catalog).unwrap(), &mut false)
                        .unwrap();
                });
            }
        });
        assert_eq!(paths.snapshot().unwrap().hosts.len(), 2);
        crate::credentials::remove(&paths, "linux").unwrap();
        assert_eq!(paths.snapshot().unwrap().hosts.len(), 1);
        let h = r#"{"address":"::1","port":22,"user":"test","platform":"linux-x64","auth":{"kind":"agent"}}"#;
        for invalid in [
            format!(r#"{{"schema":1,"hosts":{{"a":{h},"a":{h}}}}}"#),
            format!(r#"{{"schema":1,"hosts":{{"-option":{h}}}}}"#),
            format!(r#"{{"schema":1,"hosts":{{"a":{h}}}}}"#)
                .replace("\"agent\"", "\"agent\",\"credential_ref\":\"extra\""),
            r#"{"schema":1,"schema":1,"hosts":{}}"#.into(),
            r#"{"schema":2,"hosts":{}}"#.into(),
        ] {
            fs::write(&file, invalid).unwrap();
            assert!(paths.snapshot().is_err());
        }
        fs::remove_file(&file).unwrap();
        symlink(paths.config.join("token"), file).unwrap();
        assert!(paths.private("hosts.json").is_err());
    }
}
