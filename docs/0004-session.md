# 0004 会话、接收缓冲与调用时序

[总设计](0002-architecture.md) · [公开参数与结果](0003-mcp.md) · [帧定义](0005-protocol.md) · [日志](0009-logging.md)

## 1. 所有权与状态

Registry 的一把短锁保护两个索引。保留 `by_id: SessionId → Arc<Session>` 供查询，另设 `by_port: (alias, canonical_port) → reservation_id` 仲裁独占。预占 ID 即准备发布的随机会话 ID。释放时比较 ID，旧会话迟到的清理不能删除新持有者。计时器、通道事件都绑定具体实例。

```mermaid
stateDiagram-v2
    [*] --> Opening: 原子预占
    Opening --> Open: Opened 并发布
    Opening --> Released: 失败回收
    Open --> Closing: 显式关闭或空闲或停机
    Open --> Disconnected: 断线或日志失败
    Disconnected --> Ended: 通道与日志收尾完成
    Disconnected --> Closing: 请求释放
    Ended --> Closing: 显式关闭或空闲或停机
    Closing --> Released: 清理结算并移除
    Released --> [*]
```

| 内部状态 | 对外 state | 资源与操作 |
| --- | --- | --- |
| Opening | 列表不可见 | 预占端口。竞争者收到 PORT_BUSY，owner=opening |
| Open | open | 可读写和关闭。每次只允许一个前台操作 |
| Disconnected | closed | 断开原因已确定，接收环冻结，可读。通道和日志仍在收尾 |
| Ended | closed | 通道和日志已结束，仅保留元数据和环。可读或释放 |
| Closing | closed | 正在释放，拒绝新操作，返回 SESSION_BUSY。管理关闭可等待同一结果 |
| Released | 列表不可见 | by_id 已移除。后续调用返回 SESSION_NOT_FOUND |

- 先读登记、校验并规范化端口，在锁内检查并预占，随后在锁外依 [总时序](0002-architecture.md) 启动。发布时一次性设置 opened_at、last_call_at、空闲期限与 by_id。失败或取消必须结束已启动的 Worker 并收尾日志，再解除预占。
- 已发布会话断开时，服务回收本机 SSH 通道子进程后按 ID 解除 by_port 占用，保留旧 by_id 和接收环。网络失联时远端 Worker 可能仍在等心跳超时。新 Worker 必须重新独占打开，不能因为本地预占已解除就判定远端空闲。
- 每会话有单独的操作许可、时钟、环形缓冲、读位置、当前请求确认槽和一次性收尾任务。后台分发按通道顺序提交 Rx、Written、Fault 和 EOF。先处理已经完整解码的帧，再结算终止原因，禁止关闭通知抢先丢掉已读的确认。EOF 时结合 [主连接状态](0007-ssh.md) 区分主机与单通道故障。一次性收尾结果供所有关闭入口共享。
- 显式 close 正常结束原因是 USER_CLOSED。停止提交新指令，发送 Close，接收到 Closed 之前仍收尾部 Rx，待管道结束后冻结环，完成 finish，移除条目再返回成功。已断开只需等待现有收尾并释放。关闭失败返回具体错误及 `details.released` 布尔值。若调用到期清理未完成，条目保持 Closing，后台继续，结束后移除。
- 普通断开保留首个根因。日志收尾也失败时对外用 LOG_FAILED 并在 details 中保留此前的 cause。日志失败立即停止该会话继续采集，已经进入环的数据可读。读取 closed 不需要等待慢磁盘，后续列表反映最终原因。

### 并发、续期与取消

1. read、write、expect、带 session_id 的 status 和 close 按 ID 获取引用后立即 try_acquire，失败返回 SESSION_BUSY，details 给出正在进行的 operation 和 since。取得许可后再验证仍已发布且未释放。这些操作持有许可到结果提交，write 含等待全程、expect 含就绪检查到最后一步的全程不可插入其他调用。list 和不带 session_id 的 status 只取快照。
   expect 与设备状态采集的每次写入（就绪检查的行尾、命令、中断）都经同一 Pending 写入路径和确认槽，与 write 的发送时间估算、WRITE_UNCERTAIN 处理相同，任何一次写入都会清除会话的续等状态。规则见 [0013 §8](0013-device-automation.md)。
2. 通过校验并获准的操作在开始时更新 last_call_at 和单调活动时间。空闲任务根据 `last_activity + idle_timeout` 唤醒，取得同一许可并重新检查期限和 ID 后才释放。操作未结束则在归还许可时复检。不为拒绝、心跳、推送、列表、读取本地文件续期。closed 读取可续期。服务停机和 CLI 强制关闭由管理层发出取消信号，见 [0008](0008-management.md)。
3. 客户端取消被服务感知时，未提交的写入直接取消。已提交的写入由独立任务持有许可和确认槽，继续到确认、失败或原截止时间，不能随着 HTTP future 的 drop 丢失状态。取消未完成的等待不移动读位置。已提交读结果后响应丢失无法回滚，可显式传旧游标重读。打开成功但返回时客户端断开，可用 status 找回。expect 和设备状态采集被取消时不移动共享读位置、不保存续等状态、不更新快照标签。
4. 锁顺序为先取 Registry 引用并释放映射锁，再取得操作许可，再短暂锁会话数据。访问 by_port 用 ID 比较单独操作。持有环或状态锁时只做内存拷贝和原子状态修改。心跳、收帧、日志故障和断线通知不取操作许可。

### 人工控制台

[0014](0014-console.md) 的控制台附着不取操作许可，也不移动共享读位置。

- 控制台用私有游标按 `max(cursor, base)` 复制环中数据。落后超过环容量时报告丢失字节数，不为慢消费者缓存数据，也不阻塞 drive 循环。
- 人工输入进入独立的人工输入队列（容量 8 块，每块 1～4096 字节），与 Agent 写入队列（容量 1）分开，Agent 写入不会因人工队列已满而失败。drive 循环在没有在途写入时先取 Agent 队列，再取人工队列，两者共用唯一的在途写入槽和确认规则。人工输入的确认截止从出队时起算，为 5 秒加按波特率估算的发送时间。未确认时与 Agent 写入相同，按 WRITE_UNCERTAIN 终止通道。
- 仲裁状态与环共用短锁：附着数、接管者、最近人工输入时刻、未完成行的开始时刻、已确认的人工写入累计字节数。Agent 的每次写入在交给 drive 循环前检查，接管或正在输入时返回 CONSOLE_CONTROL，不清除续等状态。普通 close 另在有控制台附着时拒绝，管理关闭和停机不受限。
- 至少一个控制台附着时空闲任务不释放会话。最后一个控制台断开时活动时间设为断开时刻，按 idle_timeout 重新计时。人工输入不更新 last_call_at。

## 2. 原始字节环

以下为会话同步相关的核心字段。SessionCore 及其中的 RxRing 受同一短锁保护。公开快照读一次锁即可得到一致的状态和三个游标。

```rust
struct Session {
    id: SessionId,
    port_key: PortKey,
    operation: Semaphore,
    core: Mutex<SessionCore>,
    changed: watch::Sender<u64>,
}

struct SessionCore {
    phase: Phase,
    reason: Option<Error>,
    rx: RxRing,
    last_activity: Instant,
    last_call_at: UtcMillis,
    pending_write: Option<PendingWrite>,
}

struct RxRing {
    bytes: Box<[u8]>,
    base: u64,
    end: u64,
    position: u64,
    last_rx: Option<Instant>,
    revision: u64,
    // 按 Rx 帧的 (帧首游标, Worker 时间戳)，供 expect 的按行时间戳使用
    times: VecDeque<(u64, i64)>,
}
```

时间索引与字节同步淘汰，只保留覆盖 base 的那一项及之后的项，项数上限为 C / 256（至少 64），规则见 [0013 §4.5](0013-device-automation.md)。

以半开区间表示字节。初始 `base=end=position=0`。环容量 C 在打开时按串口参数确定，为 120 秒满速输出的字节数 `ceil(baud / (1 + data_bits + parity_bits + stop_bits)) × 120`，限制在 1048576～16777216 之间，依据见 [0002 §6](0002-architecture.md)。内存按实际接收量增长，不预先分配 C。每次追加 n 个字节写入模 C 的一个或两个连续区间，推进 `end += n`，设置 `base = max(0,end-C)`，更新 last_rx 单调时刻和 revision。position 可以落在 base 之前。保留 revision 变化通知，订阅后先检查状态，等待时比较版本，防止检查和休眠之间漏掉事件。

| 符号 | 一次读取中的定义 |
| --- | --- |
| r | read 指定的 cursor 或 position，write.wait 则固定为写前 end |
| s | 当前快照的 `max(r,base)` |
| e | 当前快照的 end，若 r 大于 e 则拒绝 |
| k | 此次实际返回的原始字节数，包括命中的末字节，不计编码后的长度 |
| 结果 | `cursor=s`、`next_cursor=s+k`、`lost_bytes=s-r`、`pending_bytes=e-s-k` |
| 带 wait 的写入 | 在写前同一快照保存 p=position 与 r=end，结果额外给出 `skipped_bytes=r-p` |
| 会话列表 | `base_cursor=base`、`read_cursor=position`、`end_cursor=end` |

将同一版本的字节、e、state 作为结果快照，提交后 position 设为 next_cursor，允许显式回看使位置后移或前移。pending_bytes 以该快照为准。等待期间发生覆盖时重新计算 s，丢弃依赖旧前缀的匹配状态，lost_bytes 从原始 r 计算。单次仅复制所需窗口及 UTF-8 边界所需的至多 3 个额外字节。

写前跳过区间为 `[p,r)`，本次覆盖区间为 `[r,s)`。需要回看时可由 `p=cursor-lost_bytes-skipped_bytes` 恢复旧读位置。回看时环仍可能覆盖数据。例：写前 p=3、r=10，确认时 base=12、end=17，读取剩余 5 字节。返回 cursor=12、skipped_bytes=7、lost_bytes=2、next_cursor=17、pending_bytes=0。

## 3. 读取与匹配

1. 记录当前截止时间，订阅 Rx 或关闭变化。对 `[s,min(e,s+max_bytes))` 的原始字节查找 until。选择**结束位置最早**的匹配，同一结束位置取输入数组靠前者。匹配末端包含在 data 中。对分帧追加复用流式匹配状态（例如逐模式 KMP），环回绕不重置。省略 until 不进行搜索。
2. 命中优先于满页、超时和断开。无命中且窗口已满时立即进入下述分页处理。解码后每个模式长度必须不超过 max_bytes，否则在任何读位置变化或写入前拒绝。
3. 无 until 且已有有效数据时，last_rx 距现在满 100 ms 即返回，历史数据满足静默条件则立即返回。无数据时等待到截止或断开。有 until 时静默不结束等待。closed、超时或 timeout_ms 为 0 均在检查现有匹配后立即返回可用部分，无命中时 matched 为 null。
4. 仍需等待时只等待 revision 改变、截止或适用的静默定时器。等待过程中只扫描新增字节。到达截止时取最终快照，不因处理分片反复延长截止时间。

### 分页和超时的返回边界

完整命中时直接返回到匹配末端。未命中时设窗口右端点 `w=min(e,s+max_bytes)`。当 w 小于 e 或会话仍能接收时，后面可能还有字节。

1. 有 until 且后面可能还有字节时，求窗口后缀中能作为任一模式**真前缀**的最长长度 h，无则为 0。可直接取各模式 KMP 状态的最大值。保留这 h 个字节，候选返回终点为 `w-h`。无 until 或已断开且读到最后一页时不保留模式前缀。
2. hex 按字节返回。utf8 还要检查原始窗口末尾的字符。若分页切在合法字符中间，或 open 时只收到合法字符的部分字节，取字符起点与上一步终点的较小值。模式前缀与字符前缀可能重叠，不重复扣减。已确定非法或流结束时残缺的序列按 Rust `from_utf8_lossy` 替换。显式游标落在续字节时也按无效开头处理。
3. 未返回的字节计入 pending_bytes。因为 h 严格小于模式长度，且 utf8 窗口至少 4 字节，满页时 next_cursor 必定前进。超时或显式 0 时若全是前缀，可以返回空串和原游标。继续等待时传相同 until、编码和 next_cursor。服务仅在有变化或截止时再次计算，不能因保留字节立即循环。若只想读取已有内容，省略 until，残缺 UTF-8 可用 hex 取回。
4. 静默条件满足但只有不完整 UTF-8 字符时，继续等待变化或截止。已断开且 w=e 时返回全部余量，禁止永久保留无法完成的前缀。

### 断言示例

| 输入与事件 | 应返回 |
| --- | --- |
| 测试容量 8，已收 ASCII `0123456789AB`，r=1，max_bytes=4 | `4567`，lost=3，next=8，pending=4 |
| 分片 `A\r`、`\nOK!`，until 为 `["OK","K"]` | `A\r\nOK`，matched=OK，next=5，pending=1 |
| `abc中Z`，r=0，utf8，max_bytes=4 | `abc`，next=3，pending=4。下一页为 `中Z` |
| hex 数据 `ff0001`，until 为 `["00 01"]` | matched 保留 `00 01`，next=3 |
| 只收到 `e4 b8` 即超时，随后收到 `ad` | 首次 utf8 不消耗，续读得到 `中`，共消耗 3 字节 |
| `abcdeLogin:`，max_bytes=8，until 为 `["Login:"]` | 第一页只给 `abcde`，next=5，pending=6。续读命中 `Login:`，next=11 |
| 只收到 `log`，until 为 `["login:"]`，超时 | data 为空，next=0，pending=3。收到 `in:` 后续读命中。若先断开则读出 `log` |
| `abc中`，max_bytes=4，until 为 `["c中"]` | 第一页返回 `ab`，next=2。续读命中 `c中`，next=6 |
| max_bytes=4，until 为 `["login:"]` | INVALID_ARGUMENT，位置不动。write.wait 同样拒绝，发送帧数为 0 |

## 4. 写入、确认与预算

read 和 write 的硬截止 `D = 入口单调时间 + 50 s`。read 的实际截止为 D 与入口时间加 timeout_ms 的较早者。list、open、close 也以入口后 50 秒为上限，逐层扣减，超时按阶段报错。接收等待正常届满不报 OPERATION_TIMEOUT。

1. 完成编码与校验，令 N 为追加行尾后的长度。使用宽整数向上取整计算 `estimated_ms = ceil(N × (1 + data_bits + parity_bits + stop_bits) × 1000 / baud_rate)`，none 时 parity_bits=0，否则为 1。比较前取剩余完整毫秒数。若 N 超过 65536 或估算超过剩余时间则返回 WRITE_TOO_LARGE，不发帧。例如 8N1、9600 波特、48001 字节需 50002 ms，必拒绝。
2. 确认会话 open，并在将 Write 交给通道唯一写任务前保存 position 和 end。使用请求 ID 和一次性确认槽。未交给写任务就失败可确定未写。交付后即使只写了部分管道也按可能已发处理。禁止重试整帧。r 只能隔离已经进入本机环的历史数据，设备主动输出和在途数据仍可能被匹配。
3. 完整 Written 必须与 ID、N 一致。按 Worker 给出的写开始时间投递 Tx。无 wait 不改 position。有 wait 时以 `min(D,确认时刻+wait.timeout_ms)` 为截止从 r 读取，确认前到达的 Rx 同样参与匹配，剩余时间为零仍检查现有数据。先前未读字节可通过显式游标回看。
4. 确认槽与超时、断开在同一状态转换中结算一次。D 前已完整接收并验证的确认有效。若超时、短写失败、强制关闭或协议异常导致没有完整确认，返回 WRITE_UNCERTAIN，终止该通道并禁止再次写入。已知下界放在 accepted_bytes，不将部分发送记为完整 Tx。迟到的确认不可用于下一次调用。
5. 已确认后发生断开，带 wait 的结果照常给出缓冲和 closed 原因。若写入已确认但 Tx 投递日志失败，无 wait 返回 LOG_FAILED 并带 `written_bytes=N`，有 wait 返回 closed 及 LOG_FAILED。后续异步磁盘错误通过会话状态呈现。已经确定成功的发送不降为 WRITE_UNCERTAIN。

测试同时覆盖 Worker 先发回显再确认、确认消耗 49 秒后只等 1 秒、超时后迟到确认、客户端取消与强制关闭竞争、旧会话释放不误删新端口。
