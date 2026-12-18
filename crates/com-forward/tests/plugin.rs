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
    for (market, client, helper, root) in [
        (
            ".agents/plugins",
            "codex",
            "http_headers_helper",
            "${PLUGIN_ROOT}",
        ),
        (
            ".claude-plugin",
            "claude",
            "headersHelper",
            "${CLAUDE_PLUGIN_ROOT}",
        ),
    ] {
        // 仓库根目录是本地开发市场，packaging/marketplace 是 dist 分支的发布市场，两者指向同一插件目录结构。
        for (prefix, name) in [
            ("", "com-forward-local"),
            ("packaging/marketplace/", "com-forward"),
        ] {
            let catalog = read(&format!("{prefix}{market}/marketplace.json"));
            assert_eq!(catalog["name"], name);
            let plugins = catalog["plugins"].as_array().unwrap();
            assert_eq!(plugins.len(), 1);
            assert_eq!(plugins[0]["name"], "com-forward");
            let source = &plugins[0]["source"];
            let path = source.as_str().or_else(|| source["path"].as_str()).unwrap();
            assert_eq!(path, "./plugin");
        }
        let plugin = read(&format!("plugin/.{client}-plugin/plugin.json"));
        assert_eq!(plugin["name"], "com-forward");
        assert_eq!(plugin["version"], env!("CARGO_PKG_VERSION"));

        // 两端替换插件根目录的变量不同，各自声明钩子文件，并调用同一脚本。
        let hooks_path = format!("./hooks/{client}.json");
        assert_eq!(plugin["hooks"], hooks_path.as_str());
        let hooks = read(&format!("plugin/{hooks_path}"));
        let events = hooks["hooks"].as_object().unwrap();
        assert_eq!(events.len(), 1);
        let groups = events["SessionStart"].as_array().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups[0]["hooks"],
            serde_json::json!([{
                "type": "command",
                "command": format!("sh \"{root}/hooks/session-start.sh\""),
                "timeout": 120
            }])
        );
        assert!(!repo.join("plugin/hooks/hooks.json").exists());
        // Claude Code 默认发现插件根目录的 skills/，Codex 由清单声明
        if client == "codex" {
            assert_eq!(plugin["skills"], "./skills/");
        }
        let skill =
            fs::read_to_string(repo.join("plugin/skills/serial-automation/SKILL.md")).unwrap();
        assert!(skill.starts_with("---\nname: serial-automation\ndescription: "));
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

    // 源码仓库中的插件目录不含服务发布包，钩子静默跳过，不触碰用户环境。
    let result = Command::new("/bin/sh")
        .arg(repo.join("plugin/hooks/session-start.sh"))
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(result.stdout.is_empty() && result.stderr.is_empty());
    assert!(!home.join(".config").exists());
}
