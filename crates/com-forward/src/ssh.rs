use crate::{
    Error, Result,
    channel::HelloReader,
    config::{Auth, Host, Paths, Platform},
    random,
};
use com_forward_protocol::{CALL_BUDGET, Hello};
use serde_json::json;
use std::{
    collections::HashMap,
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, ChildStdout, Command},
    sync::{Mutex as AsyncMutex, watch},
    time::{Instant, sleep, sleep_until, timeout_at},
};
use tokio_util::sync::CancellationToken;

// 主连接退出等待。
const STOP: Duration = Duration::from_secs(5);
// 最后一个租约归还后保留主连接的时间，在重新认证成本和长期占用之间取舍。
const IDLE: Duration = Duration::from_secs(600);
// CLI 登记时需要人工确认指纹和输入口令，比工具调用预算宽松。
const ENROLL: Duration = Duration::from_secs(120);
// 每代主连接最多删除的远端旧 Worker 数，其余留给下一代，限制首次打开的额外耗时。
const PRUNE_LIMIT: usize = 16;
const WORKER_PREFIX: &str = "com-forward-worker-";

/// 判断远端文件名是否为同平台、其他摘要的 Worker：前缀 + 64 位小写十六进制 + 与当前文件相同的后缀。
/// 上传中的 `.tmp-` 临时文件更长，不会匹配。
fn stale_worker(current: &str, line: &[u8]) -> bool {
    let digits = WORKER_PREFIX.len()..WORKER_PREFIX.len() + 64;
    line.len() == current.len()
        && line != current.as_bytes()
        && line.starts_with(WORKER_PREFIX.as_bytes())
        && line[digits.clone()]
            .iter()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && line[digits.end..] == current.as_bytes()[digits.end..]
}

#[derive(Clone)]
pub(crate) struct Programs {
    pub ssh: PathBuf,
    pub sftp: PathBuf,
}
impl Default for Programs {
    fn default() -> Self {
        Self {
            ssh: "/usr/bin/ssh".into(),
            sftp: "/usr/bin/sftp".into(),
        }
    }
}
#[derive(Clone)]
struct Target {
    programs: Programs,
    paths: Paths,
    alias: String,
    host: Host,
    socket: PathBuf,
    enroll: Option<PathBuf>,
}
fn fail(stage: &str, message: &str) -> Error {
    let code = match stage {
        "stat" | "put" | "chmod" | "rename" | "exec" | "cleanup" | "prune" => "DEPLOY_FAILED",
        _ => "SSH_FAILED",
    };
    Error::stage(code, stage, message)
}
fn quoted(path: &Path) -> Result<String> {
    let raw = path
        .to_str()
        .ok_or_else(|| fail("connect", "路径编码无效"))?;
    if raw.contains(['"', '\\', '$']) || raw.contains(char::is_control) {
        return Err(fail("connect", "OpenSSH 路径含不支持的字符"));
    }
    Ok(format!("\"{}\"", raw.replace('%', "%%")))
}
fn option(c: &mut Command, s: &str) {
    c.arg("-o").arg(s);
}
impl Target {
    fn command(&self, stage: &str) -> Result<Command> {
        let sftp = matches!(
            stage,
            "stat" | "put" | "chmod" | "rename" | "cleanup" | "prune"
        );
        let mut c = Command::new(if sftp {
            &self.programs.sftp
        } else {
            &self.programs.ssh
        });
        c.env("LC_ALL", "C")
            .env_remove("SSH_ASKPASS")
            .env_remove("SSH_ASKPASS_REQUIRE")
            .env_remove("COM_FORWARD_HOST")
            .env_remove("COM_FORWARD_CREDENTIAL_REF")
            .env_remove("COM_FORWARD_TOKEN");
        c.args(["-F", "/dev/null"]);
        for o in [
            "ForwardAgent=no",
            "ForwardX11=no",
            "ClearAllForwardings=yes",
            "UpdateHostKeys=no",
        ] {
            option(&mut c, o)
        }
        let user = quoted(&self.paths.home.join(".ssh/known_hosts"))?;
        if let Some(file) = &self.enroll {
            option(&mut c, "StrictHostKeyChecking=ask");
            option(&mut c, "HashKnownHosts=no");
            option(
                &mut c,
                &format!("UserKnownHostsFile={} {user}", quoted(file)?),
            );
        } else {
            option(&mut c, "StrictHostKeyChecking=yes");
            option(
                &mut c,
                &format!(
                    "UserKnownHostsFile={user} {}",
                    quoted(&self.paths.config.join("known_hosts"))?
                ),
            );
        }
        let h = &self.host;
        if sftp {
            c.arg("-S").arg(&self.programs.ssh).args(["-b", "-"]);
            option(&mut c, &format!("ControlPath={}", quoted(&self.socket)?));
            option(&mut c, &format!("User=\"{}\"", h.user));
            c.arg("-P").arg(h.port.to_string());
        } else {
            c.arg("-S")
                .arg(&self.socket)
                .arg("-l")
                .arg(&h.user)
                .arg("-p")
                .arg(h.port.to_string());
        }
        if stage == "connect" {
            c.args(["-M", "-N", "-T"]);
            for o in [
                "ControlPersist=no",
                "ConnectTimeout=10",
                "ConnectionAttempts=1",
                "ServerAliveInterval=10",
                "ServerAliveCountMax=3",
                "KbdInteractiveAuthentication=no",
            ] {
                option(&mut c, o)
            }
            let password = matches!(h.auth, Auth::Password { .. });
            if password {
                for o in [
                    "PreferredAuthentications=password",
                    "PubkeyAuthentication=no",
                    "PasswordAuthentication=yes",
                    "NumberOfPasswordPrompts=1",
                ] {
                    option(&mut c, o)
                }
            } else {
                option(&mut c, "PreferredAuthentications=publickey");
                option(&mut c, "PasswordAuthentication=no");
            }
            if self.enroll.is_some() || password {
                option(&mut c, "BatchMode=no");
                c.env("SSH_ASKPASS_REQUIRE", "force")
                    .env("COM_FORWARD_HOST", &self.alias);
                if self.enroll.is_some() {
                    c.env(
                        "SSH_ASKPASS",
                        self.socket.parent().unwrap().join("com-forward-enroll"),
                    )
                    .env("COM_FORWARD_TARGET", trust_name(h))
                    .env("COM_FORWARD_USER", &h.user)
                    .env("COM_FORWARD_ADDRESS", &h.address);
                } else {
                    c.env("SSH_ASKPASS", self.paths.bin().join("com-forward-askpass"));
                }
            } else {
                option(&mut c, "BatchMode=yes")
            }
            match &h.auth {
                Auth::Password { credential_ref } => {
                    c.env("COM_FORWARD_CREDENTIAL_REF", credential_ref);
                }
                Auth::Agent {} => {
                    option(&mut c, "IdentityFile=none");
                }
                Auth::Key { identity_file } => {
                    if !identity_file.is_file() {
                        return Err(Error::stage(
                            "AUTH_FAILED",
                            "connect",
                            "登记的私钥文件不可用",
                        ));
                    }
                    c.arg("-i").arg(identity_file);
                    option(&mut c, "IdentitiesOnly=yes");
                    option(&mut c, "IdentityAgent=none");
                }
            }
        } else {
            for o in ["ProxyCommand=false", "BatchMode=yes", "ControlMaster=no"] {
                option(&mut c, o)
            }
            match stage {
                "check" | "exit" => {
                    c.arg("-O").arg(stage);
                }
                "exec" => {
                    c.args(["-T", "-e", "none"]);
                }
                _ => {}
            }
        }
        if sftp && h.address.contains(':') {
            c.arg(format!("[{}]", h.address));
        } else {
            c.arg(&h.address);
        }
        Ok(c)
    }
    async fn control(&self, stage: &'static str, deadline: Instant) -> Result<()> {
        let mut child = Process::spawn(self.command(stage)?, stage, false)?;
        child.finish(deadline).await
    }
    fn socket_present(&self) -> Result<bool> {
        match self.socket.symlink_metadata() {
            Ok(m) if m.file_type().is_socket() && m.uid() == unsafe { libc::geteuid() } => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            _ => Err(fail("check", "控制套接字归属或类型异常")),
        }
    }
    async fn start(&self, deadline: Instant, cancel: CancellationToken) -> Result<Process> {
        if self.socket.as_os_str().len() + 17 >= 108
            || self.socket.as_os_str().as_encoded_bytes().contains(&b'%')
        {
            return Err(fail("connect", "控制套接字路径过长或含百分号"));
        }
        if self.socket_present()? {
            match self.control("check", deadline).await {
                Err(e) if e.details["stderr_tail"] == "Connection refused" => {
                    fs::remove_file(&self.socket)
                        .map_err(|_| fail("check", "无法移除失效套接字"))?
                }
                _ => return Err(fail("check", "控制套接字已存在，无法确认失效")),
            }
        }
        if matches!(self.host.auth, Auth::Agent {}) {
            let mut agent = Command::new("/usr/bin/ssh-add");
            agent.arg("-l");
            let mut check = Process::spawn(agent, "connect", false)?;
            tokio::select! {
                _=cancel.cancelled()=>{check.kill().await;return Err(fail("connect","建连取消"))}
                result=check.finish(deadline)=>result.map_err(|_| {
                    Error::stage("AUTH_FAILED", "connect", "SSH agent 不可用或没有身份")
                })?
            }
        }
        if cancel.is_cancelled() {
            return Err(fail("connect", "建连取消"));
        }
        let mut master = Process::spawn(self.command("connect")?, "connect", false)?;
        let mut delay = Duration::from_millis(20);
        loop {
            tokio::select! {
                biased;
                status=master.wait()=>return Err(status.err().unwrap_or_else(||fail("connect","主连接提前退出"))),
                _=cancel.cancelled()=>{master.kill().await;return Err(fail("connect","建连取消"))}
                _=sleep_until(deadline)=>{master.kill().await;return Err(Error::timeout("connect"))}
                result=async{
                    sleep(delay).await;
                    if !self.socket_present()?{return Ok(false)}
                    match self.control("check",deadline).await{
                        Ok(())=>Ok(true),
                        Err(e) if matches!(e.details["stderr_tail"].as_str(),Some("Connection refused"|"No such file or directory"))=>Ok(false),
                        Err(e)=>Err(e)
                    }
                }=>{
                    let ready=match result{Ok(b)=>b,Err(e)=>{master.kill().await;return Err(e)}};
                    if ready{
                        if master.exited.borrow().is_some(){return Err(master.wait().await.err().unwrap_or_else(||fail("connect","主连接提前退出")))}
                        return Ok(master)
                    }
                }
            }
            delay = (delay * 2).min(Duration::from_millis(250));
        }
    }
    async fn stop(&self, process: &mut Process) -> Result<()> {
        let deadline = Instant::now() + STOP;
        if let Err(e) = self.control("exit", deadline).await {
            process.kill().await;
            return Err(e);
        }
        match process.finish(deadline).await {
            // OpenSSH 9.6 的 -N 主进程在成功响应 -O exit 后可能没有远端命令退出码。
            Err(e)
                if e.details["exit_code"] == 255
                    && e.details.get("stderr_tail").is_none()
                    && !self.socket_present()? =>
            {
                Ok(())
            }
            result => result,
        }
    }
}
fn diagnostic(stage: &str, status: ExitStatus, tail: &[u8]) -> Error {
    let text = String::from_utf8_lossy(tail);
    let mut e = fail(stage, "OpenSSH 子进程异常退出");
    e.details["exit_code"] = json!(status.code());
    for (needle, code, message) in [
        (
            "COM_FORWARD_AUTH_FAILED",
            "AUTH_FAILED",
            "凭据不可用或提示未通过校验",
        ),
        (
            "REMOTE HOST IDENTIFICATION HAS CHANGED",
            "HOST_KEY_CHANGED",
            "主机密钥已变化",
        ),
        ("REVOKED HOST KEY", "HOST_KEY_CHANGED", "主机密钥已撤销"),
        (
            "Host key verification failed",
            "HOST_KEY_UNKNOWN",
            "主机密钥未确认",
        ),
        ("Permission denied", "AUTH_FAILED", "SSH 认证失败"),
        (
            "administratively prohibited",
            "",
            "通道被拒，请检查并发会话和 MaxSessions",
        ),
        (
            "session request failed",
            "",
            "通道被拒，请检查并发会话和 MaxSessions",
        ),
        ("Connection refused", "", "连接被拒绝"),
        ("No such file or directory", "", "路径不存在"),
        ("Connection timed out", "", "连接超时"),
    ] {
        if text.contains(needle) {
            if !code.is_empty() && stage == "connect" {
                e.code = code
            }
            e.message = message.into();
            e.details["stderr_tail"] = json!(needle);
            break;
        }
    }
    e
}

pub(crate) struct Process {
    pub input: Option<ChildStdin>,
    pub output: Option<ChildStdout>,
    cancel: CancellationToken,
    exited: watch::Receiver<Option<Result<()>>>,
    stage: &'static str,
}
impl Drop for Process {
    fn drop(&mut self) {
        self.cancel.cancel()
    }
}
impl Process {
    fn spawn(mut c: Command, stage: &'static str, pipes: bool) -> Result<Self> {
        let pipe = || if pipes { Stdio::piped() } else { Stdio::null() };
        let mut child = c
            .stdin(pipe())
            .stdout(pipe())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| fail(stage, &e.to_string()))?;
        let mut stderr = child.stderr.take().unwrap();
        let (tx, exited) = watch::channel(None);
        let cancel = CancellationToken::new();
        let process = Self {
            input: child.stdin.take(),
            output: child.stdout.take(),
            cancel: cancel.clone(),
            exited,
            stage,
        };
        tokio::spawn(async move {
            let mut tail = Vec::new();
            let mut block = [0; 2048];
            let mut eof = false;
            let status = loop {
                tokio::select! {
                    status=child.wait()=>break status,
                    _=cancel.cancelled()=>{let _=child.start_kill();break child.wait().await}
                    read=stderr.read(&mut block),if !eof=>match read{
                        Ok(0)|Err(_)=>eof=true,
                        Ok(n)=>{tail.extend_from_slice(&block[..n]);tail.drain(..tail.len().saturating_sub(4096));}
                    }
                }
            };
            if !eof {
                let _ = tokio::time::timeout(
                    Duration::from_millis(100),
                    stderr.take(4096).read_to_end(&mut tail),
                )
                .await;
            }
            let start = tail
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, c)| **c == b'\n')
                .nth(8)
                .map_or(0, |(i, _)| i + 1)
                .max(tail.len().saturating_sub(4096));
            tx.send_replace(
                match status {
                    Ok(s) if s.success() => Ok(()),
                    Ok(s) => Err(diagnostic(stage, s, &tail[start..])),
                    Err(e) => Err(fail(stage, &e.to_string())),
                }
                .into(),
            );
        });
        Ok(process)
    }
    pub async fn wait(&mut self) -> Result<()> {
        self.exited
            .wait_for(Option::is_some)
            .await
            .map_err(|_| fail(self.stage, "子进程监督中断"))?
            .clone()
            .unwrap()
    }
    pub async fn kill(&mut self) {
        self.cancel.cancel();
        let _ = self.wait().await;
    }
    pub async fn finish(&mut self, deadline: Instant) -> Result<()> {
        self.input.take();
        match timeout_at(deadline, self.wait()).await {
            Ok(result) => result,
            Err(_) => {
                self.kill().await;
                Err(Error::timeout(self.stage))
            }
        }
    }
}

#[derive(Clone)]
enum Phase {
    Starting,
    Ready,
    Stopping,
    Done(Result<()>),
}
struct Generation {
    target: Target,
    phase: watch::Sender<Phase>,
    users: Mutex<usize>,
    changed: tokio::sync::Notify,
    deployed: AsyncMutex<bool>,
}
struct Lease(Arc<Generation>);
impl Drop for Lease {
    fn drop(&mut self) {
        let mut users = self.0.users.lock().unwrap();
        *users -= 1;
        if *users == 0 {
            self.0.changed.notify_one()
        }
    }
}
impl Generation {
    fn retiring(&self) -> bool {
        let users = self.users.lock().unwrap();
        if *users != 0 {
            return false;
        }
        self.phase.send_replace(Phase::Stopping);
        true
    }
    async fn supervise(self: Arc<Self>) {
        let result = self.run().await;
        if let Err(e) = &result {
            eprintln!("{} {} {}", self.target.alias, e.code, e.details["stage"])
        }
        self.phase.send_replace(Phase::Done(result));
    }
    async fn run(&self) -> Result<()> {
        let cancel = CancellationToken::new();
        let startup = self
            .target
            .start(Instant::now() + CALL_BUDGET, cancel.clone());
        tokio::pin!(startup);
        let mut child = loop {
            tokio::select! {
                started=&mut startup=>break started.map_err(|mut e|{e.details["host"]=json!(self.target.alias);e})?,
                _=self.changed.notified()=>if self.retiring(){
                    cancel.cancel();
                    if let Ok(mut child)=startup.await{self.target.stop(&mut child).await?}
                    return Ok(())
                }
            }
        };
        let mut phase = self.phase.subscribe();
        self.phase.send_if_modified(|p| {
            if matches!(p, Phase::Starting) {
                *p = Phase::Ready;
                true
            } else {
                false
            }
        });
        loop {
            let idle = *self.users.lock().unwrap() == 0;
            tokio::select! {
                status=child.wait()=>{
                    let mut e=fail("channel","SSH 主连接断开");
                    if let Err(status)=status{e.details["exit_code"]=status.details["exit_code"].clone()}
                    return Err(e)
                }
                _=self.changed.notified()=>{}
                _=sleep(IDLE),if idle=>if self.retiring(){break},
                _=phase.wait_for(|p|matches!(p,Phase::Stopping))=>break
            }
        }
        self.target.stop(&mut child).await
    }
}

pub(crate) struct Pool {
    paths: Paths,
    programs: Programs,
    slots: Mutex<HashMap<String, Arc<Generation>>>,
    pub hashes: HashMap<String, [u8; 32]>,
    pub release: PathBuf,
}
impl Pool {
    pub fn new(
        paths: Paths,
        programs: Programs,
        release: PathBuf,
        hashes: HashMap<String, [u8; 32]>,
    ) -> Self {
        Self {
            paths,
            programs,
            slots: Mutex::default(),
            hashes,
            release,
        }
    }
    pub fn count(&self) -> usize {
        self.slots
            .lock()
            .unwrap()
            .values()
            .filter(|g| matches!(*g.phase.borrow(), Phase::Ready))
            .count()
    }
    pub async fn shutdown(&self) -> Result<()> {
        let slots: Vec<_> = self
            .slots
            .lock()
            .unwrap()
            .drain()
            .map(|(_, g)| g)
            .filter(|g| !matches!(*g.phase.borrow(), Phase::Done(_)))
            .collect();
        for g in &slots {
            g.phase.send_if_modified(|phase| {
                if matches!(phase, Phase::Ready) {
                    *phase = Phase::Stopping;
                    true
                } else {
                    false
                }
            });
            g.changed.notify_one();
        }
        let mut outcome = Ok(());
        for g in slots {
            let mut phase = g.phase.subscribe();
            if let Ok(p) = phase.wait_for(|p| matches!(p, Phase::Done(_))).await
                && let Phase::Done(Err(e)) = &*p
            {
                outcome = Err(e.clone());
            }
        }
        outcome
    }
    async fn acquire(&self, alias: &str, host: &Host) -> Result<Lease> {
        let hash = host.fingerprint(alias);
        let socket = self.paths.run.join(format!("m-{}", &hash[..32]));
        loop {
            let (mut phase, lease) = {
                let mut slots = self.slots.lock().unwrap();
                if slots
                    .get(alias)
                    .is_some_and(|g| matches!(*g.phase.borrow(), Phase::Done(_)))
                {
                    slots.remove(alias);
                }
                let g = slots.entry(alias.into()).or_insert_with(|| {
                    let g = Arc::new(Generation {
                        target: Target {
                            programs: self.programs.clone(),
                            paths: self.paths.clone(),
                            alias: alias.into(),
                            host: host.clone(),
                            socket: socket.clone(),
                            enroll: None,
                        },
                        phase: watch::channel(Phase::Starting).0,
                        users: Mutex::new(0),
                        changed: Default::default(),
                        deployed: AsyncMutex::new(false),
                    });
                    tokio::spawn(g.clone().supervise());
                    g
                });
                let mut users = g.users.lock().unwrap();
                let phase = g.phase.subscribe();
                let state = phase.borrow().clone();
                let lease = if matches!(state, Phase::Stopping | Phase::Done(_)) {
                    None
                } else if g.target.socket != socket {
                    if *users != 0 {
                        return Err(Error::stage(
                            "CONFIG_FAILED",
                            "connect",
                            "当前主机仍有不同配置的连接",
                        ));
                    }
                    g.phase.send_replace(Phase::Stopping);
                    g.changed.notify_one();
                    None
                } else {
                    *users += 1;
                    g.changed.notify_one();
                    Some(Lease(g.clone()))
                };
                (phase, lease)
            };
            let ready = phase
                .wait_for(|p| {
                    matches!(p, Phase::Done(_)) || lease.is_some() && matches!(p, Phase::Ready)
                })
                .await
                .map_err(|_| fail("connect", "连接监督已结束"))?
                .clone();
            match ready {
                Phase::Ready => return Ok(lease.unwrap()),
                Phase::Done(Err(e)) => return Err(e),
                _ => {}
            }
        }
    }
    pub async fn open(&self, alias: &str, host: &Host, deadline: Instant) -> Result<Channel> {
        let lease = timeout_at(deadline, self.acquire(alias, host))
            .await
            .map_err(|_| Error::timeout("connect"))??;
        let target = &lease.0.target;
        let hash = self.hashes[host.platform.name()];
        let name = format!(
            "{WORKER_PREFIX}{}{}",
            hex::encode(hash),
            if host.platform == Platform::Windows {
                ".exe"
            } else {
                ""
            }
        );
        let cwd = self.release.join("workers").join(host.platform.name());
        let mut stale = vec![];
        {
            let mut deployed = timeout_at(deadline, lease.0.deployed.lock())
                .await
                .map_err(|_| Error::timeout("stat"))?;
            if !*deployed {
                stale = target.deploy(&cwd, &name, deadline).await?;
                *deployed = true;
            }
        }
        let result = target.exec(&name, hash, deadline).await;
        if result.is_err() {
            *lease.0.deployed.lock().await = false
        }
        let child = result?;
        // 当前 Worker 已握手成功后再删旧文件
        target.prune(&cwd, &name, &stale, deadline).await;
        Ok(Channel { child, lease })
    }
}
pub(crate) struct Channel {
    pub child: Process,
    lease: Lease,
}
impl Channel {
    pub async fn disconnected(&self) -> Error {
        let mut phase = self.lease.0.phase.subscribe();
        let _ = phase.wait_for(|p| matches!(p, Phase::Done(_))).await;
        self.failure()
    }
    pub fn failure(&self) -> Error {
        if let Phase::Done(Err(e)) = &*self.lease.0.phase.borrow() {
            return e.clone();
        }
        Error::stage("WORKER_EXITED", "channel", "Worker 通道中断")
    }
}
impl Target {
    fn ensure_socket(&self) -> Result<()> {
        if self.socket_present()? {
            Ok(())
        } else {
            Err(fail("check", "主连接套接字已丢失"))
        }
    }
    /// 执行一行 sftp 批命令，逐行流式比对输出，返回是否有与 name 完全相同的行，以及最多
    /// PRUNE_LIMIT 个同平台旧 Worker 文件名。每行最多缓存 name 长度加一个字节，不保存完整文件列表。
    async fn batch(
        &self,
        stage: &'static str,
        cwd: &Path,
        line: &str,
        name: &str,
        deadline: Instant,
    ) -> Result<(bool, Vec<String>)> {
        self.ensure_socket()?;
        let mut cmd = self.command(stage)?;
        cmd.current_dir(cwd);
        let mut process = Process::spawn(cmd, stage, true)?;
        let io = async {
            let mut stdin = process.input.take().unwrap();
            stdin.write_all(format!("@{line}\n").as_bytes()).await?;
            drop(stdin);
            let mut stdout = process.output.take().unwrap();
            let mut found = false;
            let mut stale = vec![];
            let mut current = Vec::with_capacity(name.len() + 1);
            let mut buf = [0; 8192];
            loop {
                let n = stdout.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                for &b in &buf[..n] {
                    if b == b'\n' {
                        if current == name.as_bytes() {
                            found = true
                        } else if stale.len() < PRUNE_LIMIT && stale_worker(name, &current) {
                            // stale_worker 已限定为 ASCII
                            stale.push(String::from_utf8(current.clone()).unwrap())
                        }
                        current.clear();
                    } else if current.len() <= name.len() {
                        current.push(b)
                    }
                }
            }
            Ok::<_, io::Error>((found, stale))
        };
        let listing = match timeout_at(deadline, io).await {
            Ok(r) => r,
            Err(_) => {
                process.kill().await;
                return Err(Error::timeout(stage));
            }
        };
        process.finish(deadline).await?;
        listing.map_err(|e| fail(stage, &e.to_string()))
    }
    /// 确保当前 Worker 存在，返回远端同平台的旧 Worker 文件名，供握手成功后清理。
    async fn deploy(&self, cwd: &Path, name: &str, deadline: Instant) -> Result<Vec<String>> {
        let (found, stale) = self.batch("stat", cwd, "ls -1", name, deadline).await?;
        if found {
            return Ok(stale);
        }
        let temp = format!("{name}.tmp-{}", random::<12>());
        let upload: Result<()> = async {
            self.batch(
                "put",
                cwd,
                &format!("put {} {temp}", self.host.platform.filename()),
                name,
                deadline,
            )
            .await?;
            if self.host.platform == Platform::Linux {
                self.batch("chmod", cwd, &format!("chmod 700 {temp}"), name, deadline)
                    .await?;
            }
            self.batch(
                "rename",
                cwd,
                &format!("rename {temp} {name}"),
                name,
                deadline,
            )
            .await?;
            Ok(())
        }
        .await;
        if let Err(mut e) = upload {
            if let Err(cleanup) = self
                .batch("cleanup", cwd, &format!("rm {temp}"), name, deadline)
                .await
            {
                e.details["cleanup"] = json!(cleanup)
            }
            return Err(e);
        }
        Ok(stale)
    }
    /// 删除远端旧 Worker。这是顺带的维护，失败不影响本次打开，只写运行日志，下一代主连接重新列出后重试。
    /// 另一实例正在运行的 Worker 在 Windows 上无法删除，属于预期失败。
    async fn prune(&self, cwd: &Path, name: &str, stale: &[String], deadline: Instant) {
        let deadline = deadline.min(Instant::now() + STOP);
        let quiet = std::env::var("COM_FORWARD_LOG_LEVEL").as_deref() == Ok("error");
        for file in stale {
            if Instant::now() >= deadline {
                break;
            }
            if let Err(e) = self
                .batch("prune", cwd, &format!("rm {file}"), name, deadline)
                .await
                && !quiet
            {
                eprintln!("{} 未能删除旧 Worker {file}：{}", self.alias, e.code);
            }
        }
    }
    async fn exec(&self, name: &str, hash: [u8; 32], deadline: Instant) -> Result<Process> {
        self.ensure_socket()?;
        let mut c = self.command("exec")?;
        let prefix = if self.host.platform == Platform::Windows {
            ".\\"
        } else {
            "./"
        };
        c.arg(format!("{prefix}{name}"));
        let mut child = Process::spawn(c, "exec", true)?;
        let mut hello = HelloReader::default();
        let result = timeout_at(
            deadline.min(Instant::now() + STOP),
            hello.verify(child.output.as_mut().unwrap(), &Hello(hash)),
        )
        .await;
        if matches!(result, Ok(Ok(()))) {
            return Ok(child);
        }
        let prefix = hello.prefix_hex();
        if matches!(&result,Ok(Err(e)) if e.kind()==io::ErrorKind::UnexpectedEof)
            && prefix.is_empty()
        {
            child.finish(deadline).await?;
        }
        child.kill().await;
        Err(Error::new(
            "HANDSHAKE_FAILED",
            "Worker 握手失败，请核对版本、摘要和默认 shell",
        )
        .with(json!({"stage":"hello","prefix_hex":prefix})))
    }
}

fn trust_name(host: &Host) -> String {
    if host.port == 22 {
        host.address.clone()
    } else {
        format!("[{}]:{}", host.address, host.port)
    }
}
pub(crate) async fn enroll(paths: &Paths, alias: &str, host: &Host, trust: &Path) -> Result<()> {
    let dir = tempfile::Builder::new()
        .prefix("e")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in(&paths.run)
        .map_err(|e| fail("connect", &e.to_string()))?;
    std::os::unix::fs::symlink(
        std::env::current_exe().map_err(|e| fail("connect", &e.to_string()))?,
        dir.path().join("com-forward-enroll"),
    )
    .map_err(|e| fail("connect", &e.to_string()))?;
    let target = Target {
        paths: paths.clone(),
        alias: alias.into(),
        host: host.clone(),
        socket: dir.path().join("s"),
        enroll: Some(trust.into()),
        programs: Programs::default(),
    };
    let mut process = target
        .start(Instant::now() + ENROLL, CancellationToken::new())
        .await?;
    target.stop(&mut process).await?;
    if dir
        .path()
        .join("confirmed")
        .try_exists()
        .map_err(|e| fail("connect", &e.to_string()))?
    {
        use base64::{
            Engine,
            engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
        };
        use sha2::{Digest, Sha256};
        let expected = trust_name(host);
        let fingerprint = fs::read_to_string(dir.path().join("confirmed"))
            .map_err(|e| fail("connect", &e.to_string()))?;
        let data = fs::read_to_string(trust).map_err(|e| fail("connect", &e.to_string()))?;
        if !data.lines().any(|l| {
            let mut fields = l.split_whitespace();
            fields
                .next()
                .is_some_and(|h| h.eq_ignore_ascii_case(&expected))
                && fields
                    .nth(1)
                    .and_then(|s| STANDARD.decode(s).ok())
                    .is_some_and(|key| {
                        format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(key)))
                            == fingerprint
                    })
        }) {
            return Err(fail("connect", "主机密钥未写入"));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "ssh_tests.rs"]
mod tests;
