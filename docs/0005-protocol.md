# 0005 服务与 Worker 二进制协议 v2

[总设计](0002-architecture.md) · [Worker 执行](0006-worker.md) · [SSH 通道](0007-ssh.md)

本协议只在一个 ssh exec 通道的 stdin/stdout 上运行。一个进程处理一次枚举或一个串口会话。下文 S 为服务，W 为 Worker。stderr 独立排空。协议 crate 提供 `Hello`、`Message`、`Frame`、`WireError` 和字节编解码，禁止直接传输 Rust 结构体内存布局。

## 1. 握手

W 启动后先写下列 42 个字节并立即 flush。握手无帧头，S 在握手成功前不发请求。整数一律**大端**。版本须完全相等：v1 的 Worker 与 v2 的服务（或反之）在握手时以 HANDSHAKE_FAILED 拒绝，不会按另一版本的格式解析帧。v2 相对 v1 只改变 Ports 的格式。

| 偏移 | 字节数 | 定义 |
| --- | --- | --- |
| 0 | 8 | 魔数 `43 46 57 00 0a 0d 1a ff` |
| 8 | 2 | u16 协议版本 `00 02` |
| 10 | 32 | 运行中 Worker 可执行文件的 SHA-256 原始摘要 |

W 在启动时流式读取自身可执行文件计算摘要，禁止使用包含自身哈希的编译期常量。S 与发布清单中所选平台文件的摘要比较。此检查可发现传输、缓存或版本错误，主机身份仍依赖 SSH 信任。握手超时为启动后 5 秒且不超过调用截止。空输出且进程启动失败归 DEPLOY_FAILED。收到不完整字节、魔数、版本、摘要不符或等待超时归 HANDSHAKE_FAILED。返回 stage 和实际已收前至多 16 字节的 prefix_hex。不要跳过噪声搜索魔数，不自动覆盖远端同名文件。诊断仅随本次错误返回。

## 2. 帧与基本类型

| 偏移 | 类型 | 用途 |
| --- | --- | --- |
| 0 | u32 L | 后续字节数，范围 5～1048576，长度字段本身不计入 |
| 4 | u8 | kind |
| 5 | u32 | id |
| 9 | L−5 字节 | body，顺序按下表，必须耗尽 |

先 read_exact 长度并校验，再为此帧分配有界空间。读到边界 EOF 与帧中 EOF 分开处理。部分读写循环推进，不要求一帧对应一次系统调用。组帧检查加法溢出和业务上限。每端由唯一写者完成整帧 write_all 和 flush，禁止心跳插入帧内。

- `str` 为 u16 字节数加严格 UTF-8 字节，无 NUL。长度上限按字段定义，禁止截断半个字符。`raw` 为本帧剩余原始字节，无内层长度。
- `ts` 为 i64 Unix UTC 毫秒。服务检查可表示为四位年份时间，拒绝越界值。所有时间预算只在本地进程计算。
- S 从 1 开始递增分配 id，有关联的请求、响应同号。0 保留给异步事件。用尽前主动结束通道，禁止回绕复用。至多一个业务请求在途，心跳可独立在途。收到未知、重复 ID 或与请求不符的响应均终止通道。

## 3. 消息表

| kind（hex） | 名称与方向 | body，按序 | 约束 |
| --- | --- | --- | --- |
| 01 | List S→W | 空 | 首请求，成功返回 Ports |
| 81 | Ports W→S | count:u16，再重复 count 组 PortInfo，格式见下 | 总长超限返回 Fault，不能截短列表 |
| 02 | Open S→W | port:str、baud:u32、bits:u8、parity:u8、stop:u8 | 首请求。baud 为实际波特率 1～4294967295，bits 为 5、6、7 或 8。parity 的 0、1、2 分别为 none、odd、even。stop 为 1 或 2。流控固定关闭 |
| 82 | Opened W→S | 空 | 端口和读写资源已就绪，必须在首个 Rx 前发出 |
| 03 | Write S→W | raw | 1～65536 字节，无编码、无行尾加工 |
| 83 | Written W→S | ts、accepted:u32 | ts 取首次写调用前，accepted 必须等于请求长度 |
| 04 | Close S→W | 空 | 正常关闭，终止读取并释放设备 |
| 84 | Closed W→S | 空 | 之前的 Rx 已发完、句柄已关闭，flush 后进程退出 |
| 05 | Ping S→W | 空 | Opened 后每 10 秒发送 |
| 85 | Pong W→S | 空 | 与 Ping 同 id，不经串口写入队列 |
| 90 | Rx W→S | ts、raw | id=0，1～65536 字节，ts 取串口读返回时刻 |
| ff | Fault W→S | code:u16、os_code:i32、accepted:u32、message:str | 关联失败给原 id，自发异常给 0，最后一帧，flush 后失败退出 |

PortInfo 按序为：

| 字段 | 类型 | 约束 |
| --- | --- | --- |
| port | str | 1～255 字节 |
| description | str | 最多 1024 字节，空表示未知 |
| flags | u8 | 0 表示无 USB 信息，1 表示后接 USB 字段，其他值为协议错误 |
| vid、pid | u16、u16 | 仅 flags=1 |
| serial、manufacturer、product | str ×3 | 仅 flags=1，各最多 255 字节，空表示未知 |
| interface | u8 | 仅 flags=1，`ff` 表示未知 |
| by_id | count:u8，再重复 count 个 str | Linux `/dev/serial/by-id` 下指向该端口的链接名，至多 8 个，每个 1～255 字节 |
| by_path | 同 by_id | `/dev/serial/by-path` 下的链接名 |
| location | str | USB 物理位置如 `1-1.3`，最多 255 字节，空表示未知 |

Worker 读到的元数据超长或含 NUL 时该字段按未知处理，端口照常列出。

Fault 的 os_code 无值为 −1，accepted 在写入失败时给已知已接收的字节下界，否则 0。message 最多 512 字节，仅给阶段和脱敏原因。禁止堆栈、指令、回显和凭据。错误号为十进制，1 PORT_NOT_FOUND、2 PORT_BUSY、3 PERMISSION_DENIED、4 SERIAL_FAILED、5 PROTOCOL_ERROR、6 RESOURCE_LIMIT、7 HEARTBEAT_TIMEOUT。未知编号视为协议错误。服务依据当前请求补充 port、owner 或 stage。写入存在未确认字节时顶层优先 WRITE_UNCERTAIN。

### 允许的序列

- Hello 后 S 只能选择 List 或 Open。Ports 或 Open 失败后不再发请求。Ports、Closed 后需正常 EOF 和成功退出。Fault 后 EOF 对应已报告的故障，不能用通用退出码覆盖。
- Opened 后可出现任意次 Rx、Write/Written 和 Ping/Pong。不同 ID 的响应允许交错。Close 前不再启动 Write 和 Ping。W 先发已接受的 Pong 和排队的 Rx 再发 Closed。Close 时仍有未确认的 Write 属于强制终止路径，S 关闭管道，按 [0004](0004-session.md) 结算。
- S 用固定单调节拍发 Ping，记录每个未答 Ping 的发送时刻。最早一个满 30 秒无匹配 Pong 即断开，其他 Rx 不算应答。写管道任务无法在同一时限交付心跳也要终止。W 从输出 Hello 后开始计时，完整校验合法入站消息才更新最后联系时间。30 秒无联系独立退出。关闭期间由关闭预算监管。
- 长度非法、截断、状态错误或额外字段立即终止，不继续重同步。W 能安全组帧时发 Fault，否则关闭 stdout。S 将异常标为 PROTOCOL_ERROR。已打开后帧边界处非预期 EOF 按 SSH 或 Worker 退出处理。

## 4. 互操作测试向量

每行一个独立帧，空格和换行仅为阅读。Open 的参数是 COM4、115200、8N1。Ports 为一个端口：COM4，描述 USB，USB 0403:6001，序列号 A1，厂商未知，产品 FT232R，接口 0，by-id 链接 x，无 by-path，位置 1-2。Rx 的采集时间为 Unix epoch 后 1 ms，数据含非 UTF-8 字节。

```text
00 00 00 05 01 00 00 00 01
00 00 00 30 81 00 00 00 01 00 01 00 04 43 4f 4d 34 00 03 55 53 42 01 04 03 60 01 00 02 41 31 00 00 00 06 46 54 32 33 32 52 00 01 00 01 78 00 00 03 31 2d 32
00 00 00 12 02 00 00 00 01 00 04 43 4f 4d 34 00 01 c2 00 08 00 01
00 00 00 09 03 00 00 00 02 41 54 0d 0a
00 00 00 11 83 00 00 00 02 00 00 00 00 00 00 00 01 00 00 00 04
00 00 00 0f 90 00 00 00 00 00 00 00 00 00 00 00 01 00 ff
00 00 00 05 05 00 00 00 03
00 00 00 05 85 00 00 00 03
```

两端均须对固定向量逐字节比对，不能只测自身编码再解码。逐字节分段、合并多帧、L=4、L=1048577、非法 UTF-8、未知 kind、错误方向、重复确认和 stdout 前缀污染均要覆盖。

另用含 `00 0a 0d 1a ff 0a 7e 2e` 的 Write 和 Rx 测试换行后的 `~.`，包括恰好在 LF 后分包的情况。真实 SSH 的双向透明性独立验证，见 [0010 阶段 B1](0010-verification.md)。Hello 只检验从 Worker 到服务的固定字节，无法证明反向或大块数据也能透明传输。
