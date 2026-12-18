use crate::{
    Error, Result,
    config::{self, Paths},
    install,
    log::Logs,
    rx::Wait,
    session::{BUDGET, Open, Registry, Write},
    ssh::{Pool, Programs},
};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Path, Request, State},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use com_forward_protocol::CALL_BUDGET;
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use schemars::JsonSchema;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use tokio::time::{Instant, timeout, timeout_at};

pub const ADDRESS: &str = "127.0.0.1:17836";
// 停机：已提交的写入最多等满一次调用预算取得确认，再留 5 秒关闭通道、刷新日志和退出主连接。
pub const SHUTDOWN: Duration = Duration::from_secs(CALL_BUDGET.as_secs() + 5);
// 停机超时后运行时强制回收任务的时间。systemd 的 TimeoutStopSec 须再多留 10 秒。
pub const FORCE_STOP: Duration = Duration::from_secs(5);
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Empty {}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Host {
    #[schemars(regex(pattern = r"^[A-Za-z0-9][A-Za-z0-9_-]{0,62}$"))]
    host: String,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Id {
    #[schemars(regex(pattern = r"^s_[0-9a-f]{32}$"))]
    session_id: String,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Read {
    #[schemars(regex(pattern = r"^s_[0-9a-f]{32}$"))]
    session_id: String,
    #[schemars(range(min = 0, max = 9007199254740991u64))]
    cursor: Option<u64>,
    #[serde(flatten)]
    wait: Wait,
}

fn tool<T: JsonSchema>(name: &'static str, desc: &'static str) -> Tool {
    let mut schema = schemars::schema_for!(T).to_value();
    schema["additionalProperties"] = json!(false);
    Tool::new(name, desc, schema.as_object().unwrap().clone())
}
fn tools() -> Vec<Tool> {
    vec![
        tool::<Empty>(
            "serial_hosts",
            "列出已登记的主机别名和平台。后续操作请使用返回的别名。",
        ),
        tool::<Host>(
            "serial_list",
            "枚举指定主机的串口，不打开设备。busy 只表示本服务占用，外部占用在打开时检查。",
        ),
        tool::<Open>(
            "serial_open",
            "独占打开串口并开始持续接收。默认保存收发日志，敏感交互请从打开起选择 log_mode=off。返回共享会话 ID 和本机日志路径。",
        ),
        tool::<Empty>(
            "serial_sessions",
            "查找共享会话、状态、断开原因和游标。read_cursor 为共享读位置，可回看的范围是 base_cursor 到 end_cursor 之前。列举不续期。",
        ),
        tool::<Read>(
            "serial_read",
            "读取原始字节并移动共享读位置，显式 cursor 回看也会移动。带 until 默认等 3 秒，否则立即读。未匹配时用相同条件和 next_cursor 续读，省略 until 可取回保留的提示符前缀。断开后仍可读取尾部。",
        ),
        tool::<Write>(
            "serial_write",
            "实际发送一次数据。wait 从写前接收尾匹配并移动共享读位置，skipped_bytes 表示跳过量。等待超时请继续读。WRITE_UNCERTAIN 会关闭通道，响应丢失或写入未确认时禁止自动重发。",
        ),
        tool::<Id>(
            "serial_close",
            "关闭并释放共享会话，刷新已启用的日志。释放后所有客户端都无法再读缓冲区。操作冲突时返回 SESSION_BUSY。",
        ),
    ]
}
fn parse<T: DeserializeOwned>(v: Value) -> Result<T> {
    serde_path_to_error::deserialize(v).map_err(|e| {
        let mut path = e.path().to_string();
        let msg = e.inner().to_string();
        if (msg.starts_with("missing field") || msg.starts_with("unknown field"))
            && let Some(key) = msg.split('`').nth(1)
        {
            if path == "." {
                path = key.to_string()
            } else if !path.ends_with(key) {
                path.push('.');
                path.push_str(key)
            }
        }
        Error::field(path)
    })
}
#[derive(Clone)]
struct Api(Arc<Registry>, bool);
impl Api {
    async fn dispatch(&self, name: &str, args: Value) -> Result<Value> {
        let start = Instant::now();
        let deadline = start + BUDGET;
        let r = &self.0;
        if r.stopping.is_cancelled() {
            return Err(stopping());
        }
        match name {
            "serial_hosts" => {
                parse::<Empty>(args)?;
                let hosts: Vec<_> = r
                    .paths
                    .hosts()
                    .await?
                    .into_iter()
                    .map(|(host, h)| json!({"host":host,"platform":h.platform}))
                    .collect();
                Ok(json!({"hosts":hosts}))
            }
            "serial_list" | "serial_open" => tokio::select! {
                _=r.stopping.cancelled()=>Err(stopping()),
                result=timeout_at(deadline,async{
                    if name=="serial_list"{r.list(parse::<Host>(args)?.host,deadline).await}
                    else{r.open(parse(args)?,deadline).await}
                })=>result.map_err(|_|Error::timeout("channel"))?
            },
            "serial_sessions" => {
                parse::<Empty>(args)?;
                Ok(json!({"sessions":r.sessions()}))
            }
            "serial_read" => {
                let a: Read = parse(args)?;
                r.get(&a.session_id)?.read(a.cursor, a.wait, start).await
            }
            "serial_write" => {
                let a: Write = parse(args)?;
                r.get(&a.session_id)?.write(a, deadline).await
            }
            "serial_close" => close(r, &parse::<Id>(args)?.session_id, false).await,
            _ => Err(Error::field("name")),
        }
    }
}
fn stopping() -> Error {
    Error::stage("SERVICE_STOPPING", "shutdown", "服务正在停止")
}
async fn close(r: &Registry, id: &str, force: bool) -> Result<Value> {
    timeout(BUDGET, r.get(id)?.close(force, "USER_CLOSED"))
        .await
        .map_err(|_| {
            let mut e = Error::timeout("close");
            e.message = "会话仍在关闭，请查询会话列表".into();
            e.details["released"] = json!(false);
            e
        })?
}
impl ServerHandler for Api {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new("com-forward", env!("CARGO_PKG_VERSION")),
        )
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()))
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        if !matches!(
            request.name.as_ref(),
            "serial_hosts"
                | "serial_list"
                | "serial_open"
                | "serial_sessions"
                | "serial_read"
                | "serial_write"
                | "serial_close"
        ) {
            return Err(ErrorData::invalid_params("未知工具", None));
        }
        let args = Value::Object(request.arguments.unwrap_or_default());
        let start = Instant::now();
        let result = tokio::select! {
            biased;
            _=ctx.ct.cancelled()=>return Err(ErrorData::internal_error("请求已取消",None)),
            value=self.dispatch(&request.name,args)=>value
        };
        if self.1 {
            eprintln!(
                "{} {} ms {}",
                request.name,
                start.elapsed().as_millis(),
                result.as_ref().err().map_or("ok", |e| e.code)
            );
        }
        Ok(match result {
            Ok(value) => CallToolResult::structured(value),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(json!(e).to_string())]),
        }
        .into())
    }
}

#[derive(Clone)]
struct Gate {
    bearer: Arc<String>,
    hosts: [String; 2],
}
async fn protect(State(gate): State<Gate>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let mut auth = headers.get_all(header::AUTHORIZATION).iter();
    if !auth
        .next()
        .is_some_and(|v| bool::from(v.as_bytes().ct_eq(gate.bearer.as_bytes())))
        || auth.next().is_some()
    {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    }
    let mut hosts = headers.get_all(header::HOST).iter();
    let Some(host) = hosts.next().and_then(|v| v.to_str().ok()) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let mut origins = headers.get_all(header::ORIGIN).iter();
    if hosts.next().is_some()
        || !gate.hosts.iter().any(|h| h == host)
        || origins
            .next()
            .is_some_and(|v| v.as_bytes() != format!("http://{host}").as_bytes())
        || origins.next().is_some()
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    if req.uri().query().is_some() {
        return Error::field("query").into_response();
    }
    if headers.contains_key(header::CONTENT_ENCODING)
        || req.method() == Method::POST
            && !headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|s| {
                    s.split(';')
                        .next()
                        .unwrap()
                        .trim()
                        .eq_ignore_ascii_case("application/json")
                })
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    if req.uri().path() == "/mcp" && req.method() == Method::GET {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let (parts, body) = req.into_parts();
    let Ok(bytes) = to_bytes(body, 1 << 20).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    if parts.uri.path().starts_with("/admin/")
        && match parts.method {
            Method::GET => !bytes.is_empty(),
            Method::POST => serde_json::from_slice::<Empty>(&bytes).is_err(),
            _ => false,
        }
    {
        return Error::field("body").into_response();
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self.code {
            "INVALID_ARGUMENT" => StatusCode::BAD_REQUEST,
            "SESSION_NOT_FOUND" => StatusCode::NOT_FOUND,
            "SESSION_BUSY" | "SESSION_CLOSED" => StatusCode::CONFLICT,
            "OPERATION_TIMEOUT" => StatusCode::GATEWAY_TIMEOUT,
            "SERVICE_STOPPING" => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, Json(self)).into_response()
    }
}
async fn status(State(r): State<Arc<Registry>>) -> Json<Value> {
    let sessions = r.sessions();
    let open = sessions.iter().filter(|s| s["state"] == "open").count();
    let (quota, used) = r.log_usage();
    Json(
        json!({"version":env!("CARGO_PKG_VERSION"),"pid":std::process::id(),"started_at":r.started,"open_sessions":open,"closed_sessions":sessions.len()-open,"masters":r.pool.count(),"log_quota_bytes":quota,"log_used_bytes":used}),
    )
}
async fn sessions(State(r): State<Arc<Registry>>) -> Json<Value> {
    Json(json!({"sessions":r.sessions()}))
}
async fn force(State(r): State<Arc<Registry>>, Path(id): Path<String>) -> Result<Json<Value>> {
    close(&r, &id, true).await.map(Json)
}
fn transport_config(hosts: &[String; 2]) -> StreamableHttpServerConfig {
    StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_allowed_hosts(hosts.clone())
        .with_allowed_origins(hosts.iter().map(|h| format!("http://{h}")))
}
fn router(r: Arc<Registry>, token: String, port: u16) -> Router {
    let hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    let config = transport_config(&hosts);
    let api = Api(
        r.clone(),
        std::env::var("COM_FORWARD_LOG_LEVEL").as_deref() == Ok("debug"),
    );
    let mcp: StreamableHttpService<Api, LocalSessionManager> =
        StreamableHttpService::new(move || Ok(api.clone()), Default::default(), config);
    Router::new()
        .route_service("/mcp", mcp)
        .route("/admin/v1/status", get(status))
        .route("/admin/v1/sessions", get(sessions))
        .route("/admin/v1/sessions/{id}/close", post(force))
        .with_state(r)
        .layer(middleware::from_fn_with_state(
            Gate {
                hosts,
                bearer: Arc::new(format!("Bearer {token}")),
            },
            protect,
        ))
}

pub fn serve(paths: Paths) -> anyhow::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let level = std::env::var("COM_FORWARD_LOG_LEVEL").unwrap_or_else(|_| "info".into());
    anyhow::ensure!(
        matches!(level.as_str(), "error" | "warn" | "info" | "debug"),
        "COM_FORWARD_LOG_LEVEL 无效"
    );
    config::directory(&paths.run)?;
    let lock = config::lock_file(&paths.run.join("service.lock"))?;
    lock.try_lock()?;
    let token = paths.token()?;
    paths.snapshot()?;
    paths.private("known_hosts")?;
    let release = std::env::current_exe()?.parent().unwrap().to_owned();
    let hashes = install::verify(&release)?;
    let pool = Pool::new(paths.clone(), Programs::default(), release, hashes);
    config::directory(paths.logs.parent().unwrap())?;
    let (service, _) = paths.service()?;
    let logs = Logs::recover(paths.logs.clone(), service.log_quota_mib() << 20)?;
    let r = Registry::new(paths, pool, logs);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let mut term = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let listener = tokio::net::TcpListener::bind(ADDRESS).await?;
        if matches!(level.as_str(), "info" | "debug") {
            eprintln!("com-forward {} 已启动 {ADDRESS}", env!("CARGO_PKG_VERSION"))
        }
        let server = axum::serve(listener, router(r.clone(), token, 17836))
            .with_graceful_shutdown(r.stopping.clone().cancelled_owned());
        let mut task = tokio::spawn(std::future::IntoFuture::into_future(server));
        tokio::select! {
            result=&mut task=>{result??;anyhow::bail!("监听意外结束")}
            _=term.recv()=>{}
            _=interrupt.recv()=>{}
        }
        timeout(SHUTDOWN, async {
            r.shutdown().await?;
            task.await??;
            Ok::<_, anyhow::Error>(())
        })
        .await?
    });
    runtime.shutdown_timeout(FORCE_STOP);
    result
}
#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;
