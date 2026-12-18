# CLI 易用性：帮助信息与 list 默认列出所有主机

基线为 347abd5（main），分支 `feat/cli-help`，工作树 `.worktree/cli-help`。

## 目标与边界

- 痛点：`com-forward list` 不带 `--host` 直接返回 `INVALID_ARGUMENT`；管理命令（install、host、session 等）没有说明，工具命令大量参数没有帮助文本，也看不出哪些必填；`com-forward session` 等命令组不知道怎么用。
- 交付：
  1. `list` 的 `host` 改为可选，省略时并发列出所有已登记主机的串口。改在服务端，MCP 与 CLI 两个入口同时获得。
  2. 所有命令和参数有中文说明；命令组和工具命令带示例；帮助标题本地化；`com-forward help <命令> [子命令]` 与 `<命令> --help` 都可用。
  3. 工具命令帮助标出 schema 中的必填字段，schema 无描述的字段由 CLI 补充说明。
  4. 服务返回 `INVALID_ARGUMENT` 时，stderr 指出对应的 `--参数` 并提示查看该命令帮助。
- 不改：七个工具名、其余工具的参数和结果、退出码、stdout 内容、管理命令的参数与输出格式。CLI 不做参数校验（仍由服务端完成）。

## 决策

- `list` 省略 host 的结果为 `{hosts:[{host,ports}|{host,error}]}`，按别名排序，单台主机失败（含任务 panic）不影响其他主机，error 与单主机调用的错误对象相同。给出 host 时结果仍为 `{ports:[…]}`，保持兼容。每台主机的截止时间比整次调用早 1 秒，避免一台主机超时拖垮整次结果。
- 帮助在命令定义处注册，只有一个来源：管理命令用 clap derive 的文档注释和 `after_help`；工具命令的参数说明写在 schema 字段的文档注释上（MCP 与 CLI 共用），示例在 `http::definitions()` 中随工具注册，退出码说明与 `success_code` 放在一起。不另设按名称索引的帮助表。
- schema 字段补描述后 tools/list 由 7095 字节增至 8536 字节（+1441），expect+status 仍在 3 KiB 限额内。
- 顶层帮助按“工具命令 / 管理命令”分组，工具摘要取 description 第一句；测试保证不漏命令。
- 新增 `session list`（经管理接口读取，表格输出）；`host list`、`profile list` 改为带表头的对齐表格；`serve` 隐藏。
- 工具命令 stdout 在终端中缩进显示，管道中保持与 MCP 逐字节一致。INVALID_ARGUMENT 的 stderr 指出对应的 `--参数`。
- `profile unbind` 在主机仍登记时按平台规范名精确匹配端口，修复 Linux 上大小写不同的端口被一并解除的问题。

## 阶段与验收

- [x] 1 服务端 list：host 可选、并发、单台失败隔离；测试覆盖一台失败（panic）、无主机、非法 host，以及 CLI 与 MCP 输出一致。
- [x] 2 CLI 帮助：本地化模板、管理命令说明与示例、`session list`、表格输出、工具命令必填标注、INVALID_ARGUMENT 提示；测试覆盖每个命令和参数都有中文说明、无英文默认提示、分组完整、示例可解析、位置参数顺序、表格宽字符对齐。
- [x] 3 文档：0003 list 行与工具描述、0013 §11、0008 命令表、README、插件 skill。`make check` 通过。
- [ ] 4 实机：安装新版本后运行 `com-forward list`，确认列出 win-pc 的串口。本机服务仍为 main 的 0.2.0，尚未替换。

## 风险

- `feat/req-0015` 并行修改了 `call.rs`、`http.rs`、0003、0013，合入时会有文本冲突，需要以后合入方解决。
- 省略 host 时会对每台主机建立 SSH 连接，主机多或不可达时耗时取决于最慢一台，上限为单次调用预算。
