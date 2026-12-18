# CI 构建与插件市场自动更新

基线为 7c79890。参考 pele_claude 的 `dist` 分支发布方式。

## 目标与边界

- GitHub Actions 在每次推送和 PR 上运行格式、Clippy、测试和发布包构建。推送 `v<版本>` 标签时生成预编译的 `dist` 分支，从市场实际安装验证后再创建 Release。
- `dist` 分支同时是 Claude Code 和 Codex 的 Git 插件市场。插件内附带本机服务发布包，客户端更新插件后，会话启动钩子按需安装服务，或在没有打开的会话时升级服务。
- 保留现有服务行为、认证方式、本地开发市场 `com-forward-local` 和源码安装流程。不做服务降级、旧发布目录清理和 Release 签名。

## 决策

- 发布包中的服务程序改为 `x86_64-unknown-linux-musl` 静态链接。GitHub 主机构建的 glibc 程序依赖 GLIBC 2.39，较旧发行版无法运行。
- `install --auto` 只在未安装或已安装版本较旧时动作，已有打开的会话时跳过并说明，相同或更新版本静默退出。安装锁防止多个会话同时启动时并发安装。
- 两个客户端替换插件根目录的变量不同，钩子分别放在 `hooks/claude.json` 和 `hooks/codex.json`，由各自清单声明，避免默认文件名被另一客户端加载。
- 版本号同时写在 `Cargo.toml`、`Cargo.lock` 和两份插件清单中，由 `packaging/check-version.sh` 检查，标签必须与版本一致且高于 `dist` 上已发布的版本。

## 进度与验收

- [x] 安装器 `--auto` 与安装锁，版本比较和跳过条件有单测。
- [x] 钩子、发布市场模板、暂存脚本、Makefile 与 CI。
- [x] 本地验证（2026-12-18，Claude Code 2.1.352，Codex 0.178.0）：`make check`、`make probe-local`、`make marketplace` 通过，服务程序无 INTERP 和 NEEDED。`claude plugin validate --strict` 对市场和插件均通过。`tests/clients.sh` 在临时配置目录中从暂存市场安装两端插件，缓存保留服务程序可执行位，Codex `hooks/list` 只识别 `hooks/codex.json` 且路径已替换。actionlint 1.7.7 无告警。
- [x] 一次性 systemd 容器：Ubuntu 22.04 上 `tests/marketplace.sh` 用 Claude Code 安装出的插件副本首装服务、重复运行静默、经 MCP 列出七个工具。Ubuntu 24.04 上先装 0.1.1 发布包，钩子输出升级说明并升到 0.1.2。三个钩子并发且未设 XDG_RUNTIME_DIR 时只有一个执行安装，其余静默退出。
- [x] Codex 实测：钩子信任按插件内容指纹记录，插件版本变化后状态变为 modified，需要用户重新确认。
- [ ] 推送后 CI 通过；首次打标签发布后 `dist`、`release` 任务在 GitHub 主机上完成。
- [ ] 未实测：有打开会话时跳过升级（需要真实串口会话），Codex Git 市场的 `marketplace upgrade` 与自动刷新，GitHub 主机上 `loginctl enable-linger` 启动用户 systemd。

## 风险

- Codex 的插件钩子需要用户信任后才会运行，版本更新后若钩子内容改变需重新信任。钩子命令保持不变以减少重新确认。
- 检查会话数与停止服务之间仍有短暂窗口，期间新打开的会话会被升级结束。
- 每次升级在数据目录保留一份旧版本，卸载时一并删除。
