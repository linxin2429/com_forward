# 协议、Worker 和 B1 探针验证

[开发索引](0002-architecture.md) · [阶段验收契约](0010-verification.md)

## 本地构建

在 Linux x64 工作区根目录执行。Rust 版本和组件由 `rust-toolchain.toml` 指定。默认检查使用 Linux PTY，测试程序自行创建 master，只向测试 Worker 提供对应的 slave。生产入口没有替换设备清单或缩短心跳的参数。

```bash
make build
make check
```

`target/debug/com-forward-worker` 只接受 [协议 v1](0005-protocol.md) 二进制管道。测试中的 PTY 入口独立于这个文件。服务端管道读写、握手及上层调用的检查见 [服务与发布包](0012-service-validation.md)。

## 独立探针

探针是 Cargo example，不随生产 Worker 构建或发布。校验程序使用 Python 3.11 及以上标准库。`make probe-local` 运行本地管道和错误路径检查。`make probe-windows` 只交叉编译，需要 Windows GNU 标准库和 MinGW-w64。

```bash
make probe-local
make probe-windows
cargo build --locked -p com-forward-worker --target x86_64-pc-windows-gnu
```

每次运行先核对 42 字节 Hello 和探针文件 SHA-256，再分别以连续和分片形式交换两轮。每轮正向发送 10 个固定字节及 65536 个随机字节，返回大端 u32 长度和 32 字节摘要。反向发送同一前缀及独立生成的向量。向量由 2048 个 SHA-256 块组成，每块输入依次为 ASCII `com-forward/B1`、从 0 开始的单字节轮次和从 0 开始的大端 u32 块号。分片轮在 LF 后拆开 `~.` 所在片段。检查末尾 EOF 和退出状态。摘要不符时偏移指向确认中的首个差异，单凭摘要无法还原原始输入的损坏位置。

## 已授权的 Windows 隔离主机

分别准备默认 shell 为 cmd 和 Windows PowerShell 5.1 的隔离环境。记录系统、OpenSSH 和默认 shell 版本。按 [0007](0007-ssh.md) 建立专用测试主连接并确认就绪，使用该连接的绝对控制套接字路径、地址、用户和端口执行以下命令。例中地址为占位值。

```bash
python3 tests/b1.py target/x86_64-pc-windows-gnu/debug/examples/b1-probe.exe \
  --socket /run/user/1000/com-forward/test-master \
  --address 192.0.2.10 --user "test user" --port 22
```

该命令通过 SFTP 在远端用户主目录上传随机命名的探针，以相对路径直接执行，结束时仅清理本次探针，保留已有主连接。控制套接字失效时通道会失败。探针不访问串口。不要更改真实主机的默认 shell 来执行此试验。

## 2026-12-16 验证记录

Linux x64，已安装的 stable 与固定版本均为 Rust 1.100.1，检查使用 `RUSTUP_TOOLCHAIN=stable`。Windows 交叉构建使用项目 `target/cross/` 下按发行摘要校验的目标标准库与 MinGW-w64。构建结果为调试版本。

若复用本次工作区里的临时交叉工具，先在当前终端设置以下变量。执行 `cargo clean` 会删除这些工具。已通过 rustup 和系统包安装目标标准库与链接器的环境可直接使用上面的构建命令。

```bash
export RUSTUP_TOOLCHAIN=stable
export PATH="$PWD/target/cross/usr/bin:$PATH"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc-posix
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="--sysroot=$PWD/target/cross/rust-std-1.100.1-x86_64-pc-windows-gnu/rust-std-x86_64-pc-windows-gnu"
```

| 范围 | 结果与证据 |
| --- | --- |
| A | make build、make check 通过。同步和 Tokio 管道逐字节比较固定向量，覆盖分片、粘连、方向和 ID 错误、长度越界、截断、握手污染 |
| B | 共 11 个 Rust 测试、4 组 PTY 场景通过。64 KiB 写入中收到回显与 Pong，确认时间取写入开始。重复占用、拔出、关闭重开、EOF、无心跳、写阻塞和 stdout 积压均验证退出与回收。sysfs 过滤使用临时目录和模拟枚举结果 |
| Windows x64 | Worker 与探针均通过目标 Clippy 和编译，检查 PE 导入表。COM 名称和错误映射在 Linux 上用模拟输入验证 |
| B1 本地 | make probe-local 通过。两轮每轮双向各 65546 字节。另有 3 项测试覆盖噪声、截断、摘要不符、尾部污染和模拟 SSH 命令与清理 |
| B1 实机 | cmd 未运行，Windows PowerShell 5.1 未运行。没有指定获授权的隔离主机，默认 shell 的 SSH 双向透明性仍未知 |
| 真实串口 | 未运行。未访问硬件，Windows 驱动并发、取消、外部占用和 COM4 均未实测 |
