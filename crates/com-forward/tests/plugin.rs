use serde_json::Value;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    process::Command,
};

#[test]
fn plugin_manifests_and_header_helpers() {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read = |path: &str| -> Value {
        serde_json::from_slice(&fs::read(repo.join(path)).unwrap()).unwrap()
    };
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let home = temp.path().join("home with spaces");
    fs::create_dir_all(home.join(".local/bin")).unwrap();
    symlink(
        env!("CARGO_BIN_EXE_com-forward"),
        home.join(".local/bin/com-forward"),
    )
    .unwrap();
    for (market, client, helper) in [
        (".agents/plugins", "codex", "http_headers_helper"),
        (".claude-plugin", "claude", "headersHelper"),
    ] {
        let catalog = read(&format!("{market}/marketplace.json"));
        assert_eq!(catalog["name"], "com-forward-local");
        let entry = &catalog["plugins"][0];
        let source = &entry["source"];
        let path = source.as_str().or_else(|| source["path"].as_str()).unwrap();
        assert_eq!(path, "./plugin");
        let plugin = read(&format!("{path}/.{client}-plugin/plugin.json"));
        assert_eq!(plugin["name"], "com-forward");
        assert_eq!(entry["name"], plugin["name"]);
        assert_eq!(plugin["version"], env!("CARGO_PKG_VERSION"));
        let servers = plugin["mcpServers"].as_object().unwrap();
        assert_eq!(servers.len(), 1);
        let server = &servers["com-forward"];
        assert_eq!(server["url"], "http://127.0.0.1:17836/mcp");

        // 直接运行清单中的命令。临时 HOME 没有受管服务，必须在返回认证头前失败。
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(server[helper].as_str().unwrap())
            .env_clear()
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", temp.path());
        let result = command.output().unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("share/com-forward"));
        let output = temp.path().join("output");
        let result = command
            .stdout(fs::File::create(&output).unwrap())
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&result.stderr).contains("需要客户端输出管道"));
        assert_eq!(fs::metadata(output).unwrap().len(), 0);
    }
}
