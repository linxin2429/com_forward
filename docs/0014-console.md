# 0014 人工控制台：与 Agent 共用串口

[总设计](0002-architecture.md) · [MCP 接口](0003-mcp.md) · [会话与收发](0004-session.md) · [管理接口](0008-management.md) · [日志](0009-logging.md)

Agent 用 `open` 打开 Windows 串口后，Worker 独占该 COM 口，用户原有的 PuTTY、MobaXterm 等终端无法再打开它，看不到设备输出，也不能输入命令。本设计不在远端共享物理串口，而是让人也通过本机服务访问同一会话：`com-forward console` 附着到会话，实时显示收发并转发键盘输入。Agent 和人共用一个会话、一个 Worker、一个串口句柄。

七个 MCP 工具的参数不变。新增错误码 `CONSOLE_CONTROL`，结果和会话信息增加可省略字段，见 §5。

## 1. 方案选择

| 方案 | 结论 | 原因 |
| --- | --- | --- |
| **服务端多路复用，本机 `console` 附着（采用）** | 采用 | 服务已经持有全部收发，只需增加观察游标和第二个输入来源。不改 Worker、协议和远端环境，日志、写入确认和游标规则可以复用 |
| Windows 虚拟串口对（com0com 等） | 否决 | 需要在远端安装内核驱动、管理员权限和常驻配置，违背“远端无常驻、无监听”的边界 |
| Worker 在远端开放 TCP 或命名管道 | 否决 | 远端新增监听端口，扩大信任边界，仍需解决与 Agent 写入的仲裁 |
| 浏览器控制台（复用 17836 端口） | 暂缓 | 入口只接受 Bearer 头，不接受 Cookie 和查询参数令牌。浏览器认证和终端渲染可在本方案的会话层能力上另行迭代 |

用户在哪台机器前都通过运行服务的 Linux 主机查看：

| 用户位置 | 用法 |
| --- | --- |
| 运行服务的 Linux 主机 | 另开终端运行 `com-forward console` |
| Windows 主机或其他电脑 | `ssh -t <Linux 主机> com-forward console …`，Windows 10/11 自带 OpenSSH 客户端 |
| 想用 MobaXterm、SecureCRT、PuTTY | Linux 上 `com-forward console … --listen 127.0.0.1:7001`，Windows 上 `ssh -L 7001:127.0.0.1:7001 <Linux 主机>`，终端软件以 Raw 模式连接 `127.0.0.1:7001` |

## 2. 总览

```mermaid
flowchart LR
    Agent["MCP 客户端"] -->|read / write / expect| Session
    Human["com-forward console"] -->|console.sock| Hub["控制台连接"]
    Hub -->|私有游标读环| Session
    Hub -->|人工输入| Session
    subgraph Service["本机用户服务"]
        Session["Session：环、共享读位置、仲裁状态"]
        Session --> Drive["drive 循环：一次一个 Write"]
        Drive -->|确认后广播 Tx| Hub
        Drive --> Logs["日志"]
    end
    Drive <-->|现有通道| Worker["远端 Worker"]
    Worker <--> COM["COM 口"]
```

- 控制台只读接收环，使用自己的游标，**不移动共享读位置**，对 Agent 的读取结果没有影响。
- 人工输入与 Agent 写入进入同一个 drive 循环，仍遵守“一个通道只有一个 Write 在途”。写入确认、未确认即终止通道、日志等规则与 Agent 写入相同。
- 仲裁状态由服务保存：附着数、接管者、人工输入时刻。Agent 被拒时不发送任何字节。

## 3. 会话层

### 3.1 观察游标

`Attachment::peek(from, max)` 在会话短锁内复制 `[max(from, base), …)` 的至多 max 字节，返回实际起点和接收尾，不修改共享读位置，不参与 until 匹配。每个控制台连接维护私有游标，订阅环的变化通知后循环复制，每帧至多 16 KiB。

- 慢消费者不阻塞 drive 循环，服务也不为它缓存数据。落后超过环容量时，起点大于游标，连接发送 lost 通知后继续。
- 附着起点：`tail`（默认，最近 4 KiB 中第一个换行之后；窗口从环起点开始时取环起点）、`base`（环内全部历史）、`end`（只看新数据）。先订阅变化再计算起点，不漏掉其间的数据。

### 3.2 事件广播

Session 有一个容量 64 的广播通道，推送三类事件。接收方落后得到 Lagged，连接发送 lagged 通知，不影响串口收发。

| 事件 | 时机 | 内容 |
| --- | --- | --- |
| Tx | drive 循环收到 Written 并写入日志后 | 来源（Agent 或控制台序号）、实际字节数、前 1024 字节 |
| Control | 附着、断开、接管、释放 | 当前接管者、附着数 |
| Blocked | Agent 写入或关闭被仲裁拒绝 | 操作名、原因 |

### 3.3 输入来源与写入路径

Agent 写入队列 `commands` 容量为 1，并持有操作许可。人工输入另用 `inputs` 队列，容量 8 块，每块 1～4096 字节，不占许可。两条队列分开，人工队列排满时 Agent 写入不会被误报为通道故障。

- drive 循环在没有在途写入时先取 Agent 队列，再取人工队列，两者都生成 `Message::Write`，共用唯一的在途写入槽。
- 人工输入的确认截止在出队时计算，为 5 秒加按波特率估算的发送时间，排队时间不占确认时间。
- 人工输入队列满时，连接的读取任务停止读套接字，背压传回 CLI，不丢弃按键。
- 未得到完整确认时与 Agent 写入相同：终止通道，会话转为 closed，排队中的输入以 SESSION_CLOSED 拒绝。
- 连接主循环持有每块输入的确认结果。会话结束时先报告未确认或被拒的输入，再发送结束帧。
- 日志中的人工 Tx 记录带 `"by":"console"`。

### 3.4 仲裁

仲裁字段与环共用会话短锁：附着数、下一个控制台序号、接管者、最近人工输入时刻、未完成行的开始时刻、已确认的人工写入累计字节数。

人工输入提交时（入队前）即更新输入状态，Agent 的下一次写入立即看到：`last_input = now`；块的末字节为 CR、LF、0x03（Ctrl-C）或 0x04（Ctrl-D）时清空未完成行，否则在其为空时记为 now。

| 状态 | Agent 写入（write、expect、status 的每一步） | Agent read | Agent close | 人工输入 |
| --- | --- | --- | --- | --- |
| 无控制台 | 原行为 | 原行为 | 原行为 | — |
| 已附着、空闲 | 允许 | 允许 | `CONSOLE_CONTROL`，cause=attached | 允许 |
| 正在输入：3 秒内有输入，或 30 秒内有未完成的行 | `CONSOLE_CONTROL`，cause=typing，给 retry_after_ms | 允许 | 同左 | 允许 |
| 某控制台接管 | `CONSOLE_CONTROL`，cause=takeover | 允许 | `CONSOLE_CONTROL`，cause=takeover | 仅接管者可输入，其他控制台被拒 |

- 检查在共享写入入口 `Session::submit` 中、交给 drive 循环前完成，被拒时发送帧数为 0，也不清除 expect 的续等状态。expect 中途被拒时，错误另给 call_id、step 和已完成步骤。
- Agent 写入已通过检查后，人工在其等待期间输入的字节照常发送，人优先。调用结果附带 `console_tx_bytes`，为调用期间确认的人工写入字节数。
- 接管与控制台连接绑定，连接关闭（包括进程被杀）时立即释放，不跨服务重启保留。同一会话同时只有一个接管者。
- 管理 CLI 的 `session close` 和服务停机不受仲裁限制，控制台收到结束原因。

### 3.5 空闲与关闭

- 至少一个控制台附着时空闲任务不释放会话。最后一个控制台断开时活动时间设为断开时刻，按 idle_timeout_min 重新计时。人工输入不更新 last_call_at。
- drive 循环结束后，控制台先读完环中剩余数据，再收到结束原因。会话被释放后连接关闭。

## 4. 控制台通道与 CLI

### 4.1 本机套接字

服务取得 `service.lock` 后、绑定 HTTP 端口前创建 `$XDG_RUNTIME_DIR/com-forward/console.sock`，权限 0600。启动时只删除同名旧套接字，路径被普通文件或符号链接占用时启动失败。接受连接后核对对端 uid 等于服务 uid，不符立即关闭。同 uid 本就能读取 Token 文件，所以信任范围与 Bearer 令牌一致。全服务最多同时 8 个控制台连接，超出时以 RESOURCE_LIMIT 结束。停机时停止接受新连接，服务退出前删除套接字。

不复用 HTTP：入口中间件把正文读满后再分派，管理 CLI 是一次性的阻塞 HTTP 客户端，WebSocket 需要新依赖并绕过入口检查。

### 4.2 帧格式

帧为 `kind: u8 | len: u32 BE | payload`，payload 至多 65536 字节，超限、截断或未知 kind 时关闭连接。JSON 载荷拒绝未知字段。

| 方向 | kind | 载荷 |
| --- | --- | --- |
| C→S | 0x01 Hello | `{version:1, session_id?, open?, from?, read_only?}`。open 与 `open` 工具参数相同，不能与 session_id 同时给出。两者都省略时恰有一个 open 会话则附着，否则以 INVALID_ARGUMENT 结束并在 details.sessions 列出会话 |
| C→S | 0x02 Input | 原始字节，1～4096 |
| C→S | 0x03 Control | `{op:"takeover"\|"release"\|"read_only"\|"writable"}` |
| S→C | 0x81 Ready | `{console, existing, cursor, idle_timeout_min, session}`，session 为 SessionInfo |
| S→C | 0x82 Rx | 8 字节起点游标（大端）加原始字节 |
| S→C | 0x83 Tx | `{by:"agent"\|"console", console?, total, self, head}`，head 为前 1024 字节的 hex |
| S→C | 0x84 Notice | kind 为 lost、lagged、control、blocked、mode、rejected，见下 |
| S→C | 0x85 End | 结束原因，Error 结构；Hello 失败时为失败原因 |

Notice：lost 给 bytes；lagged 给 events；control 给 takeover、consoles、self；blocked 给 op、cause；mode 给 read_only；rejected 给 error（本连接的输入或控制请求被拒，包括 CONSOLE_READ_ONLY、CONSOLE_CONTROL、WRITE_UNCERTAIN、SESSION_CLOSED）。

`open` 使用与 open 工具相同的校验和 Registry 路径。端口已有会话时直接附着并返回 `existing:true`，忽略本次的串口参数。端口处于预占时返回 PORT_BUSY。控制台打开的会话与 MCP 打开的会话相同，Agent 用 status 可以找到。

### 4.3 CLI

```text
com-forward console [SESSION_ID]
                    [--host H --port P [--baud-rate N] [--data-bits N] [--parity none|odd|even]
                                       [--stop-bits N] [--idle-timeout-min N] [--log-mode text|binary|off]]
                    [--read-only] [--from tail|base|end] [--show-tx]
                    [--enter cr|lf|crlf] [--escape ^]] [--listen 127.0.0.1:PORT]
```

- 设备数据原样写到标准输出，服务提示以 `[com-forward] …` 写到标准错误，终端支持时着色。附着横幅显示会话、主机、端口、波特率、控制台序号和转义键；附着到已有会话时另给打开者、用途记录和最近的操作与时间；本控制台打开端口、记录日志、只读或已被接管时另行说明。
- 标准输入是终端时进入 raw 模式，Ctrl-C 作为 0x03 发给设备。正常退出、SIGTERM、SIGHUP、SIGINT、SIGQUIT 和 panic 时恢复终端设置。标准输入不是终端且未用 `--listen` 时只读，不读取标准输入，可用于 `| tee`。
- Enter 默认发送 CR。设备负责回显，CLI 不做本地回显。
- 转义键默认 Ctrl-]，之后按：`q` 或 `.` 断开附着，`t` 接管或释放，`w` 切换只读，`x` 切换显示发送内容，再按一次转义键发送它本身，其他键显示帮助。按下转义键时先发出之前缓冲的输入，保证与控制命令的先后顺序。
- 默认对其他来源的写入显示一行字节数，`--show-tx` 或 `x` 时显示前 1024 字节的转义形式。本控制台自己的写入不提示。
- 退出码：0 为用户断开，1 为连接或附着失败，2 为需要指定会话，3 为会话结束。用户断开后提示会话仍在运行、空闲释放时间和立即释放的命令。

### 4.4 GUI 终端桥接

`--listen` 由 CLI 进程（不是服务）监听，只接受回环地址，只接受一个 TCP 连接，随后关闭监听。设备数据和提示都写入该连接，提示同时写到标准错误；转义键在 TCP 输入中处理。连接关闭视为用户断开。回环端口对本机所有用户可见，启动时打印该风险。

## 5. 对外接口增量

| 位置 | 增加内容 |
| --- | --- |
| 错误码 | `CONSOLE_CONTROL`：人工控制台阻止了写入或关闭，未发送任何数据。details 含 cause（takeover、typing、attached），typing 时含 retry_after_ms |
| read、write、带 session_id 的 expect 和 status 的成功结果 | `console_tx_bytes`，调用期间确认的人工写入字节数，为 0 时省略 |
| SessionInfo | `consoles`（附着数，为 0 时省略），`control:"takeover"`（仅接管时出现） |
| 工具描述与 instructions | write、close 的描述提到 CONSOLE_CONTROL；instructions 第 6 条说明 typing 可稍后重试，takeover 和 attached 需询问用户 |
| 日志 JSONL | 人工 Tx 记录增加 `"by":"console"` |
| CLI 与运行目录 | `com-forward console`，`$XDG_RUNTIME_DIR/com-forward/console.sock` |

## 6. 验收

默认检查使用模拟 Worker 和真实 Unix 套接字，不连接设备。

| 编号 | 场景 | 应观察到 | 测试 |
| --- | --- | --- | --- |
| T1 | 控制台从 base 附着后 Agent 读取 | Agent 结果的 cursor、lost_bytes 与无控制台时相同，read_cursor 不受控制台影响，SessionInfo 显示 consoles | `shared_input_and_arbitration` |
| T2 | 人工输入 `ls\r`，另一个控制台旁观 | 一个 Write 帧；旁观者收到 Tx（by=console、self=false）；日志 tx 记录带 by=console，Agent 的不带 | 同上 |
| T3 | 人工刚输入完一行、输入半行后静默 3 秒、Agent 等待期间人工输入、控制台附着时普通关闭 | 前两者 CONSOLE_CONTROL typing 且帧数不变，半行时 retry_after_ms 超过 20 秒；控制台收到 blocked；等待结果 console_tx_bytes=4；关闭为 attached，断开后可关闭 | 同上 |
| T4 | 一个控制台接管，另一个也请求接管并输入；Agent 写入、expect、关闭、读取；接管者断开；切换只读 | 第二个接管和输入被拒；Agent 三种操作为 takeover 且帧数为 0，读取正常，status 显示 control；断开后接管解除，Agent 写入恢复；只读时输入以 CONSOLE_READ_ONLY 拒绝 | `takeover_and_read_only` |
| T5 | 无会话时不指定目标；版本错误；控制台打开端口；再次打开同端口；不指定目标；Agent 打开同端口；管理关闭 | 列出空会话表；version 字段错误；existing 依次为 false、true，第三个附着同一会话；Agent 得到 PORT_BUSY 和该会话 ID；三个控制台都收到 USER_CLOSED。套接字 0600，路径被普通文件占用时绑定失败且文件保留 | `open_attach_and_end` |
| T6 | Worker 不确认写入，控制台连续输入 9 块，3 秒后 Agent 写入 | Agent 写入不报 WORKER_EXITED，以 SESSION_CLOSED 结束；控制台收到 WRITE_UNCERTAIN 后再收到结束原因，与 Agent 看到的原因相同；只发出一个 Write | `unconfirmed_input_and_queue` |
| T7 | 空闲 1 分钟的会话附着控制台 80 秒，断开后再推进 | 附着期间不释放；断开后 50 秒仍在，60 秒释放 | `attached_console_suspends_idle` |
| T8 | 转义命令、Enter 映射、只读丢弃、帧接收到结束 | 输入与控制命令顺序正确，q 之后的字节不发送；只读时只发控制命令；Rx 原样输出，结束帧退出码 3，未收到结束即断开为 1 | `terminal::tests` |

伪终端冒烟（`console_e2e_server` 忽略测试加 Python pty 驱动，不在默认检查中）覆盖 raw 模式、输入与回显、接管提示、Ctrl-C 转发、转义 q 退出、SIGTERM 退出码 143、终端设置恢复、只读管道观察者，以及 `--listen` 的回环限制、单连接和 TCP 内转义。

未自动化：控制台落后超过环容量时的 lost 通知（最小环 1 MiB，模拟 Worker 输出速度下需要数分钟）；其他 uid 连接被拒（需要第二个用户）。

实机验收（需授权的 Windows 主机和 COM 口）：Agent 打开 COM 口并执行带 wait 的命令时，用户在控制台中看到同一输出并能输入；接管后 Agent 收到 CONSOLE_CONTROL；释放后 Agent 继续。

2026-12-18 在 win-pc 的 COM4（115200，设备停在 `TP-LINK login:`，只发送回车）上验收，服务为本分支 `make package` 产物，Worker 为同包的 Windows 版本：

| 场景 | 结果 |
| --- | --- |
| 控制台空闲时 Agent 带 wait 写入 | 匹配 `login:`，console_tx_bytes 为 0，控制台实时看到同一输出 |
| 控制台刚输入回车后 Agent 写入 | CONSOLE_CONTROL typing，retry_after_ms 约 2.7 秒；回车到达设备 |
| Agent 等待期间控制台输入 | 结果 console_tx_bytes=1 |
| 接管后 Agent 写入、关闭；status 总览 | 写入和关闭为 CONSOLE_CONTROL takeover，控制台提示被拒；总览显示 consoles 与 control=takeover |
| 释放并静默 3 秒后 Agent 写入 | 成功 |
| 控制台附着时 Agent 关闭；管理关闭 | 关闭为 attached；管理关闭后只读观察者退出码 3 |
| 转义 q 断开 | 退出码 0，终端设置还原；日志中控制台的 tx 记录带 by=console |

控制台在服务所在主机的伪终端中直接运行，未经 `ssh -t` 远程登录。`ssh -t` 只多了一层终端转发，控制台进程和数据路径相同。

## 7. 与 0013 设备自动化的关系

[0013](0013-device-automation.md) 的 expect 和设备状态采集经同一写入入口 `Session::submit`，每一步写入（就绪检查的行尾、命令、中断）都经过 §3.4 的仲裁，结果同样带 console_tx_bytes。expect 后台等待期间持有操作许可，控制台仍可附着查看输出。
