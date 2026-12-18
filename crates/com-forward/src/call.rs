//! CLI 工具命令：由 MCP 工具定义生成同名子命令，经本机 `/mcp` 调用同一实现。
//! 这里只做参数转换、输出和退出码，参数校验和工具逻辑都在服务端。
use crate::{config::Paths, http, install};
use clap::{Arg, ArgAction, ArgMatches, Command};
use com_forward_protocol::CALL_BUDGET;
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeSet,
    io::{IsTerminal, Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

/// 服务端单次预算加 15 秒，覆盖序列化、日志 mark 和调度延迟。
pub const READ_TIMEOUT: Duration = Duration::from_secs(CALL_BUDGET.as_secs() + 15);
const PROTOCOL: &str = "2025-06-18";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// CLI 工具命令的 clientInfo 名称，服务据此把打开者记为 cli。
pub const CLIENT: &str = "com-forward-cli";

/// 参数值如何转换为 JSON。
#[derive(Clone, Debug, PartialEq)]
enum Kind {
    Text,
    Number,
    Bool,
    /// 带值为字符串，不带值为 true
    TextOrBool,
    /// 能按数字解析时为数字，否则为字符串
    TextOrNumber,
    /// 单个值为字符串，多个值为数组
    TextOrList,
    List(Box<Kind>),
    /// 嵌套对象本身：只写参数名表示空对象
    Object,
    /// 无法归类的类型，按 JSON 解析，失败时作为字符串
    Json,
}
/// 一个 CLI 参数与 arguments 中路径的对应。
#[derive(Clone, Debug)]
struct Field {
    id: String,
    path: Vec<String>,
    kind: Kind,
    help: String,
    /// schema 的 required 中列出（嵌套字段指在父对象中必填）
    required: bool,
}

fn resolve<'a>(root: &'a Value, s: &'a Value) -> &'a Value {
    match s["$ref"].as_str().and_then(|r| r.strip_prefix("#/")) {
        Some(r) => resolve(root, root.pointer(&format!("/{r}")).unwrap_or(&Value::Null)),
        None => s,
    }
}
/// 展开 anyOf、oneOf 与 $ref，去掉 null，返回各分支。
fn variants<'a>(root: &'a Value, s: &'a Value) -> Vec<&'a Value> {
    let s = resolve(root, s);
    for key in ["anyOf", "oneOf"] {
        if let Some(list) = s[key].as_array() {
            return list.iter().flat_map(|v| variants(root, v)).collect();
        }
    }
    if s["type"] == "null" {
        return vec![];
    }
    vec![s]
}
fn json_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}
fn types(root: &Value, s: &Value) -> BTreeSet<&'static str> {
    let mut set = BTreeSet::new();
    for v in variants(root, s) {
        match &v["type"] {
            Value::String(t) => {
                set.insert(match t.as_str() {
                    "integer" | "number" => "number",
                    "string" => "string",
                    "boolean" => "boolean",
                    "array" => "array",
                    "object" => "object",
                    _ => "other",
                });
            }
            Value::Array(list) => set.extend(
                list.iter()
                    .filter_map(|t| t.as_str())
                    .filter(|t| *t != "null")
                    .map(|t| match t {
                        "integer" | "number" => "number",
                        "string" => "string",
                        "boolean" => "boolean",
                        "array" => "array",
                        "object" => "object",
                        _ => "other",
                    }),
            ),
            _ => {
                if let Some(c) = v.get("const") {
                    set.insert(json_type(c));
                } else if let Some(list) = v["enum"].as_array() {
                    set.extend(list.iter().map(json_type).filter(|t| *t != "null"));
                } else {
                    set.insert("other");
                }
            }
        }
    }
    set
}
fn scalar(types: &BTreeSet<&str>) -> Kind {
    match types.iter().copied().collect::<Vec<_>>().as_slice() {
        ["string"] => Kind::Text,
        ["number"] => Kind::Number,
        ["boolean"] => Kind::Bool,
        ["boolean", "string"] => Kind::TextOrBool,
        ["number", "string"] => Kind::TextOrNumber,
        _ => Kind::Json,
    }
}
/// 字段描述：取字段自身的 description，没有时取 anyOf、oneOf 分支中的第一个。
fn description<'a>(root: &'a Value, s: &'a Value) -> Option<&'a str> {
    s["description"].as_str().or_else(|| {
        variants(root, s)
            .into_iter()
            .find_map(|v| v["description"].as_str())
    })
}
/// 帮助文本：字段描述加取值约束，均取自 schema。
fn help(root: &Value, s: &Value) -> String {
    let mut parts = vec![];
    let description = description(root, s);
    let mut values = vec![];
    let mut range = (None, None);
    // 字符串取值不加引号，便于直接照抄到命令行
    let text = |x: &Value| x.as_str().map_or_else(|| x.to_string(), str::to_owned);
    for v in variants(root, s) {
        if let Some(c) = v.get("const") {
            values.push(text(c));
        }
        if let Some(list) = v["enum"].as_array() {
            values.extend(list.iter().filter(|x| !x.is_null()).map(text));
        }
        range.0 = range.0.or(v["minimum"].as_u64());
        range.1 = range.1.or(v["maximum"].as_u64());
    }
    if let Some(d) = description {
        parts.push(d.to_owned());
    }
    if !values.is_empty() {
        parts.push(format!("取值 {}", values.join("、")));
    }
    match range {
        (Some(a), Some(b)) => parts.push(format!("范围 {a}～{b}")),
        (Some(a), None) => parts.push(format!("最小 {a}")),
        (None, Some(b)) => parts.push(format!("最大 {b}")),
        _ => {}
    }
    parts.join("。")
}
/// 按 schema 展开字段：snake_case 转 kebab-case，嵌套对象按路径展开。
fn fields(root: &Value, s: &Value, prefix: &[String], out: &mut Vec<Field>) {
    let s = resolve(root, s);
    let Some(props) = s["properties"].as_object() else {
        return;
    };
    let required = s["required"].as_array();
    for (name, schema) in props {
        let mut path = prefix.to_vec();
        path.push(name.clone());
        let id = path.join("-").replace('_', "-");
        let set = types(root, schema);
        let help = help(root, schema);
        let required = required.is_some_and(|r| r.contains(&json!(name)));
        if set.len() == 1 && set.contains("object") {
            out.push(Field {
                id,
                path: path.clone(),
                kind: Kind::Object,
                help,
                required,
            });
            for v in variants(root, schema) {
                fields(root, v, &path, out);
            }
            continue;
        }
        let kind = if set.contains("array") {
            let rest: BTreeSet<_> = set.iter().copied().filter(|t| *t != "array").collect();
            let items: BTreeSet<_> = variants(root, schema)
                .into_iter()
                .filter(|v| {
                    v["type"] == "array"
                        || v["type"]
                            .as_array()
                            .is_some_and(|t| t.contains(&json!("array")))
                })
                .flat_map(|v| types(root, &v["items"]))
                .collect();
            match (
                rest.iter().copied().collect::<Vec<_>>().as_slice(),
                scalar(&items),
            ) {
                ([], item) => Kind::List(Box::new(item)),
                (["string"], Kind::Text) => Kind::TextOrList,
                _ => Kind::Json,
            }
        } else {
            scalar(&set)
        };
        // 对象数组：每个值是一个 JSON 对象，可重复给出
        let help = if kind == Kind::List(Box::new(Kind::Json)) {
            format!("{help}。每个值为一个 JSON 对象，可重复")
        } else {
            help
        };
        out.push(Field {
            id,
            path,
            kind,
            help,
            required,
        });
    }
}
fn tool_fields(tool: &rmcp::model::Tool) -> Vec<Field> {
    let root = Value::Object((*tool.input_schema).clone());
    let mut out = vec![];
    fields(&root, &root, &[], &mut out);
    out
}
/// 顶层帮助列表中的摘要：工具描述的第一句。
pub fn summary(tool: &str) -> String {
    let t = http::tools().into_iter().find(|t| t.name == tool);
    let d = t.and_then(|t| t.description).unwrap_or_default();
    d.split('。').next().unwrap_or_default().to_owned()
}
/// 参数帮助：schema 的 required 标注加字段描述与取值约束。
fn arg_help(f: &Field) -> String {
    let mut parts = vec![];
    if f.required {
        parts.push(if f.path.len() == 1 {
            "必填".to_owned()
        } else {
            let parent = f.path[..f.path.len() - 1].join("-").replace('_', "-");
            format!("使用 --{parent} 时必填")
        });
    }
    if !f.help.is_empty() {
        parts.push(f.help.clone());
    }
    parts.join("。")
}
/// `--help` 尾部：工具定义中注册的示例，以及输出与退出码说明。
fn after_help(def: &http::Def) -> String {
    let mut out = String::from("示例（$SID 为 open 返回的 session_id）:\n");
    for (note, cmd) in def.examples {
        out.push_str(&format!("  # {note}\n  {cmd}\n"));
    }
    out.push_str(&format!(
        "\n输出: stdout 为结果 JSON（终端中缩进显示），stderr 为摘要或错误。\n退出码: {}。",
        exit_codes(&def.tool.name)
    ));
    out
}
fn arg(f: &Field) -> Arg {
    let a = Arg::new(f.id.clone())
        .long(f.id.clone())
        .value_name(f.id.to_uppercase().replace('-', "_"))
        .help(arg_help(f));
    match &f.kind {
        Kind::Object => a.action(ArgAction::SetTrue),
        Kind::Bool => a
            .num_args(0..=1)
            .require_equals(true)
            .default_missing_value("true")
            .value_name("BOOL"),
        Kind::TextOrBool => a
            .num_args(0..=1)
            .default_missing_value("true")
            .allow_hyphen_values(true),
        Kind::List(_) | Kind::TextOrList => a
            .action(ArgAction::Append)
            .num_args(1)
            .allow_hyphen_values(true),
        Kind::Text | Kind::Number | Kind::TextOrNumber | Kind::Json => {
            a.num_args(1).allow_hyphen_values(true)
        }
    }
}
/// 七个工具的同名子命令，说明、参数帮助和示例都取自工具定义。
pub fn commands() -> Vec<Command> {
    http::definitions()
        .iter()
        .map(|def| {
            let t = &def.tool;
            let fields = tool_fields(t);
            let ids: Vec<String> = fields.iter().map(|f| f.id.clone()).collect();
            Command::new(t.name.to_string())
                .about(t.description.as_deref().unwrap_or_default().to_owned())
                .after_help(after_help(def))
                // 必填参数排在前面，--json 排在最后
                .args(
                    fields
                        .iter()
                        .map(|f| arg(f).display_order(usize::from(!f.required))),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .value_name("JSON")
                        .help("原样传入整个参数对象（字段名为 snake_case），`-` 从 stdin 读取，与逐项参数互斥")
                        .display_order(2)
                        .conflicts_with_all(ids),
                )
        })
        .collect()
}
pub fn is_tool(name: &str) -> bool {
    http::tools().iter().any(|t| t.name == name)
}
fn convert(kind: &Kind, s: &str) -> Value {
    match kind {
        Kind::Text => json!(s),
        Kind::Bool | Kind::TextOrBool => match s {
            "true" => json!(true),
            "false" => json!(false),
            _ => json!(s),
        },
        // 无法解析时原样作为字符串，由服务端返回带字段路径的 INVALID_ARGUMENT
        Kind::Number | Kind::Json => serde_json::from_str::<Value>(s)
            .ok()
            .filter(|v| *kind == Kind::Json || v.is_number())
            .unwrap_or_else(|| json!(s)),
        Kind::TextOrNumber => s.parse::<u64>().map_or_else(|_| json!(s), |n| json!(n)),
        Kind::List(item) => convert(item, s),
        Kind::TextOrList | Kind::Object => json!(s),
    }
}
fn insert(args: &mut Map<String, Value>, path: &[String], value: Value) {
    let (last, parents) = path.split_last().unwrap();
    let mut map = args;
    for p in parents {
        let entry = map.entry(p.clone()).or_insert_with(|| json!({}));
        map = entry.as_object_mut().unwrap();
    }
    if !(value.is_object() && map.contains_key(last)) {
        map.insert(last.clone(), value);
    }
}
/// 由命令行参数组装 arguments；`--json` 原样使用。
pub fn arguments(tool: &str, m: &ArgMatches, stdin: &mut dyn Read) -> Result<Value, String> {
    if let Some(text) = m.get_one::<String>("json") {
        let text = if text == "-" {
            let mut s = String::new();
            stdin
                .read_to_string(&mut s)
                .map_err(|e| format!("读取 stdin 失败：{e}"))?;
            s
        } else {
            text.clone()
        };
        let v: Value =
            serde_json::from_str(&text).map_err(|e| format!("--json 不是合法 JSON：{e}"))?;
        if !v.is_object() {
            return Err("--json 须为 JSON 对象".into());
        }
        return Ok(v);
    }
    let t = http::tools().into_iter().find(|t| t.name == tool).unwrap();
    let mut args = Map::new();
    // 嵌套对象的字段排在对象本身之后，先建对象再填字段
    for f in tool_fields(&t) {
        let value = match &f.kind {
            Kind::Object => {
                if !m.get_flag(&f.id) {
                    continue;
                }
                json!({})
            }
            Kind::List(_) | Kind::TextOrList => {
                let Some(values) = m.get_many::<String>(&f.id) else {
                    continue;
                };
                let list: Vec<Value> = values.map(|s| convert(&f.kind, s)).collect();
                if f.kind == Kind::TextOrList && list.len() == 1 {
                    list.into_iter().next().unwrap()
                } else {
                    Value::Array(list)
                }
            }
            kind => {
                let Some(s) = m.get_one::<String>(&f.id) else {
                    continue;
                };
                convert(kind, s)
            }
        };
        insert(&mut args, &f.path, value);
    }
    Ok(Value::Object(args))
}

/// 本机服务地址与认证。
pub struct Endpoint {
    pub addr: SocketAddr,
    pub host: String,
    pub token: String,
    /// 服务端须与之相同的版本
    pub version: String,
}
/// 一次调用的输出：stdout 只有一个 JSON 或为空，stderr 给人看。
#[derive(Debug)]
pub struct Outcome {
    pub stdout: Option<String>,
    pub stderr: String,
    pub code: i32,
}
fn unreachable(message: String) -> Outcome {
    Outcome {
        stdout: None,
        stderr: message,
        code: 7,
    }
}
fn chunked(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = vec![];
    loop {
        let end = body.windows(2).position(|w| w == b"\r\n")?;
        let size = std::str::from_utf8(&body[..end]).ok()?;
        let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
        body = &body[end + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(body.get(..size)?);
        body = body.get(size + 2..)?;
    }
}
fn post(e: &Endpoint, id: u64, method: &str, params: Value) -> Result<Value, String> {
    let body = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string();
    let mut stream =
        TcpStream::connect_timeout(&e.addr, Duration::from_secs(2)).map_err(|err| {
            let hint = if matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::PermissionDenied
            ) {
                "。服务未运行，或连接被沙箱拦截，可改用 MCP 工具"
            } else {
                ""
            };
            format!("无法连接服务 {}：{err}{hint}", e.addr)
        })?;
    let io = |err: std::io::Error| format!("与服务通信失败：{err}");
    stream.set_read_timeout(Some(READ_TIMEOUT)).map_err(io)?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(io)?;
    write!(
        stream,
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAuthorization: Bearer {}\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nMCP-Protocol-Version: {PROTOCOL}\r\nContent-Length: {}\r\n\r\n{body}",
        e.host,
        e.token,
        body.len()
    )
    .map_err(io)?;
    let mut response = vec![];
    stream
        .take(64 << 20)
        .read_to_end(&mut response)
        .map_err(io)?;
    let split = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("服务响应不完整")?;
    let head = String::from_utf8_lossy(&response[..split]).to_ascii_lowercase();
    let mut body = response[split + 4..].to_vec();
    let status = head.split_whitespace().nth(1).unwrap_or_default();
    match status {
        "200" => {}
        "401" => return Err("认证失败：token 与服务不一致，请运行 com-forward restart".into()),
        other => return Err(format!("服务返回 HTTP {other}")),
    }
    let header = |name: &str| {
        head.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(':').map(str::trim))
    };
    if header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        body = chunked(&body).ok_or("服务响应分块格式错误")?;
    }
    let text = String::from_utf8(body).map_err(|_| "服务响应不是 UTF-8")?;
    // JSON 响应模式下直接是 JSON-RPC 响应；若服务改用 SSE，取 id 对应的那条
    let message = if header("content-type").is_some_and(|v| v.starts_with("text/event-stream")) {
        text.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .filter_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
            .find(|v| v["id"] == id)
            .ok_or("服务 SSE 响应中没有结果")?
    } else {
        serde_json::from_str(&text).map_err(|_| "服务响应不是 JSON")?
    };
    if let Some(err) = message.get("error") {
        return Err(format!("服务返回协议错误：{err}"));
    }
    Ok(message["result"].clone())
}
/// 帮助中的退出码说明，须与 success_code、error_code 一致。
fn exit_codes(tool: &str) -> String {
    let own = match tool {
        "expect" => "；ok=false 时为 1，超时为 3（按结果中的 next 续等），会话关闭为 4",
        "status" => "；带 --session-id 时任一项失败、跳过或不完整为 1",
        _ => "",
    };
    format!(
        "0 成功{own}。错误时 2 参数无效，4 会话不存在或已关闭，5 写入未确认（不要重发），\
         6 其他工具错误（code 见 stdout），7 服务不可达或版本不一致"
    )
}
/// 成功结果的退出码，按工具由结果字段推出（0013 §11.3）。
fn success_code(tool: &str, v: &Value) -> i32 {
    match tool {
        "expect" if v["ok"] == true => 0,
        "expect" => match v["ended_by"].as_str() {
            Some("timeout") => 3,
            Some("closed") => 4,
            _ => 1,
        },
        // 总览没有 ok 字段
        "status" if v.get("ok").is_some_and(|ok| ok != true) => 1,
        _ => 0,
    }
}
fn error_code(code: &str) -> i32 {
    match code {
        "INVALID_ARGUMENT" => 2,
        "SESSION_CLOSED" | "SESSION_NOT_FOUND" => 4,
        "WRITE_UNCERTAIN" => 5,
        _ => 6,
    }
}
/// 检查服务版本后调用工具。
pub fn invoke(e: &Endpoint, tool: &str, args: Value) -> Outcome {
    let client = json!({"name":CLIENT,"version":VERSION});
    let init = json!({"protocolVersion":PROTOCOL,"capabilities":{},"clientInfo":client});
    let info = match post(e, 1, "initialize", init) {
        Ok(v) => v,
        Err(m) => return unreachable(m),
    };
    let version = info["serverInfo"]["version"].as_str().unwrap_or_default();
    if version != e.version {
        return unreachable(format!(
            "服务版本 {version} 与 CLI 版本 {} 不一致，请运行 com-forward restart",
            e.version
        ));
    }
    // 无状态服务的 tools/call 看不到握手，clientInfo 随请求 _meta 再带一次
    let params =
        json!({"name":tool,"arguments":args,"_meta":{"io.modelcontextprotocol/clientInfo":client}});
    let result = match post(e, 2, "tools/call", params) {
        Ok(v) => v,
        Err(m) => return unreachable(m),
    };
    if result["isError"] == true {
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        let error: Value = serde_json::from_str(text).unwrap_or_default();
        let code = error["code"].as_str().unwrap_or("INTERNAL_ERROR");
        return Outcome {
            stdout: Some(text.to_owned()),
            stderr: format!("{code}：{}", error["message"].as_str().unwrap_or_default()),
            code: error_code(code),
        };
    }
    let value = result["structuredContent"].clone();
    Outcome {
        stdout: Some(value.to_string()),
        stderr: value["summary"].as_str().unwrap_or_default().to_owned(),
        code: success_code(tool, &value),
    }
}
/// 本机服务的调用端点。
pub fn local(paths: &Paths) -> anyhow::Result<Endpoint> {
    // 先确认监听者是本用户的服务，再发送 token
    install::owner(paths)?;
    Ok(Endpoint {
        addr: http::ADDRESS.parse()?,
        host: http::ADDRESS.into(),
        token: paths.token()?,
        version: VERSION.into(),
    })
}
/// 运行一个工具命令，返回进程退出码。
pub fn run(paths: anyhow::Result<Paths>, tool: &str, m: &ArgMatches) -> i32 {
    let args = match arguments(tool, m, &mut std::io::stdin()) {
        Ok(v) => v,
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };
    let outcome = match paths.and_then(|paths| local(&paths)) {
        Ok(e) => invoke(&e, tool, args),
        Err(err) => unreachable(format!(
            "无法连接服务：{err:#}。可运行 com-forward install 或检查 systemctl --user status com-forward.service；在沙箱中可改用 MCP 工具"
        )),
    };
    if let Some(out) = &outcome.stdout {
        // 管道和脚本中保持与 MCP 文本逐字节一致，终端中缩进显示
        if std::io::stdout().is_terminal()
            && let Ok(v) = serde_json::from_str::<Value>(out)
            && let Ok(pretty) = serde_json::to_string_pretty(&v)
        {
            println!("{pretty}");
        } else {
            println!("{out}");
        }
    }
    let stderr = hint(tool, &outcome);
    if !stderr.is_empty() {
        eprintln!("{stderr}");
    }
    outcome.code
}
/// INVALID_ARGUMENT 时在摘要后指出对应的命令行参数，如 `wait.until[0]` 对应 `--wait-until`。
fn hint(tool: &str, outcome: &Outcome) -> String {
    let field = outcome
        .stdout
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(|v| v["code"] == "INVALID_ARGUMENT")
        .and_then(|v| v["details"]["field"].as_str().map(str::to_owned));
    let Some(field) = field else {
        return outcome.stderr.clone();
    };
    let mut path = String::new();
    let mut depth = 0;
    for c in field.chars() {
        match c {
            '[' => depth += 1,
            ']' => depth -= 1,
            _ if depth > 0 => {}
            '.' | '_' => path.push('-'),
            c => path.push(c),
        }
    }
    let path = path.trim_matches('-');
    if path.is_empty() {
        return format!(
            "{}。运行 com-forward {tool} --help 查看用法",
            outcome.stderr
        );
    }
    format!(
        "{}：--{path}。运行 com-forward {tool} --help 查看用法",
        outcome.stderr
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(tool: &str, argv: &[&str]) -> Result<ArgMatches, clap::Error> {
        let cmd = commands()
            .into_iter()
            .find(|c| c.get_name() == tool)
            .unwrap();
        cmd.try_get_matches_from(std::iter::once(tool).chain(argv.iter().copied()))
    }
    fn build(tool: &str, argv: &[&str]) -> Value {
        arguments(tool, &matches(tool, argv).unwrap(), &mut std::io::empty()).unwrap()
    }

    #[test]
    fn schema_maps_every_field() {
        // C1：每个工具一个同名命令，每个字段（含嵌套）一个参数，无重名，帮助与 description 一致
        let tools = http::tools();
        let cmds = commands();
        assert_eq!(cmds.len(), 7);
        for (t, c) in tools.iter().zip(&cmds) {
            assert_eq!(c.get_name(), t.name);
            assert_eq!(
                c.get_about().unwrap().to_string(),
                t.description.as_deref().unwrap()
            );
            let fields = tool_fields(t);
            let mut ids: Vec<_> = fields.iter().map(|f| f.id.as_str()).collect();
            ids.push("json");
            let unique: BTreeSet<_> = ids.iter().collect();
            assert_eq!(unique.len(), ids.len(), "{} 参数重名", t.name);
            for f in &fields {
                assert_ne!(f.kind, Kind::Json, "{} {} 类型无法归类", t.name, f.id);
            }
            let root = Value::Object((*t.input_schema).clone());
            let count = |s: &Value| -> usize {
                fn walk(root: &Value, s: &Value) -> usize {
                    let s = resolve(root, s);
                    s["properties"].as_object().map_or(0, |p| {
                        p.values()
                            .map(|v| {
                                1 + variants(root, v)
                                    .iter()
                                    .map(|x| walk(root, x))
                                    .sum::<usize>()
                            })
                            .sum()
                    })
                }
                walk(&root, s)
            };
            assert_eq!(fields.len(), count(&root), "{}", t.name);
            let args: Vec<_> = c.get_arguments().map(|a| a.get_id().to_string()).collect();
            assert_eq!(args.len(), fields.len() + 1);
        }
        let kinds: Vec<_> = tool_fields(tools.iter().find(|t| t.name == "expect").unwrap())
            .into_iter()
            .map(|f| (f.id, f.kind))
            .collect();
        for (id, kind) in [
            ("command", Kind::TextOrList),
            ("interrupt", Kind::TextOrBool),
            ("exit-code", Kind::Bool),
            ("timeout-ms", Kind::Number),
            ("until", Kind::List(Box::new(Kind::Text))),
            ("continue", Kind::Text),
            ("observe", Kind::Bool),
            ("from", Kind::TextOrNumber),
            ("respond", Kind::List(Box::new(Kind::Json))),
        ] {
            assert!(
                kinds.contains(&(id.to_owned(), kind.clone())),
                "{id} {kinds:?}"
            );
        }
        let write = tool_fields(tools.iter().find(|t| t.name == "write").unwrap());
        let ids: Vec<_> = write.iter().map(|f| f.id.as_str()).collect();
        for id in [
            "wait",
            "wait-until",
            "wait-timeout-ms",
            "wait-max-bytes",
            "wait-encoding",
            "line-ending",
        ] {
            assert!(ids.contains(&id), "{ids:?}");
        }
    }

    #[test]
    fn arguments_follow_mechanical_rules() {
        // C2 的 CLI 一侧：逐项参数与 --json 组装出相同的 arguments
        let id = format!("s_{}", "0".repeat(32));
        let cases = [
            (
                "expect",
                vec![
                    "--session-id",
                    &id,
                    "--command",
                    "uname -a",
                    "--timeout-ms",
                    "600",
                    "--exit-code=false",
                ],
                json!({"session_id":id,"command":"uname -a","timeout_ms":600,"exit_code":false}),
            ),
            (
                "expect",
                vec![
                    "--session-id",
                    &id,
                    "--command",
                    "a",
                    "--command",
                    "-b",
                    "--until",
                    "# ",
                    "--interrupt",
                ],
                json!({"session_id":id,"command":["a","-b"],"until":["# "],"interrupt":true}),
            ),
            (
                "expect",
                vec!["--session-id", &id, "--interrupt", "x_1", "--exit-code"],
                json!({"session_id":id,"interrupt":"x_1","exit_code":true}),
            ),
            (
                "expect",
                vec!["--session-id", &id, "--observe", "--from", "unread"],
                json!({"session_id":id,"observe":true,"from":"unread"}),
            ),
            (
                "expect",
                vec!["--session-id", &id, "--observe", "--from", "4096"],
                json!({"session_id":id,"observe":true,"from":4096}),
            ),
            (
                "expect",
                vec![
                    "--session-id",
                    &id,
                    "--command",
                    "reboot",
                    "--respond",
                    r#"{"when":"Hit any key","send":" "}"#,
                    "--respond",
                    r#"{"when":"Enter","send":"","line_ending":"cr"}"#,
                ],
                json!({"session_id":id,"command":"reboot","respond":[{"when":"Hit any key","send":" "},{"when":"Enter","send":"","line_ending":"cr"}]}),
            ),
            (
                "write",
                vec![
                    "--session-id",
                    &id,
                    "--data",
                    "AT",
                    "--line-ending",
                    "crlf",
                    "--wait-until",
                    "OK",
                    "--wait-timeout-ms",
                    "100",
                ],
                json!({"session_id":id,"data":"AT","line_ending":"crlf","wait":{"until":["OK"],"timeout_ms":100}}),
            ),
            (
                "write",
                vec!["--session-id", &id, "--data", "x", "--wait"],
                json!({"session_id":id,"data":"x","wait":{}}),
            ),
            (
                "read",
                vec!["--session-id", &id, "--timeout-ms", "abc"],
                json!({"session_id":id,"timeout_ms":"abc"}),
            ),
            ("status", vec![], json!({})),
        ];
        for (tool, argv, want) in cases {
            assert_eq!(build(tool, &argv), want, "{tool} {argv:?}");
            let text = want.to_string();
            assert_eq!(build(tool, &["--json", &text]), want);
            let m = matches(tool, &["--json", "-"]).unwrap();
            assert_eq!(arguments(tool, &m, &mut text.as_bytes()).unwrap(), want);
        }
        // 参数无法组成 JSON 时退出码 2：clap 报错、非法 JSON、非对象、与逐项参数混用
        assert_eq!(matches("read", &["--bogus"]).unwrap_err().exit_code(), 2);
        assert_eq!(
            matches("read", &["--json", "{}", "--session-id", &id])
                .unwrap_err()
                .exit_code(),
            2
        );
        for bad in ["{", "[1]"] {
            let m = matches("read", &["--json", bad]).unwrap();
            assert!(arguments("read", &m, &mut std::io::empty()).is_err());
        }
    }

    /// 按 shell 规则拆分示例命令行，只支持单引号。
    fn words(line: &str) -> Vec<String> {
        let (mut out, mut cur, mut quoted, mut has) = (vec![], String::new(), false, false);
        for c in line.chars() {
            match c {
                '\'' => (quoted, has) = (!quoted, true),
                ' ' if !quoted => {
                    if has {
                        out.push(std::mem::take(&mut cur));
                    }
                    has = false;
                }
                c => (cur, has) = (cur + &c.to_string(), true),
            }
        }
        assert!(!quoted, "{line}");
        if has {
            out.push(cur);
        }
        out
    }

    #[test]
    fn examples_and_help_follow_definitions() {
        let defs = http::definitions();
        for def in &defs {
            let name = def.tool.name.as_ref();
            assert!(!def.examples.is_empty(), "{name} 缺少示例");
            // 示例与实际参数一致，且组装出的 arguments 是对象
            for (_, line) in def.examples {
                let argv = words(line);
                assert_eq!(argv[..2], ["com-forward", name], "{line}");
                let m = matches(
                    name,
                    &argv[2..].iter().map(String::as_str).collect::<Vec<_>>(),
                )
                .unwrap_or_else(|e| panic!("{line}\n{e}"));
                assert!(
                    arguments(name, &m, &mut std::io::empty())
                        .unwrap()
                        .is_object()
                );
            }
            let cmd = commands()
                .into_iter()
                .find(|c| c.get_name() == name)
                .unwrap();
            let help = cmd.get_after_help().unwrap().to_string();
            assert!(help.contains(&super::exit_codes(name)), "{name}");
            // schema 的 required 字段在帮助中标为必填，其余不标
            let required: Vec<&str> = def
                .tool
                .input_schema
                .get("required")
                .and_then(|r| r.as_array())
                .map(|r| r.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            for a in cmd.get_arguments().filter(|a| a.get_id() != "json") {
                let id = a.get_id().as_str().replace('-', "_");
                let help = a.get_help().unwrap().to_string();
                assert_eq!(
                    help.starts_with("必填"),
                    required.contains(&id.as_str()),
                    "{name} {id}: {help}"
                );
            }
            assert!(!summary(name).is_empty() && !summary(name).contains('。'));
        }
        let open = commands()
            .into_iter()
            .find(|c| c.get_name() == "open")
            .unwrap();
        // port 可由 device 代替，不是必填
        let port = open.get_arguments().find(|a| a.get_id() == "port").unwrap();
        assert_eq!(
            port.get_help().unwrap().to_string(),
            "串口名，如 COM4、/dev/ttyUSB0"
        );
    }

    #[test]
    fn invalid_argument_names_the_option() {
        let outcome = |field: &str| Outcome {
            stdout: Some(
                json!({"code":"INVALID_ARGUMENT","message":"参数无效","details":{"field":field}})
                    .to_string(),
            ),
            stderr: "INVALID_ARGUMENT：参数无效".into(),
            code: 2,
        };
        for (field, flag) in [
            ("session_id", "--session-id"),
            ("wait.until[0]", "--wait-until"),
            ("command[1]", "--command"),
        ] {
            assert_eq!(
                hint("write", &outcome(field)),
                format!(
                    "INVALID_ARGUMENT：参数无效：{flag}。运行 com-forward write --help 查看用法"
                )
            );
        }
        let other = Outcome {
            stdout: Some(json!({"code":"SESSION_NOT_FOUND","message":"会话不存在"}).to_string()),
            stderr: "SESSION_NOT_FOUND：会话不存在".into(),
            code: 4,
        };
        assert_eq!(hint("read", &other), other.stderr);
    }

    #[test]
    fn exit_codes() {
        for (v, code) in [
            (json!({"ok":true,"ended_by":"exit_code"}), 0),
            (json!({"ok":false,"ended_by":"timeout"}), 3),
            (json!({"ok":false,"ended_by":"closed"}), 4),
            (json!({"ok":false,"ended_by":"exit_code"}), 1),
            (json!({"ok":false,"ended_by":"interrupted"}), 1),
            (json!({"ok":false,"ended_by":"data_lost"}), 1),
        ] {
            assert_eq!(success_code("expect", &v), code, "{v}");
        }
        assert_eq!(success_code("status", &json!({"version":"1"})), 0);
        assert_eq!(success_code("status", &json!({"ok":false})), 1);
        assert_eq!(success_code("read", &json!({"matched":null})), 0);
        assert_eq!(success_code("close", &json!({"state":"closed"})), 0);
        for (code, exit) in [
            ("INVALID_ARGUMENT", 2),
            ("SESSION_CLOSED", 4),
            ("SESSION_NOT_FOUND", 4),
            ("WRITE_UNCERTAIN", 5),
            ("SESSION_BUSY", 6),
            ("DEVICE_NOT_READY", 6),
        ] {
            assert_eq!(error_code(code), exit);
        }
        assert_eq!(READ_TIMEOUT, Duration::from_secs(65));
        assert_eq!(
            chunked(b"3\r\nabc\r\n2;x\r\nde\r\n0\r\n\r\n").unwrap(),
            b"abcde"
        );
    }
}
