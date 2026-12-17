# com-forward

com-forward 为 Codex 和 Claude Code 提供串口插件。设备接在远程 Linux 或 Windows 主机上，客户端通过 SSH 列出端口、收发文本或十六进制数据、等待指定回复。

本机的 Linux 用户服务负责管理 SSH 连接和串口会话。首次访问时，服务通过 SFTP 按需部署远端程序（Worker），再通过 SSH 启动它。远端无需常驻服务，也无需为串口另开网络端口。

一个会话独占一个串口。多个客户端可以接续同一会话，**共享读位置**。重新打开客户端后，用 `serial_sessions` 找回仍在运行的会话。

## 从源码安装

| 环境 | 要求 |
| --- | --- |
| 本机 | Linux x64、systemd 用户服务、OpenSSH 8.4 或更新版本及 `sftp` |
| 构建 | rustup、Rust 1.100.1、Make、Python 3.11+、GNU binutils、tar、musl 和 MinGW-w64 链接工具 |
| 远端 | Linux x64 或 Windows x64，允许 SSH 直连和 SFTP，登录用户可在主目录写入并执行程序、有权访问串口 |

在仓库根目录执行。以下命令使用默认的 Cargo 输出目录，打包时会同时构建两个平台的 Worker。

```bash
rustup toolchain install 1.100.1 --profile minimal --component rustfmt,clippy
rustup target add --toolchain 1.100.1 x86_64-unknown-linux-musl x86_64-pc-windows-gnu
make package
(
  cd target/dist &&
  sha256sum -c com-forward-0.1.1-linux-x64.tar.gz.sha256 &&
  tar -xzf com-forward-0.1.1-linux-x64.tar.gz &&
  ./com-forward-0.1.1-linux-x64/com-forward install
)
```

安装会启用并启动当前用户的 `com-forward.service`。请使用普通用户运行，升级前先结束正在使用的会话。确认 `~/.local/bin` 已加入 `PATH`，运行 `com-forward status` 检查服务版本和会话数量。

## 安装客户端插件

先安装 0.1.1 或更高版本的本机服务。在仓库根目录执行所需客户端的命令。两端都使用本仓库作为本地插件市场，请保留仓库路径。插件通过本机程序获取认证头，启动客户端时无需设置令牌。

**Codex**

```bash
codex plugin marketplace add "$PWD"
codex plugin add com-forward@com-forward-local
codex plugin list --marketplace com-forward-local
```

**Claude Code**

```bash
claude plugin marketplace add "$PWD" --scope user
claude plugin install com-forward@com-forward-local --scope user
claude plugin details com-forward@com-forward-local
```

从手动注册迁移时，确认原来的用户级 `com-forward` 指向同一本机服务，再按需执行 `codex mcp remove com-forward` 或 `claude mcp remove com-forward --scope user`。同名独立配置可能遮蔽插件。全新安装跳过这一步。

重新打开客户端，运行 `codex mcp get com-forward` 或 `claude mcp get plugin:com-forward:com-forward` 检查注册。也可在新会话中要求「用 com-forward 列出已登记的主机和现有会话，不打开设备」。两个客户端各有七个工具，均连接 `http://127.0.0.1:17836/mcp`。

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

如果 `serial_hosts` 返回 `lab`，但 `serial_list` 失败，检查用户服务的 SSH 认证环境、远端 SFTP 和执行权限。返回空列表表示枚举成功但没有发现可见端口。`busy` 只反映本服务的占用情况。

## 操作串口

| MCP 工具 | 用法 |
| --- | --- |
| `serial_hosts`、`serial_list` | 查找已登记的主机和主机上的串口 |
| `serial_open` | 按主机别名和端口名打开设备，返回 `session_id` 和日志路径 |
| `serial_read` | 读取已收到的数据，可用 `until` 等待提示符，用 `next_cursor` 续读 |
| `serial_write` | 发送一次数据，可指定行尾并通过 `wait` 等待回复 |
| `serial_sessions` | 查看共享会话、读位置和断开原因 |
| `serial_close` | 释放会话，所有客户端都将失去该会话的接收缓冲区 |

默认串口参数为 **115200、8N1、无流控**，会话空闲超时为 30 分钟。服务默认在本机保存收发日志。涉及口令等敏感内容时，从打开设备起就设置 `log_mode` 为 `off`。例如，将下面的端口替换为 `serial_list` 返回的目标端口，作为 `serial_open` 的参数。

```json
{"host": "lab", "port": "/dev/ttyUSB0", "baud_rate": 115200, "log_mode": "off"}
```

**等待回复超时后，先用 `serial_read` 继续读。** 如果收到 `WRITE_UNCERTAIN` 或写请求的响应丢失，设备可能已经执行指令，请勿自动重发。

## 开发与排查

- `make build` 构建本机调试程序，可执行 `target/debug/com-forward --help` 查看命令。安装需要 `make package` 生成的完整目录。
- `make check` 运行格式检查、Clippy 和工作区测试。默认测试使用模拟通道和 Linux 伪终端，无需真实串口。
- `com-forward session list` 查看共享会话。`journalctl --user -u com-forward.service -n 100` 查看服务诊断。

更多细节见 [系统架构](docs/0002-architecture.md)、[MCP 参数与错误](docs/0003-mcp.md)、[SSH 与 Worker 部署](docs/0007-ssh.md)、[服务管理与卸载](docs/0008-management.md) 和 [日志管理](docs/0009-logging.md)。实机验证范围见 [Worker 验证记录](docs/0011-worker-validation.md) 和 [服务与发布包验证记录](docs/0012-service-validation.md)。
