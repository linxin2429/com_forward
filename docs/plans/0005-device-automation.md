# 串口设备自动化：expect 与设备状态

设计见 [0013 设备自动化](../0013-device-automation.md)。

基线为 main 3662720：`feat/timing-and-capacity` 已变基到 494384d（插件市场 CI 与会话钩子自动安装）并快进合入。本计划依赖其中的时间常量和按波特率确定的接收环容量。

## 目标与边界

- 交付 `expect`、`status`（合并 serial_hosts、serial_sessions 与设备状态快照）、profile 与端口绑定、CLI 工具命令、MCP instructions、日志 mark、Agent 用法 skill。
- 其余五个工具改名为 list、open、read、write、close（去掉 `serial_` 前缀），已有字段和行为不变，只增加 0013 §6.3 所列字段。工具总数仍为七个。
- `status` 输出保持顶层 `version`；`install --auto` 使用的内部管理路由不变，新旧版本可互相升级。
- 不改 Worker、协议、SSH 和环容量规则。不做自动登录、脚本分支、跨调用租约和超时自动中断。

## 决策

- 按 Agent 调用场景收窄接口：只有 session_id 必填，设备细节归 profile，模式默认子串，结果给 ok、summary、next，游标收进 raw。不适用字段省略，ok、exit_code 等有判定含义的 false 和 0 必须输出。
- 续等状态、提示符学习、快照标签由服务端保存，上下文压缩后不依赖 Agent 记忆。
- 命令列表失败即停，以一次调用完成复现脚本。不单独提供 profile 列举工具，profile 列表并入 status。
- MCP 工具与 CLI 工具命令是同一组命令，工具名与命令名相同、不加前缀，客户端按服务名 com-forward 加命名空间。每个工具常驻 Agent 上下文，新能力先并入已有命令，确需新增时两个入口同时增加（2026-12-18 决定）。设备状态因此并入 status，不单独设 snapshot。
- 工具命令按机械规则映射参数，由同一工具定义生成，经本机 `/mcp` 调用同一实现；CLI 只做参数转换、输出和退出码，不自动续等（0013 §11）。
- 不做带进度的长等待（2026-12-18 决定）。单次调用固定 50 秒，长等待用 continue，后台场景由调用方按退出码 3 循环续等。
- 按 2026-12-18 评审修订以下契约，在扫描器开发前定稿：
  - 结束与成功分 until、退出码、普通提示符三种模式；退出标记改用带前导换行的 printf，取不到标记时报告无法判定（0013 §3.5、§3.6）。
  - continue 与定向 interrupt 携带 call_id，不一致时不发送任何字节（§4.2）。
  - 扫描前被覆盖的数据使结果不完整，不能判为成功（§4.2）。
  - 已发送命令后除 WRITE_UNCERTAIN 外以结果返回，列出已执行与跳过的步骤（§4.3）。
  - 退出码按工具分别定义（§11.3）。
  - 无 profile 时只学习以 `#`、`$`、`%` 结尾且不是登录或 Bootloader 的尾行（§3.3）。
  - 状态采集先固定基线、在完整输出上脱敏、保存成功后再更新索引；绑定文件移出 profiles 目录并记录目标标识（§5.2、§6.2）。

## 阶段与验收

- [x] 0 基线：变基 `feat/timing-and-capacity` 到 main，处理与 494384d 的冲突，`make check` 通过，快进合入 main（2026-12-18）。
- [x] 1 扫描器 `expect.rs`：模式、规范化、规则、稳定期、提示符学习与非就绪识别、回显、退出标记、三种结束模式、截断配额、summary 与 next。E1～E6、E11、E12、E14 的纯单测通过。
- [x] 2 会话接入：共享写入路径（每步重新仲裁）、就绪检查、未读告警、命令列表与部分执行结果、call_id 续等与中断、数据丢失判定、取消结算、mark。E7～E10、E13、E15～E17 用模拟 shell 的假通道通过（真实时间，未用暂停时间），现有 S1～S9、L1～L4 不回退。
- [x] 3 Profile：schema、内置 linux-sh、绑定（独立文件、目标标识、失效显示）、CLI 事务、现有工具增量字段。R1 通过。
- [x] 4 status：总览（并入原 hosts、sessions 和服务状态，保持顶层 version）与设备状态采集（基线固定、编排、完整输出脱敏、解析、摘要、保存与索引提交顺序、对比、响应计量）。N0～N8 通过；N7 中“改名后、索引提交前被取消”未单独构造（索引在文件保存返回后同步提交，取消点只在保存期间），以索引提交失败代替验证标签与 previous 不变。
- [x] 5 MCP 与文档：新增 expect、status，移除 serial_hosts、serial_sessions，其余工具去掉 `serial_` 前缀，instructions、M1'，同步 0003/0004/0008/0009/0010、README 和插件 skill。更新依赖旧工具名和 `session list` 的 `tests/marketplace.sh`、`tests/live.py`、`crates/com-forward/tests/plugin.rs`（`tests/mcp_probe.py` 只按名称排序输出，无需改动），`tests/codex_hooks.py` 增加 skill 检查。make check 通过；make package 在开发机上因缺少 MinGW 链接器停在 Windows Worker，Linux musl 服务和 Worker 构建通过，完整打包由 CI 验证。
- [x] 5b CLI 工具命令：`src/call.rs` 生成与七个工具同名的顶层命令，移除原 `status` 和 `session list`；参数生成、arguments 组装、版本检查、HTTP 读超时、输出与按工具的退出码。C1～C4 通过，C4 的 50 秒实际超时为忽略测试，已手动运行一次。
- [ ] 5c 发布验收：完整 `make check`、`make marketplace`，U1 在隔离环境验证旧版升级到新版、两方向读取 version。
- [ ] 6 Agent 与实机：A1 在两个客户端中各跑 §1.3 的八个场景，A2 在 Claude Code、Codex 默认沙箱和无沙箱下各跑一次，按记录修正说明；实机执行 E1、E4、E5、E10、E12、N1。需明确授权的主机、端口和设备。

### 实现中的决定

- 尾行已稳定且是非就绪状态（如 `Password: `）时直接返回 DEVICE_NOT_READY，不发送行尾，避免向口令提示发送空回车。
- 超时结果附 `tail`（最后一行未完成的输出）；命令列表中超时步骤之后的命令记为 skipped(after_timeout)。
- 续等结果的 raw.cursor 沿用原调用的起点，已扫描区间被覆盖时由此给出 raw.lost_bytes。
- 快照 save_error 的 stage 在 0013 列出的阶段外增加 `index`（文件已写入、索引提交失败）。
- 快照目录为日志目录旁的 `snapshots/`，不计入会话日志配额。
- CLI 工具命令发送 token 前先确认 17836 的监听者是本用户的受管服务（与 mcp-headers 相同），失败按退出码 7。schema 中对象字段另有同名开关（如 `--wait`）表示空对象。数字参数无法解析时原样作为字符串交给服务端，由服务端返回带字段路径的 INVALID_ARGUMENT，与 MCP 一致。
- Codex 插件清单增加 `skills: "./skills/"`；Claude Code 默认发现插件根目录的 `skills/`。

## 待确认

- 测试设备的提示符、BusyBox 版本、printk 是否输出到控制台，以及“关键配置”对应的命令（uci、nvram 或厂商 CLI）。决定首个真实 profile。
- 两个客户端是否注入 instructions，阶段 6 实测。Codex 0.179.0 已实测加载插件 skill（以 `com-forward:serial-automation` 列出）；Claude Code 加载 skill 未实测。
- Claude Code 启用沙箱时 CLI 能否连本机端口；Codex 无沙箱时后台命令能否唤醒 Agent；默认沙箱下 Agent 是否在退出码 7 后退回 continue 而非反复尝试。阶段 6 的 A2 实测，结果决定 instructions 第 4 条的写法。
- 不占用会话的旁观等待、与人工控制台的写入仲裁，同 0014 由谁实现、按什么顺序合入。

## 风险

- 提示符学习的候选规则可能拒绝某些合法提示符，此时需要传 prompt 或登记 profile。实机误判样例补入单测。
- 就绪检查会发送回车，状态采集在配置允许时会发送中断，已在 instructions 和工具描述中说明。
- 行尾注释等会让退出码无法判定，只能报告 exit_code_unknown，不能给出成功。
- 快照命令由人登记，服务无法验证其只读，profile 审核是唯一控制点。
- 接收环受 16 MiB 上限约束，约 1.4 Mbaud 以上不足 120 秒；调用间隔过长导致未扫描数据被覆盖时结果为不完整，需要重新执行。

## 进度

- 2026-12-18 设计按评审修订完成，尚未开始实现。
- 2026-12-18 阶段 1～5b 在 `feat/device-automation`（`.worktree/device-automation`）完成并通过 make check。5c 的 U1 与阶段 6 需隔离环境、授权主机和设备，尚未进行。
