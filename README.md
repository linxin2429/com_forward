# com-forward

com-forward 为 Codex 和 Claude Code 提供串口插件。设备接在远程 Linux 或 Windows 主机上，客户端通过 SSH 列出端口、在设备 shell 上执行命令并判断结果、采集和对比设备状态，也可以收发原始文本或十六进制数据。

本机的 Linux 用户服务负责管理 SSH 连接和串口会话。首次访问时，服务通过 SFTP 按需部署远端程序（Worker），再通过 SSH 启动它。远端无需常驻服务，也无需为串口另开网络端口。

一个会话独占一个串口。多个客户端可以接续同一会话，**共享读位置**。重新打开客户端后，用不带参数的 `status` 找回仍在运行的会话。

## 从插件市场安装

| 环境 | 要求 |
| --- | --- |
| 本机 | Linux x64、systemd 用户服务、OpenSSH 8.4 或更新版本及 `sftp` |
| 远端 | Linux x64 或 Windows x64，允许 SSH 直连和 SFTP，登录用户可在主目录写入并执行程序、有权访问串口 |

本仓库的 `dist` 分支是两个客户端共用的插件市场，插件内附带预编译的本机服务和两个平台的 Worker。服务程序静态链接，不依赖本机 glibc 版本。按所用客户端执行一组命令。

**Claude Code**

```bash
claude plugin marketplace add 'linxin2429/com_forward#dist'
claude plugin install com-forward@com-forward --scope user
```

**Codex**

```bash
codex plugin marketplace add linxin2429/com_forward --ref dist
codex plugin add com-forward@com-forward
```

插件在每次会话启动时检查本机服务：

- 未安装时安装并启动当前用户的 `com-forward.service`，入口为 `~/.local/bin/com-forward`。
- 已安装的版本低于插件版本时，若服务没有打开的串口会话就自动升级，否则跳过并提示，关闭会话后重新打开客户端即可升级。
- 版本相同或更高时不做改动，也不输出内容。
- 安装或升级成功后删除本机旧版本的发布目录。服务连接远端主机部署 Worker 时，删除主目录中同平台的旧版本 Worker。多台机器的 com-forward 共用同一个远端账号时，对方空闲的旧版本 Worker 也会被删除，对方下次打开时自动重新上传。
- 卸载服务前请先卸载插件，否则下次会话会重新安装。

Codex 首次运行插件钩子前需要用户确认。启动 Codex 后按提示在 `/hooks` 中信任 com-forward 的会话启动钩子，然后重新打开会话。插件每次更新后 Codex 都会要求重新确认。Claude Code 无需确认。

安装后重新打开客户端，运行 `claude mcp get plugin:com-forward:com-forward` 或 `codex mcp get com-forward` 检查注册。两个客户端各有七个工具，均连接 `http://127.0.0.1:17836/mcp`。插件通过本机程序获取认证头，无需设置令牌。

### 更新

客户端按插件版本号判断更新，每个版本发布后内容不再改变。

- **Claude Code**：第三方市场默认不自动更新。在 `/plugin` 的 **Marketplaces** 标签中选择 `com-forward` 并开启自动更新后，Claude Code 会在后台检查并下载新版本，运行 `/reload-plugins` 或下次启动时生效。也可以随时执行 `claude plugin marketplace update com-forward` 和 `claude plugin update com-forward@com-forward`。
- **Codex**：执行 `codex plugin marketplace upgrade com-forward`，再执行 `codex plugin add com-forward@com-forward` 安装新版本，并在 `/hooks` 中重新信任钩子。

插件更新后，下一次会话启动时由钩子升级本机服务。

### 从本地插件迁移

之前通过本仓库目录安装过 `com-forward@com-forward-local` 时，先卸载它再安装市场版本，避免两个插件登记同名的 MCP 服务。已安装的服务、主机登记、凭据和日志都会保留。

```bash
claude plugin uninstall com-forward@com-forward-local --scope user
codex plugin remove com-forward@com-forward-local
```

从手动注册迁移时，确认原来的用户级 `com-forward` 指向同一本机服务，再按需执行 `codex mcp remove com-forward` 或 `claude mcp remove com-forward --scope user`。同名独立配置可能遮蔽插件。

## 从源码安装

除上表的本机要求外，构建需要 rustup、Rust 1.100.1、Make、Python 3.11+、GNU binutils、tar、musl 和 MinGW-w64 链接工具。在仓库根目录执行。以下命令使用默认的 Cargo 输出目录，打包时会同时构建两个平台的 Worker。

```bash
rustup toolchain install 1.100.1 --profile minimal --component rustfmt,clippy
rustup target add --toolchain 1.100.1 x86_64-unknown-linux-musl x86_64-pc-windows-gnu
make package
(
  cd target/dist &&
  sha256sum -c com-forward-0.3.0-linux-x64.tar.gz.sha256 &&
  tar -xzf com-forward-0.3.0-linux-x64.tar.gz &&
  ./com-forward-0.3.0-linux-x64/com-forward install
)
```

安装会启用并启动当前用户的 `com-forward.service`。请使用普通用户运行，升级前先结束正在使用的会话。确认 `~/.local/bin` 已加入 `PATH`，运行 `com-forward status` 检查服务版本、已登记主机和会话。

开发插件时可把本仓库作为本地市场 `com-forward-local`。它只含客户端清单，不附带服务程序，会话钩子不会安装或升级服务。

```bash
claude plugin marketplace add "$PWD" --scope user
claude plugin install com-forward@com-forward-local --scope user
codex plugin marketplace add "$PWD"
codex plugin add com-forward@com-forward-local
```

## 登记远端主机

以下示例将一台 Linux 主机登记为 `lab`。请替换地址、用户名和私钥路径。首次连接遇到指纹提示时，先通过可信渠道核对主机指纹。

```bash
com-forward host add lab --address 192.0.2.10 --user example \
  --platform linux-x64 --auth key --identity-file "$HOME/.ssh/lab_ed25519"
com-forward host list
```

- Windows 主机使用 `--platform windows-x64`。SSH 默认端口为 22，可用 `--port` 指定。服务不读取 `~/.ssh/config` 中的主机别名或跳板机配置。
- `--auth key` 需要可非交互使用的私钥。使用 SSH Agent 时，将 `--auth key --identity-file …` 换成 `--auth agent`，并确保用户服务可访问 `SSH_AUTH_SOCK`。
- 使用 `--auth password` 时，在终端提示下输入密码。密码保存在本机 Secret Service 中，服务运行时需要能访问已解锁的凭据。

先用这条提示验证登记和远端连接，全程无需打开串口。

> 列出 com-forward 已登记的主机，再列出 lab 上的串口。只显示端口名称、描述和占用状态，不打开设备。

如果 `status` 列出了 `lab`，但 `list` 失败，检查用户服务的 SSH 认证环境、远端 SFTP 和执行权限。返回空列表表示枚举成功但没有发现可见端口。`busy` 只反映本服务的占用情况。

## 操作串口

客户端中的工具名带服务前缀，例如 Claude Code 显示为 `mcp__plugin_com-forward_com-forward__expect`。每个工具都有同名命令行入口 `com-forward <工具名>`，参数写成 `--kebab-case`，也可用 `--json '{...}'` 原样传入，结果 JSON 写到 stdout，退出码见 [0013 §11](docs/0013-device-automation.md)。

| 工具 | 用法 |
| --- | --- |
| `status` | 不带参数时查看主机、设备配置（profile）和共享会话；带 `session_id` 时采集设备版本、内存、进程和配置，可打标签并与之前的快照对比 |
| `list` | 列出主机上的串口及其绑定的 profile；不给 `host` 时列出所有已登记主机，单台主机失败只在该项给出错误 |
| `open` | 按主机别名和端口名打开设备，返回 `session_id` 和日志路径 |
| `expect` | 在设备 shell 上执行一条或多条命令，等到提示符或退出码，返回成功与否、摘要和输出。超时后用 `continue` 续等，卡住时 `interrupt` |
| `read` | 读取已收到的原始数据，可用 `until` 等待，用 `next_cursor` 续读 |
| `write` | 发送一次原始数据，可指定行尾并通过 `wait` 等待回复 |
| `close` | 释放会话，所有客户端都将失去该会话的接收缓冲区 |

默认串口参数为 **115200、8N1、无流控**，会话空闲超时为 30 分钟。每次工具调用最多等待 50 秒，内存中保留约 2 分钟的满速接收数据（1～16 MiB）。服务默认在本机保存收发日志，所有会话合计 1 GiB，超出时删除最早结束的会话日志。用 `com-forward config set --log-quota-mib <MiB>` 调整，`com-forward restart` 后生效。涉及口令等敏感内容时，从打开设备起就设置 `log_mode` 为 `off`。例如，将下面的端口替换为 `list` 返回的目标端口，作为 `open` 的参数。

```json
{"host": "lab", "port": "/dev/ttyUSB0", "baud_rate": 115200, "log_mode": "off"}
```

**命令超时后按结果中的 `next` 续等，不要重发命令。** 如果收到 `WRITE_UNCERTAIN` 或写请求的响应丢失，设备可能已经执行指令，请勿自动重发。

### 在 Agent 使用时查看和输入

Agent 打开串口后，Windows 上的 COM 口由远端程序独占，PuTTY 等终端无法再打开它。改用 `com-forward console` 附着到同一会话，实时查看收发并直接输入。附着不影响 Agent 的读取进度。

```bash
com-forward console                         # 只有一个会话时直接附着
com-forward console s_0123456789abcdef0123456789abcdef
com-forward console --host lab --port COM4  # 端口已有会话时附着，否则打开它
```

- 在其他电脑上使用时，通过 SSH 登录运行服务的 Linux 主机：`ssh -t <主机> com-forward console`。
- 想用 MobaXterm 或 PuTTY：在 Linux 主机上加 `--listen 127.0.0.1:7001`，在自己的电脑上执行 `ssh -L 7001:127.0.0.1:7001 <主机>`，终端软件以 Raw 模式连接 `127.0.0.1:7001`。
- 按 Ctrl-] 后再按：`q` 断开，`t` 接管或释放，`w` 切换只读，`x` 显示 Agent 发送的内容，`?` 帮助。Ctrl-C 会发给设备。
- 你在输入时（3 秒内有按键，或一行还没敲回车），Agent 的写入会被拒绝且不发送。接管后 Agent 只能读取，不能写入或关闭会话，断开控制台即自动释放。控制台附着期间会话不会因空闲而释放。
- 记录日志的会话会保存键盘输入，输入口令前请确认会话以 `log_mode` 为 `off` 打开，例如 `com-forward console --host lab --port COM4 --log-mode off`。

完整说明见 [0014 人工控制台](docs/0014-console.md)。

### 设备配置

expect 和 status 需要知道设备的提示符、告警关键字和状态命令。没有 profile 时 expect 会从 `#`、`$`、`%` 结尾的提示符自动学习，但带 session_id 的 status 需要 profile。内置 `linux-sh` 适用于常见 Linux shell，可在 open 时传 `"profile": "linux-sh"` 或绑定端口。专用设备可由人登记 profile 并绑定端口，打开该端口时自动使用，格式见 [0013 §6](docs/0013-device-automation.md)。

```bash
com-forward profile check my-board.json
com-forward profile add my-board.json
com-forward profile bind lab /dev/ttyUSB0 my-board
com-forward profile list
```

状态命令由人登记，Agent 只能选择执行，请只登记只读命令。

## 开发与排查

- `make build` 构建本机调试程序，可执行 `target/debug/com-forward --help` 查看命令。安装需要 `make package` 生成的完整目录。
- `make check` 检查版本号一致，运行格式检查、Clippy 和工作区测试。默认测试使用模拟通道和 Linux 伪终端，无需真实串口。
- `make marketplace` 在 `make package` 的基础上生成 `target/marketplace/`，内容与 `dist` 分支相同，可作为本地市场试装。
- `com-forward --help` 列出全部命令和常用流程，`com-forward help <命令> [子命令]` 查看参数说明和示例。
- `com-forward session list` 以表格查看共享会话（脚本请用 `com-forward status` 的 JSON），`com-forward session close <session_id>` 强制关闭。`journalctl --user -u com-forward.service -n 100` 查看服务诊断。

### 发布新版本

1. 同时修改 `Cargo.toml`、`Cargo.lock` 和 `plugin/` 下两份 `plugin.json` 中的版本号，运行 `make check`，提交并推送到 `main`。
2. 推送标签 `v<版本号>`。CI 核对标签与版本号一致、版本高于 `dist` 上已发布的版本。构建和端到端测试通过后更新 `dist` 分支，再从 GitHub 按用户方式安装两个客户端插件并比对服务文件。全部通过后创建 GitHub Release，附带发布包和 SHA-256 校验文件。

每次推送和 PR 的端到端测试会在 CI 主机上从本次构建的市场安装插件，由会话钩子安装服务并连接 MCP。已有更低版本的 Release 时，先安装该版本，再验证钩子的自动升级。

更多细节见 [系统架构](docs/0002-architecture.md)、[MCP 参数与错误](docs/0003-mcp.md)、[SSH 与 Worker 部署](docs/0007-ssh.md)、[服务管理与卸载](docs/0008-management.md) 和 [日志管理](docs/0009-logging.md)。实机验证范围见 [Worker 验证记录](docs/0011-worker-validation.md) 和 [服务与发布包验证记录](docs/0012-service-validation.md)。
