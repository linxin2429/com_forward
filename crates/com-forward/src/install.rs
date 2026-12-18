use crate::{
    config::{self, Paths, Platform},
    http::ADDRESS,
    random,
};
use anyhow::{Context, Result, bail, ensure};
use com_forward_protocol::CALL_BUDGET;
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
/// 确认 17836 的监听者是本用户安装的服务，返回其 PID。发送 token 前必须调用。
pub fn owner(paths: &Paths) -> Result<u32> {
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
    // 管理关闭最多等一次调用预算，再留 10 秒传输余量
    stream.set_read_timeout(Some(CALL_BUDGET + Duration::from_secs(10)))?;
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
// 只删除已知发布文件和随后变空的目录。有未知文件时 remove_dir 失败，目录保留；中途失败可在下次重试。
fn remove_release(dir: &Path) -> Result<()> {
    for file in FILES {
        match fs::remove_file(dir.join(file)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    for name in ["workers/windows-x64", "workers/linux-x64", "workers", ""] {
        let path = dir.join(name);
        match fs::remove_dir(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(anyhow::Error::from(e).context(path.display().to_string()));
            }
            _ => {}
        }
    }
    Ok(())
}
/// 删除当前版本以外的发布目录。只处理 `主.次.修订` 命名的目录，暂存目录和其他名称不动。
/// 返回已删除的版本和无法删除的目录及原因。
fn prune(paths: &Paths) -> Result<(Vec<String>, Vec<String>)> {
    let releases = paths.data.join("releases");
    config::check(&releases, true)?;
    let mut names = vec![];
    for item in fs::read_dir(&releases)? {
        let name = item?.file_name();
        if let Some(name) = name.to_str()
            && name != VERSION
            && release(name).is_ok()
        {
            names.push(name.to_owned())
        }
    }
    names.sort_by_key(|name| release(name).unwrap());
    let (mut removed, mut failed) = (vec![], vec![]);
    for name in names {
        let dir = releases.join(&name);
        match config::check(&dir, true).and_then(|()| remove_release(&dir)) {
            Ok(()) => removed.push(name),
            Err(e) => failed.push(format!("{}：{e:#}", dir.display())),
        }
    }
    Ok((removed, failed))
}
fn release(version: &str) -> Result<(u64, u64, u64)> {
    let mut parts = version.split('.').map(str::parse::<u64>);
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch)), None) => Ok((major, minor, patch)),
        _ => bail!("无法识别版本号 {version}"),
    }
}
// 插件钩子在每次会话启动时调用。返回 None 表示需要安装或升级，否则返回给客户端的说明，空串表示无需输出。
fn auto_skip(paths: &Paths) -> Result<Option<String>> {
    if !paths.unit.try_exists()? {
        return Ok(None);
    }
    let current = managed(paths)?;
    let installed = current
        .file_name()
        .and_then(|name| name.to_str())
        .context("发布目录名无效")?;
    if release(installed)? >= release(VERSION)? {
        return Ok(Some(String::new()));
    }
    if property("ActiveState")? == "active" {
        let open = admin(paths, "status")?["open_sessions"]
            .as_u64()
            .context("服务状态缺少 open_sessions")?;
        if open > 0 {
            return Ok(Some(format!(
                "com-forward 服务 {installed} 有 {open} 个打开的串口会话，未升级到 {VERSION}。关闭这些会话后重新打开客户端即可升级"
            )));
        }
    }
    Ok(None)
}
// 多个客户端会话可能同时启动并触发安装，自动模式拿不到锁时交给正在进行的安装。
fn install_lock(paths: &Paths, wait: bool) -> Result<Option<File>> {
    mkdir(&paths.config)?;
    let file = config::lock_file(&paths.config.join("install.lock"))?;
    if wait {
        file.lock()?;
        return Ok(Some(file));
    }
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}
pub fn install(paths: &Paths, auto: bool) -> Result<()> {
    let Some(_lock) = install_lock(paths, !auto)? else {
        return Ok(());
    };
    if auto && let Some(note) = auto_skip(paths)? {
        if !note.is_empty() {
            println!("{note}");
        }
        return Ok(());
    }
    let source = std::env::current_exe()?.parent().unwrap().to_owned();
    verify(&source)?;
    let old = preflight(paths)?;
    let active = old.is_some() && property("ActiveState")? == "active";
    let enabled = old.is_some() && property("UnitFileState")? == "enabled";
    let previous = old
        .as_ref()
        .and_then(|dir| dir.file_name())
        .map(|name| name.to_string_lossy().into_owned());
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
    // 新版本已通过运行检查，旧发布目录不再用于回滚。清理失败不影响已生效的安装，只报告。
    let (removed, failed) = match prune(paths) {
        Ok(result) => result,
        Err(e) => (vec![], vec![format!("{e:#}")]),
    };
    for item in &failed {
        eprintln!("未能删除旧版本 {item}");
    }
    if auto {
        // 输出会进入客户端会话上下文，只说明结果和下一步。
        match previous {
            Some(previous) if previous != VERSION => {
                println!("com-forward 服务已从 {previous} 升级到 {VERSION}")
            }
            _ => println!(
                "已安装 com-forward 服务 {VERSION}。用 com-forward host add 登记远端主机后即可使用串口工具"
            ),
        }
        return Ok(());
    }
    if !removed.is_empty() {
        println!("已删除旧版本 {}", removed.join("、"));
    }
    println!(
        "MCP http://{ADDRESS}/mcp\nToken 文件 {}\n客户端插件的安装方法见 README",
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
    let _lock = install_lock(paths, true)?;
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
        remove_release(&dir)?;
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

    #[test]
    fn unit_stop_timeout_covers_shutdown() {
        // systemd 必须在服务停机预算和强制回收之后再留 10 秒，否则会在确认未结算前 SIGKILL
        let unit = include_str!("../../../packaging/com-forward.service");
        let value = unit
            .lines()
            .find_map(|l| l.strip_prefix("TimeoutStopSec="))
            .and_then(|v| v.strip_suffix('s'))
            .and_then(|v| v.parse::<u64>().ok())
            .expect("unit 缺少以秒为单位的 TimeoutStopSec");
        let need = crate::http::SHUTDOWN + crate::http::FORCE_STOP + Duration::from_secs(10);
        assert!(Duration::from_secs(value) >= need, "{value}s < {need:?}");
    }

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
        fs::write(source.join("manifest.json"),json!({"version":VERSION,"protocol":com_forward_protocol::VERSION,"workers":{"linux-x64":digest,"windows-x64":digest}}).to_string()).unwrap();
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

        // 相同或更新的已安装版本不访问 systemd，静默跳过。
        assert_eq!(auto_skip(&paths).unwrap().as_deref(), Some(""));
        let newer = paths.data.join("releases/99.0.0");
        config::directory(&newer).unwrap();
        switch(&paths, &newer).unwrap();
        assert_eq!(auto_skip(&paths).unwrap().as_deref(), Some(""));
        let invalid = paths.data.join("releases/1.0");
        config::directory(&invalid).unwrap();
        switch(&paths, &invalid).unwrap();
        assert!(auto_skip(&paths).is_err());
        fs::remove_file(&paths.unit).unwrap();
        assert_eq!(auto_skip(&paths).unwrap(), None);
    }
    #[test]
    fn prune_old_releases() {
        let dir = tempfile::tempdir().unwrap();
        let paths = fixture(dir.path());
        initialize(&paths).unwrap();
        let releases = paths.data.join("releases");
        let fill = |name: &str, files: &[&str]| {
            for file in files {
                let path = releases.join(name).join(file);
                mkdir(path.parent().unwrap()).unwrap();
                fs::write(path, b"x").unwrap();
            }
        };
        for name in [VERSION, "0.0.1", "0.0.2", "0.0.10", ".tmpabc", "backup"] {
            fill(name, &FILES);
        }
        // 0.0.2 含未知文件，0.0.3 为上次删除到一半的残留
        fill("0.0.2", &["notes.txt"]);
        fill("0.0.3", &["manifest.json"]);
        config::directory(&releases.join("0.0.3/workers")).unwrap();
        let (removed, failed) = prune(&paths).unwrap();
        assert_eq!(removed, ["0.0.1", "0.0.3", "0.0.10"]);
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(failed[0].contains("0.0.2"), "{failed:?}");
        let mut left: Vec<_> = fs::read_dir(&releases)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut expected = vec![".tmpabc", "0.0.2", "backup", VERSION];
        expected.sort();
        assert_eq!(left, expected);
        assert!(releases.join("0.0.2/notes.txt").exists());
        assert!(verify_files(&releases.join(VERSION)));
        // 再次执行只剩无法删除的目录
        let (removed, failed) = prune(&paths).unwrap();
        assert!(removed.is_empty());
        assert_eq!(failed.len(), 1);
    }
    fn verify_files(dir: &Path) -> bool {
        FILES.iter().all(|f| dir.join(f).is_file())
    }
    #[test]
    fn release_order_and_install_lock() {
        assert!(release("0.1.10").unwrap() > release("0.1.9").unwrap());
        assert!(release("1.0.0").unwrap() > release("0.99.99").unwrap());
        for invalid in ["", "1", "1.2", "1.2.3.4", "1.2.x", "v1.2.3", "1.2.3-rc1"] {
            assert!(release(invalid).is_err(), "{invalid}");
        }
        let dir = tempfile::tempdir().unwrap();
        let paths = fixture(dir.path());
        let held = install_lock(&paths, true).unwrap();
        assert!(held.is_some());
        assert!(install_lock(&paths, false).unwrap().is_none());
        drop(held);
        assert!(install_lock(&paths, false).unwrap().is_some());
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
    #[test]
    fn service_settings() {
        let dir = tempfile::tempdir().unwrap();
        let paths = fixture(dir.path());
        initialize(&paths).unwrap();
        // 文件不存在时使用默认值
        let (service, from_file) = paths.service().unwrap();
        assert!(!from_file);
        assert_eq!(service.log_quota_mib(), config::DEFAULT_LOG_QUOTA_MIB);
        // 越界值被拒绝且不落盘
        for bad in [127, (1 << 20) + 1] {
            assert!(
                paths
                    .update_service(|s| s.log_quota_mib = Some(bad))
                    .is_err()
            );
            assert!(!paths.service_file().exists());
        }
        paths
            .update_service(|s| s.log_quota_mib = Some(4096))
            .unwrap();
        let (service, from_file) = paths.service().unwrap();
        assert!(from_file);
        assert_eq!(service.log_quota_mib(), 4096);
        let mode = fs::metadata(paths.service_file())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o600);
        // 未知字段、错误版本、越界值和符号链接都拒绝启动
        let file = paths.service_file();
        for invalid in [
            r#"{"schema":1,"log_quota_mib":2048,"extra":1}"#,
            r#"{"schema":2}"#,
            r#"{"schema":1,"log_quota_mib":1}"#,
        ] {
            fs::write(&file, invalid).unwrap();
            assert!(paths.service().is_err(), "{invalid}");
        }
        fs::remove_file(&file).unwrap();
        symlink(paths.config.join("token"), &file).unwrap();
        assert!(paths.service().is_err());
    }
}
