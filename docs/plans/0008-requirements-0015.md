# 0015 需求第一批：时间戳、用途标注、旁观等待、设备清单、命中应答

需求见 [0015 后续需求清单](../0015-requirements.md)。本批按 REQ-11、REQ-10、REQ-06、REQ-03、REQ-01 的顺序实现，每个需求一个提交。

基线为 main 347abd5（含 0014 人工控制台），分支 `feat/req-0015`，工作树 `.worktree/req-0015`。

## 目标与边界

- 交付五项需求的服务端实现、MCP 参数与结果字段、CLI 入口、插件 skill 和设计文档同步。
- 工具仍为七个，新能力全部作为已有工具的参数；只给人用的设备清单管理放在 CLI `device` 管理命令。
- 只有 REQ-03 改协议：`Ports` 增加端口元数据，协议版本升为 2。其余需求不改 Worker 和协议。
- 不做 REQ-04 行视图，因此 REQ-11 中 `read view=lines` 的时间戳不在本批。不做 REQ-09，REQ-01 的应答暂不受拦截规则约束，设备清单不含 `agent_access`。

## 决策

### REQ-11 按行时间戳

- 接收环维护按 Rx 帧的时间索引 `(帧首游标, Worker 时间戳)`，相邻帧时间戳相同只保留前一项。与接收环同步淘汰；项数上限为环容量 / 16 / 16 字节（至少 64 项），超出时淘汰最早项，对应行显示 `[+?]`。
- 行的时间取该视图行首字节（含其前的转义序列）所在帧的时间戳。扫描只在启用时间戳时复制本段索引，未启用时不增加开销。
- expect 参数 `timestamps:true`。带命令时每步以该步命令 Written 的时间戳为零点；只等待时以调用开始的时刻为零点，按最近一帧的“Worker 时间减本机收到时间”换算到 Worker 时钟，尚未收到过数据时取第一行的时间。之前已到达的未读数据可能为负值。continue 和 interrupt 沿用原调用的设置，不接受该参数。
- 前缀只加在 output、output_head 上，不参与匹配。结果给 `time_source:"worker"`，有无法确定时间的行时给 `timestamps_unknown`（行数）。

### REQ-10 会话用途标注

- open 增加 `purpose`（1～200 字符单行）与 `attach`。会话保存用途记录（至多 4 条，超出淘汰最早的追加项，首条保留）和 `opened_by`。
- `opened_by` 只取 MCP 请求 `_meta` 中的 clientInfo（rmcp 无状态模式下 tools/call 没有握手信息）；CLI 工具命令在 `_meta` 中带上自身 clientInfo，记为 `cli`；控制台打开记为 `console`。取不到时省略。
- `attach:true` 且端口已有本服务的会话时返回现有会话，结果带 `attached:true`，串口参数、log_mode、profile 以现有会话为准，传入的 purpose 追加到用途记录。端口不在本服务时按普通 open 处理。
- status 会话信息、PORT_BUSY（owner=service）、SESSION_BUSY 的 details 与控制台横幅展示 purpose、opened_by、last_operation、last_call_at。

### REQ-06 旁观等待

- expect 参数 `observe:true` 与 `from`（`now` 默认、`unread` 或游标数值）。不取操作许可、不移动共享读位置、不使命令续等失效、不发送任何字节。
- 规则为 until、expect、reject 和 profile alerts；提示符和续行不结束旁观，结束条件只有 until、告警、超时和断开。
- 超时保存旁观状态，`{observe:true, continue:"<call_id>"}` 从私有游标续等。旁观状态与命令续等分开保存，每会话至多 8 份，10 分钟未使用即回收，第 9 份返回 RESOURCE_LIMIT。
- 旁观调用续期空闲计时；status 会话信息在有进行中的旁观调用时给出 `observers`。
- CLI 参数 `--from` 同时接受字符串与数字，CLI 增加“文本或数字”参数类型。

### REQ-03 设备清单

- 协议 v2：`Ports` 每项在 port、description 之后增加 USB 元数据与链接名。Worker 按摘要部署，服务与 Worker 版本严格相等，新旧组合在握手时以 HANDSHAKE_FAILED 拒绝。
- Linux 从 sysfs 取 USB 的 vid、pid、serial、manufacturer、product、interface，并扫描 `/dev/serial/by-id`、`/dev/serial/by-path`。Windows 由 serialport 的 SetupAPI 枚举取 vid、pid、serial、interface 与位置（`usbportinfo-location`），产品名去掉随 COM 号变化的 `(COMn)` 后缀，系统生成的含 `&` 的实例序号不作为序列号。设备实例 ID 第一版不提供，位置路径已覆盖其用途。
- `devices.json` 与 hosts.json、bindings.json 相同的权限、锁与原子替换。match 的各项同时满足才算匹配；只按 `port` 匹配时登记给出警告；USB 匹配没有序列号时提示换口失效。
- open `device` 与 host、port 互斥：未登记返回 DEVICE_UNKNOWN，主机已删除或目标标识变化（stale）同样拒绝；无匹配 DEVICE_NOT_FOUND、多个匹配 DEVICE_AMBIGUOUS，details 给出候选端口及元数据，均不打开端口。调用方显式参数优先于设备默认参数，设备 profile 优先于端口绑定。
- `device resolve` 经本机服务的 list 工具枚举，不在 CLI 里直连 SSH。`device import-bindings` 为每条绑定生成按端口名匹配的设备，不删除原绑定。

### REQ-01 命中应答

- expect 参数 `respond:[{when, send, encoding?, line_ending?, times?}]`，1～4 条，when 计入单次调用 32 条规则上限。触发次数在整个调用（含命令列表各步与 continue）内累计。
- 只有含本次调用开始之后收到的字节的行和尾行可以触发；尾行须经 settle 稳定期。命中后由调用内的扫描循环立即经共享写入路径发送，发送在两次写入之间进行，不与命令或就绪检查的写入同时在途。
- when 含 password、passwd、passphrase、login、username、密码、口令等提示词时拒绝。正则另查能否命中典型提示（`Password:`、`login:` 等）；子串另查是否为典型提示中 3 个字符以上的片段、字面文本是否命中内置或 profile 的 login、password 状态模式。命中返回 INVALID_ARGUMENT（field=`respond[i].when`），不发送任何字节。这是启发式检查，正则写法可能绕过。最初对子串也按“规则能否命中典型提示”检查，会误拒 `a`、`Enter` 这类短子串，改为片段检查。
- 每行只在首次命中时应答（尾行触发后，该行结束成完整行不再触发）；同一行同时命中 until 时以 until 结束。就绪检查和 interrupt 期间不应答。
- 结果 `responses:[{when, at_ms, bytes}]`；日志记 Tx 与 `op:"respond"` 的 mark。写入未确认时 WRITE_UNCERTAIN 的 details.step 为 `respond`。

## 阶段与验收

- [x] REQ-11：时间索引（同步淘汰、内存上限）、行首游标、expect 参数与结果字段、0003/0004/0013 与 skill。`rx::time_index`、`expect::line_positions_and_timestamps`、`line_timestamps`（已知间隔、跨帧、断言一致、只等待零点、continue 拒绝参数）通过。
- [x] REQ-10：purpose、attach、opened_by（请求 `_meta` 的 clientInfo，CLI 工具命令在 `_meta` 中携带），PORT_BUSY、SESSION_BUSY、status 的 last_operation 与用途，控制台横幅，0003/0014 与 skill。`purpose_and_attach`（PORT_BUSY 详情、attach 两条记录、4 条上限、非法用途、SESSION_BUSY、CLI 记为 cli、不传时省略）与 `owner_banner` 通过。Claude Code、Codex 是否在 tools/call 的 `_meta` 中携带 clientInfo 未实测，不携带时没有 opened_by。
- [x] REQ-06：observe、from、续等状态上限与回收、observers、next 与后台循环，CLI 文本或数字参数，0003/0013 §4.6 与 skill。schema 新增约 370 字节。`observe_without_session`（A 旁观时 B 的 expect、read 与 continue 不受影响且共享读位置只受 B 影响、observers、不发送、续等与误用 continue 的提示、from unread/游标、参数互斥、覆盖量一致的 lost_bytes、第 9 份 RESOURCE_LIMIT、取消时状态放回）、`exec::observed_reclaim` 与 CLI 参数转换测试通过。旁观期间会话不因空闲到期只经代码审阅，未做 1 分钟以上的计时测试。
- [x] REQ-03：协议 v2 与测试向量、Worker 元数据、devices.json、CLI device、open/list/status，兼容绑定，0003/0005/0006/0008/0013 与 skill。`ports_v2_vector`、`hello_version_is_exact`、共享向量（服务与 Worker 两端）、`usb_metadata`、`serial_links`、`device::matching_and_warnings`、`cli::device_args` 与 `device_inventory`（两块同 VID/PID 按序列号解析、换插口后仍正确、默认参数与显式参数优先、attach、list 元数据与设备标注、多设备匹配冲突、设备 profile 优先于绑定、host/port 打开归属设备、NOT_FOUND 候选且不打开、AMBIGUOUS、互斥参数、主机改登记后 stale 且不连接、edit 恢复、import-bindings、删除被设备使用的 profile）通过；`make package` 通过。Windows Worker 只经交叉编译与 clippy。
- [x] REQ-01：respond 规则、口令拦截、调用内发送、结果与日志、continue 恢复次数，模拟倒数验收，CLI 对象数组参数帮助，0003/0013 §4.7 与 skill。schema 新增 738 字节。`expect::respond_rules`（尾行稳定后触发、同一行不重复、起点前不触发、times、until 优先）、`respond_on_match`（模拟 U-Boot 3 秒倒数只发送一次且 at_ms<1000 并以 until 结束、日志 Tx 与 mark、起点前的文本不触发、只等待与续等触发、times=2 三次出现只发两次、超时后 continue 用完的规则不再触发、口令与各参数错误不发送、应答确认丢失为 WRITE_UNCERTAIN 且 step=respond 并清除续等）、`respond_under_takeover`（控制台接管时 CONSOLE_CONTROL、step=respond、不发送）与 CLI 参数转换测试通过。
- [x] 合入 main（7c5a317：安装清理旧版本、CLI 帮助本地化、list 省略 host）：open 的 host、port 改为可选后保留 main 补充的字段说明；list 省略 host 时各主机项同样带端口元数据与设备标注；device 命令补齐参数说明与示例，device list 改为带表头的表格；open、expect 增加设备与 respond 示例。schema 预算基线改为 main 的 tools/list 8528 字节、expect+status 3066 字节，五项需求合计新增 1673 字节。`make check` 与 `make package` 通过。
- [ ] 实机：REQ-03 的 Windows 元数据与换口解析、REQ-01 的 U-Boot 倒数，需授权的主机与设备。

## 风险

- REQ-11 的 Worker 时间戳取串口读返回时刻，精度受 USB 串口芯片延迟计时器与驱动读取粒度影响；只等待的零点换算含 SSH 单向时延，可能偏早几到几十毫秒。
- REQ-03 的 Windows 元数据只经交叉编译与单元测试，未在 Windows 实机验证；位置字符串格式取决于 serialport 对 SetupAPI 位置路径的解析。
- REQ-03 启用 `usbportinfo-location` 后，serialport 在 Linux 上读不到 USB 设备的 busnum、devpath 时会丢弃该端口（不再列为 USB 端口）。正常 sysfs 中这两个属性总是存在，需在实机 Linux 主机上确认 list 结果与升级前一致。
- REQ-03 的 open 按 host、port 打开时，若该主机登记了设备，会多一次端口枚举。
- REQ-01 的口令检查是文本启发式，不能证明正则不会命中口令提示。
