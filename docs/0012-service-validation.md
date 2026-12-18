# 服务和发布包验证

[设计索引](0002-architecture.md) · [安装与管理](0008-management.md) · [验收矩阵](0010-verification.md) · [Worker 和 B1](0011-worker-validation.md)

## 开发和打包

Linux x64 在仓库根目录执行。默认检查使用临时目录、回环随机端口、模拟进程和 PTY。运行发布服务需要完整版本目录和安装生成的配置。单独构建的调试程序可用 `target/debug/com-forward --help` 查看命令。

```bash
make build
make check
make probe-local
make test-mux
make package
(cd target/dist && sha256sum -c com-forward-0.1.1-linux-x64.tar.gz.sha256)
```

- `make test-mux` 是独立检查，需要非 root 测试用户、OpenSSH 客户端、ssh-keygen 和 /usr/sbin/sshd。临时密钥和主机信任文件均位于私有测试目录。sshd -i 通过匿名管道收发，只允许 internal-sftp，初始目录为测试目录。没有网络监听，不安装服务。
- `make package` 需要 Python 3.11 及以上、GNU binutils、tar、Linux musl 和 Windows GNU 两个 Rust x64 目标及对应链接工具。构建产物位于 `target/dist/`，设置 CARGO_TARGET_DIR 时相应变化。归档含服务、两个 Worker 和 manifest.json。安装前先核验来源和校验文件，再按 [安装流程](0008-management.md) 处理。安装会启用用户服务，升级会结束共享会话。
- 若复用本次工作区的临时工具，在 [Windows 交叉环境](0011-worker-validation.md) 的四个 export 后再设置下面的变量。使用 rustup 管理完整工具链时无需这些临时路径。清理 target 将同时删除交叉工具和发布包。

```bash
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="--sysroot=$PWD/target/cross/rust-std-1.100.1-x86_64-unknown-linux-musl/rust-std-x86_64-unknown-linux-musl"
```

## 2026-12-16 本地结果

Ubuntu 24.04 x64，Intel Core i5-10400，12 个逻辑 CPU，约 15 GiB 内存。RUSTUP_TOOLCHAIN=stable，Rust 1.100.1，OpenSSH 9.6p1。musl 标准库使用已安装 Rust 发行清单的 SHA-256 校验。

| 检查 | 观察结果 |
| --- | --- |
| make build、make check | 通过格式检查、Clippy、27 项 Rust 测试和 4 组 PTY 场景。默认跳过的两个专项测试另行执行 |
| make probe-local | 通过 3 项探针测试和连续、分片双向字节校验 |
| make test-mux | 真实 ssh 以前台主连接运行，控制检查成功。SFTP 上传、chmod 700、改名、二次跳过上传和退出通过。-O exit 成功后本机 -N 进程返回 255，已核对控制套接字消失 |
| 模拟 SSH 和 Worker | 同主机并发枚举和打开两个端口，一次主连接、一次上传、三个 exec。取消等待者、空闲租约、控制路径丢失和主进程退出按代处理。覆盖认证失败、SFTP 失败、摘要或魔数错误、Windows 大小写和访问拒绝 |
| 会话与日志 | 测试真实管道上的早到回显、模拟时钟下 49 秒后确认、断线后可读、强制关闭、并发占用、写前拒绝、分页匹配、覆盖、UTF-8、文本与 Base64、轮转、队列、配额和中断恢复 |
| 回环 HTTP | 客户端使用 2025-06-18 初始化，通知返回 202。七个工具名称和描述、参数边界、来源、认证、正文上限、JSON、进度通知在先的 SSE、跨连接读写和管理强制关闭均有测试 |
| 安装和配置 | 临时目录验证私有模式、配置锁、重复键、替换、符号链接拒绝、重复初始化保留 Token、版本目录、入口链接、同版本内容冲突和 Worker 摘要 |
| make package | Linux Worker 无动态解释器和 NEEDED 项。Windows Worker 的导入表通过系统 DLL 清单检查。解压比对、重算两个摘要、Linux Worker Hello、CLI 版本和离线空主机列表、tar.gz 校验通过 |

## 2026-12-18 客户端工具超时实测

为确认 [单次调用预算](0002-architecture.md) 的依据，用 `tests/client_timeout.py` 启动只含 sleep 工具的 Streamable HTTP MCP 服务，在两个客户端中分别让模型调用一次指定秒数的 sleep，每个时长独立进程。服务端记录调用开始、结束及回写是否成功。客户端使用本机默认配置，仅为探针服务指定地址和免审批，未设置超时参数。Claude Code 使用 `claude -p` 非交互模式，交互模式未单独测量。

```bash
python3 -I tests/client_timeout.py 17899 events.jsonl
```

| 客户端 | 成功 | 失败及提示 |
| --- | --- | --- |
| Claude Code 2.1.352 | 2、55、58 秒 | 62、65、125、310、610 秒均在约 60 秒时返回 “The operation timed out.” |
| Claude Code 2.1.352，`MCP_TOOL_TIMEOUT=200000` | 125 秒 | 无 |
| Codex CLI 0.178.0 | 2、45、55、65、125 秒 | 310 秒在 300 秒时返回 “timed out awaiting tools/call after 300s” |
| Codex CLI 0.178.0，`tool_timeout_sec=600` | 400 秒 | 无 |

第二组让探针以 SSE 响应，等待期间每 10 秒发送一次 `notifications/progress`。两个客户端都在 tools/call 中携带 progressToken 并能接收进度。

| 客户端（默认配置） | 带进度的结果 |
| --- | --- |
| Claude Code 2.1.352 | 125 秒、610 秒均成功，进度通知会重置超时 |
| Codex CLI 0.178.0 | 400 秒仍在 300 秒时超时，进度不延长总时限。超时时发送了 `notifications/cancelled` 并断开，探针在下一次进度写出时（310 秒）发现 |

- 不带进度时，Claude Code 默认截断点在 58～62 秒之间，可由 `MCP_TOOL_TIMEOUT` 放宽。Codex 默认总时限 300 秒，可由 `tool_timeout_sec` 放宽，不受进度影响。
- 非流式响应时，两个客户端超时都未发送 `notifications/cancelled`，探针的 sleep 照常结束，回写时才发现连接已断开。流式响应时，服务在下一次发送进度时即可发现客户端已放弃。
- 50 秒预算按 Claude Code 不带进度的默认值留 10 秒余量。服务不用进度通知延长单次调用，因为它对 Codex 的总时限无效。更长的等待由调用方续等。

## 性能采样

在单独的源码副本使用已有 Cargo 下载缓存和空 target，以 /usr/bin/time 计量 make check 的墙钟秒数。初次为 47.32 秒。开发期间的采样包含 mock 进程和 PTY。普通修改只变动服务 lib.rs 的一处错误消息。

| 条件 | 第一次 | 第二次 | 第三次 | 中位数 |
| --- | ---: | ---: | ---: | ---: |
| 无改动 | 6.75 | 5.48 | 5.70 | 5.70 |
| 服务源码改动 | 8.42 | 7.38 | 7.16 | 7.38 |

`cargo test --locked -p com-forward --lib profile_rss -- --ignored --nocapture` 在同一个测试进程内运行 HTTP 服务和客户端。每阶段间隔约 100 ms 采 30 次，报告主进程 RSS 中位数和阶段结束时两个模拟子进程各自的 RSS。模拟 Worker 每 10 ms 推送 128 字节。双客户端阶段并发查询同一会话。此表包含测试框架内存，真实部署的服务和 OpenSSH 内存仍需独立测量。

| 场景 | 服务测试进程数 | 主进程 KiB | 模拟子进程数 | 子进程 KiB |
| --- | ---: | ---: | ---: | --- |
| 空闲 | 1 | 13836 | 0 | 无 |
| 单端口持续接收 | 1 | 16652 | 2 | 2152、2292 |
| 两个 HTTP 客户端共享 | 1 | 18828 | 2 | 2152、2292 |

## 验收边界

在没有活动会话的 Linux 用户环境中，0.1.1 发布包完成升级，systemd 用户服务处于 enabled 状态，运行版本和安装程序摘要核对通过。Codex CLI 0.178.0 和 Claude Code 2.1.351 均从本地市场安装并启用了插件。移除独立登记后，新进程各发现一个服务和七个工具。Codex 通过 app-server 调用 `serial_sessions` 得到结构化结果，Claude Code 的 `mcp_status` 返回 connected。

尚未在真实用户环境验证全新安装、升级回滚、登录自启、卸载或 Secret Service 存取。尚未逐项注入磁盘写半行、同步失败和全部启停竞态。Worker 的 Linux PTY 与服务的模拟 Worker 分别验收，未在真实 SSH 链路上访问串口。Windows 默认 shell 透明性、驱动、真实端口和 COM4 均未运行。

`make test-live HOST=win-pc` 只用于已授权的 Windows 测试别名，需安装并运行服务。它会要求在控制终端再次输入别名，检查现有会话，以 off 模式仅打开 COM4。登录指令和能区分回显、背景输出的回复特征均无回显读取，指令只发送一次。停机前检查其他会话。测试期间应独占该测试环境，避免其他客户端在检查后打开新会话。需在目标机独立核对默认 shell、进程退出和部署记录。
