use super::*;
use std::{collections::HashMap, fs, os::unix::fs::PermissionsExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

struct Fixture {
    dir: tempfile::TempDir,
    api: Api,
}
/// 使用 Fixture 编译出的模拟 ssh 的连接池；模拟 Worker 的行为由 root/failure 决定。
fn fake_pool(paths: &Paths, root: &std::path::Path) -> Pool {
    let fake = root.join("ssh");
    Pool::new(
        paths.clone(),
        Programs {
            ssh: fake.clone(),
            sftp: fake,
        },
        root.into(),
        HashMap::from([("windows-x64".to_string(), [1; 32])]),
    )
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // 根目录充当状态目录（logs、snapshots 的父目录），与实际安装一样为 0700
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
        let fake = root.join("ssh");
        let source =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/mock_ssh.rs");
        assert!(
            std::process::Command::new("rustc")
                .args(["--edition", "2024"])
                .arg(source)
                .arg("-o")
                .arg(&fake)
                .status()
                .unwrap()
                .success()
        );
        let paths = Paths {
            home: root.into(),
            config: root.join("c"),
            data: root.join("d"),
            run: root.join("r"),
            logs: root.join("logs"),
            unit: root.join("unit"),
        };
        config::directory(&paths.config).unwrap();
        config::directory(&paths.run).unwrap();
        let host = json!({"platform":"windows-x64","address":"192.0.2.1","user":"test user","port":22,"auth":{"kind":"key","identity_file":root.join("test_key")}});
        let file = paths.config.join("hosts.json");
        fs::write(root.join("test_key"), "test").unwrap();
        fs::write(&file, json!({"schema":1,"hosts":{"dev":host}}).to_string()).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        let worker = root.join("workers/windows-x64/com-forward-worker.exe");
        fs::create_dir_all(worker.parent().unwrap()).unwrap();
        fs::write(worker, "test").unwrap();
        let pool = fake_pool(&paths, root);
        // 非默认限额，用于确认 status 报告的是实际生效值
        let logs = Logs::recover(paths.logs.clone(), 512 << 20).unwrap();
        Self {
            dir,
            api: Api(Registry::new(paths, pool, logs), false),
        }
    }
    fn events(&self, event: &str) -> usize {
        fs::read_to_string(self.dir.path().join("events"))
            .unwrap_or_default()
            .lines()
            .filter(|s| *s == event)
            .count()
    }
    fn fail(&self, stage: &str) {
        fs::write(self.dir.path().join("failure"), stage).unwrap()
    }
    async fn open(&self, port: &str) -> Result<Value> {
        self.api
            .dispatch("open", json!({"host":"dev","port":port,"log_mode":"off"}))
            .await
    }
}
async fn request(port: u16, method: &str, path: &str, headers: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost:{port}\r\n{headers}Accept: application/json, text/event-stream\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut result = String::new();
    stream.read_to_string(&mut result).await.unwrap();
    let (headers, body) = result.split_once("\r\n\r\n").unwrap();
    let code = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
    (code, body.into())
}
const AUTH: &str = "Authorization: Bearer test-only\r\n";
/// 0015 需求开始前七个工具定义的合计字节数（tools/list 中逐个序列化），含 CLI 帮助补充的字段描述。
const TOOLS_BASE: usize = 8528;
/// 同一基线中 expect 与 status 的字节数，0013 要求不超过 3 KiB。
const EXPECT_STATUS_BASE: usize = 3066;
/// 已实现的 0015 需求数，每项新增不超过 1 KiB。
const REQ_0015: usize = 5;
async fn rpc(port: u16, method: &str, params: Value) -> Value {
    let body = json!({"jsonrpc":"2.0","id":2,"method":method,"params":params}).to_string();
    let (status, text) = request(
        port,
        "POST",
        "/mcp",
        &format!("{AUTH}Origin: http://localhost:{port}\r\n"),
        &body,
    )
    .await;
    assert_eq!(status, 200, "{text}");
    let json: Value = serde_json::from_str(&text).unwrap_or_else(|_| panic!("{text}"));
    assert!(json.get("error").is_none(), "{text}");
    json["result"].clone()
}
async fn call(port: u16, name: &str, args: Value) -> Value {
    let result = rpc(port, "tools/call", json!({"name":name,"arguments":args})).await;
    if result["isError"] == true {
        return serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    }
    assert_eq!(result["isError"], false, "{result}");
    result["structuredContent"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_http() {
    timeout(Duration::from_secs(20),async{
        let f=Fixture::new();
        let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port=listener.local_addr().unwrap().port();
        let app=router(f.api.0.clone(),"test-only".into(),port);
        let task=tokio::spawn(async move{axum::serve(listener,app).await.unwrap()});
        assert_eq!(request(port,"POST","/mcp","","{}").await.0,401);
        assert_eq!(request(port,"GET","/mcp",AUTH,"").await.0,405);
        assert_eq!(request(port,"POST","/mcp",&format!("{AUTH}Origin: http://127.0.0.1:{port}\r\n"),"{}").await.0,403);
        assert_eq!(request(port,"POST","/mcp",AUTH,&" ".repeat((1<<20)+1)).await.0,413);
        let init=rpc(port,"initialize",json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}})).await;
        assert_eq!(init["serverInfo"]["name"],"com-forward");
        // M1'：instructions 存在且不超过 800 字
        assert_eq!(init["instructions"],INSTRUCTIONS);
        assert!(INSTRUCTIONS.chars().count()<=800,"{}",INSTRUCTIONS.chars().count());
        let notification=json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        assert_eq!(request(port,"POST","/mcp",AUTH,&notification.to_string()).await.0,202);
        let list=rpc(port,"tools/list",json!({})).await;
        let tools=list["tools"].as_array().unwrap();
        let mut names:Vec<_>=tools.iter().map(|t|t["name"].as_str().unwrap()).collect();
        names.sort();
        assert_eq!(names,["close","expect","list","open","read","status","write"]);
        let read_schema=tools.iter().find(|t|t["name"]=="read").unwrap();
        assert_eq!(read_schema["inputSchema"]["properties"]["timeout_ms"]["maximum"],com_forward_protocol::CALL_BUDGET_MS,"{read_schema}");
        for tool in tools{
            assert_eq!(tool["inputSchema"]["additionalProperties"],false);
            assert!(include_str!("../../../docs/0003-mcp.md").contains(&format!("| {} | {} |",tool["name"].as_str().unwrap(),tool["description"].as_str().unwrap())),"{}",tool["name"]);
        }
        // M1'：expect 与 status 合计不超过 3 KiB（0013）；0015 每项需求新增的 schema 与描述不超过 1 KiB
        let size=|t:&Value|t.to_string().len();
        let new:usize=tools.iter().filter(|t|t["name"]=="expect"||t["name"]=="status").map(size).sum();
        assert!(new<=EXPECT_STATUS_BASE+REQ_0015*1024,"expect+status {new} 字节");
        let total:usize=tools.iter().map(size).sum();
        assert!(total<=TOOLS_BASE+REQ_0015*1024,"tools/list {total} 字节");
        let overview=call(port,"status",json!({})).await;
        assert_eq!(overview["version"],env!("CARGO_PKG_VERSION"));
        assert_eq!(overview["hosts"],json!([{"host":"dev","platform":"windows-x64"}]));
        assert_eq!(overview["profiles"][0]["name"],"linux-sh");
        assert_eq!(overview["log_quota_bytes"],512u64<<20);
        assert_eq!(call(port,"status",json!({"label":"x"})).await["code"],"INVALID_ARGUMENT");
        assert_eq!(call(port,"open",json!({"host":"dev","port":"com4","other":null})).await["code"],"INVALID_ARGUMENT");
        assert_eq!(f.events("master"),0);
        let (a,b,ports)=tokio::join!(call(port,"open",json!({"host":"dev","port":"com4","log_mode":"off","baud_rate":null})),f.open("COM3"),call(port,"list",json!({"host":"dev"})));
        assert!(a["session_id"].is_string(),"{a}");
        assert!(a["log_path"].is_null());
        assert_eq!(ports["ports"][2]["port"],"COM4","{ports}");
        assert_eq!(f.events("master"),1);
        assert_eq!(f.events("put"),1);
        assert_eq!(f.events("exec"),3);
        assert_eq!(f.open("COM4").await.unwrap_err().code,"PORT_BUSY");
        let id=&a["session_id"];
        let result=call(port,"status",json!({})).await;
        assert_eq!(result["sessions"].as_array().unwrap().len(),2);
        let read=call(port,"read",json!({"session_id":id,"until":["OK"]})).await;
        assert_eq!(read["matched"],"OK","{read}");
        let write=call(port,"write",json!({"session_id":id,"data":"AT","line_ending":"crlf","wait":{"until":["AT"]}})).await;
        assert_eq!(write["data"],"AT","{write}");
        assert_eq!(write["skipped_bytes"],0);
        assert_eq!(call(port,"read",json!({"session_id":id})).await["data"],"\r\n");
        let written=call(port,"write",json!({"session_id":id,"data":"ff","encoding":"hex","wait":null})).await;
        assert_eq!(written,json!({"written_bytes":1}));
        assert_eq!(call(port,"write",json!({"session_id":id,"data":"A","wait":{}})).await["data"],"A");
        assert_eq!(call(port,"close",json!({"session_id":id})).await["state"],"closed");
        assert_eq!(call(port,"read",json!({"session_id":id})).await["code"],"SESSION_NOT_FOUND");
        let path=format!("/admin/v1/sessions/{}/close",b.unwrap()["session_id"].as_str().unwrap());
        assert_eq!(request(port,"POST",&path,AUTH,"{}").await.0,200);
        let (code,text)=request(port,"GET","/admin/v1/status",AUTH,"").await;
        assert_eq!(code,200,"{text}");
        let status:serde_json::Value=serde_json::from_str(&text).unwrap();
        assert_eq!(status["log_quota_bytes"],512u64<<20,"{status}");
        assert_eq!(status["log_used_bytes"],0,"{status}");
        assert_eq!(fs::read_dir(&f.api.0.paths.logs).unwrap().count(),0);
        f.api.0.shutdown().await.unwrap();
        assert_eq!(f.events("exit"),1);
        task.abort();
    }).await.unwrap()
}

#[tokio::test]
async fn prune_remote_workers() {
    timeout(Duration::from_secs(20), async {
        let f = Fixture::new();
        // 模拟 sftp 的远端主目录就是 Fixture 根目录
        let root = f.dir.path();
        // 参数重复到 64 个字符，Fixture 的当前摘要为 32 个字节 0x01
        let old = |c: &str| format!("com-forward-worker-{}.exe", c.repeat(64 / c.len()));
        let current = old("01");
        let stale = [old("a"), old("b")];
        let kept = [
            format!("com-forward-worker-{}", "a".repeat(64)),
            format!("{}.tmp-0123456789ab", old("c")),
            old("A"),
            "com-forward-worker-old.exe".to_string(),
        ];
        for name in stale.iter().chain(&kept) {
            fs::write(root.join(name), "old").unwrap();
        }
        let close = |id: Value| f.api.dispatch("close", json!({"session_id":id}));
        // 删除失败不影响打开，旧文件保留
        f.fail("rm");
        let opened = f.open("COM4").await.unwrap();
        assert_eq!(f.events("rm"), 2);
        assert!(stale.iter().all(|n| root.join(n).exists()));
        close(opened["session_id"].clone()).await.unwrap();
        // 同一代主连接已部署，不再列目录和删除；exec 失败后下次打开重新列出并重试
        f.fail("exec");
        assert_eq!(f.open("COM4").await.unwrap_err().details["stage"], "exec");
        assert_eq!(f.events("ls"), 1);
        f.fail("");
        let opened = f.open("COM4").await.unwrap();
        assert_eq!(f.events("ls"), 2);
        assert_eq!(f.events("rm"), 4);
        assert!(stale.iter().all(|n| !root.join(n).exists()));
        assert!(kept.iter().all(|n| root.join(n).exists()));
        assert!(root.join(&current).exists());
        close(opened["session_id"].clone()).await.unwrap();
        // 没有旧文件时不增加 sftp 调用
        f.fail("exec");
        f.open("COM4").await.unwrap_err();
        f.fail("");
        let opened = f.open("COM4").await.unwrap();
        assert_eq!(f.events("ls"), 3);
        assert_eq!(f.events("rm"), 4);
        close(opened["session_id"].clone()).await.unwrap();
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn deployment_and_failures() {
    timeout(Duration::from_secs(20), async {
        let f = Fixture::new();
        for (failure, code, stage) in [
            ("auth", "AUTH_FAILED", "connect"),
            ("ls", "DEPLOY_FAILED", "stat"),
            ("put", "DEPLOY_FAILED", "put"),
            ("rename", "DEPLOY_FAILED", "rename"),
            ("exec", "DEPLOY_FAILED", "exec"),
            ("hello", "HANDSHAKE_FAILED", "hello"),
            ("hash", "HANDSHAKE_FAILED", "hello"),
            ("denied", "PERMISSION_DENIED", "channel"),
        ] {
            f.fail(failure);
            let error = f.open("COM4").await.unwrap_err();
            assert_eq!(error.code, code, "{failure} {error}");
            assert_eq!(error.details["stage"], stage);
            assert!(f.api.0.sessions().is_empty());
        }
        f.fail("disconnect");
        let opened = f.open("COM4").await.unwrap();
        let id = &opened["session_id"];
        let args = json!({"session_id":id,"data":"AT"});
        let result = f.api.dispatch("write", args.clone()).await.unwrap_err();
        assert_eq!(result.code, "WRITE_UNCERTAIN");
        assert_eq!(
            f.api.dispatch("write", args).await.unwrap_err().code,
            "SESSION_CLOSED"
        );
        assert_eq!(f.events("write"), 1);
        let value = f
            .api
            .dispatch("read", json!({"session_id":id}))
            .await
            .unwrap();
        assert_eq!(value["state"], "closed");
        assert_eq!(value["data"], "OKAT");
        f.api.0.shutdown().await.unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn cancellation_and_log() {
    timeout(Duration::from_secs(15),async{
        let f=Fixture::new();
        let opened=f.api.dispatch("open",json!({"host":"dev","port":"COM4"})).await.unwrap();
        let id=&opened["session_id"];
        let path=std::path::Path::new(opened["log_path"].as_str().unwrap());
        let s=f.api.0.get(id.as_str().unwrap()).unwrap();
        let query=json!({"session_id":id,"until":["OK"]});
        assert_eq!(f.api.dispatch("read",query.clone()).await.unwrap()["matched"],"OK");
        let mut wait=Box::pin(f.api.dispatch("read",query));
        tokio::select!{
            biased;
            _=&mut wait=>panic!("读取提前结束"),
            _=tokio::task::yield_now()=>{}
        }
        assert_eq!(s.close(false,"USER_CLOSED").await.unwrap_err().code,"SESSION_BUSY");
        drop(wait);
        for (args,code) in [
            (json!({"session_id":id,"data":"0 f","encoding":"hex"}),"INVALID_ARGUMENT"),
            (json!({"session_id":id,"data":"AT","wait":{"max_bytes":4,"until":["login:"]}}),"INVALID_ARGUMENT"),
            (json!({"session_id":id,"data":"a".repeat(65535),"line_ending":"crlf"}),"WRITE_TOO_LARGE")
        ]{
            assert_eq!(f.api.dispatch("write",args).await.unwrap_err().code,code)
        }
        assert_eq!(f.events("write"),0);
        let reply=f.api.dispatch("write",json!({"session_id":id,"data":"AT","line_ending":"crlf","wait":{"until":["AT"]}})).await.unwrap();
        assert_eq!(reply["cursor"],2);
        let close=s.close(false,"USER_CLOSED").await.unwrap();
        assert_eq!(close["state"],"closed");
        let lines:Vec<Value>=fs::read_to_string(path).unwrap().lines().map(|line|serde_json::from_str(line).unwrap()).collect();
        assert_eq!(lines[0]["data"],"OKAT\r\n");
        assert_eq!(lines[1]["data"],"AT\r\n");
        assert_eq!(lines[1]["dir"],"tx");
        f.fail("blocked");
        let id=f.open("COM4").await.unwrap()["session_id"].clone();
        let mut write=Box::pin(f.api.dispatch("write",json!({"session_id":id,"data":"test"})));
        tokio::select!{
            biased;
            _=&mut write=>panic!("写入提前结束"),
            _=async{while f.events("write")<2{tokio::time::sleep(Duration::from_millis(5)).await}}=>{}
        }
        let session=f.api.0.get(id.as_str().unwrap()).unwrap();
        let (result,forced)=tokio::join!(write,session.close(true,"USER_CLOSED"));
        assert_eq!(result.unwrap_err().code,"WRITE_UNCERTAIN");
        assert!(forced.is_ok());
        assert_eq!(f.events("write"),2);
        f.api.0.shutdown().await.unwrap()
    }).await.unwrap()
}
#[test]
fn strict_inputs() {
    assert!(parse::<Read>(json!({"session_id":"x","unused":null})).is_err());
    assert!(parse::<Read>(json!({"session_id":"x","timeout_ms":null,"until":null})).is_ok());
    assert!(parse::<Write>(json!({"session_id":"x","data":null})).is_err());
    assert!(parse::<Write>(json!({"session_id":"x","data":"A","wait":{"cursor":null}})).is_err());
    assert!(parse::<Write>(json!({"session_id":"x","data":"A","wait":{"until":[null]}})).is_err());
    let schema = serde_json::to_value(tools()).unwrap();
    for tool in schema.as_array().unwrap() {
        let props = &tool["inputSchema"]["properties"];
        if tool["name"] == "read" {
            assert_eq!(props["timeout_ms"]["maximum"], 50000);
            assert!(props.get("until").is_some());
        }
    }
}

#[tokio::test]
async fn master_deadlines_and_cancellation() {
    let f = Fixture::new();
    f.fail("delay");
    let (cancelled, active) = tokio::join!(
        timeout(Duration::from_millis(50), f.open("COM1")),
        f.open("COM3")
    );
    assert!(cancelled.is_err());
    let id = active.unwrap()["session_id"].clone();
    assert_eq!(f.events("master"), 1);
    f.api
        .dispatch("close", json!({"session_id":id}))
        .await
        .unwrap();
    tokio::task::yield_now().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(599)).await;
    tokio::time::resume();
    assert_eq!(f.events("exit"), 0);
    let id = f.open("COM1").await.unwrap()["session_id"].clone();
    assert_eq!(f.events("master"), 1);
    f.api
        .dispatch("close", json!({"session_id":id}))
        .await
        .unwrap();
    tokio::task::yield_now().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(601)).await;
    tokio::time::resume();
    timeout(Duration::from_secs(3), async {
        while f.events("exit") == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    f.api.0.shutdown().await.unwrap();
    assert_eq!(f.events("exit"), 1);
    assert_eq!(f.events("check"), 1);
}

#[tokio::test]
async fn socket_lost_and_master_exit() {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let f = Fixture::new();
    f.open("COM1").await.unwrap();
    f.open("COM3").await.unwrap();
    let socket = fs::read_dir(&f.api.0.paths.run)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut master = UnixStream::connect(&socket).unwrap();
    fs::remove_file(&socket).unwrap();
    assert_eq!(f.open("COM4").await.unwrap_err().code, "SSH_FAILED");
    assert_eq!(f.events("master"), 1);
    master.write_all(&[1]).unwrap();
    timeout(Duration::from_secs(3), async {
        while f.api.0.sessions().iter().any(|s| s["state"] == "open") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let sessions = f.api.0.sessions();
    assert_eq!(sessions[0]["reason"]["code"], "SSH_FAILED");
    assert_eq!(sessions[0]["reason"], sessions[1]["reason"]);
    f.api.0.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "手动测量回环 HTTP 进程和模拟通道 RSS"]
async fn profile_rss() {
    fn rss(pid: u32) -> u64 {
        let data = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        data.lines()
            .find(|s| s.starts_with("VmRSS:"))
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap()
    }
    let f = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = router(f.api.0.clone(), "test-only".into(), port);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    f.fail("stream");
    let mut children = Vec::new();
    for phase in ["idle", "rx", "clients"] {
        if phase == "rx" {
            f.open("COM4").await.unwrap();
            for item in fs::read_dir("/proc").unwrap() {
                let Ok(pid) = item.unwrap().file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                if fs::read_link(format!("/proc/{pid}/exe"))
                    .is_ok_and(|p| p == f.dir.path().join("ssh"))
                {
                    children.push(pid)
                }
            }
            assert_eq!(children.len(), 2);
        }
        let mut samples = vec![];
        for _ in 0..30 {
            if phase == "clients" {
                let (a, b) = tokio::join!(
                    call(port, "status", json!({})),
                    call(port, "status", json!({}))
                );
                assert_eq!(
                    a["sessions"][0]["session_id"],
                    b["sessions"][0]["session_id"]
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            samples.push(rss(std::process::id()));
        }
        samples.sort();
        println!(
            "{phase} median {} KiB, children {:?} KiB",
            samples[15],
            children.iter().map(|&id| rss(id)).collect::<Vec<_>>()
        );
    }
    f.api.0.shutdown().await.unwrap();
    task.abort()
}

#[tokio::test]
async fn delayed_ack_uses_original_deadline() {
    let f = Fixture::new();
    f.fail("delayed_ack");
    let id = f.open("COM4").await.unwrap()["session_id"].clone();
    let result = f
        .api
        .dispatch("read", json!({"session_id":id,"until":["OK"]}))
        .await
        .unwrap();
    assert_eq!(result["matched"], "OK");
    let api = f.api.clone();
    let start = Instant::now();
    let task = tokio::spawn(async move {
        api.dispatch(
            "write",
            json!({"session_id":id,"data":"AT","wait":{"until":["OK"]}}),
        )
        .await
        .unwrap()
    });
    for n in 0..=4 {
        let (event, count) = if n == 0 { ("write", 1) } else { ("ping", n) };
        timeout(Duration::from_secs(2), async {
            while f.events(event) < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(if n == 4 { 9 } else { 10 })).await;
        tokio::time::resume();
    }
    fs::write(f.dir.path().join("ack"), b"").unwrap();
    let v = timeout(Duration::from_millis(1500), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v["data"], "AT");
    assert_eq!(v["matched"], Value::Null);
    assert_eq!(v["cursor"], 2);
    assert!(start.elapsed() >= Duration::from_secs(50));
    assert_eq!(f.events("write"), 1);
    f.api.0.shutdown().await.unwrap()
}

#[derive(Clone)]
struct Progress;
impl ServerHandler for Progress {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
    async fn call_tool(
        &self,
        _: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        let token = context.meta.get_progress_token().unwrap();
        context
            .peer
            .notify_progress(rmcp::model::ProgressNotificationParam::new(token, 50.0))
            .await
            .unwrap();
        Ok(CallToolResult::structured(json!({"finished":true})).into())
    }
}
#[tokio::test]
async fn intermediate_progress_precedes_result() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = transport_config(&[format!("127.0.0.1:{port}"), format!("localhost:{port}")]);
    let service: StreamableHttpService<Progress, LocalSessionManager> =
        StreamableHttpService::new(|| Ok(Progress), Default::default(), config);
    let app = Router::new().route_service("/mcp", service);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"test_progress","arguments":{},"_meta":{"progressToken":1}}});
    let (code, content) = timeout(
        Duration::from_secs(5),
        request(port, "POST", "/mcp", AUTH, &body.to_string()),
    )
    .await
    .unwrap();
    task.abort();
    assert_eq!(code, 200);
    assert!(content.contains("data:"));
    assert!(content.find("notifications/progress").unwrap() < content.find("finished").unwrap());
}

#[path = "automation_tests.rs"]
mod automation;
#[path = "console_tests.rs"]
mod console_tests;
