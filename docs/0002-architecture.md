# 0002 总体设计与开发索引

Linux x64 用户运行一个常驻服务。受信任的本机客户端通过认证后，共享已登记的 SSH 主机和全部串口会话。远端只运行按需部署的 Windows x64 或 Linux x64 Worker。[初稿](0001-com-forward-design.md) 记录产品目标和操作示例，下表各文档分别定义首版实现契约。构建、测试和已验证范围见 [Worker 与探针](0011-worker-validation.md) 和 [服务与发布包](0012-service-validation.md)。

## 1. 开发入口

| 初稿章节 | 主责文档 | 开发时从这里确定 |
| --- | --- | --- |
| §1、§2、§8 | 本文 | 工程边界、资源归属、调用链、启动与停机 |
| §4 | [0003 MCP 接口](0003-mcp.md) | HTTP、工具输入输出、错误和客户端恢复 |
| §4 | [0004 会话与收发](0004-session.md) | 并发、状态、时间预算、游标算法和取消 |
| §2 | [0005 二进制协议](0005-protocol.md) | 握手、帧、请求关联和测试向量 |
| §2、§6 | [0006 Worker](0006-worker.md) | 平台适配、独占、读写、失联退出 |
| §1、§3 | [0007 SSH 与部署](0007-ssh.md) | 主机信任、认证、复用、上传、通道故障 |
| §3 | [0008 安装与管理](0008-management.md) | 发布布局、CLI、配置事务、管理 HTTP |
| §5 | [0009 会话日志](0009-logging.md) | 记录、计时、磁盘配额、恢复和检索 |
| §6～§8 | [0010 开发与验收](0010-verification.md) | 依赖顺序、测试替身、CI、发布和实机清单 |
| — | [0014 人工控制台](0014-console.md) | 人与 Agent 共用会话：观察游标、人工输入、仲裁、控制台套接字和 CLI |

每个决定只在主责文档维护完整定义。例如协议中的错误号由 0005 分配，对外错误及字段由 0003 定义，转换工作属于服务。初稿没有规定的默认值、格式和上限按以下设计执行，修改公共行为时同时修改对应验收用例。

### 首版约定速查

| 开发时需要统一的选择 | 首版取值 |
| --- | --- |
| 本机环境 | Linux x64、systemd 用户实例、OpenSSH ≥ 8.4。服务直接监督前台 `ssh -M -N` 子进程。密码模式另需可用的 Secret Service |
| 服务入口 | `http://127.0.0.1:17836/mcp` 与同端口 `/admin/v1`，凭据由安装器生成 |
| 读取与等待 | read 不带 until 时默认立即返回，带 until 时默认等 3000 ms。write 的 wait 对象默认等 3000 ms。单次总预算 50000 ms，依据见 §6。显式游标也更新共享读位置 |
| 故障后操作 | closed 仍能 read，返回数据和原因。write 拒绝，close 释放。CLI 强制关闭可打断操作，普通 MCP 调用遇忙立即返回 |
| 平台分工 | 两端共用协议 v1。Linux 使用 serialport 原生 TTY，Windows 使用 serialport 枚举与 Win32 重叠 I/O 收发 |

## 2. 进程与信任边界

```mermaid
flowchart LR
    Agent["本机 MCP 客户端"] -->|HTTP /mcp| API
    CLI["管理 CLI"] -->|HTTP /admin/v1| API
    Human["人工控制台 console"] -->|Unix 套接字| Sessions
    CLI --> Config["本机配置与信任文件"]
    subgraph Local["systemd 用户服务"]
        API["认证与协议适配"] --> App["HostService / SessionRegistry"]
        App --> Sessions["每会话一个 Session"]
        App --> Pool["每别名一个 HostSlot"]
        Sessions --> Rx["接收环与事件通知"]
        Sessions --> Logs["日志队列与全局容量管理"]
        Sessions --> Transport["WorkerChannel"]
        Pool --> Transport
    end
    Config --> App
    Logs --> Disk["本机状态目录"]
    Pool --> Master["OpenSSH 主连接"]
    Transport <-->|ssh 子进程管道| Master
    Master <-->|独立通道| Worker["远端 Worker"]
    Worker <--> Device["串口"]
```

- 服务以当前用户身份运行。Token 代表整套服务权限，持有者能列出、读取、写入和关闭其他客户端的会话。人工控制台经运行目录中的 Unix 套接字接入，只接受同一 uid，信任范围与 Token 相同。MCP 连接断开、重建或客户端上下文压缩不释放串口。没有面向不同租户的隔离。
- 主机登记、密钥确认、软件安装只由本机 CLI 完成。服务只接受登记别名和类型化参数。主机地址、认证引用、命令、路径选择均不由 Agent 提供。远端描述、诊断、串口字节均按不可信数据处理，不解释为命令。
- 远端没有监听端口、常驻守护进程或日志文件。服务只保存配置、主机信任、令牌、会话日志。会话、读位置和待确认请求属于进程内状态，重启不恢复。未确认写入永不重放。
- 时间使用两套来源。截止时间、空闲、心跳、静默窗口都依赖所属进程的单调时钟。对外时间统一为 UTC RFC 3339 毫秒，如 `2026-12-16T02:30:05.106Z`。会话元数据取本机时间，收发取 Worker 采集时间。跨主机时钟不能用于排序或计算超时。

## 3. Cargo Workspace 与模块接口

根目录含 `Cargo.toml`、`Cargo.lock`、`Makefile`、`crates/`、`tests/` 下的设备和 SSH 测试资料、`packaging/` 下的 unit 模板。可执行集成测试放在相应 crate 的 `tests/` 中，由 Cargo 发现。两个可执行 crate 只向下依赖共享协议。禁止通过嵌入 Worker 二进制使服务构建依赖交叉编译。

| 位置（相对 crates/） | 模块职责与内部调用约定 |
| --- | --- |
| `com-forward/src/main.rs`、`cli`、`install` | 进程入口先识别 askpass 调用，其余交给命令解析。仅 `serve` 创建常驻运行时，普通管理命令调用本机 API 或更新登记 |
| `com-forward/src/config`、`credentials` | `snapshot() -> Result<HostCatalog>`，`lookup(alias) -> Result<HostSpec>`。以不可变快照交给连接层，密码只在登记和 askpass 进程短暂可见 |
| `com-forward/src/http`、`mcp`、`admin` | 共享监听和认证。将 HTTP、rmcp 类型转为领域请求，调用下层，生成公开结果。只在这层处理 MCP 传输和 JSON 错误 |
| `com-forward/src/ssh`、`deploy` | `acquire(spec, deadline) -> Result<MasterLease>`，`ensure_worker(lease, platform) -> Result<WorkerPath>`。持有主连接和进程监督器 |
| `com-forward/src/channel` | `start(lease, path, deadline) -> Result<WorkerChannel>` 完成握手。向上提供 list、open、write、close 以及有序接收事件，向下持有 ssh 管道与通道租约 |
| `com-forward/src/session`、`rx` | Registry 持有端口占用表和会话表。Session 提供 read、write、close 和 snapshot。RxRing 只处理原始字节、位置与变化通知 |
| `com-forward/src/log` | `begin(meta) -> Result<LogSink>`，非阻塞 `try_append(event)`，异步 `finish(reason)`。统一对所有会话分配磁盘额度，向 Session 报告故障 |
| `com-forward-protocol/src/{hello,frame,message}.rs` | 纯字节编解码与类型约束。同步和异步调用方各自完成管道 I/O，不在此引入 Tokio、HTTP、平台串口依赖 |
| `com-forward-worker/src/{main,ports,runtime}.rs` | stdio 和监护、平台枚举和打开、收发线程。依赖 serialport、共享协议及文件哈希实现，不读取本机服务配置 |

服务用 Tokio 管理网络、子进程与计时器，rmcp 负责 Streamable HTTP 和工具发现。阻塞的文件、Secret Service 和系统管理操作移出异步调度线程。复用 serde 定义 DTO，工具 schema 从同一类型生成。内部错误保存源错误、所属阶段和可公开字段，跨 HTTP 边界按白名单投影。后台任务都要有归属、停止信号和可等待的结束结果。

## 4. 从第一次调用到释放

```mermaid
sequenceDiagram
    participant C as MCP 客户端
    participant R as Registry
    participant H as 主机连接池
    participant W as Worker
    participant L as 日志模块
    C->>R: serial_open
    R->>R: 校验并预占主机与端口
    R->>H: 取得租约并确保部署
    H->>W: 独立 ssh 通道启动
    W-->>R: Hello
    R->>L: 准备日志
    R->>W: Open
    W-->>R: Opened
    R-->>C: session_id 和 log_path
    C->>R: serial_write 含 wait
    R->>R: 独占操作并记录接收尾位置
    R->>W: Write
    W-->>R: Rx 可以先于确认
    R->>L: 追加 Rx
    W-->>R: Written
    R->>L: 用写入开始时间追加 Tx
    R-->>C: 匹配结果和游标
    C->>R: serial_close
    R->>W: Close
    W-->>R: Closed 后退出
    R->>H: 归还通道租约
    R->>L: 排空并刷新
    L-->>R: 完成
    R-->>C: 已释放
```

枚举复用上述连接、部署和握手流程。服务发 List、收 Ports 并等待进程退出，不创建会话或日志。打开时服务先挂好事件接收者，再发 Open。Opened 之后的第一帧可能早于 HTTP 响应。

失败时调用方只回收本次取得的资源。打开失败由 Registry 等待通道和日志收尾后解除预占。已发布会话断开后，通道回收即解除端口占用，日志独立完成收尾，接收环保留到会话释放。服务报告首个失败及清理失败信息。

## 5. 服务生命周期和容量边界

1. 启动校验 XDG 路径、安装清单、令牌、配置结构和运行目录权限。持有运行目录中 `service.lock` 的非阻塞独占锁到进程退出。恢复日志索引，初始化连接池和 Registry，最后绑定固定回环地址。任一步失败向 stderr 输出脱敏原因并以非零退出。无需启动时连接全部主机。
2. 接受请求时记录开始时间，跨层传递同一个绝对截止时间。没有网络 I/O 的列表取快照。跨 await 持有的互斥仅限单主机建连与部署、单会话操作等明确的局部串行段。禁止以全局映射锁等待子进程、文件刷新或客户端。
3. 每个打开会话拥有独立通道、心跳、接收环和可选日志队列。为单次输入、帧、stderr、待写记录分别限长。内存随未释放会话数增长，主要成本是每会话接收环（按实际接收量增长，上限见 §6）、日志队列和在途数据。SSH 服务器拒绝额外通道时明确报错，不能用第二条连接绕过限制。
4. SIGTERM 时停止接收新操作，停止空闲计时器，取消尚未提交的打开和部署。并行结束各会话，对已发出的写入保留确认机会，截止仍未知按 0004 结算。排空日志、回收子进程，再逐台退出主连接。服务内部总停机预算 60 秒，其中最后 5 秒留给强制回收和诊断，systemd 额外留 10 秒。失败或超时给出可见诊断并以非零退出。
5. 进程崩溃时依赖用户 unit 的控制组清理本地子进程、Worker 的 EOF 或心跳超时释放串口。下次启动处理未结束日志，调用旧 ID 返回 `SESSION_NOT_FOUND`。严禁根据日志重新连接或补发。

首版单机信任模型、缓冲保留范围和文件可见性决定了恢复能力。需要回看超过内存窗口的数据时使用 [日志检索](0009-logging.md)，关闭记录的会话无法恢复已覆盖字节。实施阶段和可执行判据见 [0010](0010-verification.md)。

## 6. 时间与容量常量

跨进程共用的时间定义在 `com-forward-protocol/src/timing.rs`，服务与 Worker 都从这里引用。由它推导的值用编译期断言或单元测试约束。只有取值依赖用户环境、没有按调用传参的替代方式、且修改不破坏组件间约束的参数才开放配置。

| 常量 | 取值 | 依据 | 位置与约束 |
| --- | --- | --- | --- |
| 单次调用预算 `CALL_BUDGET` | 50 s | Claude Code 2.1.352 默认约 60 秒截断工具调用，Codex 0.178.0 默认 300 秒，取较严者并留 10 秒余量。两者超时时都不通知服务取消，服务继续执行会使结果丢失，所以预算必须低于客户端上限。实测见 [0012](0012-service-validation.md) | protocol。read、write、list、open、close 的截止和 `timeout_ms` 上限。不开放配置：服务被多个客户端共享，须满足最严格的一个。更长的等待由调用方分次续读 |
| Worker 单次写入上限 `WRITE_LIMIT` | 等于 CALL_BUDGET | 写入确认必须能在同一次调用内返回 | protocol。编译期断言不超过 CALL_BUDGET |
| 心跳间隔 / 失联判定 | 10 s / 30 s | 判定期覆盖三个间隔，网络短暂抖动不误判 | protocol。两端须一致，不开放配置 |
| 停机预算 / 强制回收 / unit TimeoutStopSec | 55 s / 5 s / 70 s | 已提交写入最多等满一次调用预算再留 5 秒收尾；systemd 在 60 秒之后再留 10 秒 | `http.rs`。单元测试检查 unit 值不小于前两者之和加 10 秒 |
| 管理 CLI 读超时 | 60 s | 强制关闭最多等一次调用预算，再留 10 秒 | `install.rs`，由 CALL_BUDGET 推导 |
| 串口读轮询 | 100 ms | 停止标志的响应延迟与 Rx 合并延迟 | Worker `ports.rs`，Linux 读超时与 Windows 读常量、等待共用 |
| 主连接空闲保留 / 登记超时 | 600 s / 120 s | 重新认证成本与连接占用的取舍；登记需要人工确认 | `ssh.rs`。暂无按主机调整的需求 |
| 接收环容量 | 按波特率保留 120 秒满速输出，1～16 MiB | 一次调用预算加 Agent 两次调用之间的推理时间。115200 8N1 约 1.3 MiB，921600 约 10.5 MiB。8N1 约 1.4 Mbaud 以上受 16 MiB 上限约束，不足 120 秒，3 Mbaud 约 56 秒 | `session.rs`。按实际接收量分配，空闲会话不预占 |
| 日志总限额 | 默认 1024 MiB，可设 128～1048576 MiB | 取决于磁盘大小与日志保留需求 | `service.json` 的 `log_quota_mib`，见 [0008](0008-management.md)，重启生效 |
| 协议与输入上限 | 帧 1 MiB、单次数据 64 KiB、请求体 1 MiB、端口名 255 字节等 | 防止异常输入导致无界分配，属于协议契约 | protocol 与 `http.rs`，不开放配置 |
