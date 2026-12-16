# com-forward 远程串口 MCP 服务设计

> 本文概述需求和交互示例。开发从 [0002 总体设计与开发索引](0002-architecture.md) 开始。若本文与 0002～0010 有差异，以索引中对应模块的设计和验收契约为准。

## 1. 目标与运行方式

Agent 通过 MCP 枚举、打开和控制 SSH 主机上的串口，持续接收设备日志，发送文本或二进制数据，并等待设备响应。首版支持 Linux x64 本机和 Windows x64、Linux x64 远端。

**本机只常驻一个 com-forward 服务。** Codex 和其他 Agent 通过 Streamable HTTP 共享该服务。管理 CLI 执行完即退出。远端按需启动串口程序（Worker），无需安装系统服务、Rust 工具链或开放额外端口。

```mermaid
flowchart LR
    A[Codex] -->|MCP| S
    B[其他 Agent] -->|MCP| S
    C[管理 CLI] -->|管理接口| S

    subgraph Local["本机 Linux"]
        S["com-forward 服务"] --> M[串口会话管理]
        M --> R[实时接收缓冲区]
        M -->|异步写入| F[本地会话日志 JSONL]
        M --> SSH["每台主机一个 SSH 主连接"]
    end

    subgraph Windows["远端 Windows"]
        W[Worker] <--> P1[COM4]
    end

    subgraph Linux["远端 Linux"]
        L[Worker] <--> P2["/dev/ttyUSB0"]
    end

    SSH <-->|SSH 通道 stdio| W
    SSH <-->|SSH 通道 stdio| L
    A -.->|按需检索| F
    B -.->|按需检索| F
```

每台已登记主机按需建立一个 SSH 主连接（OpenSSH ControlMaster）。枚举、部署和串口会话在该连接上开独立通道，只在建立主连接时认证一次。枚举串口时短暂运行 Worker，返回结果后退出。每个打开的串口对应一个 SSH 通道和一个 Worker。

两次 MCP 调用之间，Worker 持续读取串口。本机服务用内存缓冲区支持实时交互，默认将收发记录写入本机会话日志。Agent 可用本机工具按需检索文件，只有工具返回的内容进入 Agent 上下文。关闭串口后释放通道、进程和缓冲区，保留日志。

### 主连接的生命周期与故障范围

- 同一主机的首次连接串行建立，控制套接字放在 `$XDG_RUNTIME_DIR/com-forward/` 下。`ControlPath` 的文件名取登记别名、地址、端口、用户和认证配置的哈希，既保证配置改变后不复用旧连接，也避免超出 Unix socket 约 108 字节的路径上限。
- 主连接由服务统一建立。开通道的 ssh 和 sftp 命令均附加 `-o ControlMaster=no -o ProxyCommand=false`：控制套接字有效时直接复用，不执行 ProxyCommand；套接字失效时，OpenSSH 默认会另建独立连接，此时连接立即失败，不访问网络，由服务报告连接失败。这样任何通道都不会绕过主连接的认证和生命周期管理。
- 服务直接启动并监督前台 `ssh -M -N -T` 主连接，以 `ssh -O check` 确认就绪。串口 Worker、枚举和部署全部归还租约后开始计时。满 10 分钟仍空闲时，在主机锁内标记停止，再执行 `ssh -O exit` 并等待子进程退出。开通道和进入停止状态使用同一把锁。
- 单个 Worker 或通道退出只结束对应会话。主连接进程退出或底层连接断开时，共用它的会话全部转为 `closed`，记录同一断开原因，其他主机不受影响。下次操作可建立新主连接，已断开的串口需要显式重新打开，未确认的写入不得重放。
- 本机服务重启会结束全部会话。正常停止时关闭 Worker、刷新日志并退出本服务管理的主连接。

## 2. Rust 工程与通信协议

使用 Cargo Workspace，按部署位置和编译依赖拆分三个 crate。

| Crate | 职责 | 主要依赖 |
| --- | --- | --- |
| `com-forward` | 本机服务、管理 CLI、MCP 接口、SSH 连接和会话管理 | `rmcp`、Tokio、系统 OpenSSH |
| `com-forward-worker` | 远端串口枚举、打开、收发和关闭 | `serialport`（关闭 `libudev` 特性）、Rust 标准库 |
| `com-forward-protocol` | 两端共用的消息类型、帧编解码及错误表示 | 保持轻量，不依赖 MCP、HTTP 或异步运行时 |

服务通过 OpenSSH 启动 Worker，禁用伪终端分配。标准输入和标准输出传输带长度前缀的二进制帧，单帧上限 1 MiB，超限按协议错误断开。标准错误只用于诊断，服务保留末尾若干行，附在启动失败的错误中。操作请求和响应通过请求标识关联，异步接收的串口数据使用独立的消息类型。串口载荷直接传输原始字节，文本和十六进制转换由本机服务负责。

- **握手**：Worker 启动后先输出固定魔数、协议版本和自身哈希。魔数包含 `00`、`0A`、`0D`、`1A`、`FF` 等字节，用于确认通道二进制透明。远端 shell 启动脚本向标准输出打印内容、换行符被转换或版本不符时，握手失败，错误中附带收到的前若干字节。
- **Worker 心跳**：本机服务每 10 秒向每个串口 Worker 发送心跳。Worker 用单调时钟计时，连续 30 秒未收到服务发来的有效消息时关闭串口并退出。串口自身的输出不重置计时。心跳和超时检测独立于工具调用、串口阻塞读写及日志写入，等待设备响应时仍照常运行。
- **SSH 保活**：主连接设置 `ServerAliveInterval=10` 和 `ServerAliveCountMax=3`。本机约 30 秒收不到 SSH 对端响应时断开连接。该检测针对整条连接，某个通道仍有流量时，其他 Worker 仍依靠各自的心跳回收。
- **采集时间**：Worker 在串口读取返回时，以及每次写入开始时，记录带毫秒精度的 UTC 时间，分别随接收数据帧和写入确认返回。写入记录使用开始时间，长指令发送期间设备的回显不会显得早于指令本身。本机按这些时间生成收发日志，SSH 传输延迟不会计入采集时间。超时判断统一使用单调时钟。

Windows 端使用 `serialport` 的 SetupAPI 和注册表枚举能力。实机检查发现，单独查询 `Win32_SerialPort` 只能看到 COM1，会漏掉 WCH 扩展卡的 COM3 和 COM4。枚举过程不打开串口。

Linux Worker 以 `x86_64-unknown-linux-musl` 静态链接，不依赖远端 glibc 版本，通过 sysfs 枚举串口。Windows Worker 以 `x86_64-pc-windows-gnu` 在 Linux 上交叉编译。

## 3. 安装、认证与远端部署

以下命令描述首版 CLI 的预期用法。示例地址和用户名为占位值。

```bash
com-forward install

com-forward host add win-pc \
  --address 192.0.2.10 \
  --user example \
  --platform windows-x64 \
  --auth password

com-forward host list
com-forward status
com-forward session list
```

- **服务**：`install` 安装并启动一个 `systemd --user` 服务，用户登录后自动运行，未启用 linger 时随用户注销停止。通过 `restart`、`stop` 和 `uninstall` 管理服务，通过 `host remove win-pc` 删除主机登记。
- **MCP 访问**：仅监听本机回环地址的固定端口，使用 Bearer Token 认证。安装时生成令牌，配置目录权限为 `0700`，令牌文件权限为 `0600`，并提供客户端注册命令。多个客户端连接同一地址。
- **配置与管理**：CLI 原子写入配置文件，服务每次连接主机时读取，登记变更无需重启服务。`status`、`session list` 和 `session close` 通过本机管理接口访问运行中的服务，使用同一令牌。
- **主机登记**：记录别名、地址、SSH 端口、用户名、平台及认证方式。`host add` 结束前执行一次连接检查，失败时不保存登记。
- **认证**：选择密码认证时交互输入密码，存入 Linux Secret Service，配置只保存凭据引用。建立主连接时，将 `SSH_ASKPASS` 设为安装时提供的可执行入口 `com-forward-askpass` 的绝对路径，并设置 `SSH_ASKPASS_REQUIRE=force`（需 OpenSSH 8.4 及以上，本机为 9.6）。该入口复用本机 CLI 取回密码，通过服务为 ssh 设置的环境变量确定主机别名。它只应答密码提示，遇到二次验证等其他提示时以非零状态退出，不把密码填入其他提示。Secret Service 不可用或钥匙环未解锁时明确报错。密钥认证使用 ssh-agent 或无口令密钥，服务不交互输入口令。
- **主机密钥**：同时使用用户的 `known_hosts` 和 com-forward 自己的 `known_hosts`，严格校验。`host add` 遇到未知主机密钥时显示指纹，用户确认后写入 com-forward 的文件；密钥变化时报错，不自动替换。MCP 工具只接受已登记的主机别名，不接受 SSH 密码、任意远程命令或程序路径。
- **Worker 部署**：首次使用主机时，通过主连接上的 SFTP 将发布包中对应平台的 Worker 上传到远端用户主目录下的固定相对路径，文件名包含程序内容哈希，同名文件已存在时跳过上传。先写临时文件再改名，Linux 端设置可执行权限；同一主机的部署在服务内串行执行。上传路径和启动命令都相对主目录，不包含用户名，兼容 Windows 的 cmd 和 PowerShell 默认 shell。上传或启动失败时报告具体阶段和原因。

Codex 注册示例中，`COM_FORWARD_URL` 为安装时提供的 MCP 地址，`COM_FORWARD_TOKEN` 由启动 Codex 的环境提供。

```bash
codex mcp add com-forward --url "$COM_FORWARD_URL" \
  --bearer-token-env-var COM_FORWARD_TOKEN
```

## 4. MCP 工具与会话

| 工具 | 主要参数 | 行为 |
| --- | --- | --- |
| `serial_hosts` | 无 | 返回已登记的主机别名和平台 |
| `serial_list` | `host` | 返回远端串口名称和可用的设备描述，标出被本服务会话占用的端口 |
| `serial_open` | `host`、`port`，可选 `baud_rate`、`data_bits`、`parity`、`stop_bits`、`idle_timeout_min`、`log_mode` | 独占打开串口，返回随机生成的 `session_id` 和本机日志路径 `log_path` |
| `serial_sessions` | 无 | 列出尚未释放的会话及其主机、端口、状态、打开时间、最近调用时间、缓冲区边界、共享读位置和 `log_path` |
| `serial_read` | `session_id`，可选 `timeout_ms`、`until`、`cursor`、`max_bytes`、`encoding` | 读取已接收的数据，或等待新数据及指定内容 |
| `serial_write` | `session_id`、`data`，可选 `encoding`、`line_ending`、`wait` | 发送数据，可在同一次调用中等待响应 |
| `serial_close` | `session_id` | 关闭串口，刷新已启用的会话日志，释放会话资源 |

### 交互示例

调用 `serial_open` 打开串口。

```json
{
  "host": "win-pc",
  "port": "COM4",
  "baud_rate": 115200
}
```

服务返回会话标识和当前日志文件的绝对路径。Agent 可直接使用返回的路径，无需推算文件名。

```json
{
  "session_id": "s_0123456789abcdef0123456789abcdef",
  "log_path": "/home/example/.local/state/com-forward/logs/win-pc/COM4/20261216T023000Z_s_0123456789abcdef0123456789abcdef/current.jsonl"
}
```

调用 `serial_write` 发送示例指令，等待 `OK` 或 `ERROR`。

```json
{
  "session_id": "s_0123456789abcdef0123456789abcdef",
  "data": "AT",
  "encoding": "utf8",
  "line_ending": "crlf",
  "wait": {
    "timeout_ms": 3000,
    "until": ["OK", "ERROR"]
  }
}
```

假设本次等待从字节位置 0 开始，设备回显指令后回复 `OK\r\n`。响应只返回到匹配结尾，其后的 `\r\n` 留给下一次读取。

```json
{
  "data": "AT\r\nOK",
  "matched": "OK",
  "cursor": 0,
  "next_cursor": 6,
  "skipped_bytes": 0,
  "lost_bytes": 0,
  "pending_bytes": 2,
  "state": "open"
}
```

### 收发和读取规则

- **串口参数**：默认 115200 波特率、8 个数据位、无校验、1 个停止位、无流控。打开时可指定波特率、数据位、校验位和停止位。
- **编码**：支持 `utf8` 文本和 `hex` 字节。`utf8` 模式下无效字节替换为 U+FFFD，返回内容不在多字节字符中间截断。换行符可选 `none`、`cr`、`lf`、`crlf`，默认不追加。
- **缓冲与游标**：每个会话分配 1 MiB 环形接收缓冲区，单次默认最多返回 8 KiB，`max_bytes` 上限 64 KiB。游标是会话打开以来的接收字节序号。未传游标时从会话的读取位置继续，每次读取和带 `wait` 的写入都把读取位置移到 `next_cursor`。指定游标可回看缓冲区内的历史数据。请求的数据已被覆盖时，在 `lost_bytes` 中返回丢失字节数，并从最早可用的数据继续。`pending_bytes` 表示 `next_cursor` 之后已收到、尚未返回的字节数。
- **等待**：`until` 按原始字节匹配，单个模式必须能放入一页。带 until 的读和写入后的 wait 默认等 3000 ms，普通读取默认立即返回。命中时 `matched` 给出原字符串。分页或超时未命中时，可能构成提示符的末尾前缀留在 `pending_bytes` 中，用相同条件从 `next_cursor` 续读。省略 until 可直接取回这些字节。无 until 的等待在已有数据静默 100 ms 或满页时返回。超时属于成功结果。
- **调用时限**：`timeout_ms` 上限为 `50000`（50 秒）。按客户端工具超时 60 秒计算，给传输和结果处理预留 10 秒。服务从收到读写请求开始计算 50 秒总预算。需要更长等待时，使用 `serial_read` 和 `next_cursor` 继续读取，不重复发送指令。客户端设置了更短时限时，调用方应相应缩短等待。
- **写入上限**：单次写入最多 64 KiB（编码转换并追加换行符后）。服务按“字节数 × 每帧位数 ÷ 波特率”估算发送耗时，每帧位数为起始位、数据位、校验位与停止位之和，超出剩余预算时直接拒绝，不向 Worker 发出写入，避免必然出现的 `WRITE_UNCERTAIN`。拒绝时返回 `WRITE_TOO_LARGE`，附估算耗时，调用方应拆分数据后分次发送。
- **写入并等待**：携带 `wait` 发送指令时，在写入前记录接收尾，从该位置开始匹配。结果的 `cursor` 给出实际起点，`skipped_bytes` 给出从原共享读位置跳到写前接收尾的字节数。收到 Worker 写入确认后，按 `wait.timeout_ms` 与调用剩余预算中的较小值等待响应。总预算耗尽时写入仍未确认，返回 `WRITE_UNCERTAIN`，关闭该通道，不自动重发。
- **会话状态**：`state` 为 `open` 或 `closed`。SSH 断线、设备拔出或 Worker 退出后，会话转为 `closed` 并附原因，缓冲区仍可读取，直到调用 `serial_close` 或空闲回收。

### 独占、并发与资源回收

同一串口（主机别名加端口名）只允许一个会话持有，Worker 以独占方式打开串口。端口被本服务已发布会话占用时返回 `PORT_BUSY`，附带占用会话的 `session_id` 和最近调用时间。确认外部占用时同样返回 `PORT_BUSY` 并注明来自外部程序。Windows 错误 5 可能由占用或权限引起，保留系统码并提示两种可能。Agent 可通过 `serial_sessions` 找回会话和游标，用户也可用 `com-forward session close` 强制关闭。

同一会话同一时间只执行一个操作，执行期间的其他调用立即返回 `SESSION_BUSY`，不排队，避免排队时间超出客户端的工具调用超时，也防止其他操作插入一次发送与等待回复的过程。不同会话可并行使用。

显式关闭或连续 `idle_timeout_min`（默认 30 分钟）没有该会话的工具调用时释放会话。心跳、设备主动输出和 Agent 读取本地日志均不续期。长时间采集时，在打开串口时设置覆盖采集周期的 `idle_timeout_min`。服务退出、SSH 通道关闭或心跳超时时，Worker 关闭串口并退出。写入请求已发出但未收到 Worker 确认时返回 `WRITE_UNCERTAIN`，禁止自动重发，以免设备重复执行指令。

### 错误与日志

错误以 MCP 工具错误结果返回，包含错误码和具体原因。

| 错误码 | 含义 |
| --- | --- |
| `HOST_UNKNOWN` | 主机别名未登记 |
| `HOST_KEY_UNKNOWN`、`HOST_KEY_CHANGED` | 主机密钥未登记或与记录不符 |
| `AUTH_FAILED` | 认证失败或凭据不可用 |
| `DEPLOY_FAILED` | Worker 上传或启动失败，附失败阶段和远端标准错误 |
| `HANDSHAKE_FAILED` | 通道不透明、shell 输出干扰或协议版本不符 |
| `PORT_NOT_FOUND` | 远端没有该串口 |
| `PORT_BUSY` | 串口被本服务会话或外部程序占用 |
| `PERMISSION_DENIED` | 系统拒绝打开串口。Windows 错误 5 同时提示检查外部占用和权限 |
| `SESSION_NOT_FOUND` | 会话不存在或已释放 |
| `SESSION_BUSY` | 会话正在执行其他操作 |
| `SESSION_CLOSED` | 会话已断开，附断开原因 |
| `WRITE_TOO_LARGE` | 单次写入超过 64 KiB，或估算发送耗时超出调用预算，未写入 |
| `WRITE_UNCERTAIN` | 无法确认完整写入，会话转为 closed，禁止自动重发 |
| `LOG_FAILED` | 会话日志创建、写入、轮转或刷新失败，附具体原因和受影响的路径。作为 `serial_open` 的错误或会话关闭原因返回 |

服务运行日志只记录会话元数据、字节数和错误，不记录串口载荷、发送内容和凭据。串口收发内容由独立的会话日志保存。

## 5. 会话日志与 Agent 检索

### 文件与记录格式

本机服务在 `$XDG_STATE_HOME/com-forward/logs/` 下按主机、串口和会话分目录保存日志。`XDG_STATE_HOME` 未设置时使用 `~/.local/state`。主机别名和串口名编码为安全的单个路径分量，避免 Linux 设备名中的 `/` 改变目录层级。目录权限为 `0700`，文件权限为 `0600`。

每个会话的 `session.json` 保存主机别名、端口、串口参数、开始时间和记录模式。会话结束时补充结束时间及原因。活动日志固定为 `current.jsonl`，每行一个 JSON 对象。以下示例与前面的 `AT` 调用对应。

```jsonl
{"ts":"2026-12-16T02:30:05.100Z","seq":1,"dir":"tx","data":"AT\r\n"}
{"ts":"2026-12-16T02:30:05.106Z","seq":2,"dir":"rx","data":"AT\r\n"}
{"ts":"2026-12-16T02:30:05.118Z","seq":3,"dir":"rx","data":"OK\r\n"}
```

| 字段 | 含义 |
| --- | --- |
| `ts` | Worker 采集时间，RFC 3339 格式，UTC 毫秒精度。跨多次读取的记录取首个片段的时间，精度受远端时钟、系统调度和驱动影响 |
| `seq` | 从 1 递增的会话内记录序号，按写入日志的顺序分配，跨文件轮转连续。发送记录在收到写入确认后才写入日志，可能排在其引起的回显之后，判断收发先后以 `ts` 为准。MCP 游标按接收字节计数，与 `seq` 不可互换 |
| `dir` | `rx` 表示设备输出，`tx` 表示 Worker 确认已写入的字节，`ts` 取写入开始时间。未确认的请求不记为成功发送 |
| `data` | 收发内容，保留原始换行和连续重复记录。二进制记录附加 `"encoding":"base64"` |

`serial_open` 的 `log_mode` 决定整个会话的记录方式。

- `text`（默认）按换行组织接收数据，保留行尾字节。无换行的提示符或长行在累计 100 ms 或达到 64 KiB 时分段写入。跨帧 UTF-8 字符先拼接，无法无损解码的片段使用 Base64。发送数据按每次确认的写入记录。
- `binary` 按收发片段记录 Base64，保留原始字节。两种记录模式均独立于 MCP 读取时选择的 `utf8` 或 `hex`。
- `off` 禁止本次会话的收发内容落盘，`log_path` 返回 `null`。涉及密码、令牌或其他敏感指令时应从打开串口起使用此模式，覆盖设备延迟回显。实时收发和内存游标仍然可用。

### 写入、轮转与异常

- 使用有界队列异步批量写入。从本机收到首个待写片段起，分段和刷新共用 100 ms 的计时窗口。关闭会话时写完剩余记录并刷新，随后才报告关闭成功。进程异常退出时，尚未刷新的尾部数据可能丢失。
- 单文件上限 50 MiB，在完整记录之间轮转。依次归档为 `000001.jsonl`、`000002.jsonl` 等，并继续写入同一路径的 `current.jsonl`。会话内按文件名升序读取即可恢复写入顺序。
- 所有会话日志默认共用 1 GiB 容量，按结束时间从早到晚清理已结束的会话目录。保留活动会话，因此输出量大的长时间采集可能单独占满容量。
- 清理后空间仍不足、队列满或磁盘写入失败时，Worker 关闭串口，会话转为 `closed`，原因为 `LOG_FAILED`，`session.json` 标记记录不完整。读取仍可返回缓冲区数据及断开原因，后续写入返回 `SESSION_CLOSED` 及该原因。已发出但未确认的写入仍按 `WRITE_UNCERTAIN` 处理。

### Agent 如何检索

能访问服务所在文件系统的 Agent 可将 `log_path` 赋给 `LOG`，使用本机命令筛选，只将需要的结果带入上下文。检索不改变会话游标。跨文件检索时用 `rg --sort path` 按写入顺序输出，`000001.jsonl` 等归档文件排在 `current.jsonl` 之前；不排序时 ripgrep 并行搜索的输出顺序不固定。没有本机文件访问权的客户端仍可通过 MCP 读取内存缓冲区中的数据。

```bash
# 查看当前文件最近 20 条记录
tail -n 20 "$LOG"

# 在整个会话中检索异常及其前后各 3 条记录
rg --sort path -i -C 3 'error|panic|exception' "$(dirname "$LOG")" -g '*.jsonl' | head -n 60

# 统计整个会话中包含重试提示的记录数
rg -i --no-filename 'Retrying connection' "$(dirname "$LOG")" -g '*.jsonl' | wc -l

# 在当前文件末尾 200 条记录中，显示最近 30 条设备文本及时间
tail -n 200 "$LOG" | jq -r 'select(.dir == "rx" and .encoding != "base64") | [.ts, .data] | @tsv' | tail -n 30
```

## 6. 自动化测试与实机验收

### Linux 独立测试

默认检查无需 Windows PC、物理串口、SSH 服务器或真实凭据。服务的 `ssh` 和 `sftp` 程序路径可配置，测试时指向模拟程序。测试客户端连接本机真实 MCP 服务，模拟 SSH 程序接受与 OpenSSH 相同的参数，在本机启动 Linux Worker，并可按场景注入认证失败、shell 启动输出和断线。Worker 使用伪终端（PTY）模拟串口的双向字节流。

```mermaid
flowchart LR
    T[MCP 测试客户端] --> S[本机 MCP 服务]
    S <--> F[模拟 SSH 程序]
    F <--> W[Linux Worker]
    W <--> P[虚拟串口 PTY]
    P <--> D[模拟设备]
```

模拟设备使用虚构登录凭据，校验实际收到的字节和换行符，按测试场景主动输出日志、分段回复、延迟回复或断开连接。

| 层级 | 验证内容 |
| --- | --- |
| 单元测试 | 帧编解码和单帧上限、握手校验、十六进制转换、UTF-8 边界、换行符、环形缓冲区、游标、丢失字节数、多字符串匹配 |
| Worker 测试 | PTY 双向收发、分包、持续输出、标准输入关闭后退出、心跳超时退出、关闭后重新打开 |
| MCP 集成测试 | 工具发现、枚举、打开、发送并等待、跨片段匹配、历史读取、找回会话、关闭 |
| 并发与回收 | 同一端口竞争、同一会话并发调用、不同端口并行、空闲到期、断线后缓冲区仍可读取 |
| 连接复用 | 同主机并发建立只认证一次、控制套接字失效时开通道失败而不另建连接、单个通道失败不影响其他通道、主连接断开时仅关联会话关闭、通道数归零 10 分钟后执行退出、计时期间新开通道取消回收 |
| 计时边界 | 服务端用可控时钟模拟 50 秒等待期间心跳持续、写入确认耗时计入总预算、主连接空闲回收；Worker 是独立进程，测试启动时传入缩短的心跳超时，验证失联退出。测试不实际等待数十秒或数分钟 |
| 会话日志 | 在临时目录验证时间戳、分片、收发顺序、字节还原、滚动后路径稳定和序号连续、关闭刷新、容量清理、写入失败可见、关闭记录时凭据及回显均不落盘 |
| 失败路径 | 认证失败、askpass 拒绝非密码提示、主机密钥变化、部署失败、shell 输出导致握手失败、权限不足、超时、设备拔出、写入超限被拒绝、写入不确定时不重发、日志失败后会话关闭 |
| Windows 模拟测试 | 模拟 COM1、COM3、COM4 枚举结果，验证端口信息，以及上传路径和启动命令不包含用户名 |

Windows 模拟测试覆盖本机服务对 Windows 返回数据的处理。Windows 系统 API、SSH 通道透明性、远端 shell 和实际设备响应由独立实机验收验证。

### Windows 实机验收

实机测试需显式启动，目标为已登记的 Windows x64 主机。SSH 和 SFTP 已通过只读检查，COM4 为 WCH PCI Express 串口。实际收发仍需验证。

1. 通过 `serial_list` 确认能够发现 COM1、COM3 和 COM4，首次部署和握手成功。
2. 仅打开 COM4，使用 115200、8N1、无流控，指定 `log_mode: "off"` 并确认 `log_path` 为 `null`。
3. 从本次测试的受保护输入读取用户提供的登录指令，默认追加 CRLF，发送一次。
4. 收到设备回复即通过通信验收，无需匹配固定的 `OK`。超时或断线时报告结果，不自动重试。
5. 关闭会话，确认 Worker 退出，串口可重新打开并再次关闭。
6. 打开 COM4 后停止本机服务，确认远端 Worker 退出，重启服务后 COM4 可重新打开。

真实密码、登录指令及可能包含凭据的设备回显不得写入仓库、服务运行日志、会话日志或测试报告。

## 7. 编译速度与 CI

普通源码改动后，Linux 热缓存环境下的 `make check` 目标耗时为 **2 分钟以内**。提供通用命令，不绑定 CI 托管平台。

| 命令 | 用途 |
| --- | --- |
| `make check` | 执行格式检查、Clippy 和全部自动化测试，作为日常 CI 入口 |
| `make test` | 在 Linux 上运行全部自动化测试，含 Mock 和 PTY 集成测试 |
| `make build` | 构建本机开发版本 |
| `make package` | 构建 Linux 服务及 Windows、Linux Worker 发布包，需要 musl 目标和 MinGW-w64 链接器 |
| `make test-live` | 显式执行 Windows 实机验收，独立于日常检查 |

- 复用系统 OpenSSH，按需启用 `rmcp` 服务端功能。Worker 独立编译，修改本机服务无需重新编译远端程序。
- 开发和测试配置关闭调试符号，使用增量编译。提交 `Cargo.lock`，缓存 Cargo 依赖和构建产物，按平台、工具链和依赖版本区分缓存。
- 日常检查只构建 Linux 测试所需目标。Windows 交叉编译、musl 静态构建和 release 构建由打包命令执行。
- 分别记录首次构建、热缓存无改动检查和普通源码修改后的检查耗时。测量服务空闲时和打开串口后的内存占用，核实多个 Agent 接入时常驻服务数量保持为一个。

## 8. 实施顺序

1. 建立 Cargo Workspace、共享通信协议（含握手、心跳和采集时间）和 Mock 测试环境。
2. 实现 Worker，通过 PTY 验证串口收发、采集时间、心跳超时和资源释放。随即在隔离的 Windows 环境验证 SSH 双向字节透明性，见 [0010 阶段 B1](0010-verification.md)。
3. 实现 SSH 主连接、主机密钥与密码认证、按需部署、会话管理、接收缓冲区和本地会话日志。
4. 实现 MCP 工具、管理 CLI、管理接口和用户级服务安装。
5. 完成异常场景验证、编译与内存测量、跨平台打包和 COM4 实机验收。
