# 0009 会话日志、容量与恢复

[总设计](0002-architecture.md) · [会话状态](0004-session.md) · [文件根目录](0008-management.md)

## 1. 创建和文件契约

`off` 不创建会话目录、元数据、队列或临时载荷，log_path 为 null。运行日志同样禁止串口数据。text 和 binary 使用相同目录、配额和结束协议。

```text
$XDG_STATE_HOME/com-forward/logs/<host>/<port>/<UTC开始时间>_<session_id>/current.jsonl
```

host、port 分别按 UTF-8 字节编码，仅 ASCII 字母、数字、下划线和短横线原样保留，其他字节为大写 `%HH`，包括百分号和点。示例 `/dev/ttyUSB0` 变为 `%2Fdev%2FttyUSB0`。会话目录用 `20261216T023000Z_s_0123456789abcdef0123456789abcdef` 形式。检查文件系统单分量及路径上限，无法表示返回 LOG_FAILED。路径均在私有目录下按分量创建，拒绝符号链接、目录复用或覆盖已有文件。目录 0700，文件 0600。

在发送 Open 前创建目录、初始 session.json 与空 current.jsonl，并准备写队列。started_at 为本机进入日志创建时刻，opened_at 为会话实际发布时刻。打开失败且从未接收任何数据时仅删除本次新建的空会话资料；已经收到记录时按失败原因结束保存。元数据在同目录使用临时文件、同步和原子替换。活动示例为

```json
{
  "session_id":"s_0123456789abcdef0123456789abcdef",
  "host":"win-pc",
  "port":"COM4",
  "baud_rate":115200,
  "data_bits":8,
  "parity":"none",
  "stop_bits":1,
  "log_mode":"text",
  "started_at":"2026-12-16T02:30:00.000Z",
  "ended_at":null,
  "reason":null,
  "complete":false
}
```

结束时填写 ended_at 和 [Error 结构](0003-mcp.md) 的 reason，仅保留可公开的阶段和原因。complete 表示服务已把接收的 Rx 与已确认的 Tx 全部成功保存并完成收尾，无法证明设备没有漏发、串口驱动没有丢包或未知写入已执行。正常断线后收尾成功也可为 true。日志故障或进程异常恢复为 false。

### JSONL

每行一个 UTF-8 JSON 对象加 LF，JSON 内换行转义。ts 取 Worker 的 UTC 毫秒时间，seq 从 1 连续递增（跨轮转），dir 为 rx 或 tx，data 为字符串。来自 [人工控制台](0014-console.md) 的 tx 另带 `"by":"console"`，Agent 的写入不带该字段。文本省略 encoding，二进制记录使用标准带填充的 Base64（RFC 4648，无换行）。例如回显先于确认入队时可得到

```jsonl
{"ts":"2026-12-16T02:30:05.106Z","seq":1,"dir":"rx","data":"AT\r\n"}
{"ts":"2026-12-16T02:30:05.100Z","seq":2,"dir":"tx","data":"AT\r\n"}
{"ts":"2026-12-16T02:30:05.118Z","seq":3,"dir":"rx","data":"OK\r\n"}
{"ts":"2026-12-16T02:30:05.121Z","seq":4,"dir":"rx","data":"AP8=","encoding":"base64"}
```

seq 表示实际日志顺序。ts 可能相同、逆序或受时钟校正影响。按方向和 seq 拼接解码后的字节可还原该方向已记录的内容，不能将 seq 当作 MCP 接收偏移。

expect 和设备状态采集在开始和结束时各写一条 `dir:"mark"` 记录，只在 text、binary 模式写出，不含 data。字段为 op（expect 或 status）、call（调用的 call_id）、phase（begin 或 end）、rx_cursor（当时的接收尾位置）。expect 结束时附 ended_by 和 ok，以错误结束时附 error；设备状态每项一对，附 item，结束时附该项 status 或 error。mark 的 ts 为服务本机时间，与 Rx、Tx 的 Worker 时间来源不同，只按 seq 对齐。写 mark 前先刷出待拼接的 Rx 余段，使 mark 之前的记录都早于它。按 dir 过滤 rx、tx 的检索不受影响。

```jsonl
{"ts":"2026-12-18T03:00:00.010Z","seq":41,"dir":"mark","op":"expect","call":"x_0123456789abcdef0123456789abcdef","phase":"begin","rx_cursor":1000}
{"ts":"2026-12-18T03:00:00.192Z","seq":45,"dir":"mark","op":"expect","call":"x_0123456789abcdef0123456789abcdef","phase":"end","rx_cursor":1206,"ended_by":"exit_code","ok":true}
```

MCP 的 skipped_bytes 和 lost_bytes 只说明本次读取跳过或环中已覆盖的字节。两者都不改变日志内容。Worker 无法继续可靠投递时终止会话，记录可得的故障原因，禁止在日志里伪造缺失字节或把设备侧未知丢失量折算成游标。

## 2. 事件、分段和刷新

每个记录会话由一个串行日志任务消费 `{dir, worker_ts, received_at, bytes}`。received_at 为服务收帧时的单调时间。Rx 先进入环，再以不可变字节块投递。Written 校验通过才把原始 Write 字节和写开始时间组成 Tx。mark 事件与 Rx、Tx 进入同一队列，每条按 256 字节计入数据上限。日志队列每会话最多 1024 个事件且原始数据最多 1 MiB，任一达到上限且无法接纳新事件时立即报告 LOG_FAILED。停止信号与完成通知独立于数据队列，队列满不能阻塞心跳或故障处理。

| 模式 | Rx | Tx |
| --- | --- | --- |
| text | 以 LF 为行尾，保留 LF 和前面的 CR。独立 CR 保留在数据中。剩余无 LF 数据达到 65536 原始字节或时间窗结束即分段 | 每次完整确认写一条，包括行尾，不按换行拆分 |
| binary | 每个 Rx 一条 Base64 | 每次完整确认一条 Base64 |
| off | 仅实时缓冲 | 仅确认结果 |

1. 从第一条尚未刷新的事件 received_at 起设置 100 ms 截止。分段、编码、批量写入和 flush 共用这个窗口，后续事件不续期。积压到期立刻处理，不能等队列为空。满 64 KiB 的已编码批次提前写出。到期时即使没有新输入也完成余段和用户态缓冲刷新。磁盘阻塞可能使实际可见时间晚于调度目标。
2. text 先按字节跨帧拼接。每段 ts 取其第一个字节所属帧。64 KiB 边缘遇到未完成的合法 UTF-8 前缀时移至下段并保留原时间。时间窗或关闭时仍不完整的片段、含非法序列的片段整体 Base64，不替换字节。可无损解码的内容包括 NUL 由 JSON 转义。重复行不去重。
3. Tx 不与待拼接的 Rx 合并。按完整记录生成次序分配 seq，允许一个尚未成行的 Rx 晚于 Tx 写入。编码时限制批次和单条分配，最坏情形按 JSON 转义后大小核算磁盘空间。任何一步失败停止接收新事件，并通知会话终止。
4. finish 停止接纳，排空已接受事件，写出无换行尾段，flush 并 sync_data，最后提交带结束信息的元数据。正常关闭成功必须等到这一步。常规 100 ms flush 不保证断电持久化。并发 finish 共享同一完成结果。

## 3. 轮转与全局配额

- 单文件阈值为 52428800 字节。用已编码行长（含 LF）预判，刚好相等可以写入。跨越时先提交旧批次并同步、关闭 current.jsonl，按递增六位编号改名为 `000001.jsonl` 等，独占新建同路径 current.jsonl 后再写本条。不得覆盖旧归档或拆分单条。log_path 字符串稳定，持有旧文件描述符的读者需要重新打开。
- 一个进程级容量管理器维护各会话路径、活动标记、结束时间、计入大小和在途预留。总限额默认 1073741824 字节，由 [service.json](0008-management.md) 的 log_quota_mib 设置，服务启动时生效，管理 status 返回实际值。按受管 JSONL 的实际文件长度和元数据计费。每个 session.json 固定预留 8192 字节（含结束原因空间，限制序列化结果不超过该值），目录项及原子替换临时开销由文件系统承担。
- 开始会话及写每批前向管理器申请字节额度。串行执行 `已计入 + 已预留 + 本次申请` 的检查和预留，写完转为实际长度，失败以实际文件长度结算。并发写者不能重复使用最后一份空间。只对容量操作串行，其他会话的普通文件写入可独立进行。
- 若超过限额，按 ended_at、session_id 升序删除已完成收尾的会话目录，删除成功才扣减。仅限根目录下通过名称、元数据和所有权校验的受管目录。禁止清理活动或正在收尾的目录。已断开且已收尾的会话可被清理，即使保留内存环，返回的 log_path 也可能已失效。单个活动会话占满配额时结束请求额外空间的会话。
- 未授权文件、符号链接、损坏元数据及清理失败不得作为可回收空间。空间仍不足或 I/O 失败则给 LOG_FAILED，details.stage 取 create、queue、quota、write、rotate、flush、metadata、cleanup，附 path 与可公开系统原因。队列故障仍尝试排空先前成功投递的内容。底层写失败不得盲目重写可能部分完成的行。标记 complete=false，若磁盘连元数据都不能更新，保留初始未完成标记和运行诊断，报告两个失败。

## 4. 启动恢复与使用

单例锁获取后，按目录流式扫描受管元数据及文件长度重建索引，不读取整份 JSONL。已结束资料按 ended_at 恢复。尚无 ended_at 的旧会话填入本次发现时间，标记 SERVICE_INTERRUPTED 和 complete=false，不续写、不修剪可能残缺的尾行。归档已改名但 current 未重建也视作中断。元数据缺失、不可解析、目录归属异常或无法核算时保留现场并报告路径，禁止猜测归属后删除，索引无法安全建立则启动失败。

本机读取不续期、不移动游标。活动中轮转和清理可能与检索并发，需要稳定结果时应先正常关闭并及时取回文件。以下 LOG 使用 open 返回的非空路径。按 call_id 定位一次 expect 时，取 `select(.dir == "mark" and .call == "x_…")` 两条记录之间的 seq 范围。

设备状态快照不属于会话日志，保存在日志目录旁的 `snapshots/` 目录，不计入日志配额，自有上限为 64 MiB 和 1000 个文件，见 [0013 §5.4](0013-device-automation.md)。log_mode=off 的会话只在内存中保留快照。

```bash
tail -n 20 "$LOG"
rg --sort path -i -C 3 'error|panic|exception' "$(dirname "$LOG")" -g '*.jsonl' | head -n 60
tail -n 200 "$LOG" | jq -r 'select(.dir == "rx" and .encoding != "base64") | [.ts, .data] | @tsv' | tail -n 30
```

二进制检索应按归档名升序再读 current，逐行解析 data，无 encoding 时重编码 UTF-8，有 base64 时解码。遇到残缺行标出文件和行号。敏感交互必须在打开时选 off，调用方还需控制其自身的客户端历史和输出。
