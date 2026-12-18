//! 人工控制台（0014 §6）：真实 Unix 套接字加模拟 Worker。普通 Worker 把每次写入回显为 Rx 并确认。
use super::*;
use crate::console::{self as cons, read_frame, write_frame};
use std::path::{Path, PathBuf};
use tokio::net::UnixStream;

const WAIT: Duration = Duration::from_secs(5);

fn serve(f: &Fixture) -> PathBuf {
    let path = f.api.0.paths.run.join(cons::SOCKET);
    let listener = cons::bind(&path).unwrap();
    tokio::spawn(cons::serve(f.api.0.clone(), listener));
    path
}
struct Client(UnixStream);
impl Client {
    async fn connect(path: &Path, hello: Value) -> (Self, u8, Value) {
        let mut s = UnixStream::connect(path).await.unwrap();
        write_frame(&mut s, cons::HELLO, hello.to_string().as_bytes())
            .await
            .unwrap();
        let (kind, payload) = timeout(WAIT, read_frame(&mut s))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        (Self(s), kind, serde_json::from_slice(&payload).unwrap())
    }
    async fn attach(path: &Path, id: &str) -> (Self, Value) {
        let (c, kind, ready) =
            Self::connect(path, json!({"version":1,"session_id":id,"from":"end"})).await;
        assert_eq!(kind, cons::READY, "{ready}");
        (c, ready)
    }
    async fn input(&mut self, data: &[u8]) {
        write_frame(&mut self.0, cons::INPUT, data).await.unwrap()
    }
    async fn control(&mut self, op: &str) {
        write_frame(
            &mut self.0,
            cons::CONTROL,
            json!({"op":op}).to_string().as_bytes(),
        )
        .await
        .unwrap()
    }
    /// 读帧直到 pick 返回 Some，跳过其他帧。
    async fn until<T>(&mut self, mut pick: impl FnMut(u8, &[u8]) -> Option<T>) -> T {
        timeout(WAIT, async {
            loop {
                let (kind, payload) = read_frame(&mut self.0).await.unwrap().expect("连接已关闭");
                if let Some(v) = pick(kind, &payload) {
                    return v;
                }
            }
        })
        .await
        .expect("等待控制台帧超时")
    }
    /// 累积 Rx 数据直到包含 needle。
    async fn rx_until(&mut self, needle: &[u8]) -> Vec<u8> {
        let mut seen = vec![];
        self.until(|kind, p| {
            if kind == cons::RX {
                seen.extend_from_slice(&p[8..]);
            }
            seen.windows(needle.len())
                .any(|w| w == needle)
                .then(|| seen.clone())
        })
        .await
    }
    async fn json(&mut self, want: u8, notice: Option<&str>) -> Value {
        self.until(|kind, p| {
            let v: Value = serde_json::from_slice(p).ok()?;
            (kind == want && notice.is_none_or(|n| v["kind"] == n)).then_some(v)
        })
        .await
    }
    async fn notice(&mut self, kind: &str) -> Value {
        self.json(cons::NOTICE, Some(kind)).await
    }
    /// 跳过不满足条件的同类帧，广播中可能还有较早的事件。
    async fn find(&mut self, want: u8, kind: Option<&str>, ok: impl Fn(&Value) -> bool) -> Value {
        self.until(|k, p| {
            let v: Value = serde_json::from_slice(p).ok()?;
            (k == want && kind.is_none_or(|n| v["kind"] == n) && ok(&v)).then_some(v)
        })
        .await
    }
}
async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await
}
async fn wait_for(mut done: impl FnMut() -> bool) {
    timeout(WAIT, async {
        while !done() {
            sleep(5).await
        }
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_input_and_arbitration() {
    timeout(Duration::from_secs(40), async {
        let f = Fixture::new();
        let path = serve(&f);
        let opened = f
            .api
            .dispatch("open", json!({"host":"dev","port":"COM4"}))
            .await
            .unwrap();
        let id = opened["session_id"].as_str().unwrap().to_owned();
        let log = PathBuf::from(opened["log_path"].as_str().unwrap());
        // C1：控制台从 base 附着，私有游标不影响 Agent 的共享读位置
        let (mut a, kind, ready) =
            Client::connect(&path, json!({"version":1,"session_id":id,"from":"base"})).await;
        assert_eq!(
            (kind, ready["existing"].clone(), ready["cursor"].clone()),
            (cons::READY, json!(true), json!(0))
        );
        assert_eq!(a.rx_until(b"OK").await, b"OK");
        let v = f
            .api
            .dispatch("read", json!({"session_id":id}))
            .await
            .unwrap();
        assert_eq!(
            (
                v["data"].clone(),
                v["cursor"].clone(),
                v["lost_bytes"].clone()
            ),
            (json!("OK"), json!(0), json!(0))
        );
        assert!(v.get("console_tx_bytes").is_none());
        let s = f.api.0.get(&id).unwrap();
        assert_eq!(
            (
                s.snapshot()["consoles"].clone(),
                s.snapshot()["read_cursor"].clone()
            ),
            (json!(1), json!(2))
        );

        // C3：人工输入经同一通道写出，其他控制台收到发送事件
        let (mut b, _) = Client::attach(&path, &id).await;
        assert_eq!(s.snapshot()["consoles"], 2);
        a.input(b"ls\r").await;
        assert!(a.rx_until(b"ls\r").await.ends_with(b"ls\r"));
        let tx = b.json(cons::TX, None).await;
        assert_eq!(
            (tx["by"].clone(), tx["self"].clone(), tx["total"].clone()),
            (json!("console"), json!(false), json!(3))
        );
        assert_eq!(tx["head"], hex::encode("ls\r"));
        assert_eq!(f.events("write"), 1);

        // C5：人工刚输入完一行，Agent 写入被拒且不发送；控制台收到提示
        let e = f
            .api
            .dispatch("write", json!({"session_id":id,"data":"AT"}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.code, e.details["cause"].clone()),
            ("CONSOLE_CONTROL", json!("typing"))
        );
        let retry = e.details["retry_after_ms"].as_u64().unwrap();
        assert!(retry > 0 && retry <= 3000, "{retry}");
        let blocked = a.notice("blocked").await;
        assert_eq!(
            (blocked["op"].clone(), blocked["cause"].clone()),
            (json!("write"), json!("typing"))
        );
        // 半行输入在静默期过后仍算正在输入
        a.input(b"ab").await;
        a.rx_until(b"ab").await;
        sleep(3100).await;
        let e = f
            .api
            .dispatch("write", json!({"session_id":id,"data":"AT"}))
            .await
            .unwrap_err();
        assert_eq!(e.details["cause"], "typing");
        assert!(e.details["retry_after_ms"].as_u64().unwrap() > 20000, "{e}");
        assert_eq!(f.events("write"), 2);
        a.input(b"\r").await;
        wait_for(|| f.events("write") == 3).await;
        sleep(3100).await;

        // C4：Agent 等待期间用户输入，结果带 console_tx_bytes，帧按提交顺序发出
        let api = f.api.clone();
        let args = json!({"session_id":id,"data":"AT","wait":{"until":["zzz"],"timeout_ms":1500}});
        let agent = tokio::spawn(async move { api.dispatch("write", args).await });
        wait_for(|| f.events("write") == 4).await;
        a.input(b"xyz\r").await;
        let v = agent.await.unwrap().unwrap();
        assert_eq!(v["console_tx_bytes"], 4, "{v}");
        assert_eq!(
            (v["data"].clone(), v["matched"].clone()),
            (json!("ATxyz\r"), Value::Null)
        );
        let tx = b.find(cons::TX, None, |v| v["by"] == "agent").await;
        assert_eq!(tx["total"], 2);

        // 有控制台附着时普通关闭被拒，管理关闭不受限
        sleep(3100).await;
        let e = f
            .api
            .dispatch("close", json!({"session_id":id}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.code, e.details["cause"].clone()),
            ("CONSOLE_CONTROL", json!("attached"))
        );
        drop(a);
        drop(b);
        wait_for(|| s.snapshot().get("consoles").is_none()).await;
        f.api
            .dispatch("close", json!({"session_id":id}))
            .await
            .unwrap();

        // 日志：人工输入的 Tx 带 by=console，Agent 的不带
        let tx: Vec<Value> = fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|l| l["dir"] == "tx")
            .collect();
        let summary: Vec<_> = tx
            .iter()
            .map(|l| (l["data"].as_str().unwrap().to_owned(), l["by"].clone()))
            .collect();
        assert_eq!(
            summary,
            [
                ("ls\r".to_owned(), json!("console")),
                ("ab".to_owned(), json!("console")),
                ("\r".to_owned(), json!("console")),
                ("AT".to_owned(), Value::Null),
                ("xyz\r".to_owned(), json!("console")),
            ]
        );
        f.api.0.shutdown().await.unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn takeover_and_read_only() {
    timeout(Duration::from_secs(30), async {
        let f = Fixture::new();
        let path = serve(&f);
        let id = f.open("COM4").await.unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let (mut a, ra) = Client::attach(&path, &id).await;
        let (mut b, _) = Client::attach(&path, &id).await;
        // C7：一个控制台接管，另一个得到通知，再请求接管被拒
        a.control("takeover").await;
        let held = |v: &Value| !v["takeover"].is_null();
        let n = a.find(cons::NOTICE, Some("control"), held).await;
        assert_eq!(
            (n["takeover"].clone(), n["self"].clone()),
            (ra["console"].clone(), json!(true))
        );
        let n = b.find(cons::NOTICE, Some("control"), held).await;
        assert_eq!(
            (n["takeover"].clone(), n["self"].clone()),
            (ra["console"].clone(), json!(false))
        );
        b.control("takeover").await;
        assert_eq!(
            b.notice("rejected").await["error"]["code"],
            "CONSOLE_CONTROL"
        );
        // C6：接管期间 Agent 写入、expect 和关闭被拒且不发送，读取照常
        for (tool, args) in [
            ("write", json!({"session_id":id,"data":"AT"})),
            (
                "expect",
                json!({"session_id":id,"command":"ls","prompt":"OK"}),
            ),
            ("close", json!({"session_id":id})),
        ] {
            let e = f.api.dispatch(tool, args).await.unwrap_err();
            assert_eq!(
                (e.code, e.details["cause"].clone()),
                ("CONSOLE_CONTROL", json!("takeover")),
                "{tool}"
            );
        }
        assert_eq!(f.events("write"), 0);
        f.api
            .dispatch("read", json!({"session_id":id}))
            .await
            .unwrap();
        let overview = f.api.dispatch("status", json!({})).await.unwrap();
        assert_eq!(overview["sessions"][0]["control"], "takeover");
        // 未接管的控制台不能输入，接管者可以
        b.input(b"x").await;
        assert_eq!(
            b.notice("rejected").await["error"]["code"],
            "CONSOLE_CONTROL"
        );
        a.input(b"hi\r").await;
        wait_for(|| f.events("write") == 1).await;
        // 接管随连接断开解除，与进程被杀时相同
        drop(a);
        let n = b
            .find(cons::NOTICE, Some("control"), |v| v["consoles"] == 1)
            .await;
        assert_eq!(n["takeover"], Value::Null);
        sleep(3100).await;
        f.api
            .dispatch("write", json!({"session_id":id,"data":"AT"}))
            .await
            .unwrap();
        assert_eq!(f.events("write"), 2);
        // 只读控制台的输入不发送
        b.control("read_only").await;
        assert_eq!(b.notice("mode").await["read_only"], true);
        b.input(b"q").await;
        assert_eq!(
            b.notice("rejected").await["error"]["code"],
            "CONSOLE_READ_ONLY"
        );
        b.control("writable").await;
        assert_eq!(b.notice("mode").await["read_only"], false);
        assert_eq!(f.events("write"), 2);
        f.api.0.shutdown().await.unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_attach_and_end() {
    timeout(Duration::from_secs(30), async {
        let f = Fixture::new();
        let path = serve(&f);
        let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600);
        // C12：路径被普通文件占用时拒绝，不删除它
        let other = f.dir.path().join("occupied");
        fs::write(&other, "x").unwrap();
        assert!(cons::bind(&other).is_err());
        assert!(other.exists());
        // 未指定会话且没有会话时列出空表
        let (_, kind, end) = Client::connect(&path, json!({"version":1})).await;
        assert_eq!(
            (
                kind,
                end["code"].clone(),
                end["details"]["sessions"].clone()
            ),
            (cons::END, json!("INVALID_ARGUMENT"), json!([]))
        );
        let (_, kind, end) = Client::connect(&path, json!({"version":2})).await;
        assert_eq!(
            (kind, end["details"]["field"].clone()),
            (cons::END, json!("version"))
        );
        // C9：控制台打开端口，第二个控制台和 Agent 都进入同一会话
        let open =
            json!({"version":1,"from":"base","open":{"host":"dev","port":"com4","log_mode":"off"}});
        let (mut a, kind, ready) = Client::connect(&path, open.clone()).await;
        assert_eq!(
            (kind, ready["existing"].clone()),
            (cons::READY, json!(false)),
            "{ready}"
        );
        let id = ready["session"]["session_id"].as_str().unwrap().to_owned();
        let (mut b, kind, again) = Client::connect(&path, open).await;
        assert_eq!(
            (
                kind,
                again["existing"].clone(),
                again["session"]["session_id"].clone()
            ),
            (cons::READY, json!(true), json!(id))
        );
        let (mut c, kind, only) = Client::connect(&path, json!({"version":1})).await;
        assert_eq!(
            (kind, only["session"]["session_id"].clone()),
            (cons::READY, json!(id))
        );
        let e = f.open("COM4").await.unwrap_err();
        assert_eq!(
            (e.code, e.details["session_id"].clone()),
            ("PORT_BUSY", json!(id))
        );
        let v = f
            .api
            .dispatch("read", json!({"session_id":id,"until":["OK"]}))
            .await
            .unwrap();
        assert_eq!(v["matched"], "OK");
        a.rx_until(b"OK").await;
        // C11：管理关闭后各控制台读完尾部并收到结束原因
        f.api
            .0
            .get(&id)
            .unwrap()
            .close(true, "USER_CLOSED")
            .await
            .unwrap();
        for client in [&mut a, &mut b, &mut c] {
            assert_eq!(client.json(cons::END, None).await["code"], "USER_CLOSED");
        }
        f.api.0.shutdown().await.unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unconfirmed_input_and_queue() {
    timeout(Duration::from_secs(30), async {
        let f = Fixture::new();
        f.fail("blocked");
        let path = serve(&f);
        let id = f.open("COM4").await.unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let (mut a, _) = Client::attach(&path, &id).await;
        // 首块输入得不到确认，其余在人工队列中排队
        for _ in 0..9 {
            a.input(b"x\r").await;
        }
        wait_for(|| f.events("write") == 1).await;
        // C13：人工队列排满时 Agent 写入仍进入自己的队列，不误报 WORKER_EXITED
        sleep(3100).await;
        let e = f
            .api
            .dispatch("write", json!({"session_id":id,"data":"AT"}))
            .await
            .unwrap_err();
        assert_eq!(e.code, "SESSION_CLOSED", "{e}");
        // C10：人工输入未确认时终止通道，不重发，控制台和 MCP 看到同一原因
        // 排队中的输入随后以 SESSION_CLOSED 拒绝，通知顺序不固定
        a.find(cons::NOTICE, Some("rejected"), |v| {
            v["error"]["code"] == "WRITE_UNCERTAIN"
        })
        .await;
        let end = a.json(cons::END, None).await;
        assert_eq!(end["code"], e.details["reason"]["code"]);
        assert_eq!(f.events("write"), 1);
        f.api.0.shutdown().await.unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn attached_console_suspends_idle() {
    let f = Fixture::new();
    let path = serve(&f);
    let id = f
        .api
        .dispatch(
            "open",
            json!({"host":"dev","port":"COM4","log_mode":"off","idle_timeout_min":1}),
        )
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (a, _) = Client::attach(&path, &id).await;
    // 每步推进 10 秒并等心跳往返，避免一次推进越过心跳超时
    let mut pings = 0;
    let mut step = |ping: bool| {
        pings += 1;
        let target = pings;
        let f = &f;
        async move {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(10)).await;
            tokio::time::resume();
            if ping {
                wait_for(|| f.events("ping") >= target).await;
            }
        }
    };
    // C8：附着期间超过空闲期限（1 分钟）仍不关闭
    for _ in 0..8 {
        step(true).await;
    }
    assert!(f.api.0.get(&id).is_ok());
    drop(a);
    wait_for(|| {
        f.api
            .0
            .get(&id)
            .unwrap()
            .snapshot()
            .get("consoles")
            .is_none()
    })
    .await;
    // 断开后按断开时刻重新计时：50 秒时仍在，满 60 秒到期释放
    for _ in 0..5 {
        step(true).await;
    }
    assert!(f.api.0.get(&id).is_ok());
    step(false).await;
    wait_for(|| f.api.0.get(&id).is_err()).await;
    f.api.0.shutdown().await.unwrap()
}

/// 手工与伪终端冒烟用：在 CF_CONSOLE_E2E 指定的文件写入运行根目录，打开模拟 shell 会话，
/// 直到根目录出现 stop 文件。`cargo test ... console_e2e_server -- --ignored`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn console_e2e_server() {
    let report = std::env::var("CF_CONSOLE_E2E").expect("需要 CF_CONSOLE_E2E");
    let f = Fixture::new();
    let root = f.dir.path().to_owned();
    let run = root.join("com-forward");
    config::directory(&run).unwrap();
    let listener = cons::bind(&run.join(cons::SOCKET)).unwrap();
    tokio::spawn(cons::serve(f.api.0.clone(), listener));
    f.fail("shell:");
    let id = f.open("COM4").await.unwrap()["session_id"].clone();
    fs::write(
        &report,
        format!("{}\n{}\n", root.display(), id.as_str().unwrap()),
    )
    .unwrap();
    while !root.join("stop").exists() {
        sleep(50).await;
    }
    let s = f.api.0.get(id.as_str().unwrap()).unwrap();
    fs::write(root.join("final.json"), s.snapshot().to_string()).unwrap();
    f.api.0.shutdown().await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn respond_under_takeover() {
    timeout(Duration::from_secs(30), async {
        let f = Fixture::new();
        let path = serve(&f);
        let id = f.open("COM4").await.unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let (mut a, _) = Client::attach(&path, &id).await;
        a.control("takeover").await;
        a.find(cons::NOTICE, Some("control"), |v| !v["takeover"].is_null())
            .await;
        // 只等待的 expect 不写入，接管期间可以开始；规则命中时应答被仲裁拒绝，不发送
        let api = f.api.clone();
        let sid = id.clone();
        let call = tokio::spawn(async move {
            api.dispatch(
                "expect",
                json!({"session_id":sid,"until":["DONE"],"respond":[{"when":"Hit any key","send":" "}],"timeout_ms":5000}),
            )
            .await
        });
        sleep(300).await;
        // 普通 Worker 把写入回显为 Rx：接管者的输入产生命中的行
        a.input(b"Hit any key\r\n").await;
        let e = call.await.unwrap().unwrap_err();
        assert_eq!(
            (e.code, e.details["cause"].clone(), e.details["step"].clone()),
            ("CONSOLE_CONTROL", json!("takeover"), json!("respond")),
            "{e}"
        );
        assert_eq!(f.events("write"), 1, "只有控制台的输入");
        f.api.0.shutdown().await.unwrap()
    })
    .await
    .unwrap()
}
