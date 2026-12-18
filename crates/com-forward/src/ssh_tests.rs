use super::*;
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
#[ignore = "需要本机 sshd、ssh-keygen、OpenSSH 和可用的非 root 测试账户"]
async fn mux_over_pipes() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let root = dir.path();
    let user = std::process::Command::new("id")
        .arg("-un")
        .output()
        .unwrap();
    let user = String::from_utf8(user.stdout).unwrap().trim().to_owned();
    assert!(crate::config::alias(&user) && user != "root");
    for name in ["client", "host"] {
        assert!(
            std::process::Command::new("/usr/bin/ssh-keygen")
                .current_dir(root)
                .args(["-q", "-t", "ed25519", "-N", "", "-f", name])
                .status()
                .unwrap()
                .success()
        );
    }
    let remote = root.join("remote");
    fs::create_dir(&remote).unwrap();
    let key = fs::read_to_string(root.join("host.pub")).unwrap();
    fs::write(root.join("known_hosts"), format!("localhost {key}")).unwrap();
    // sshd -i 只收发匿名管道，临时公钥位于 /tmp 下，测试账户只能执行 internal-sftp。
    fs::write(
        root.join("sshd_config"),
        format!(
            "HostKey {0}/host
UsePAM no
StrictModes no
AllowUsers {user}
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitUserRC no
AuthorizedKeysFile {0}/client.pub
ForceCommand internal-sftp -d {0}/remote
Subsystem sftp internal-sftp
DisableForwarding yes
",
            root.display()
        ),
    )
    .unwrap();
    let ssh = root.join("ssh");
    fs::write(&ssh,format!(r#"#!/bin/sh
for arg in "$@"; do
    if test "$arg" = -M; then
        exec /usr/bin/ssh -o GlobalKnownHostsFile=/dev/null -o "ProxyCommand=/usr/sbin/sshd -i -f {}/sshd_config" "$@"
    fi
done
exec /usr/bin/ssh -o GlobalKnownHostsFile=/dev/null "$@"
"#,root.display())).unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let target = Target {
        programs: Programs {
            ssh,
            ..Default::default()
        },
        paths: Paths {
            home: root.into(),
            config: root.into(),
            data: root.into(),
            logs: root.into(),
            run: root.into(),
            unit: root.join("unit"),
        },
        alias: "test".into(),
        host: Host {
            address: "localhost".into(),
            user,
            port: 22,
            platform: Platform::Linux,
            auth: Auth::Key {
                identity_file: root.join("client"),
            },
        },
        socket: root.join("socket"),
        enroll: None,
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut master = target
        .start(deadline, CancellationToken::new())
        .await
        .unwrap();
    fs::write(root.join("com-forward-worker"), "test").unwrap();
    let name = format!("com-forward-worker-{}", "0".repeat(64));
    // 真实 sftp 的 ls -1 输出能识别旧 Worker，rm 能删除，Windows 后缀的文件不属于本平台
    let old = format!("com-forward-worker-{}", "f".repeat(64));
    let other = format!("{old}.exe");
    fs::write(remote.join(&old), "old").unwrap();
    fs::write(remote.join(&other), "old").unwrap();
    let stale = target.deploy(root, &name, deadline).await.unwrap();
    assert_eq!(stale, std::slice::from_ref(&old));
    target.prune(root, &name, &stale, deadline).await;
    assert!(!remote.join(&old).exists());
    assert!(remote.join(&other).exists());
    assert_eq!(fs::read_to_string(remote.join(&name)).unwrap(), "test");
    assert_eq!(remote.join(&name).metadata().unwrap().mode() & 0o777, 0o700);
    fs::remove_file(root.join("com-forward-worker")).unwrap();
    target.deploy(root, &name, deadline).await.unwrap();
    target.stop(&mut master).await.unwrap();
    assert!(!target.socket_present().unwrap());
    assert!(
        target
            .batch("stat", root, "ls -1", &name, deadline)
            .await
            .is_err()
    );
}
