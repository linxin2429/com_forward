use crate::{
    config::{self, Auth, Host, Paths},
    ssh, valid_id,
};
use anyhow::{Context, Result, bail, ensure};
use secret_service::{
    EncryptionType,
    blocking::{Item, SecretService},
};
use std::{
    collections::HashMap,
    env,
    fs::{self, OpenOptions},
    io::{self, BufRead, Write},
    path::Path,
};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

fn attrs(reference: &str) -> HashMap<&str, &str> {
    HashMap::from([
        ("application", "com-forward"),
        ("credential_ref", reference),
    ])
}
fn service() -> Result<SecretService<'static>> {
    SecretService::connect(EncryptionType::Dh).map_err(|_| anyhow::anyhow!("Secret Service 不可用"))
}
fn lookup<'a>(service: &'a SecretService<'a>, reference: &str) -> Result<Item<'a>> {
    let mut items = service.search_items(attrs(reference))?;
    ensure!(
        items.locked.is_empty() && items.unlocked.len() == 1,
        "凭据锁定、缺失或不唯一"
    );
    Ok(items.unlocked.pop().unwrap())
}
fn valid(password: &[u8]) -> bool {
    !password.is_empty() && !password.iter().any(|b| matches!(b, b'\r' | b'\n' | 0))
}
fn store(alias: &str, reference: &str) -> Result<()> {
    let password = Zeroizing::new(rpassword::prompt_password("SSH 密码 ")?);
    ensure!(valid(password.as_bytes()), "密码格式无效");
    let service = service()?;
    let previous = service.search_items(attrs(reference))?;
    ensure!(
        previous.locked.is_empty() && previous.unlocked.is_empty(),
        "凭据引用冲突"
    );
    let collection = service.get_default_collection()?;
    collection.ensure_unlocked()?;
    collection.create_item(
        &format!("com-forward {alias}"),
        attrs(reference),
        password.as_bytes(),
        false,
        "text/plain",
    )?;
    Ok(())
}
fn delete(reference: &str) -> Result<()> {
    let service = service()?;
    lookup(&service, reference)?.delete()?;
    Ok(())
}
fn password_prompt(prompt: &str, user: &str, address: &str) -> bool {
    prompt.trim_end_matches(' ') == format!("{user}@{address}'s password:")
}
fn host_fingerprint<'a>(prompt: &'a str, address: &str) -> Result<&'a str> {
    let mut lines = prompt.lines();
    let host = lines
        .next()
        .and_then(|s| s.strip_prefix("The authenticity of host '"))
        .and_then(|s| s.strip_suffix("' can't be established."))
        .context("未知主机提示")?;
    ensure!(
        host.split(" (")
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case(address))
            && prompt
                .trim_end()
                .ends_with("Are you sure you want to continue connecting (yes/no/[fingerprint])?"),
        "未知确认提示"
    );
    let fingerprint = lines
        .next()
        .and_then(|s| s.split_once(" key fingerprint is ").map(|(_, fp)| fp))
        .context("缺少主机指纹")?
        .trim_end_matches('.');
    ensure!(
        fingerprint.starts_with("SHA256:")
            && fingerprint.len() == 50
            && fingerprint[7..]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/')),
        "无效指纹"
    );
    Ok(fingerprint)
}
fn confirm(prompt: &str, address: &str, entry: &Path) -> Result<()> {
    let fingerprint = host_fingerprint(prompt, address)?;
    let mut tty = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
    writeln!(
        tty,
        "主机 {address}，指纹 {fingerprint}。请通过可信途径核验后输入 yes 确认"
    )?;
    let mut answer = String::new();
    io::BufReader::new(tty).read_line(&mut answer)?;
    ensure!(answer.trim_end() == "yes", "未确认");
    fs::File::create_new(entry.parent().context("无登记目录")?.join("confirmed"))?
        .write_all(fingerprint.as_bytes())?;
    println!("yes");
    Ok(())
}
pub fn askpass(entry: &Path, enroll: bool) -> Result<()> {
    let prompt = env::args().nth(1).context("缺少提示")?;
    let alias = env::var("COM_FORWARD_HOST")?;
    let (user, address) = if enroll {
        let address = env::var("COM_FORWARD_ADDRESS")?;
        if prompt.starts_with("The authenticity of host '") {
            return confirm(&prompt, &env::var("COM_FORWARD_TARGET")?, entry);
        }
        (env::var("COM_FORWARD_USER")?, address)
    } else {
        let host = Paths::load()?
            .snapshot()?
            .hosts
            .remove(&alias)
            .context("主机不存在")?;
        ensure!(
            matches!(host.auth,Auth::Password{credential_ref} if env::var("COM_FORWARD_CREDENTIAL_REF").as_ref()==Ok(&credential_ref)),
            "登记不匹配"
        );
        (host.user, host.address)
    };
    ensure!(password_prompt(&prompt, &user, &address), "未知密码提示");
    let reference = env::var("COM_FORWARD_CREDENTIAL_REF")?;
    ensure!(valid_id(&reference, "cf_"), "凭据引用无效");
    let service = service()?;
    let password = Zeroizing::new(lookup(&service, &reference)?.get_secret()?);
    ensure!(valid(&password), "凭据格式无效");
    let mut out = io::stdout().lock();
    out.write_all(&password)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
pub fn add(paths: &Paths, alias: String, host: Host) -> Result<()> {
    host.validate(&alias)?;
    config::directory(&paths.run)?;
    let _lock = paths.lock()?;
    let mut catalog = paths.snapshot()?;
    ensure!(!catalog.hosts.contains_key(&alias), "别名已存在");
    let trust = paths.private("known_hosts")?;
    let mut temp = NamedTempFile::new_in(&paths.config)?;
    io::copy(&mut fs::File::open(&trust)?, temp.as_file_mut())?;
    let mut visible = false;
    let mut trusted = false;
    let reference = if let Auth::Password { credential_ref } = &host.auth {
        store(&alias, credential_ref)?;
        Some(credential_ref.clone())
    } else {
        None
    };
    let result: Result<()> = (|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(ssh::enroll(paths, &alias, &host, temp.path()))?;
        config::publish(temp, &trust, &mut trusted)?;
        catalog.hosts.insert(alias, host);
        config::replace(
            &paths.config.join("hosts.json"),
            &serde_json::to_vec_pretty(&catalog)?,
            &mut visible,
        )
    })();
    if let Err(e) = result {
        if trusted {
            eprintln!("已发布主机信任记录")
        }
        if !visible
            && let Some(reference) = reference
            && let Err(cleanup) = delete(&reference)
        {
            bail!("{e:#}，清除暂存凭据 {reference} 失败 {cleanup:#}")
        }
        return Err(e);
    }
    Ok(())
}
pub fn remove(paths: &Paths, alias: &str) -> Result<()> {
    let _lock = paths.lock()?;
    let mut catalog = paths.snapshot()?;
    let host = catalog.hosts.remove(alias).context("别名不存在")?;
    config::replace(
        &paths.config.join("hosts.json"),
        &serde_json::to_vec_pretty(&catalog)?,
        &mut false,
    )?;
    if let Auth::Password { credential_ref } = host.auth {
        delete(&credential_ref)
            .with_context(|| format!("登记已删除，凭据 {credential_ref} 清除失败"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn host_confirmation() {
        let prompt = "The authenticity of host '[lab]:2222 ([192.0.2.1]:2222)' can't be established.\nED25519 key fingerprint is SHA256:SXUgMVDnJMgK1eOZnWbizdhSWeM/EmpZUFGftX3G4WY.\nThis key is not known by any other names.\nAre you sure you want to continue connecting (yes/no/[fingerprint])? ";
        assert!(host_fingerprint(prompt, "[lab]:2222").is_ok());
        assert!(host_fingerprint(prompt, "lab").is_err());
        assert!(host_fingerprint(prompt, "[test]:2222").is_err());
    }
    #[test]
    fn only_expected_prompt() {
        for prompt in [
            "Password:",
            "Enter passphrase for key",
            "a@else's password: ",
            "a@host's password: otp",
        ] {
            assert!(!password_prompt(prompt, "a", "host"));
        }
        assert!(password_prompt(
            "test user@host's password: ",
            "test user",
            "host"
        ));
    }
}
