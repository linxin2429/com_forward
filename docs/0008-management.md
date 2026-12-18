# 0008 安装、主机登记与管理接口

[总设计](0002-architecture.md) · [SSH](0007-ssh.md) · [MCP 类型](0003-mcp.md)

## 1. 安装与文件布局

首版按 Linux 当前用户安装，无需 root。使用 XDG 绝对目录，CONFIG、DATA、STATE 未设置或为空时分别取 `~/.config`、`~/.local/share`、`~/.local/state`。RUNTIME 必须为当前用户拥有的有效运行目录。CLI 与 systemd 用户管理器使用相同的 XDG 设置。创建应用私有目录 0700，umask 0077，检查所有者、文件类型和权限，拒绝跟随指向其他位置的链接。下表中由安装器管理的入口链接例外，需校验预期目标。

| 位置 | 内容与权限 |
| --- | --- |
| `~/.local/bin/com-forward`、`~/.local/bin/com-forward-askpass` | 指向当前发布目录内同一可执行程序的链接，由 argv[0] 分派 |
| `$XDG_DATA_HOME/com-forward/releases/<version>/` | `com-forward`、`workers/linux-x64/com-forward-worker`、`workers/windows-x64/com-forward-worker.exe`、`manifest.json`。本机程序 0700，Worker 作为上传文件保存。安装成功后只保留当前版本 |
| `$XDG_DATA_HOME/com-forward/current` | 原子切换到已验证的版本目录，服务运行期间固定解析后的发布目录 |
| `$XDG_CONFIG_HOME/com-forward/` | `hosts.json`、`known_hosts`、`token`、`config.lock`、`install.lock`，可选的 `service.json`、`bindings.json`、`devices.json`，均 0600；`profiles/<name>.json` 目录 0700、文件 0600 |
| `$XDG_CONFIG_HOME/systemd/user/com-forward.service` | 安装时生成的用户 unit，ExecStart 使用绝对程序路径并正确转义 |
| `$XDG_RUNTIME_DIR/com-forward/` | 服务单例锁、主连接套接字、登记检查暂存入口和人工控制台套接字 `console.sock`（0600） |
| `$XDG_STATE_HOME/com-forward/logs/` | [会话目录与容量管理](0009-logging.md) |
| `$XDG_STATE_HOME/com-forward/snapshots/` | 设备状态快照与 `index.json`，至多 64 MiB、1000 个文件，见 [0013 §5.4](0013-device-automation.md) |

发布包解压后的根目录与上表版本目录相同。manifest 的格式如下，示例摘要为占位值。version 取 Cargo 包版本，protocol 必须与编译常量一致，workers 恰含两个平台到 SHA-256 的映射。路径由平台固定推导，禁止从清单接收任意文件名。校验和用于检查包内一致性，安装者需信任发布包来源。

```json
{
  "version": "0.1.0",
  "protocol": 1,
  "workers": {
    "linux-x64": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "windows-x64": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
  }
}
```

### install 与生命周期

预检固定端口 `127.0.0.1:17836`。若当前用户的受管 unit 正在运行，先核对 unit、主进程和监听套接字归属，再按升级流程处理。其他情况下尝试独占绑定并立即释放测试监听。其他用户的实例同样会冲突。遇到占用或无法确定归属时停止安装，报告地址及检查方法，禁止终止未知进程或向它发送 Token。预检与正式启动之间仍可能发生竞争，最终以服务 bind 结果为准。

CLI 发送管理令牌前，通过用户 systemd 取得服务 MainPID，将 `/proc/net/tcp` 中目标 IPv4 监听套接字的 inode 与 `/proc/<MainPID>/fd/` 中的 socket 链接匹配。监听者不符、服务已退出或无法读取时明确报错。安装或重启后，若主进程仍在启动且端口尚未监听，最多等待 30 秒。

1. `./com-forward install` 先持有 install.lock 独占锁，`uninstall` 同样持锁，避免并发安装。随后预检架构、systemd 用户管理器、OpenSSH 版本、程序与 Worker 清单、目标位置所有权和既有安装。未知同名文件或同版本不同内容明确报错。保留已有配置、信任、Token 和日志。首次创建空登记及信任文件，用系统随机源取 32 字节写为 64 位小写 hex Token，文件末尾一个 LF，读取时只去掉该 LF。
2. 在目标文件系统暂存发布目录和 unit，校验后改名。首次安装生成入口链接。升级前停止旧服务，说明升级会结束现有会话。原子切换 current 和 unit，执行 `systemctl --user daemon-reload`、`systemctl --user enable --now com-forward.service`。同版本同内容重装不重置凭据。同名目标仅更新本安装所管理的内容。
3. unit 使用 `Type=simple`、`ExecStart=<绝对路径> serve`、`UMask=0077`、`Restart=on-failure`、`RestartSec=3s`、`KillMode=mixed`、`TimeoutStopSec=70s`、`WantedBy=default.target`。登录自启，不启用 linger。SIGTERM 由服务先执行 [停机次序](0002-architecture.md)，超时后 systemd 清理整个控制组。
4. 以管理 status 验证运行版本和地址后才报告成功，打印 MCP URL、Token 文件路径和客户端插件安装提示，禁止打印 Token。失败返回阶段、systemd 诊断位置和当前生效版本。升级失败时恢复安装前的入口、unit 和启停状态，恢复失败也明确列出。已结束会话不能恢复。
   status 验证通过后删除 `releases/` 下当前版本以外、名称为 `主.次.修订` 的目录，非自动模式列出已删除的版本。只删除清单中的发布文件和随后变空的目录，暂存目录和其他名称不动。目录含未知文件或删除失败时保留该目录，在 stderr 报告路径和原因，安装结果仍为成功，下次安装重试。远端旧 Worker 由服务部署时清理，见 [0007 §4](0007-ssh.md)。
5. `restart` 和 `stop` 调用对应用户 unit 命令并检查最终状态。restart 再做 status 检查。`uninstall` disable --now、删除本安装的 unit、入口及受管发布文件、daemon-reload。保留登记、凭据、Token、信任、日志和远端当前版本的 Worker，列出保留位置。需清除主机凭据时在卸载前执行 host remove。

### 插件自动安装与升级

`install --auto` 供插件的会话启动钩子调用，其余步骤与 install 相同，只在以下情况动作。

| 当前状态 | 行为 |
| --- | --- |
| install.lock 被其他安装持有 | 交给正在进行的安装，静默退出 0 |
| 未安装，即用户 unit 不存在 | 完整安装，输出一行安装结果 |
| 已安装版本相同或更高 | 不访问 systemd，静默退出 0，不降级 |
| 已安装版本较旧，服务运行且有打开的会话 | 不升级，输出会话数和关闭会话后重开客户端的提示 |
| 已安装版本较旧，服务未运行或没有打开的会话 | 升级，输出原版本和新版本 |

版本按 `主.次.修订` 三段数字比较，无法识别时报错。输出会进入客户端会话上下文，所以只给结果和下一步。检查会话数和停止服务之间仍有短暂窗口，期间新打开的会话会随升级结束。

钩子脚本 `plugin/hooks/session-start.sh` 在非 Linux x64 或插件目录不含 `service/` 时直接退出，后者对应仓库内的开发市场。客户端未传递 XDG_RUNTIME_DIR 时使用 `/run/user/<uid>`。Claude Code 和 Codex 替换插件根目录的变量分别为 `${CLAUDE_PLUGIN_ROOT}` 和 `${PLUGIN_ROOT}`，两份钩子配置为 `hooks/claude.json` 和 `hooks/codex.json`，由各自清单的 `hooks` 字段声明。插件目录不使用默认的 `hooks/hooks.json`，避免被另一客户端加载。Codex 按插件内容指纹记录钩子信任，插件每次更新后需用户重新确认。

### 客户端插件

按 [README](../README.md#从插件市场安装) 安装用户级插件。`dist` 分支的市场 `com-forward` 和仓库根目录的开发市场 `com-forward-local` 都指向 `plugin/`，前者另含 `plugin/service/` 发布包。Codex 使用 `http_headers_helper`，Claude Code 使用 `headersHelper`，由客户端调用 `~/.local/bin/com-forward mcp-headers`。该内部入口要求标准输出为管道或套接字，核实监听者归属、文件权限和令牌格式后，才向客户端返回认证头。客户端随后自行建立 HTTP 连接。客户端配置和插件缓存均无需保存令牌。

插件附带 Agent 用法 skill `skills/serial-automation/`。Claude Code 自动发现插件根目录的 `skills/`，Codex 由清单的 `skills` 字段声明。服务在 initialize 中另下发简短的 instructions，客户端未加载 skill 时也能完成基本操作。

本机程序依赖与用户服务一致的 HOME 和 XDG 目录。Codex 的认证命令在缺少 XDG_RUNTIME_DIR 时使用 `/run/user/<uid>`。如果使用自定义目录，请确认客户端向认证命令传递了对应变量。认证失败时先检查 `com-forward status`，不要单独运行认证命令或记录其输出。

卸载客户端插件不会停止服务或释放会话。按需执行对应命令，再重新打开客户端。开发市场的插件 ID 为 `com-forward@com-forward-local`。要卸载服务时，先在所有客户端卸载插件，否则下次会话启动时钩子会重新安装。

```bash
codex plugin remove com-forward@com-forward
claude plugin uninstall com-forward@com-forward --scope user
```

## 2. CLI 与配置模型

| 命令 | 行为 |
| --- | --- |
| `host add <alias> --address <addr> --user <user> --platform <platform> --auth <mode> [--port <n>] [--identity-file <path>]` | 只新增，重复别名拒绝。验证、连接检查、提交登记 |
| `host list` | 离线读快照，输出带表头的对齐表格：别名、平台、地址、端口、用户和认证方式，隐藏引用和密码。没有登记时 stdout 为空，stderr 提示 host add |
| `host remove <alias>` | 删除登记及其独占的 Secret Service 条目，保留 known_hosts 和用户密钥文件 |
| `status`、`list`、`open`、`read`、`write`、`expect`、`close` | 工具命令，与同名 MCP 工具相同，经本机 `/mcp` 调用。参数由工具定义生成（`--kebab-case`，`--json` 原样传参），stdout 为结果或 Error JSON，退出码按工具定义，见 [0013 §11](0013-device-automation.md)。调用前确认监听者是本用户的服务，服务版本与 CLI 不一致时退出码 7 |
| `session list` | 经管理接口 `GET /admin/v1/sessions` 读取会话，输出带表头的对齐表格：会话 ID、主机、端口、状态、profile、打开时间、最近调用，备注列汇总关闭原因、待续等的 call_id、控制台附着数与接管。不接触设备、不续期。没有会话时 stdout 为空，stderr 给出提示 |
| `session close <session_id>` | 访问下述管理接口强制关闭，与普通 `close` 不同：不等待进行中的操作，不受控制台附着或接管限制 |
| `console [<session_id>] [--host <alias> --port <port> [串口参数]] [--read-only] [--from tail\|base\|end] [--show-tx] [--enter cr\|lf\|crlf] [--escape ^X] [--listen 127.0.0.1:<port>]` | 人工控制台，经 `console.sock` 附着到会话，实时显示收发并转发键盘输入，见 [0014](0014-console.md)。退出码 0 为用户断开，1 为连接或附着失败，2 为需要指定会话，3 为会话结束 |
| `profile list`、`profile show <name>`、`profile check <file>` | 离线读取：list 先输出 profile 表（名称、digest、说明），再输出端口绑定表（主机、端口、profile、状态，失效的绑定标出），均带表头；show 显示内容；check 校验文件但不登记 |
| `profile add <file> [--replace]`、`profile remove <name>` | 在 config.lock 下校验并原子写入 `profiles/<name>.json`。同名已存在须加 --replace，不得与内置同名，至多 64 个。删除仍被绑定的 profile 时拒绝 |
| `profile bind <host> <port> <name>`、`profile unbind <host> <port>` | 在 config.lock 下写 `bindings.json`，记录主机的目标标识。主机删除或改地址后绑定失效，需重新 bind。unbind 在主机仍登记时按平台规范名精确匹配端口（Linux 区分大小写），主机已删除时不区分大小写。格式见 [0013 §6.2](0013-device-automation.md)。有绑定时 `profile list` 提示可迁移为设备清单 |
| `device add <name> --host <alias> [匹配参数] [--profile <name>] [--description <text>] [串口参数]` | 登记设备，见下文“设备清单”。匹配参数为 `--usb-vid`、`--usb-pid`、`--usb-serial`、`--usb-interface`、`--by-id`、`--by-path`、`--location`、`--port`，串口参数为 `--baud-rate`、`--data-bits`、`--parity`、`--stop-bits`、`--log-mode`。匹配条件较弱时在 stderr 给出提示 |
| `device edit <name> [同 add 的参数] [--unset <字段>]` | 给出任一匹配参数时整体替换匹配条件，其余参数逐项替换；`--unset` 清除 profile、description 或某个串口参数。同时重新记录主机的目标标识，用于主机改登记后恢复失效的设备 |
| `device list`、`device show <name>`、`device remove <name>` | 离线读取或删除。list 输出带表头的对齐表格：设备、主机、匹配条件、profile、状态（失效的设备标出）、说明；没有设备时 stdout 为空，stderr 给出提示。show 输出 JSON |
| `device resolve <name>` | 经本机服务的 list 枚举主机端口，输出当前匹配到的端口及元数据；没有或有多个匹配时列出候选并以 1 退出。不在 CLI 里直连 SSH |
| `device import-bindings` | 为每条端口绑定生成按端口名匹配的设备（名称为 `<host>-<端口名>`），沿用绑定的 profile 和目标标识，不删除原绑定；同名或已有同端口设备时跳过 |
| `config show` | 离线读取 service.json，输出生效值及来源（service.json 或默认） |
| `config set --log-quota-mib <n>` | 在 config.lock 下校验并原子写入 service.json，提示执行 restart 后生效 |
| `serve` | 用户服务前台主进程，由 systemd 调用，运行到停机信号，不再派生服务实例。不在帮助中列出 |

别名匹配 `[A-Za-z0-9][A-Za-z0-9_-]{0,62}`。address 为 IPv4、无方括号的 IPv6 或合法 ASCII DNS 主机名，不接受协议、内嵌用户、端口或选项。端口 1～65535，默认 22。user 为非空用户名，拒绝控制字符和选项注入，带空格用户名作为一个值传递。platform 只取 linux-x64、windows-x64。管理命令成功退出 0，解析或用法错误 2，其他失败 1，诊断写 stderr；工具命令的退出码按工具定义。服务不可达直接报告并提供 unit 状态，不能自行启动第二个服务。

`hosts.json` 顶层 schema 为 1，hosts 是别名到 HostSpec 的映射。拒绝重复键、未知版本、未知字段、认证变体不匹配，空登记为 `{"schema":1,"hosts":{}}`。

```json
{
  "schema": 1,
  "hosts": {
    "win-pc": {
      "address": "192.0.2.10",
      "port": 22,
      "user": "example",
      "platform": "windows-x64",
      "auth": {"kind":"password","credential_ref":"cf_0123456789abcdef0123456789abcdef"}
    },
    "lab": {
      "address": "192.0.2.11",
      "port": 22,
      "user": "example",
      "platform": "linux-x64",
      "auth": {"kind":"agent"}
    }
  }
}
```

第三种变体为 `{"kind":"key","identity_file":"/home/example/.ssh/lab_ed25519"}`，仅该模式要求 --identity-file，保存校验后的绝对路径，不复制私钥。密码模式必须从控制终端无回显读取，拒绝空值、NUL 和换行。Secret Service 使用 `application=com-forward` 和 `credential_ref=cf_<随机128位小写hex>` 唯一定位，别名用于用户可读标签，禁止按别名模糊检索。

`service.json` 保存服务级设置，安装器不创建，不存在时全部取默认值。格式为 `{"schema":1,"log_quota_mib":1024}`，log_quota_mib 可省略，范围 128～1048576，默认 1024，含义见 [0009](0009-logging.md)。拒绝未知字段和版本，文件须通过与其他配置相同的所有者、权限和链接检查，否则服务启动失败。服务只在启动时读取。降低限额后，超出部分在下次申请日志空间时按已结束会话的先后清理。

### 设备清单

`devices.json` 给板子起名，Agent 用 `open {"device":"dut-a"}` 打开，端口名漂移后仍能找到同一块板子。文件位于 `$XDG_CONFIG_HOME/com-forward/devices.json`，权限、config.lock 与原子替换同 bindings.json，至多 256 个设备，不存在时为空清单。

```json
{
  "schema": 1,
  "devices": [
    {
      "name": "dut-a",
      "host": "lab",
      "target": "<目标标识>",
      "match": {"usb": {"vid": "0403", "pid": "6001", "serial": "A50285BI"}},
      "profile": "tplink-ash",
      "serial": {"baud_rate": 115200},
      "description": "AX3000 样机 #1"
    }
  ]
}
```

| 字段 | 说明 |
| --- | --- |
| name | 规则同主机别名，全局唯一 |
| host、target | 主机别名与登记时的 [目标标识](0013-device-automation.md)。主机删除或改登记到另一台机器后设备失效：status 标出 `stale`，open 返回 DEVICE_UNKNOWN，list 不再据此标注端口；`device edit` 重新记录 |
| match | 至少一项，各项同时满足才算匹配。`usb:{vid?,pid?,serial?,interface?}` 至少给 vid、pid、serial 之一，vid、pid 为 4 位十六进制；`by_id`、`by_path` 为 Linux `/dev/serial` 下的链接名（不含目录）；`location` 为 USB 物理位置；`port` 为端口名，按主机平台规范化 |
| profile | 可选，打开该设备时取代端口绑定 |
| serial | 可选，默认的 baud_rate、data_bits、parity、stop_bits、log_mode，调用方显式参数优先 |
| description | 可选，1～200 字符的单行说明，status 中给 Agent 看 |

- 稳定性从强到弱：USB 序列号（换口仍有效）、by_id（Linux，通常含序列号）、by_path 与 location（绑定物理插口，换口后失效）、port（随插拔顺序变化，登记时提示）。没有序列号的芯片（如 CH340）只按 vid、pid 登记时，插上两块会 DEVICE_AMBIGUOUS，登记时提示改加 by_path 或 location。
- 元数据来自 Worker 枚举（[0005](0005-protocol.md) 的 Ports）。Linux 取 sysfs 的 USB 属性与 `/dev/serial/by-id`、`by-path` 链接，位置为 `总线-端口链`。Windows 取 SetupAPI 的 USB 属性与位置路径，产品名去掉随 COM 号变化的 ` (COMn)` 后缀，系统为无序列号设备生成的含 `&` 的实例序号不作为序列号；没有 by-id、by-path。
- open 带 device 时读取清单、在该主机枚举一次端口（耗时同 list），恰好一个匹配才预占和打开；没有匹配返回 DEVICE_NOT_FOUND，多个匹配返回 DEVICE_AMBIGUOUS，均附候选端口元数据，不打开任何端口。只在打开时解析一次，会话期间端口名变化不会切换。
- open 带 host、port 且该主机登记了有效设备时，同样先枚举一次：端口恰好属于一个设备时按该设备的默认参数和 profile 打开，会话信息带 device。没有登记设备的主机不多做枚举。
- 同一端口同时有设备和绑定时以设备为准。bindings.json 继续读取，`device import-bindings` 可生成按端口名匹配的设备，再逐个改为更稳定的条件。删除仍被设备使用的 profile 时拒绝。

### 写入事务与并发修改

1. 修改时持有 config.lock 独占文件锁并重新读取完整配置。host add 生成全新引用并暂存凭据，使用 [登记检查](0007-ssh.md) 的临时信任文件。连接失败时删除本次暂存项，不发表登记或信任；清理失败同时报告引用供定位。
2. 按文件在同目录独占新建临时文件、写完、sync_all、rename、同步父目录。先发布已确认的信任，再以 hosts.json 改名为登记生效点。多个文件和 Secret Service 之间没有跨系统原子提交。登记改名前失败清理本次凭据，已发布的信任保留并明确报告。改名后同步失败报告已可见但持久性未知，不能删除已被引用的凭据。
3. remove 先移除配置并确认持久化，再清除对应凭据，失败要报告已删除登记和未清除的凭据引用。用户自己的 key、agent 和信任记录不随登记删除。
4. 服务每次 status 总览、list 和 open 读取一个完整快照，文件损坏时失败，不使用旧缓存。已开始的操作沿用原快照，删除登记阻止新的连接操作，现有串口继续到关闭，仍可用 status 找回。需要立即断开时用 session close。重用别名且配置改变的规则见 [主连接租约](0007-ssh.md)。

## 3. 本机管理 HTTP

与 MCP 共用端口、来源检查和认证。固定前缀 `/admin/v1`。无查询参数，成功 200 application/json。CLI 不暴露运行时替换地址或外发 Token 的选项。

| 方法与相对路径 | 输入 | 结果 |
| --- | --- | --- |
| GET /status | 无正文 | `{version,pid,started_at,open_sessions,closed_sessions,masters,log_quota_bytes,log_used_bytes}`，masters 为活主连接数，含空闲。后两项为本次启动生效的日志限额和已计入字节 |
| GET /sessions | 无正文 | 与 status 总览中的 sessions 同一快照和 SessionInfo |
| POST /sessions/{session_id}/close | JSON 空对象 | 与 close 同一释放结果，但为强制关闭 |

强制关闭先原子标记 Closing，阻止新调用，唤醒 read 或 wait 返回已到数据和 closed。若写仍未确认则终止通道并向原调用报告 WRITE_UNCERTAIN。等待已有操作归还许可，复用唯一收尾任务；已有关闭任务时只等待该任务，不再发 Close。超时后任务继续，CLI 明确提示查询列表。普通 MCP close 遇到操作冲突仍返回 SESSION_BUSY。

人工控制台不走 HTTP。服务取得单例锁后在运行目录创建 `console.sock`，删除同名旧套接字，路径被其他类型文件或符号链接占用时启动失败。连接按对端凭据核对 uid 与服务相同，同 uid 本就能读取 Token 文件，信任范围与 Bearer 令牌一致。帧格式与会话层规则见 [0014](0014-console.md)。停机时停止接受新连接，已附着的控制台随会话关闭收到结束原因，服务退出前删除套接字。

错误正文使用 [Error](0003-mcp.md)。认证与来源按入口规则；参数错误 400，未知资源或会话 404，方法不支持 405，状态冲突 409，超时 504，停机 503，其他内部或清理错误 500。管理 CLI 只读 Token 文件，禁用代理和重定向，关闭命令 HTTP 超时设为 60 秒。服务运行日志只记录阶段、别名、会话 ID、字节计数、状态和脱敏错误，不记录请求正文、Authorization、凭据和串口内容。

### 运行诊断

服务向 stderr 输出，unit 设置 `StandardError=journal`。用 `journalctl --user -u com-forward.service -n 100` 查看最近记录。默认 info，允许通过用户 unit 的 Environment 设置 `COM_FORWARD_LOG_LEVEL` 为 error、warn、info 或 debug，重启后生效。非法值启动时报错。debug 也只增加耗时、进程退出状态和连接代号，沿用相同的敏感信息限制。运行诊断与 [会话日志](0009-logging.md) 分开。
