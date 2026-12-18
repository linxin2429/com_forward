# 0006 远端 Worker 与串口适配

[总设计](0002-architecture.md) · [协议与错误号](0005-protocol.md) · [部署](0007-ssh.md)

## 1. 可执行入口

`com-forward-worker` 无业务命令行参数。远端程序只依赖 Rust 标准库、协议 crate、`serialport`（关闭默认 libudev 功能）、SHA-256 和必要的平台 API。stdin、stdout 直接使用管道二进制 I/O，无终端、编码转换、进度输出或调试 println。只向 stderr 写固定阶段和可公开系统原因，禁止输出帧内容。启动顺序为计算文件摘要、Hello、启动监护、读取首个请求。List 完成即退出，Open 至多一次。成功退出码 0，握手或协议错误 2，串口错误 3，失联、管道或内部资源错误 4。已有有效 Fault 时以帧为准。

## 2. 设备选择

平台层提供 `enumerate() -> Result<Vec<PortInfo>>` 与 `open(settings) -> Result<PortHandles>`。PortInfo 输出规范 port、可得描述和 [0005](0005-protocol.md) 定义的 USB 元数据、链接名与位置，供设备清单匹配（[0008](0008-management.md)）。使用与 List 相同的枚举规则在 Open 当时重新确认名称，允许直接调用 serial_open。远端独立校验参数，禁止把任意路径交给串口库。设备拔出可能发生在检查和打开之间，最终以打开结果为准。

| 平台 | 枚举与准入 | 打开与独占 |
| --- | --- | --- |
| Linux x64 | 使用无 libudev 的 sysfs 枚举，先检查 `/sys/class/tty` 可读。只接受其返回的 `/dev/<单一设备名>`，拒绝空分量、控制字符、点路径、符号链接和非字符设备。描述可取 USB 产品名、厂商，缺失留空。USB 属性（vid、pid、序列号、厂商、产品、接口号、`总线-端口链` 位置）取自 sysfs，另扫描 `/dev/serial/by-id`、`by-path` 中指向该端口的链接名，目录不存在时为空，悬空链接跳过 | 使用 serialport 原生 TTYPort、raw 模式、TIOCEXCL 和非阻塞 flock。检查独占、应用设置和克隆结果。禁止设置共享打开 |
| Windows x64 | 使用 serialport 的 SetupAPI 与注册表枚举，保留无 USB 信息的 COM 端口，拒绝其他设备命名空间。将 com4 归一为 COM4，保留 COM10 等多位编号。描述可来自 USB 产品，缺失返回空。USB 属性与位置路径来自 SetupAPI；产品名取自友好名，去掉 ` (COMn)` 后缀；含 `&` 的系统生成实例序号不作为序列号 | 规范名内部转为 `\\.\COMn`，使用 CreateFileW 读写、OPEN_EXISTING、共享模式 0、FILE_FLAG_OVERLAPPED。失败当场保存 GetLastError，成功后用 OwnedHandle 接管一次，再设置二进制 DCB 和超时 |

- 枚举不探测性打开，按规范名去重，优先带 USB 信息的项。读取枚举根目录或系统 API 失败必须报告，成功但无设备才返回空列表。元数据超过协议上限或含 NUL 时该字段按未知处理。端口名不得截短。测试 PTY 通过独立测试入口注入允许的 slave 名，生产二进制不接受替换枚举或超时的环境参数。
- 使用无流控、请求的 baud、数据位、校验和停止位。Windows 在一次 DCB 更新中关闭软件和硬件流控、启用 binary、禁用空字节丢弃及错误字符替换，正确设置校验开关。拒绝不可表达的组合（如 Windows 5 数据位加 2 停止位）。复读关键配置发现驱动改写时关闭并给出 SERIAL_FAILED。打开后不主动清空输入、不发送探测数据或人为切换 DTR/RTS，驱动自身打开行为需实机确认。
- Linux 无 libudev 枚举选用支持 `serial-base` 的 serialport 4.9.0 及以上 4.x 版本，以 [4.10.1 源码](https://docs.rs/crate/serialport/4.10.1/source/src/posix/enumerate.rs) 为核对基线，锁定后回归。只对 `ttyS` 加十进制编号的候选项读取对应 sysfs 的 `type`，明确为 0（PORT_UNKNOWN）时滤除。属性缺失时保留符合其他条件的候选项，设备已消失则跳过。其他读取或解析失败报告具体路径。禁止用试开设备判断型号。
- Windows 在 CreateFileW 失败处保留系统码，避免库层合并不存在和拒绝访问。Linux 的 serialport 将 EBUSY 和独占 flock 冲突映射到 NoDevice。按锁定版本的映射测试实际错误，禁止根据本地化文案猜测类型。
- Linux 的 TIOCEXCL 可阻止后续普通打开，flock 只约束协作方，不能排除已经持有设备且不加锁的进程或特权进程。Windows ERROR_ACCESS_DENIED 也可能来自其他持有者。对有明确冲突证据的请求返回 PORT_BUSY，其余拒绝访问时报告 PERMISSION_DENIED 并提示检查权限和占用，保留系统码。外部占用信息不能从枚举或单一模糊错误推断。

## 3. 并发执行

| 执行单元 | 输入与输出 | 阻塞和退出边界 |
| --- | --- | --- |
| 主监护线程 | 维护最后有效消息时刻、终止标志和退出原因 | 独立用单调截止和通知等待。stdin、串口和 stdout 阻塞均不能阻止退出 |
| stdin 解码线程 | 校验帧、方向和状态，更新最后联系，直接提交 Pong，转交一次业务请求 | EOF、坏帧立即通知监护。业务槽容量 1，不排队第二个 Write |
| 业务线程 | 执行 List 或 Open，持写句柄执行 Write 和 Close | 不持有读线程的锁，忙时仍可响应心跳。生成响应交给唯一 stdout 写者 |
| 串口读线程 | 持读端，每次最多 16 KiB，读返回后立即取 UTC 毫秒并投递 Rx | I/O 超时 100 ms 检查退出，超时本身无数据且不产生 Rx。EOF 或非超时异常通知监护 |
| stdout 写线程 | 按入队顺序完整发送帧并 flush | 有界队列限制为 64 帧且 body 合计最多 2 MiB。满时通知监护并终止，禁止静默丢弃或无界积压 |

打开成功后先准备读线程及启动栅栏，再排入 Opened 并放行读线程。读写共享同一 OS 配置，启动后禁止重新配置。心跳监护始终独立。

- Linux 使用 TTYPort 的 try_clone 分离读写端。读线程处理 TimedOut，写端设置自身等待上限。两端都释放才算关闭完成。
- Windows 使用 windows-sys 的重叠 I/O，避免同步句柄上长写挡住读操作。读写端共享同一个受管句柄，各持独立的 OVERLAPPED、手动复位事件和稳定地址的缓冲区，每方向至多一个操作在途。ReadFile、WriteFile 立即完成时直接取字节数。ERROR_IO_PENDING 时等待完成事件，用 GetOverlappedResult 取得结果，其他错误直接保留系统码。关闭时对未完成操作调用 CancelIoEx，等待完成或取消结果再释放缓冲区、事件和最后一个句柄引用。取消与成功并发时以实际完成结果为准。
- Windows 读端在读操作完成后通过 ClearCommError 检查 CE_OVERRUN 和 CE_RXOVER。调用失败时报告系统错误。确认溢出时按 SERIAL_FAILED 终止并报告接收缺口风险，不把未知数量的丢失计入服务环的 lost_bytes。[SetupComm](https://learn.microsoft.com/windows/win32/api/winbase/nf-winbase-setupcomm) 的缓冲大小是驱动建议值。先用隔离串口对测量长写回显，必要时比较首次 I/O 前请求 64 KiB 输入缓冲的效果，不能仅凭调用成功推断实际容量。

### 写入与收尾

1. Write 先验证长度及状态。在第一次系统写入前取 ts。按剩余切片写出，累计每次返回的正字节数。仅当系统明确未消费任何字节的 Interrupted 时继续当前切片。短写只推进已成功部分。零写入、超时或其他错误均报告 Fault 并结束，不从头重试。
2. 保持串口读超时 100 ms。Windows 的 COMMTIMEOUTS 读间隔和读倍率均为 MAXDWORD，读常量 100 ms，超时成功返回零字节按无数据处理。写倍率 0、写常量 50000 ms。两平台均由监护线程对整次 Write 设 50 秒上限，不因短写重置。所有字节被系统写接口接受即回 Written，不依赖可能无限阻塞的 drain，不表示物理发送完毕或设备回应。
3. 正常 Close 停止读循环，等待最后一次读操作完成、释放读写端、排入 Closed，等待写者刷新后退出。未完成时禁止发送 Closed。List 同样等待 Ports 刷新。设备拔出和写故障只允许一个终止者封闭队列，能写时最后输出一次 Fault。
4. stdin EOF、stdout 写失败或 30 秒失联时立即设置停止标志。正常收尾最多再给 1 秒退出时间。阻塞系统调用无法唤醒时由监护线程结束整个 Worker 进程，依靠 OS 关闭句柄。不可无限 join 阻塞的 stdin 或 stdout 线程。无确认后果由服务按 [写入规则](0004-session.md) 处理。

## 4. 故障与验证

| 证据 | 报告和断言 |
| --- | --- |
| 枚举不存在、ENOENT、Windows 2 或 3 | PORT_NOT_FOUND，不启动读写线程 |
| 已确认 EBUSY、flock 冲突、Windows 32 | PORT_BUSY，服务标注 external |
| EACCES、EPERM | PERMISSION_DENIED，保留可得系统错误 |
| Windows CreateFileW 返回 5 | PERMISSION_DENIED，os_code=5，提示检查其他程序占用及用户权限。枚举成功不能证明拥有访问权，不推断 owner |
| 参数被驱动拒绝、拔出、读取 EOF、短写后失败 | SERIAL_FAILED，区分 open、read、write，写失败携带已知下界 |
| 协议失序、队列满、心跳到期 | 分别为 PROTOCOL_ERROR、RESOURCE_LIMIT、HEARTBEAT_TIMEOUT，无法发送时本机通过退出察觉 |

PTY 覆盖原始换行、00、1A、FF、连续输出、字节分片、重复打开与释放。测试替身模拟短写、阻塞读写、输出管道塞满和错误码。Windows 模拟核对 COM1、COM3、COM4、COM10、重复大小写和缺失描述。实机必须验证 [0010](0010-verification.md) 的独立步骤。
