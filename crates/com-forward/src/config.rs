use crate::{Error, valid_id};
use anyhow::{Context, Result, bail, ensure};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, MapAccess, Visitor},
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env, fmt,
    fs::{self, File, OpenOptions},
    io::Write,
    net::IpAddr,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

#[derive(Clone, Debug)]
pub struct Paths {
    pub home: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
    pub run: PathBuf,
    pub logs: PathBuf,
    pub unit: PathBuf,
}
impl Paths {
    pub fn load() -> Result<Self> {
        let absolute = |key: &str, default: Option<PathBuf>| -> Result<PathBuf> {
            let path = env::var_os(key)
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
                .or(default)
                .context(format!("缺少 {key}"))?;
            ensure!(
                path.is_absolute() && path.to_str().is_some_and(|s| !s.contains(char::is_control)),
                "{key} 必须为绝对路径"
            );
            Ok(path)
        };
        let home = absolute("HOME", None)?;
        let config = absolute("XDG_CONFIG_HOME", Some(home.join(".config")))?;
        let data = absolute("XDG_DATA_HOME", Some(home.join(".local/share")))?;
        let state = absolute("XDG_STATE_HOME", Some(home.join(".local/state")))?;
        let runtime = absolute("XDG_RUNTIME_DIR", None)?;
        check(&runtime, true)?;
        Ok(Self {
            home,
            config: config.join("com-forward"),
            data: data.join("com-forward"),
            run: runtime.join("com-forward"),
            logs: state.join("com-forward/logs"),
            unit: config.join("systemd/user/com-forward.service"),
        })
    }
    pub fn bin(&self) -> PathBuf {
        self.home.join(".local/bin")
    }
    pub fn token(&self) -> Result<String> {
        let s = fs::read_to_string(self.private("token")?)?;
        let token = s.strip_suffix('\n').context("token 缺少行尾")?;
        ensure!(
            token.len() == 64
                && token
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "token 格式错误"
        );
        Ok(token.to_owned())
    }
    pub fn private(&self, name: &str) -> Result<PathBuf> {
        check(&self.config, true)?;
        let file = self.config.join(name);
        check(&file, false)?;
        Ok(file)
    }
    pub fn lock(&self) -> Result<File> {
        check(&self.config, true)?;
        let file = lock_file(&self.config.join("config.lock"))?;
        file.lock()?;
        Ok(file)
    }
    pub fn snapshot(&self) -> Result<Catalog> {
        let file = File::open(self.private("hosts.json")?)?;
        let catalog: Catalog =
            serde_json::from_reader(std::io::BufReader::new(file)).map_err(|e| {
                anyhow::anyhow!("hosts.json 格式错误，行 {} 列 {}", e.line(), e.column())
            })?;
        ensure!(catalog.schema == 1, "不支持的登记版本");
        for (name, host) in &catalog.hosts {
            host.validate(name)?;
        }
        Ok(catalog)
    }
    pub async fn hosts(&self) -> crate::Result<BTreeMap<String, Host>> {
        let paths = self.clone();
        tokio::task::spawn_blocking(move || paths.snapshot())
            .await
            .map_err(|_| Error::stage("INTERNAL_ERROR", "config", "登记读取任务中断"))?
            .map(|c| c.hosts)
            .map_err(|_| Error::stage("CONFIG_FAILED", "config", "无法读取或校验 hosts.json"))
    }
}
pub fn check(path: &Path, dir: bool) -> Result<()> {
    let m = path
        .symlink_metadata()
        .with_context(|| path.display().to_string())?;
    ensure!(
        m.uid() == unsafe { libc::geteuid() }
            && if dir {
                m.is_dir() && m.mode() & 0o7777 == 0o700
            } else {
                m.is_file() && m.nlink() == 1 && m.mode() & 0o7777 == 0o600
            },
        "文件类型、所有者或权限异常 {}",
        path.display()
    );
    Ok(())
}
pub fn directory(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e.into()),
        _ => check(path, true),
    }
}
pub fn lock_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    check(path, false)?;
    Ok(file)
}
pub fn publish(temp: NamedTempFile, path: &Path, visible: &mut bool) -> Result<()> {
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    *visible = true;
    File::open(path.parent().unwrap())?
        .sync_all()
        .context("已发布文件，目录同步失败，持久性未知")
}
pub fn replace(path: &Path, data: &[u8], visible: &mut bool) -> Result<()> {
    let mut temp = NamedTempFile::new_in(path.parent().unwrap())?;
    temp.write_all(data)?;
    publish(temp, path, visible)
}

pub const DEFAULT_LOG_QUOTA_MIB: u64 = 1024;
// 下限保证至少能容纳两个完整轮转文件（单文件 50 MiB），上限 1 TiB
pub const LOG_QUOTA_MIB: std::ops::RangeInclusive<u64> = 128..=1 << 20;

/// 服务级设置，文件可不存在。修改后需重启服务生效。
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub schema: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_quota_mib: Option<u64>,
}
impl Service {
    pub fn log_quota_mib(&self) -> u64 {
        self.log_quota_mib.unwrap_or(DEFAULT_LOG_QUOTA_MIB)
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(self.schema == 1, "不支持的服务设置版本");
        if let Some(n) = self.log_quota_mib {
            ensure!(
                LOG_QUOTA_MIB.contains(&n),
                "log_quota_mib 须在 {}～{} 之间",
                LOG_QUOTA_MIB.start(),
                LOG_QUOTA_MIB.end()
            );
        }
        Ok(())
    }
}
impl Paths {
    pub fn service_file(&self) -> PathBuf {
        self.config.join("service.json")
    }
    /// 读取 service.json，不存在时返回默认值并标记来源。
    pub fn service(&self) -> Result<(Service, bool)> {
        let path = self.service_file();
        if !path.try_exists()? {
            return Ok((
                Service {
                    schema: 1,
                    log_quota_mib: None,
                },
                false,
            ));
        }
        let file = File::open(self.private("service.json")?)?;
        let service: Service =
            serde_json::from_reader(std::io::BufReader::new(file)).map_err(|e| {
                anyhow::anyhow!("service.json 格式错误，行 {} 列 {}", e.line(), e.column())
            })?;
        service.validate()?;
        Ok((service, true))
    }
    /// 在配置锁内更新 service.json，返回更新后的设置。
    pub fn update_service(&self, change: impl FnOnce(&mut Service)) -> Result<Service> {
        let _lock = self.lock()?;
        let (mut service, _) = self.service()?;
        change(&mut service);
        service.validate()?;
        let mut data = serde_json::to_vec_pretty(&service)?;
        data.push(b'\n');
        replace(&self.service_file(), &data, &mut false)?;
        Ok(service)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub schema: u32,
    #[serde(deserialize_with = "unique_hosts")]
    pub hosts: BTreeMap<String, Host>,
}
fn unique_hosts<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, Host>, D::Error> {
    struct Hosts;
    impl<'de> Visitor<'de> for Hosts {
        type Value = BTreeMap<String, Host>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("主机登记")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut hosts = BTreeMap::new();
            while let Some((alias, host)) = map.next_entry()? {
                if hosts.insert(alias, host).is_some() {
                    return Err(de::Error::custom("重复别名"));
                }
            }
            Ok(hosts)
        }
    }
    d.deserialize_map(Hosts)
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, clap::ValueEnum)]
pub enum Platform {
    #[serde(rename = "linux-x64")]
    #[value(name = "linux-x64")]
    Linux,
    #[serde(rename = "windows-x64")]
    #[value(name = "windows-x64")]
    Windows,
}
impl Platform {
    pub fn name(self) -> &'static str {
        match self {
            Self::Linux => "linux-x64",
            Self::Windows => "windows-x64",
        }
    }
    pub fn filename(self) -> &'static str {
        match self {
            Self::Linux => "com-forward-worker",
            Self::Windows => "com-forward-worker.exe",
        }
    }
    pub fn port(self, port: &str) -> crate::Result<String> {
        if port.len() <= 255 && !port.contains(char::is_control) {
            match self {
                Self::Linux
                    if port
                        .strip_prefix("/dev/")
                        .is_some_and(|n| !matches!(n, "" | "." | "..") && !n.contains('/')) =>
                {
                    return Ok(port.to_string());
                }
                Self::Windows => {
                    let name = port.to_ascii_uppercase();
                    if name.strip_prefix("COM").is_some_and(|n| {
                        !n.is_empty()
                            && !n.starts_with('0')
                            && n.bytes().all(|b| b.is_ascii_digit())
                    }) {
                        return Ok(name);
                    }
                }
                _ => {}
            }
        }
        Err(Error::field("port"))
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub address: String,
    pub port: u16,
    pub user: String,
    pub platform: Platform,
    pub auth: Auth,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Auth {
    Agent {},
    Key { identity_file: PathBuf },
    Password { credential_ref: String },
}
impl Auth {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Agent {} => "agent",
            Self::Key { .. } => "key",
            Self::Password { .. } => "password",
        }
    }
}
pub fn alias(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
impl Host {
    pub fn validate(&self, name: &str) -> Result<()> {
        ensure!(alias(name), "非法主机别名");
        let dns = self.address.strip_suffix('.').unwrap_or(&self.address);
        ensure!(
            self.address.parse::<IpAddr>().is_ok()
                || (dns.len() <= 253
                    && dns.split('.').all(|s| (1..=63).contains(&s.len())
                        && !s.starts_with('-')
                        && !s.ends_with('-')
                        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))),
            "非法主机地址"
        );
        ensure!(self.port > 0, "非法端口");
        ensure!(
            !self.user.trim().is_empty()
                && !self.user.starts_with('-')
                && !self.user.contains(['"', '\\', '%', '$', '@'])
                && !self.user.contains(char::is_control),
            "非法用户名"
        );
        match &self.auth {
            Auth::Password { credential_ref } if !valid_id(credential_ref, "cf_") => {
                bail!("凭据引用格式错误")
            }
            Auth::Key { identity_file }
                if !identity_file.is_absolute()
                    || !identity_file.to_str().is_some_and(|s| {
                        !s.contains(['%', '$', '"', '\\']) && !s.contains(char::is_control)
                    }) =>
            {
                bail!("私钥路径无效")
            }
            _ => Ok(()),
        }
    }
    /// 目标标识：同一别名、地址、端口、用户和平台视为同一台设备，不含认证字段，轮换凭据不影响基线和绑定。
    pub fn target(&self, name: &str) -> String {
        let mut hash = Sha256::new();
        let port = self.port.to_string();
        for s in [name, &self.address, &port, &self.user, self.platform.name()] {
            hash.update((s.len() as u64).to_be_bytes());
            hash.update(s.as_bytes());
        }
        hex::encode(hash.finalize())
    }
    pub fn fingerprint(&self, name: &str) -> String {
        let mut hash = Sha256::new();
        let port = self.port.to_string();
        let credential = match &self.auth {
            Auth::Agent {} => "",
            Auth::Key { identity_file } => identity_file.to_str().unwrap(),
            Auth::Password { credential_ref } => credential_ref,
        };
        for s in [
            name,
            &self.address,
            &port,
            &self.user,
            self.platform.name(),
            self.auth.kind(),
            credential,
        ] {
            hash.update((s.len() as u64).to_be_bytes());
            hash.update(s.as_bytes());
        }
        hex::encode(hash.finalize())
    }
}
