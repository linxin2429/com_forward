use super::*;
use std::{os::unix::fs::symlink, path::PathBuf};

fn ash() -> Value {
    json!({
        "schema":1,"name":"ash","description":"测试 ash","prompt":"[#$] $","continuation":"^> $",
        "states":[{"state":"login","pattern":"(?i)login: ?$"},{"state":"password","pattern":"(?i)password: ?$"},{"state":"bootloader","pattern":"^(?:=>|U-Boot>) ?$"}],
        "noise":["^\\[\\s*\\d+\\.\\d+\\] "],"alerts":["Kernel panic","(?i)\\boops\\b"],"shell":"posix",
        "status":{"items":[
            {"key":"version","command":"cat /proc/version","parser":"text"},
            {"key":"uptime","command":"cat /proc/uptime","parser":{"regex":"^(?P<up>[0-9.]+) (?P<idle>[0-9.]+)"},"volatile":["/up","/idle"]},
            {"key":"memory","command":"cat /proc/meminfo","parser":"meminfo","summary":["/MemTotal","/MemAvailable"],"volatile":["/MemFree"]},
            {"key":"processes","command":"ps","parser":{"table":{"key":"COMMAND"}},"volatile":["*/PID","*/VSZ","*/STAT"]},
            {"key":"config.network","command":"uci show network","parser":"kv","redact":["(?i)(key|password|psk)='[^']*'"]}
        ]}
    })
}
impl Fixture {
    fn profile(&self, v: Value) {
        let dir = self.api.0.paths.profiles();
        let _ = config::directory(&dir);
        let file = dir.join(format!("{}.json", v["name"].as_str().unwrap()));
        fs::write(&file, v.to_string()).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    async fn shell(&self, mode: &str, profile: Option<&str>, log: &str) -> String {
        self.fail(&format!("shell:{mode}"));
        let mut args = json!({"host":"dev","port":"COM4","log_mode":log});
        if let Some(p) = profile {
            args["profile"] = json!(p)
        }
        let v = self.api.dispatch("open", args).await.unwrap();
        // 等开机输出稳定，避免就绪检查因稳定期未到而多发一次回车
        tokio::time::sleep(Duration::from_millis(150)).await;
        v["session_id"].as_str().unwrap().to_owned()
    }
    async fn expect(&self, id: &str, mut args: Value) -> Result<Value> {
        args["session_id"] = json!(id);
        self.api.dispatch("expect", args).await
    }
    fn last_write(&self) -> Vec<u8> {
        fs::read(self.dir.path().join("last_write")).unwrap_or_default()
    }
}
async fn within<T>(f: impl std::future::Future<Output = T>) -> T {
    timeout(Duration::from_secs(40), f).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_and_exit_codes() {
    within(async {
        let f = Fixture::new();
        f.profile(ash());
        let id = f.shell("", Some("ash"), "off").await;
        // E1、E5：退出码、回显与提示符剔除
        let v = f.expect(&id, json!({"command":"echo hi"})).await.unwrap();
        assert_eq!(
            (v["ok"].clone(), v["exit_code"].clone(), v["output"].clone()),
            (json!(true), json!(0), json!("hi")),
            "{v}"
        );
        assert_eq!(
            (v["ended_by"].clone(), v["device_ready"].clone()),
            (json!("exit_code"), json!(true))
        );
        assert_eq!(v["summary"], "成功，退出码 0");
        assert!(v.get("echo").is_none() && v.get("next").is_none() && v.get("steps").is_none());
        assert!(String::from_utf8_lossy(&f.last_write()).contains("; printf '\\n__CF_"));
        assert_eq!(f.events("write"), 1, "尾行已是提示符时不发送回车");
        for (cmd, code) in [("false", 1), ("missing", 127)] {
            let v = f.expect(&id, json!({"command":cmd})).await.unwrap();
            assert_eq!(
                (v["ok"].clone(), v["exit_code"].clone()),
                (json!(false), json!(code)),
                "{v}"
            );
            assert!(
                v["summary"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("退出码 {code}"))
            );
            assert_eq!(v["failed_checks"][0]["kind"], "exit_code");
        }
        let v = f.expect(&id, json!({"command":"printf x"})).await.unwrap();
        assert_eq!(
            (v["exit_code"].clone(), v["output"].clone()),
            (json!(0), json!("x"))
        );
        let v = f.expect(&id, json!({"command":"bg &"})).await.unwrap();
        assert_eq!(
            (
                v["ok"].clone(),
                v["exit_code_skipped"].clone(),
                v["ended_by"].clone()
            ),
            (json!(true), json!(true), json!("prompt")),
            "{v}"
        );
        let v = f
            .expect(&id, json!({"command":"true # note"}))
            .await
            .unwrap();
        assert_eq!(
            (v["ok"].clone(), v["exit_code_unknown"].clone()),
            (json!(false), json!(true)),
            "{v}"
        );
        // 续行：ended_by=continuation，next 为 interrupt
        let v = f.expect(&id, json!({"command":"echo 'a"})).await.unwrap();
        assert_eq!(v["ended_by"], "continuation", "{v}");
        assert_eq!(v["next"][0]["arguments"]["interrupt"], true);
        let v = f
            .expect(&id, v["next"][0]["arguments"].clone())
            .await
            .unwrap();
        assert_eq!(
            (
                v["ended_by"].clone(),
                v["device_ready"].clone(),
                v["ok"].clone()
            ),
            (json!("interrupted"), json!(true), json!(false)),
            "{v}"
        );
        assert_eq!(f.last_write(), vec![3]);
        // E4：printk 行不进入输出；E6：子串与 re: 断言
        let v = f
            .expect(
                &id,
                json!({"command":"noisy","expect":["a","re:^b$"],"reject":["usb ["]}),
            )
            .await
            .unwrap();
        assert_eq!(
            (v["ok"].clone(), v["output"].clone()),
            (json!(true), json!("a\nb")),
            "{v}"
        );
        // E5：until 模式下提示符不结束等待
        let v = f
            .expect(
                &id,
                json!({"command":"reboot","until":["login:"],"timeout_ms":5000}),
            )
            .await
            .unwrap();
        assert_eq!(
            (v["ok"].clone(), v["ended_by"].clone()),
            (json!(true), json!("until")),
            "{v}"
        );
        assert!(v["output"].as_str().unwrap().contains("U-Boot"));
        // 设备停在登录提示：DEVICE_NOT_READY，不发送任何字节
        tokio::time::sleep(Duration::from_millis(150)).await;
        let writes = f.events("write");
        let e = f
            .expect(&id, json!({"command":"echo x"}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.code, e.details["state"].clone()),
            ("DEVICE_NOT_READY", json!("login")),
            "{e}"
        );
        assert_eq!(f.events("write"), writes);
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lists_alerts_and_truncation() {
    within(async {
        let f = Fixture::new();
        f.profile(ash());
        f.fail("shell:panic");
        let id = f.shell("panic", Some("ash"), "off").await;
        // E12：执行前未读数据中的告警只报告
        let v = f.expect(&id, json!({"command":"echo hi"})).await.unwrap();
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["alerts"][0]["where"], "before");
        assert_eq!(v["unread_before"], json!({"bytes":46,"lines":1}));
        let v = f.expect(&id, json!({"command":"oops"})).await.unwrap();
        assert_eq!(
            (v["ok"].clone(), v["ended_by"].clone()),
            (json!(false), json!("alert")),
            "{v}"
        );
        assert_eq!(v["alerts"][0]["where"], "output");
        // E7：第二条失败，第三条 after_failure，只发送两条命令
        tokio::time::sleep(Duration::from_millis(150)).await;
        let writes = f.events("write");
        let v = f
            .expect(
                &id,
                json!({"command":["echo a","boom","echo c"],"timeout_ms":5000}),
            )
            .await
            .unwrap();
        assert_eq!(f.events("write") - writes, 2, "{v}");
        assert_eq!(v["ok"], false);
        assert!(
            v["summary"]
                .as_str()
                .unwrap()
                .starts_with("第 2/3 步失败：退出码 2"),
            "{v}"
        );
        assert_eq!(
            v["steps"][2],
            json!({"command":"echo c","skipped":"after_failure"})
        );
        assert_eq!(v["steps"][0]["ok"], true);
        // E3：300 KiB 输出一次结束，保留尾部与开头
        let v = f
            .expect(&id, json!({"command":"big 28000","timeout_ms":20000}))
            .await
            .unwrap();
        assert_eq!(v["ok"], true, "{}", v["summary"]);
        let (out, head) = (
            v["output"].as_str().unwrap(),
            v["output_head"].as_str().unwrap(),
        );
        assert!(head.starts_with("line 00000") && out.ends_with("line 27999"));
        assert_eq!(head.len() + out.len(), 16384);
        assert_eq!(
            head.len() + out.len() + v["omitted_bytes"].as_u64().unwrap() as usize,
            28000 * 11 - 1
        );
        assert!(v["summary"].as_str().unwrap().contains("截断"));
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_execution() {
    within(async {
        let f = Fixture::new();
        f.profile(ash());
        // E7：预算不足时以结果返回（低波特率下第二条估算发送时间超过剩余预算）
        f.fail("shell:");
        let v = f.api.dispatch("open", json!({"host":"dev","port":"COM4","log_mode":"off","profile":"ash","baud_rate":300})).await.unwrap();
        let id = v["session_id"].as_str().unwrap().to_owned();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let long = format!("echo {}", "y".repeat(80));
        let v = f.expect(&id, json!({"command":["true", long],"timeout_ms":3000})).await.unwrap();
        assert_eq!(v["steps"][0]["ok"], true, "{v}");
        assert_eq!(v["steps"][1]["skipped"], "budget");
        assert_eq!(v["ok"], false);
        // 尚未发送命令时预算不足按错误返回
        let e = f.expect(&id, json!({"command":long,"timeout_ms":1000})).await.unwrap_err();
        assert_eq!(e.code, "WRITE_TOO_LARGE");
        f.api.dispatch("close", json!({"session_id":id})).await.unwrap();
        // E7：第一条执行后设备进入登录状态，第二条 not_ready
        let id = f.shell("", Some("ash"), "off").await;
        f.fail("shell:");
        let v = f.expect(&id, json!({"command":["lock","echo x"],"until":["bye"],"timeout_ms":8000})).await.unwrap();
        assert_eq!(v["steps"][0]["ok"], true, "{v}");
        assert_eq!(v["steps"][1]["skipped"], "not_ready");
        assert!(v["summary"].as_str().unwrap().contains("未就绪"));
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_and_interrupt() {
    within(async {
        let f = Fixture::new();
        f.profile(ash());
        let id = f.shell("", Some("ash"), "off").await;
        // E8：超时后 continue，输出不重复
        let v = f
            .expect(&id, json!({"command":"slow 800 done","timeout_ms":200}))
            .await
            .unwrap();
        assert_eq!(
            (v["ok"].clone(), v["ended_by"].clone()),
            (json!(false), json!("timeout")),
            "{v}"
        );
        let call = v["call_id"].as_str().unwrap().to_owned();
        let next = v["next"].as_array().unwrap();
        assert!(
            next.iter()
                .any(|n| n["arguments"]["continue"] == call.as_str())
        );
        assert!(
            next.iter()
                .any(|n| n["arguments"]["interrupt"] == call.as_str())
        );
        let shell = next.iter().find_map(|n| n["shell"].as_str()).unwrap();
        assert!(
            shell.contains(&format!(
                "--session-id {id} --continue {call} --timeout-ms 50000"
            )),
            "{shell}"
        );
        let sessions = f.api.dispatch("status", json!({})).await.unwrap();
        assert_eq!(
            sessions["sessions"][0]["pending_expect"]["call_id"],
            call.as_str()
        );
        let v = f.expect(&id, json!({"continue":call})).await.unwrap();
        assert_eq!(
            (v["ok"].clone(), v["exit_code"].clone(), v["output"].clone()),
            (json!(true), json!(0), json!("done")),
            "{v}"
        );
        assert_eq!(v["call_id"], call.as_str());
        // 旧 continue 晚到：状态已清除
        let writes = f.events("write");
        let e = f.expect(&id, json!({"continue":call})).await.unwrap_err();
        assert_eq!(
            (e.code, e.details["field"].clone()),
            ("INVALID_ARGUMENT", json!("continue"))
        );
        // 超时后另一个写入使续等状态失效
        let v = f
            .expect(&id, json!({"command":"slow 600 x","timeout_ms":150}))
            .await
            .unwrap();
        let a = v["call_id"].as_str().unwrap().to_owned();
        f.api
            .dispatch("write", json!({"session_id":id,"data":"\r"}))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(700)).await;
        let writes2 = f.events("write");
        assert_eq!(
            f.expect(&id, json!({"continue":a}))
                .await
                .unwrap_err()
                .details["field"],
            "continue"
        );
        // A 超时后 B 的命令列表也超时，A 的 continue 和 interrupt 都被拒绝，B 的状态不变
        // 等 A 的输出结束后再发 B，模拟设备不会并发执行两条命令
        let v = f
            .expect(&id, json!({"command":"slow 200 a","timeout_ms":100}))
            .await
            .unwrap();
        let a = v["call_id"].as_str().unwrap().to_owned();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let v = f
            .expect(&id, json!({"command":["slow 700 b"],"timeout_ms":300}))
            .await
            .unwrap();
        assert_eq!(v["ended_by"], "timeout", "{v}");
        let b = v["call_id"].as_str().unwrap().to_owned();
        let before = f.events("write");
        assert_eq!(
            f.expect(&id, json!({"continue":a}))
                .await
                .unwrap_err()
                .details["field"],
            "continue"
        );
        assert_eq!(
            f.expect(&id, json!({"interrupt":a}))
                .await
                .unwrap_err()
                .details["field"],
            "interrupt"
        );
        assert_eq!(f.events("write"), before);
        let v = f.expect(&id, json!({"continue":b})).await.unwrap();
        assert_eq!(
            (v["ok"].clone(), v["steps"][0]["output"].clone()),
            (json!(true), json!("b")),
            "{v}"
        );
        assert!(writes2 > writes);
        // E9：interrupt 后回到提示符，只发送一次中断
        let v = f
            .expect(&id, json!({"command":"hang","timeout_ms":200}))
            .await
            .unwrap();
        let call = v["call_id"].as_str().unwrap().to_owned();
        let before = f.events("write");
        let v = f.expect(&id, json!({"interrupt":call})).await.unwrap();
        assert_eq!(
            (v["ended_by"].clone(), v["device_ready"].clone()),
            (json!("interrupted"), json!(true)),
            "{v}"
        );
        assert_eq!((f.events("write") - before, f.last_write()), (1, vec![3]));
        f.api
            .dispatch("close", json!({"session_id":id}))
            .await
            .unwrap();
        // 中断后没有提示符
        let id = f.shell("silent", Some("ash"), "off").await;
        let v = f
            .expect(&id, json!({"interrupt":true,"timeout_ms":300}))
            .await
            .unwrap();
        assert_eq!(
            (v["ended_by"].clone(), v["device_ready"].clone()),
            (json!("interrupted"), json!(false)),
            "{v}"
        );
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readiness_and_learning() {
    within(async {
        let f = Fixture::new();
        f.profile(ash());
        // E10：有无 profile 各跑一遍
        for profile in [Some("ash"), None] {
            for (mode, state) in [
                ("login", "login"),
                ("password", "password"),
                ("bootloader", "bootloader"),
                ("busy", "busy"),
                ("silent", "unknown"),
            ] {
                let id = f.shell(mode, profile, "off").await;
                let e = f
                    .expect(&id, json!({"command":"echo x"}))
                    .await
                    .unwrap_err();
                assert_eq!(
                    (e.code, e.details["state"].clone()),
                    ("DEVICE_NOT_READY", json!(state)),
                    "{mode} {profile:?} {e}"
                );
                assert!(
                    !String::from_utf8_lossy(&f.last_write()).contains("echo x"),
                    "{mode} 命令帧数应为 0"
                );
                assert!(e.details["next"].is_array());
                f.api
                    .dispatch("close", json!({"session_id":id}))
                    .await
                    .unwrap();
                let _ = fs::remove_file(f.dir.path().join("last_write"));
            }
        }
        // E11：无 profile 学习提示符，cd 后路径变化
        let id = f.shell("", None, "off").await;
        let v = f.expect(&id, json!({"command":"echo hi"})).await.unwrap();
        assert_eq!(
            (
                v["ok"].clone(),
                v["output"].clone(),
                v["prompt_source"].clone()
            ),
            (json!(true), json!("hi"), json!("learned")),
            "{v}"
        );
        assert!(v.get("exit_code").is_none());
        let v = f.expect(&id, json!({"command":"cd /tmp"})).await.unwrap();
        assert_eq!(v["ok"], true, "{v}");
        let v = f
            .expect(&id, json!({"command":"echo again","timeout_ms":900}))
            .await
            .unwrap();
        assert_eq!(
            (v["ok"].clone(), v["output"].clone()),
            (json!(true), json!("again")),
            "{v}"
        );
        // 只等待且无法确定提示符时参数错误
        f.api
            .dispatch("close", json!({"session_id":id}))
            .await
            .unwrap();
        let id = f.shell("ready", None, "off").await;
        let e = f
            .expect(&id, json!({"command":"echo x"}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.code, e.details["state"].clone()),
            ("DEVICE_NOT_READY", json!("unknown")),
            "{e}"
        );
        assert!(
            e.details["next"][0]["why"]
                .as_str()
                .unwrap()
                .contains("prompt")
        );
        assert_eq!(
            f.expect(&id, json!({})).await.unwrap_err().details["field"],
            "prompt"
        );
        let v = f
            .expect(
                &id,
                json!({"command":"echo x","prompt":"ready>","exit_code":false}),
            )
            .await;
        assert!(v.is_ok(), "{v:?}");
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_arguments_send_nothing() {
    within(async {
        let f = Fixture::new();
        f.profile(ash());
        let id = f.shell("", Some("ash"), "off").await;
        let rules: Vec<String> = (0..33).map(|i| format!("p{i}")).collect();
        for (args, field) in [
            (json!({"command":"x","expect":rules}), "expect"),
            (json!({"command":"x","until":["re:("]}), "until[0]"),
            (json!({"command":"x","expect":["re:\\w{1000}{1000}"]}), "expect[0]"),
            (json!({"command":"x","continue":"x_0123456789abcdef0123456789abcdef"}), "continue"),
            (json!({"continue":"x_0123456789abcdef0123456789abcdef","until":["a"]}), "until"),
            (json!({"command":[]}), "command"),
            (json!({"command":"a\u{1}"}), "command"),
            (json!({"command":"x","timeout_ms":0}), "timeout_ms"),
            (json!({"command":"x","max_output_bytes":100}), "max_output_bytes"),
            (json!({"command":"x","profile":"missing"}), ""),
        ] {
            let e = f.expect(&id, args.clone()).await.unwrap_err();
            if field.is_empty() {
                assert_eq!(e.code, "PROFILE_UNKNOWN");
            } else {
                assert_eq!((e.code, e.details["field"].clone()), ("INVALID_ARGUMENT", json!(field)), "{args}");
            }
        }
        // 33 条规则超限时报告越界的字段
        let mut over = json!({"command":"x","until":["a"],"expect":(0..32).map(|i| format!("p{i}")).collect::<Vec<_>>()});
        assert_eq!(f.expect(&id, over.take()).await.unwrap_err().details["field"], "expect");
        assert_eq!(f.events("write"), 0);
        // E15：expect 进行中其他调用得到 SESSION_BUSY(operation=expect)，总览照常返回
        let api = f.api.clone();
        let busy_id = id.clone();
        let task = tokio::spawn(async move { api.dispatch("expect", json!({"session_id":busy_id,"command":"slow 600 x"})).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        for (tool, args) in [("read", json!({"session_id":id})), ("write", json!({"session_id":id,"data":"x"})), ("status", json!({"session_id":id})), ("close", json!({"session_id":id}))] {
            let e = f.api.dispatch(tool, args).await.unwrap_err();
            assert_eq!((e.code, e.details["operation"].clone()), ("SESSION_BUSY", json!("expect")), "{tool}");
            assert!(e.details["since"].is_string());
        }
        let overview = f.api.dispatch("status", json!({})).await.unwrap();
        assert_eq!(overview["sessions"][0]["profile"], "ash");
        assert!(task.await.unwrap().unwrap()["ok"] == true);
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncertain_closed_and_lost() {
    within(async {
        let f = Fixture::new();
        f.profile(ash());
        // E13：确认丢失
        let id = f.shell("", Some("ash"), "off").await;
        let e = f.expect(&id, json!({"command":["echo a","drop"]})).await.unwrap_err();
        assert_eq!(e.code, "WRITE_UNCERTAIN");
        assert_eq!((e.details["step"].clone(), e.details["completed"].clone()), (json!(2), json!([true])), "{e}");
        assert!(e.details["call_id"].as_str().unwrap().starts_with("x_"));
        // 确认后断线
        let id = f.shell("", Some("ash"), "off").await;
        let v = f.expect(&id, json!({"command":"die"})).await.unwrap();
        assert_eq!((v["ended_by"].clone(), v["state"].clone(), v["ok"].clone()), (json!("closed"), json!("closed"), json!(false)), "{v}");
        // E16：两次调用之间覆盖已扫描区间，只影响 raw
        let id = f.shell("", Some("ash"), "off").await;
        let v = f.expect(&id, json!({"command":"two 900000 1500 900000 tail","timeout_ms":1000})).await.unwrap();
        assert_eq!(v["ended_by"], "timeout", "{}", v["summary"]);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let v = f.expect(&id, json!({"continue":v["call_id"]})).await.unwrap();
        assert_eq!(v["ok"], true, "{}", v["summary"]);
        assert!(v["raw"]["lost_bytes"].as_u64().unwrap() > 0, "{}", v["raw"]);
        assert!(v.get("incomplete").is_none());
        // 未扫描区间被覆盖（其中含 reject 文本）：不完整，不能判为成功
        let v = f.expect(&id, json!({"command":["two 10 800 2000000 ERROR","echo next"],"reject":["ERROR"],"timeout_ms":300})).await.unwrap();
        assert_eq!(v["ended_by"], "timeout");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let v = f.expect(&id, json!({"continue":v["call_id"]})).await.unwrap();
        assert_eq!((v["ok"].clone(), v["ended_by"].clone()), (json!(false), json!("data_lost")), "{}", v["summary"]);
        assert!(v["steps"][0]["incomplete"]["lost_bytes"].as_u64().unwrap() > 0);
        assert_eq!(v["steps"][1]["skipped"], "after_failure");
        {
            let s = f.api.0.get(&id).unwrap();
            let c = s.core.lock().unwrap();
            assert!(c.waiting.is_none());
            assert_eq!(c.ring.position, v["raw"]["next_cursor"].as_u64().unwrap());
        }
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_keeps_state() {
    within(async {
        let f = Fixture::new();
        f.profile(ash());
        let id = f.shell("", Some("ash"), "text").await;
        let s = f.api.0.get(&id).unwrap();
        // E17：写入提交前取消（首次轮询停在读取 profile）：无 Tx
        let mut call = Box::pin(f.expect(&id, json!({"command":"echo x"})));
        assert!(futures_poll(&mut call).await.is_none());
        drop(call);
        assert_eq!(f.events("write"), 0);
        // 确认后等待期间取消：不保存续等状态，不移动共享读位置
        let position = s.core.lock().unwrap().ring.position;
        let call = f.expect(&id, json!({"command":"hang","timeout_ms":5000}));
        assert!(timeout(Duration::from_millis(400), call).await.is_err());
        assert_eq!(f.events("write"), 1);
        {
            let c = s.core.lock().unwrap();
            assert!(c.waiting.is_none());
            assert_eq!(c.ring.position, position);
        }
        // 许可已释放，可以中断
        let v = f.expect(&id, json!({"interrupt":true})).await.unwrap();
        assert_eq!(v["device_ready"], true, "{v}");
        // 写入已提交、确认未到时取消：由 drive 结算并记录 Tx，仍不保存续等状态、不移动共享读位置
        tokio::time::sleep(Duration::from_millis(200)).await;
        let position = s.core.lock().unwrap().ring.position;
        let writes = f.events("write");
        let mut call = Box::pin(f.expect(&id, json!({"command":"slowack"})));
        tokio::select! {
            _ = &mut call => panic!("调用提前结束"),
            _ = async { while f.events("write") == writes { tokio::time::sleep(Duration::from_millis(5)).await } } => {}
        }
        drop(call);
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(f.events("write"), writes + 1);
        {
            let c = s.core.lock().unwrap();
            assert!(c.waiting.is_none());
            assert_eq!(c.ring.position, position);
        }
        let v = f.expect(&id, json!({"command":"echo after"})).await.unwrap();
        assert_eq!(v["output"], "after", "{v}");
        let log = s.path.clone().unwrap();
        f.api
            .dispatch("close", json!({"session_id":id}))
            .await
            .unwrap();
        let lines: Vec<Value> = fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let marks: Vec<_> = lines.iter().filter(|l| l["dir"] == "mark").collect();
        assert!(
            marks.iter().any(|m| m["op"] == "expect"
                && m["phase"] == "end"
                && m["ended_by"] == "interrupted"),
            "{marks:?}"
        );
        for cmd in ["hang", "slowack"] {
            assert!(
                lines
                    .iter()
                    .any(|l| l["dir"] == "tx" && l["data"].as_str().unwrap().starts_with(cmd)),
                "{cmd}"
            );
        }
        f.api.0.shutdown().await.unwrap();
    })
    .await
}
async fn futures_poll<F: std::future::Future + Unpin>(f: &mut F) -> Option<F::Output> {
    std::future::poll_fn(|cx| {
        std::task::Poll::Ready(match std::pin::Pin::new(&mut *f).poll(cx) {
            std::task::Poll::Ready(v) => Some(v),
            std::task::Poll::Pending => None,
        })
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_status_snapshots() {
    within(async {
        let f = Fixture::new();
        f.profile(ash());
        let id = f.shell("", Some("ash"), "text").await;
        // N0：总览不接触设备
        let writes = f.events("write");
        let v = f.api.dispatch("status", json!({})).await.unwrap();
        let names: Vec<_> = v["profiles"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["linux-sh", "ash"], "{v}");
        assert_eq!(f.events("write"), writes);
        // N1：打标签、改配置后对比
        let before = f.api.dispatch("status", json!({"session_id":id,"label":"before"})).await.unwrap();
        assert_eq!((before["ok"].clone(), before["complete"].clone()), (json!(true), json!(true)), "{before}");
        assert_eq!(before["items"]["memory"]["value"], json!({"MemTotal":249856,"MemAvailable":51200}));
        assert_eq!(before["items"]["processes"]["rows"].as_array().unwrap().len(), 3);
        assert!(!before.to_string().contains("s3cr3t"));
        let path = PathBuf::from(before["path"].as_str().unwrap());
        assert!(!fs::read_to_string(&path).unwrap().contains("s3cr3t"));
        config::check(&path, false).unwrap();
        f.expect(&id, json!({"command":"killall httpd"})).await.unwrap();
        let after = f.api.dispatch("status", json!({"session_id":id,"baseline":"before","label":"after"})).await.unwrap();
        assert_eq!(after["ok"], true, "{after}");
        assert_eq!(
            after["changes"],
            json!([
                {"key":"memory","path":"/MemAvailable","before":51200,"after":40960,"delta":-10240},
                {"key":"processes","path":"/httpd -f","change":"removed"}
            ]),
            "{after}"
        );
        let unchanged: Vec<_> = after["unchanged"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
        assert_eq!(unchanged, ["version", "uptime", "config.network"]);
        assert!(after["items"].as_object().unwrap().is_empty());
        assert!(after["summary"].as_str().unwrap().contains("与 before 相比 2 处变化"));
        // N2：同一次调用 label=before 且 baseline=before，对比的是旧 before
        let same = f.api.dispatch("status", json!({"session_id":id,"baseline":"before","label":"before","items":["memory"]})).await.unwrap();
        assert_eq!(same["changes"][0]["path"], "/MemAvailable", "{same}");
        let prev = f.api.dispatch("status", json!({"session_id":id,"baseline":"previous","items":["memory"]})).await.unwrap();
        assert_eq!(prev["unchanged"], json!(["memory"]));
        let e = f.api.dispatch("status", json!({"session_id":id,"baseline":"nothing"})).await.unwrap_err();
        assert_eq!(e.code, "SNAPSHOT_NOT_FOUND");
        // 服务重启后按标签与 previous 找回
        f.api.dispatch("close", json!({"session_id":id})).await.unwrap();
        f.api.0.shutdown().await.unwrap();
        let paths = f.api.0.paths.clone();
        let restarted = Api(Registry::new(paths.clone(), fake_pool(&paths, f.dir.path()), Logs::recover(paths.logs.clone(), 512 << 20).unwrap()), false);
        f.fail("shell:");
        let id = restarted.dispatch("open", json!({"host":"dev","port":"COM4","log_mode":"text","profile":"ash"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let v = restarted.dispatch("status", json!({"session_id":id,"baseline":"after","items":["version"]})).await.unwrap();
        assert_eq!(v["unchanged"], json!(["version"]), "{v}");
        // N3：解析失败、reject 命中、超时（不中断与中断）
        let mut p = ash();
        p["name"] = json!("odd");
        p["status"]["items"] = json!([
            {"key":"bad","command":"ps","parser":{"table":{"key":"CMD"}}},
            {"key":"rejected","command":"uci show network","parser":"kv","reject":["proto"],"redact":["s3cr3t-[a-z0-9]+"]},
            {"key":"slow","command":"hang","parser":"text","timeout_ms":300},
            {"key":"after","command":"cat /proc/version","parser":"text"}
        ]);
        f.profile(p.clone());
        let v = restarted.dispatch("status", json!({"session_id":id,"profile":"odd"})).await.unwrap();
        assert_eq!((v["ok"].clone(), v["complete"].clone()), (json!(false), json!(false)));
        assert_eq!(v["items"]["bad"]["status"], "parse_failed", "{v}");
        assert_eq!(v["items"]["rejected"]["status"], "failed");
        assert!(!v["items"]["rejected"]["output"].as_str().unwrap().contains("s3cr3t"));
        assert_eq!(v["items"]["slow"]["status"], "timeout");
        assert_eq!(v["items"]["after"], json!({"status":"skipped","reason":"device_busy"}));
        restarted.dispatch("expect", json!({"session_id":id,"interrupt":true})).await.unwrap();
        p["status"]["interrupt_on_timeout"] = json!(true);
        f.profile(p);
        let v = restarted.dispatch("status", json!({"session_id":id,"profile":"odd","items":["slow","after"]})).await.unwrap();
        assert_eq!((v["items"]["slow"]["status"].clone(), v["items"]["after"]["value"].clone()), (json!("timeout"), json!("Linux version 5.4.213 (test)")), "{v}");
        // 预算不足：剩余时间小于该项 timeout 时跳过
        let mut p = ash();
        p["name"] = json!("budget");
        p["status"]["items"] = json!([
            {"key":"version","command":"cat /proc/version","parser":"text","timeout_ms":1000},
            {"key":"memory","command":"cat /proc/meminfo","parser":"meminfo","timeout_ms":30000}
        ]);
        f.profile(p);
        let s = restarted.0.get(&id).unwrap();
        let args: Status = parse(json!({"session_id":id,"profile":"budget"})).unwrap();
        let v = s.status(args, Instant::now() - Duration::from_secs(45)).await.unwrap();
        assert_eq!(v["items"]["version"]["value"], "Linux version 5.4.213 (test)", "{v}");
        assert_eq!(v["items"]["memory"], json!({"status":"skipped","reason":"budget"}), "{v}");
        // N4：第二项写入未确认
        let mut p = ash();
        p["name"] = json!("lossy");
        p["status"]["items"] = json!([{"key":"version","command":"cat /proc/version","parser":"text"},{"key":"gone","command":"drop","parser":"text"}]);
        f.profile(p);
        let e = restarted.dispatch("status", json!({"session_id":id,"profile":"lossy"})).await.unwrap_err();
        assert_eq!((e.code, e.details["step"].clone()), ("WRITE_UNCERTAIN", json!("gone")), "{e}");
        let saved: Value = serde_json::from_slice(&fs::read(paths.snapshots().join(format!("{}.json", e.details["snapshot_id"].as_str().unwrap()))).unwrap()).unwrap();
        assert_eq!((saved["complete"].clone(), saved["items"]["version"]["status"].clone()), (json!(false), json!("ok")));
        restarted.0.shutdown().await.unwrap();
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_storage_limits() {
    within(async {
        let f = Fixture::new();
        let mut p = ash();
        p["status"]["items"] = json!([
            {"key":"config.network","command":"uci show network","parser":"text","redact":["s3cr3t-[a-z0-9]+"]},
            {"key":"big","command":"huge 5000","parser":"text","max_output_bytes":1000}
        ]);
        f.profile(p);
        // N5、N7：log_mode=off 不写文件，响应中只有 ***；超出上限的项 too_large、不保留文本
        let id = f.shell("", Some("ash"), "off").await;
        let v = f.api.dispatch("status", json!({"session_id":id,"label":"x","detail":"full"})).await.unwrap();
        assert_eq!(v["items"]["config.network"]["value"], "network.lan.proto='static'\nnetwork.wan.key='***'", "{v}");
        assert_eq!(v["items"]["big"]["status"], "too_large");
        assert!(v["items"]["big"].get("output").is_none());
        assert!(v.get("path").is_none());
        assert!(!f.api.0.paths.snapshots().exists());
        let v = f.api.dispatch("status", json!({"session_id":id,"baseline":"x","items":["config.network"]})).await.unwrap();
        assert_eq!(v["unchanged"], json!(["config.network"]), "{v}");
        f.api.dispatch("close", json!({"session_id":id})).await.unwrap();
        // 会话释放后内存快照删除
        let id = f.shell("", Some("ash"), "off").await;
        assert_eq!(f.api.dispatch("status", json!({"session_id":id,"baseline":"x"})).await.unwrap_err().code, "SNAPSHOT_NOT_FOUND");
        f.api.dispatch("close", json!({"session_id":id})).await.unwrap();
        // N6：符号链接和非受管文件不删除、不跟随；目录权限异常时照常返回并带 save_error
        let dir = f.api.0.paths.snapshots();
        config::directory(dir.parent().unwrap()).unwrap();
        config::directory(&dir).unwrap();
        let outside = f.dir.path().join("outside.json");
        fs::write(&outside, "{}").unwrap();
        let link = dir.join(format!("snap_{}.json", "a".repeat(32)));
        symlink(&outside, &link).unwrap();
        let id = f.shell("", Some("ash"), "text").await;
        let v = f.api.dispatch("status", json!({"session_id":id,"items":["config.network"]})).await.unwrap();
        assert!(v["path"].is_string(), "{v}");
        assert!(link.symlink_metadata().is_ok() && outside.exists());
        let e = f.api.dispatch("status", json!({"session_id":id,"baseline":format!("snap_{}", "a".repeat(32))})).await.unwrap_err();
        assert_eq!(e.code, "SNAPSHOT_NOT_FOUND");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let v = f.api.dispatch("status", json!({"session_id":id,"items":["config.network"],"label":"z"})).await.unwrap();
        assert_eq!((v["save_error"]["code"].clone(), v["save_error"]["details"]["stage"].clone()), (json!("SNAPSHOT_SAVE_FAILED"), json!("create")), "{v}");
        assert_eq!(v["ok"], true);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(f.api.dispatch("status", json!({"session_id":id,"baseline":"z"})).await.unwrap_err().code, "SNAPSHOT_NOT_FOUND");
        // N7：文件已保存但索引提交失败（锁文件权限异常）：结果照常返回，标签与 previous 保持原值
        let kept = f.api.dispatch("status", json!({"session_id":id,"items":["config.network"],"label":"y"})).await.unwrap();
        let lock = dir.join("index.lock");
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
        let v = f.api.dispatch("status", json!({"session_id":id,"items":["config.network"],"label":"w"})).await.unwrap();
        assert_eq!((v["ok"].clone(), v["save_error"]["details"]["stage"].clone()), (json!(true), json!("index")), "{v}");
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(f.api.dispatch("status", json!({"session_id":id,"baseline":"w"})).await.unwrap_err().code, "SNAPSHOT_NOT_FOUND");
        let v = f.api.dispatch("status", json!({"session_id":id,"items":["config.network"],"baseline":"previous"})).await.unwrap();
        assert_eq!(v["baseline"], kept["snapshot_id"], "{v}");
        // 未绑定含状态命令的 profile 时参数错误，不发送
        f.api.dispatch("close", json!({"session_id":id})).await.unwrap();
        let id = f.shell("", None, "off").await;
        let writes = f.events("write");
        let e = f.api.dispatch("status", json!({"session_id":id})).await.unwrap_err();
        assert_eq!((e.code, e.details["field"].clone()), ("INVALID_ARGUMENT", json!("session_id")));
        assert_eq!(f.events("write"), writes);
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_without_host_covers_all_hosts() {
    within(async {
        let f = Fixture::new();
        let file = f.api.0.paths.config.join("hosts.json");
        let mut hosts: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        // 夹具只提供 windows Worker，linux 主机在部署阶段失败，用来验证单台失败不影响其他主机
        let mut broken = hosts["hosts"]["dev"].clone();
        broken["platform"] = json!("linux-x64");
        hosts["hosts"]["a-linux"] = broken;
        fs::write(&file, hosts.to_string()).unwrap();
        let single = f.api.dispatch("list", json!({"host":"dev"})).await.unwrap();
        for args in [json!({}), json!({"host":null})] {
            let v = f.api.dispatch("list", args).await.unwrap();
            let all = v["hosts"].as_array().unwrap();
            assert_eq!(all.len(), 2, "{v}");
            assert_eq!(all[0]["host"], "a-linux");
            assert!(all[0]["error"]["code"].is_string(), "{v}");
            assert!(all[0].get("ports").is_none());
            assert_eq!(all[1], json!({"host":"dev","ports":single["ports"]}));
        }
        fs::write(&file, json!({"schema":1,"hosts":{}}).to_string()).unwrap();
        let v = f.api.dispatch("list", json!({})).await.unwrap();
        assert_eq!(v, json!({"hosts":[]}));
        let e = f
            .api
            .dispatch("list", json!({"host":"-x"}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.code, e.details["field"].clone()),
            ("INVALID_ARGUMENT", json!("host"))
        );
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bindings_in_list_and_open() {
    within(async {
        let f = Fixture::new();
        f.profile(ash());
        f.fail("shell:");
        let paths = f.api.0.paths.clone();
        profile::bind(&paths, "dev", "com4", "ash").unwrap();
        let v = f.api.dispatch("list", json!({"host":"dev"})).await.unwrap();
        assert_eq!(v["ports"][0]["profile"], "ash", "{v}");
        let v = f
            .api
            .dispatch("open", json!({"host":"dev","port":"COM4","log_mode":"off"}))
            .await
            .unwrap();
        assert_eq!(v["profile"], "ash");
        f.api
            .dispatch("close", json!({"session_id":v["session_id"]}))
            .await
            .unwrap();
        // 不存在的 profile 不占用端口
        let e = f
            .api
            .dispatch("open", json!({"host":"dev","port":"COM4","profile":"nope"}))
            .await
            .unwrap_err();
        assert_eq!(e.code, "PROFILE_UNKNOWN");
        assert_eq!(f.events("master"), 1);
        // N2：改地址前留一份带标签的快照
        let id = f.shell("", Some("ash"), "text").await;
        let snap = |label: Option<&str>, baseline: Option<&str>| {
            let mut a = json!({"session_id":id,"items":["version"]});
            if let Some(l) = label {
                a["label"] = json!(l)
            }
            if let Some(b) = baseline {
                a["baseline"] = json!(b)
            }
            f.api.dispatch("status", a)
        };
        snap(Some("pre"), None).await.unwrap();
        assert_eq!(
            snap(None, Some("previous")).await.unwrap()["unchanged"],
            json!(["version"])
        );
        f.api
            .dispatch("close", json!({"session_id":id}))
            .await
            .unwrap();
        // 主机改为另一地址后绑定失效
        let file = paths.config.join("hosts.json");
        let mut hosts: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        hosts["hosts"]["dev"]["address"] = json!("192.0.2.9");
        fs::write(&file, hosts.to_string()).unwrap();
        // N2：同名别名指向另一设备后，旧快照的标签和 previous 都找不到
        let id = f.shell("", Some("ash"), "text").await;
        for b in ["previous", "pre"] {
            let e = f
                .api
                .dispatch(
                    "status",
                    json!({"session_id":id,"items":["version"],"baseline":b}),
                )
                .await
                .unwrap_err();
            assert_eq!(e.code, "SNAPSHOT_NOT_FOUND", "{b}");
        }
        f.api
            .dispatch("close", json!({"session_id":id}))
            .await
            .unwrap();
        let v = f.api.dispatch("list", json!({"host":"dev"})).await.unwrap();
        assert_eq!(
            (
                v["ports"][0]["profile"].clone(),
                v["ports"][0]["binding_stale"].clone()
            ),
            (Value::Null, json!(true)),
            "{v}"
        );
        let v = f
            .api
            .dispatch("open", json!({"host":"dev","port":"COM4","log_mode":"off"}))
            .await
            .unwrap();
        assert_eq!(v["profile"], Value::Null);
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

/// MCP 客户端看到的文本：成功为 content[0].text，失败为 Error JSON。
async fn mcp_text(port: u16, tool: &str, args: Value) -> (bool, String) {
    let r = rpc(port, "tools/call", json!({"name":tool,"arguments":args})).await;
    (
        r["isError"] == true,
        r["content"][0]["text"].as_str().unwrap().to_owned(),
    )
}
async fn cli(e: &Arc<crate::call::Endpoint>, tool: &str, args: Value) -> crate::call::Outcome {
    let (e, tool) = (e.clone(), tool.to_owned());
    tokio::task::spawn_blocking(move || crate::call::invoke(&e, &tool, args))
        .await
        .unwrap()
}
fn endpoint(port: u16, version: &str) -> Arc<crate::call::Endpoint> {
    Arc::new(crate::call::Endpoint {
        addr: ([127, 0, 0, 1], port).into(),
        host: format!("127.0.0.1:{port}"),
        token: "test-only".into(),
        version: version.into(),
    })
}
/// 去掉每次调用都不同的字段后比较。
fn stable(text: &str) -> Value {
    let mut v: Value = serde_json::from_str(text).unwrap();
    for key in [
        "call_id",
        "elapsed_ms",
        "raw",
        "snapshot_id",
        "path",
        "session",
    ] {
        v.as_object_mut().unwrap().remove(key);
    }
    v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_matches_mcp() {
    within(async {
        let f = Fixture::new();
        let mut p = ash();
        p["status"]["items"] = json!([
            {"key":"version","command":"cat /proc/version","parser":"text"},
            {"key":"bad","command":"cat /proc/version","parser":{"table":{"key":"CMD"}}}
        ]);
        f.profile(p);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = router(f.api.0.clone(), "test-only".into(), port);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let e = endpoint(port, env!("CARGO_PKG_VERSION"));
        f.fail("shell:");
        // C3：七个工具各经 MCP 和 CLI 执行，stdout 与 MCP 文本一致，退出码符合工具表
        let out = cli(&e, "list", json!({"host":"dev"})).await;
        assert_eq!((out.code, out.stdout.as_deref()), (0, Some(mcp_text(port, "list", json!({"host":"dev"})).await.1.as_str())));
        let out = cli(&e, "list", json!({})).await;
        assert_eq!((out.code, out.stdout.as_deref()), (0, Some(mcp_text(port, "list", json!({})).await.1.as_str())));
        assert_eq!(serde_json::from_str::<Value>(out.stdout.as_deref().unwrap()).unwrap()["hosts"][0]["host"], "dev");
        let out = cli(&e, "open", json!({"host":"dev","port":"COM4","log_mode":"text","profile":"ash"})).await;
        assert_eq!(out.code, 0, "{out:?}");
        let opened: Value = serde_json::from_str(out.stdout.as_deref().unwrap()).unwrap();
        let id = opened["session_id"].as_str().unwrap().to_owned();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let overview = cli(&e, "status", json!({})).await;
        assert_eq!(overview.code, 0);
        assert_eq!(
            serde_json::from_str::<Value>(overview.stdout.as_deref().unwrap()).unwrap()["sessions"][0]["session_id"],
            id.as_str()
        );
        // read 满页未命中与实际超时：显式游标使两次调用结果相同
        for args in [
            json!({"session_id":id,"cursor":0,"max_bytes":4,"until":["zzz"]}),
            json!({"session_id":id,"cursor":0,"until":["zzz"],"timeout_ms":100}),
        ] {
            let (is_error, text) = mcp_text(port, "read", args.clone()).await;
            let out = cli(&e, "read", args).await;
            assert!(!is_error);
            assert_eq!((out.code, out.stdout.as_deref()), (0, Some(text.as_str())));
        }
        // expect 断言失败与超时
        for (args, code) in [
            (json!({"session_id":id,"command":"echo hi","expect":["nope"]}), 1),
            (json!({"session_id":id,"command":"true"}), 0),
        ] {
            let (_, text) = mcp_text(port, "expect", args.clone()).await;
            let out = cli(&e, "expect", args).await;
            assert_eq!(out.code, code, "{out:?}");
            assert_eq!(stable(out.stdout.as_deref().unwrap()), stable(&text));
            assert_eq!(out.stderr, stable(&text)["summary"].as_str().unwrap());
        }
        let out = cli(&e, "expect", json!({"session_id":id,"command":"slow 1500 x","timeout_ms":1000})).await;
        assert_eq!(out.code, 3, "{out:?}");
        let call_id = serde_json::from_str::<Value>(out.stdout.as_deref().unwrap()).unwrap()["call_id"].clone();
        let out = cli(&e, "expect", json!({"session_id":id,"continue":call_id})).await;
        assert_eq!(out.code, 0, "{out:?}");
        // status 部分项失败
        let args = json!({"session_id":id,"label":"c3"});
        let (_, text) = mcp_text(port, "status", args.clone()).await;
        let out = cli(&e, "status", args).await;
        assert_eq!(out.code, 1, "{out:?}");
        assert_eq!(stable(out.stdout.as_deref().unwrap()), stable(&text));
        // write 与 C2：参数错误时 CLI 与 MCP 返回相同的 INVALID_ARGUMENT 和字段路径
        let out = cli(&e, "write", json!({"session_id":id,"data":"\r"})).await;
        assert_eq!((out.code, out.stdout.as_deref()), (0, Some(r#"{"written_bytes":1}"#)));
        for (tool, args) in [
            ("read", json!({"session_id":id,"timeout_ms":"abc"})),
            ("expect", json!({"session_id":id,"command":"x","until":["re:("]})),
            ("write", json!({"session_id":id,"data":"x","wait":{"until":[]}})),
        ] {
            let (is_error, text) = mcp_text(port, tool, args.clone()).await;
            let out = cli(&e, tool, args).await;
            assert!(is_error);
            assert_eq!((out.code, out.stdout.as_deref()), (2, Some(text.as_str())), "{tool}");
            assert!(text.contains("INVALID_ARGUMENT") && text.contains("field"));
        }
        // E13：写入未确认为 5，之后会话已断开为 4
        let out = cli(&e, "expect", json!({"session_id":id,"command":"drop"})).await;
        assert_eq!(out.code, 5, "{out:?}");
        let out = cli(&e, "write", json!({"session_id":id,"data":"x"})).await;
        assert_eq!(out.code, 4, "{out:?}");
        let out = cli(&e, "close", json!({"session_id":id})).await;
        assert_eq!((out.code, out.stdout.as_deref()), (0, Some(format!(r#"{{"session_id":"{id}","state":"closed"}}"#).as_str())));
        let (_, text) = mcp_text(port, "close", json!({"session_id":id})).await;
        let out = cli(&e, "close", json!({"session_id":id})).await;
        assert_eq!((out.code, out.stdout.as_deref()), (4, Some(text.as_str())));
        // C4：等待中断开连接与 MCP 取消相同，不保存续等状态、不移动共享读位置
        let v = f.api.dispatch("open", json!({"host":"dev","port":"COM4","log_mode":"off","profile":"ash"})).await.unwrap();
        let id = v["session_id"].as_str().unwrap().to_owned();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let position = f.api.0.get(&id).unwrap().core.lock().unwrap().ring.position;
        let body = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"expect","arguments":{"session_id":id,"command":"slow 600 x"}}}).to_string();
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let raw = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer test-only\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(raw.as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(stream);
        tokio::time::sleep(Duration::from_millis(800)).await;
        {
            let s = f.api.0.get(&id).unwrap();
            let c = s.core.lock().unwrap();
            assert!(c.waiting.is_none());
            assert_eq!(c.ring.position, position);
        }
        let out = cli(&e, "expect", json!({"session_id":id,"command":"echo ok"})).await;
        assert_eq!(out.code, 0, "{out:?}");
        // C4：版本不一致与服务停止时退出码 7，stdout 为空
        let out = cli(&endpoint(port, "0.0.0"), "status", json!({})).await;
        assert_eq!((out.code, out.stdout.is_none()), (7, true));
        assert!(out.stderr.contains("0.0.0"), "{}", out.stderr);
        let bad = Arc::new(crate::call::Endpoint {
            addr: ([127, 0, 0, 1], port).into(),
            host: format!("127.0.0.1:{port}"),
            token: "wrong".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        });
        let out = cli(&bad, "status", json!({})).await;
        assert_eq!((out.code, out.stdout.is_none()), (7, true));
        assert!(out.stderr.contains("认证"), "{}", out.stderr);
        server.abort();
        let _ = server.await;
        let out = cli(&e, "status", json!({})).await;
        assert_eq!((out.code, out.stdout.is_none()), (7, true));
        assert!(out.stderr.contains("沙箱"), "{}", out.stderr);
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

/// C4：`--timeout-ms 50000` 实际超时时收到退出码 3，而不是先断开。耗时约 50 秒，手动运行。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "实际等待 50 秒"]
async fn cli_full_budget_timeout() {
    let f = Fixture::new();
    f.profile(ash());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = router(f.api.0.clone(), "test-only".into(), port);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let id = f.shell("", Some("ash"), "off").await;
    let e = endpoint(port, env!("CARGO_PKG_VERSION"));
    let out = cli(
        &e,
        "expect",
        json!({"session_id":id,"command":"hang","timeout_ms":50000}),
    )
    .await;
    assert_eq!(out.code, 3, "{out:?}");
    f.api.0.shutdown().await.unwrap();
}

/// 解析带时间前缀的输出，返回每行的毫秒数（未知为 None）与正文。
fn stamped(output: &Value) -> Vec<(Option<i64>, String)> {
    output
        .as_str()
        .unwrap()
        .lines()
        .map(|l| {
            let (stamp, text) = l.strip_prefix('[').unwrap().split_once(']').unwrap();
            let ms = (stamp != "+?").then(|| {
                let (s, ms) = stamp.split_once('.').unwrap();
                let v = s[1..].parse::<i64>().unwrap() * 1000 + ms.parse::<i64>().unwrap();
                if s.starts_with('-') { -v } else { v }
            });
            (ms, text.trim_start().to_owned())
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn line_timestamps() {
    within(async {
        let f = Fixture::new();
        f.profile(ash());
        let id = f.shell("", Some("ash"), "off").await;
        // REQ-11：按已知间隔到达的行，相对时间以命令写入为零点
        let v = f
            .expect(&id, json!({"command":"tick 3 300","timestamps":true}))
            .await
            .unwrap();
        assert_eq!(
            (v["ok"].clone(), v["time_source"].clone()),
            (json!(true), json!("worker")),
            "{v}"
        );
        assert!(v.get("timestamps_unknown").is_none());
        let lines = stamped(&v["output"]);
        let texts: Vec<_> = lines.iter().map(|l| l.1.as_str()).collect();
        assert_eq!(texts, ["t0", "t1", "t2"], "{v}");
        let t: Vec<i64> = lines.iter().map(|l| l.0.unwrap()).collect();
        assert!((0..150).contains(&t[0]), "{t:?}");
        for w in t.windows(2) {
            assert!((200..450).contains(&(w[1] - w[0])), "{t:?}");
        }
        // 一行拆成两帧到达：取第一个字节所在帧的时间
        let v = f
            .expect(&id, json!({"command":"frag 300","timestamps":true}))
            .await
            .unwrap();
        let lines = stamped(&v["output"]);
        assert_eq!(lines[0].1, "hello", "{v}");
        assert_eq!(lines[1].1, "world");
        let (a, b) = (lines[0].0.unwrap(), lines[1].0.unwrap());
        assert!(a < 150 && b - a >= 450, "{a} {b}");
        // 断言、退出码和输出正文与不带时间戳时相同
        for args in [
            json!({"command":"noisy","expect":["a","re:^b$"],"reject":["usb ["]}),
            json!({"command":"noisy","expect":["zzz","re:^b$"],"reject":["re:^a$"]}),
            json!({"command":["echo x","false"]}),
        ] {
            let plain = f.expect(&id, args.clone()).await.unwrap();
            let mut with = args.clone();
            with["timestamps"] = json!(true);
            let stamped_v = f.expect(&id, with).await.unwrap();
            for key in ["ok", "failed_checks", "exit_code", "summary", "ended_by"] {
                assert_eq!(plain[key], stamped_v[key], "{key} {plain} {stamped_v}");
            }
            for (p, s) in [(&plain, &stamped_v)].into_iter().chain(
                plain["steps"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .zip(stamped_v["steps"].as_array().into_iter().flatten()),
            ) {
                if p.get("output").is_some() {
                    let body: Vec<_> = stamped(&s["output"]).into_iter().map(|l| l.1).collect();
                    assert_eq!(p["output"].as_str().unwrap(), body.join("\n"));
                }
            }
            assert!(plain.get("time_source").is_none());
        }
        // 只等待：以调用开始为零点，之前已到达的未读数据为负值或接近 0
        f.api
            .dispatch(
                "write",
                json!({"session_id":id,"data":"tick 3 300","line_ending":"cr"}),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let v = f
            .expect(
                &id,
                json!({"until":["t2"],"timestamps":true,"timeout_ms":3000}),
            )
            .await
            .unwrap();
        let lines = stamped(&v["output"]);
        let t2 = lines.iter().find(|l| l.1 == "t2").unwrap().0.unwrap();
        let t0 = lines.iter().find(|l| l.1 == "t0").unwrap().0.unwrap();
        assert!(t0 <= 50 && (300..700).contains(&t2), "{v}");
        // continue 与 interrupt 沿用原调用的设置，不接受该参数
        let e = f
            .expect(
                &id,
                json!({"continue":format!("x_{}", "0".repeat(32)),"timestamps":true}),
            )
            .await
            .unwrap_err();
        assert_eq!(
            (e.code, e.details["field"].clone()),
            ("INVALID_ARGUMENT", json!("timestamps"))
        );
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn purpose_and_attach() {
    within(async {
        let f = Fixture::new();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = router(f.api.0.clone(), "test-only".into(), port);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // REQ-10：A 带 purpose 打开，打开者取自请求 _meta 的 clientInfo
        let meta = json!({"io.modelcontextprotocol/clientInfo":{"name":"claude-code","version":"2.1"}});
        let open = |args: Value| {
            rpc(port, "tools/call", json!({"name":"open","arguments":args,"_meta":meta}))
        };
        let a = open(json!({"host":"dev","port":"COM4","log_mode":"off","purpose":"复现 bug 12345：WAN 断线"})).await;
        let id = a["structuredContent"]["session_id"].as_str().unwrap().to_owned();
        // B 打开同一端口：PORT_BUSY 中有 A 的用途、打开者和最近操作
        let b = open(json!({"host":"dev","port":"COM4","log_mode":"off"})).await;
        let e: Value = serde_json::from_str(b["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(e["code"], "PORT_BUSY", "{e}");
        let d = &e["details"];
        assert_eq!(
            (d["session_id"].as_str(), d["purpose"].clone(), d["opened_by"].clone(), d["last_operation"].clone()),
            (Some(id.as_str()), json!(["复现 bug 12345：WAN 断线"]), json!("claude-code 2.1"), json!("open")),
            "{d}"
        );
        assert!(d["last_call_at"].is_string());
        // B 用 attach 拿到 A 的会话，用途记录有两条；串口参数以现有会话为准
        let b = call(port, "open", json!({"host":"dev","port":"com4","attach":true,"purpose":"B：抓取日志","baud_rate":9600})).await;
        assert_eq!((b["session_id"].as_str(), b["attached"].clone()), (Some(id.as_str()), json!(true)), "{b}");
        let s = &call(port, "status", json!({})).await["sessions"][0];
        assert_eq!(s["purpose"], json!(["复现 bug 12345：WAN 断线", "B：抓取日志"]), "{s}");
        assert_eq!((s["opened_by"].clone(), s["last_operation"].clone()), (json!("claude-code 2.1"), json!("open")));
        // 至多 4 条，首条保留
        for i in 0..3 {
            call(port, "open", json!({"host":"dev","port":"COM4","attach":true,"purpose":format!("第 {i} 次")})).await;
        }
        let s = &call(port, "status", json!({})).await["sessions"][0];
        assert_eq!(s["purpose"], json!(["复现 bug 12345：WAN 断线", "第 0 次", "第 1 次", "第 2 次"]));
        // attach 不带 purpose 时记录不变；用途须为 1～200 字符的单行
        call(port, "open", json!({"host":"dev","port":"COM4","attach":true})).await;
        assert_eq!(call(port, "status", json!({})).await["sessions"][0]["purpose"].as_array().unwrap().len(), 4);
        for bad in [json!("a\nb"), json!(""), json!("x".repeat(201))] {
            let e = call(port, "open", json!({"host":"dev","port":"COM3","purpose":bad})).await;
            assert_eq!((e["code"].clone(), e["details"]["field"].clone()), (json!("INVALID_ARGUMENT"), json!("purpose")));
        }
        // SESSION_BUSY 同样说明会话属于谁
        let s = f.api.0.get(&id).unwrap();
        let waiting = tokio::spawn({
            let s = s.clone();
            async move { s.read(None, serde_json::from_value(json!({"until":["never"],"timeout_ms":1500})).unwrap(), Instant::now()).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let e = call(port, "write", json!({"session_id":id,"data":"x"})).await;
        assert_eq!((e["code"].clone(), e["details"]["operation"].clone()), (json!("SESSION_BUSY"), json!("read")), "{e}");
        assert_eq!((e["details"]["opened_by"].clone(), e["details"]["purpose"][0].clone()), (json!("claude-code 2.1"), json!("复现 bug 12345：WAN 断线")));
        waiting.await.unwrap().unwrap();
        assert_eq!(call(port, "status", json!({})).await["sessions"][0]["last_operation"], "read");
        // CLI 打开记为 cli；没有 attach 的端口按普通 open 处理；不传 purpose 时相关字段省略
        let e = endpoint(port, env!("CARGO_PKG_VERSION"));
        let out = cli(&e, "open", json!({"host":"dev","port":"COM3","log_mode":"off","attach":true})).await;
        assert_eq!(out.code, 0, "{out:?}");
        let opened: Value = serde_json::from_str(out.stdout.as_deref().unwrap()).unwrap();
        assert!(opened.get("attached").is_none());
        let plain = f.open("COM1").await.unwrap();
        for s in call(port, "status", json!({})).await["sessions"].as_array().unwrap() {
            if s["session_id"] == opened["session_id"] {
                assert_eq!(s["opened_by"], "cli");
                assert!(s.get("purpose").is_none());
            }
            if s["session_id"] == plain["session_id"] {
                assert!(s.get("opened_by").is_none() && s.get("purpose").is_none(), "{s}");
            }
        }
        f.api.0.shutdown().await.unwrap();
        server.abort();
    })
    .await
}

fn status_of(sessions: &Value, id: &str) -> Value {
    sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session_id"] == id)
        .cloned()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observe_without_session() {
    within(async {
        let f = Fixture::new();
        let id = f.shell("", None, "off").await;
        let position = |f: &Fixture| f.api.0.get(&id).unwrap().core.lock().unwrap().ring.position;
        // REQ-06：A 旁观等待期间 B 照常执行 expect 和 read，共享读位置只受 B 影响
        let a = tokio::spawn({
            let s = f.api.0.get(&id).unwrap();
            let args = json!({"session_id":id,"observe":true,"until":["re:Kernel panic|Oops"],"timeout_ms":8000});
            async move { s.expect(serde_json::from_value(args).unwrap(), Instant::now()).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let overview = f.api.dispatch("status", json!({})).await.unwrap();
        assert_eq!(status_of(&overview, &id)["observers"], 1, "{overview}");
        let b = f.expect(&id, json!({"command":"echo hi","prompt":"re:# $"})).await.unwrap();
        assert_eq!(b["ok"], true, "{b}");
        f.api.dispatch("read", json!({"session_id":id})).await.unwrap();
        let b = f.expect(&id, json!({"command":"oops","prompt":"re:# $"})).await.unwrap();
        assert_eq!(b["ok"], true, "{b}");
        let a = a.await.unwrap().unwrap();
        assert_eq!(
            (a["ok"].clone(), a["ended_by"].clone(), a["observed"].clone()),
            (json!(true), json!("until"), json!(true)),
            "{a}"
        );
        assert!(a.get("device_ready").is_none() && a.get("next").is_none());
        let out = a["output"].as_str().unwrap();
        assert!(out.contains("hi") && out.ends_with("Internal error: Oops: 17"), "{out}");
        assert_eq!(position(&f), b["raw"]["next_cursor"].as_u64().unwrap());
        let overview = f.api.dispatch("status", json!({})).await.unwrap();
        assert!(status_of(&overview, &id).get("observers").is_none());
        // B 的命令超时后，A 旁观期间 B 用 continue 续等，call_id 不失效
        let b = f
            .expect(&id, json!({"command":"slow 1200 done","prompt":"re:# $","timeout_ms":300}))
            .await
            .unwrap();
        assert_eq!(b["ended_by"], "timeout", "{b}");
        let a = tokio::spawn({
            let s = f.api.0.get(&id).unwrap();
            let args = json!({"session_id":id,"observe":true,"until":["done"],"timeout_ms":5000});
            async move { s.expect(serde_json::from_value(args).unwrap(), Instant::now()).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let b = f.expect(&id, json!({"continue":b["call_id"]})).await.unwrap();
        assert_eq!(b["ok"], true, "{b}");
        assert_eq!(a.await.unwrap().unwrap()["ended_by"], "until");
        // 超时保存旁观状态：next 给出 observe+continue 与后台循环，续等从私有游标继续
        let writes = f.events("write");
        let a = f
            .expect(&id, json!({"observe":true,"until":["marker-9"],"timeout_ms":200}))
            .await
            .unwrap();
        assert_eq!((a["ok"].clone(), a["ended_by"].clone()), (json!(false), json!("timeout")), "{a}");
        assert_eq!(f.events("write"), writes, "旁观不发送任何字节");
        let next = &a["next"][0]["arguments"];
        assert_eq!(*next, json!({"session_id":id,"observe":true,"continue":a["call_id"]}));
        assert!(a["next"][1]["shell"].as_str().unwrap().contains(" --observe --continue x_"), "{a}");
        f.expect(&id, json!({"command":"echo marker-9","prompt":"re:# $"})).await.unwrap();
        let e = f.expect(&id, json!({"continue":a["call_id"]})).await.unwrap_err();
        assert!(e.message.contains("observe:true"), "{e:?}");
        let again = f.expect(&id, next.clone()).await.unwrap();
        assert_eq!(
            (again["ok"].clone(), again["call_id"].clone(), again["raw"]["cursor"].clone()),
            (json!(true), a["call_id"].clone(), a["raw"]["cursor"].clone()),
            "{again}"
        );
        let e = f.expect(&id, next.clone()).await.unwrap_err();
        assert_eq!(e.details["field"], "continue", "已结束的旁观不能再续等");
        // from：unread 从共享读位置开始，不移动它；游标不能超过接收尾
        f.api
            .dispatch("write", json!({"session_id":id,"data":"echo zzz","line_ending":"cr"}))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let before = position(&f);
        let v = f
            .expect(&id, json!({"observe":true,"from":"unread","until":["zzz"],"timeout_ms":1000}))
            .await
            .unwrap();
        assert_eq!((v["ok"].clone(), v["raw"]["cursor"].clone()), (json!(true), json!(before)), "{v}");
        assert_eq!(position(&f), before);
        let v = f
            .expect(&id, json!({"observe":true,"from":before,"until":["zzz"],"timeout_ms":1000}))
            .await
            .unwrap();
        assert_eq!(v["ok"], true, "{v}");
        let end = f.api.0.get(&id).unwrap().core.lock().unwrap().ring.end;
        let writes = f.events("write");
        // 参数错误：不发送、不占用名额
        for (args, field) in [
            (json!({"observe":true,"from":end + 1}), "from"),
            (json!({"observe":true,"command":"echo x"}), "command"),
            (json!({"observe":true,"interrupt":true}), "interrupt"),
            (json!({"observe":true,"continue":a["call_id"],"until":["x"]}), "until"),
            (json!({"from":"now","until":["x"]}), "from"),
        ] {
            let e = f.expect(&id, args).await.unwrap_err();
            assert_eq!((e.code, e.details["field"].clone()), ("INVALID_ARGUMENT", json!(field)));
        }
        assert_eq!(f.events("write"), writes);
        // 旁观落后超过环容量：incomplete，lost_bytes 与覆盖量一致
        let a = f
            .expect(&id, json!({"observe":true,"until":["never"],"timeout_ms":100}))
            .await
            .unwrap();
        f.api
            .dispatch("write", json!({"session_id":id,"data":"big 200000","line_ending":"cr"}))
            .await
            .unwrap();
        let s = f.api.0.get(&id).unwrap();
        let saved = a["raw"]["next_cursor"].as_u64().unwrap();
        // 回显 12 字节、20 万行各 12 字节、提示符 12 字节
        while s.core.lock().unwrap().ring.end < saved + 2_400_024 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let base = s.core.lock().unwrap().ring.base();
        let v = f.expect(&id, a["next"][0]["arguments"].clone()).await.unwrap();
        assert_eq!(
            (v["ok"].clone(), v["ended_by"].clone(), v["incomplete"]["lost_bytes"].clone()),
            (json!(false), json!("data_lost"), json!(base - saved)),
            "{v}"
        );
        assert_eq!(v["raw"]["lost_bytes"], json!(base - a["raw"]["cursor"].as_u64().unwrap()));
        // 每会话至多 8 份：第 9 份 RESOURCE_LIMIT；续等已有状态不受限
        let mut ids = vec![];
        for _ in 0..8 {
            let v = f
                .expect(&id, json!({"observe":true,"until":["never"],"timeout_ms":50}))
                .await
                .unwrap();
            ids.push(v["call_id"].clone());
        }
        let e = f
            .expect(&id, json!({"observe":true,"until":["never"],"timeout_ms":50}))
            .await
            .unwrap_err();
        assert_eq!((e.code, e.details["limit"].clone()), ("RESOURCE_LIMIT", json!(8)));
        let v = f
            .expect(&id, json!({"observe":true,"continue":ids[0],"timeout_ms":50}))
            .await
            .unwrap();
        assert_eq!(v["ended_by"], "timeout");
        // 调用被取消时取出的状态放回，旁观者计数归零
        let mut pending = Box::pin(f.expect(&id, json!({"observe":true,"continue":ids[1],"timeout_ms":5000})));
        assert!(futures_poll(&mut pending).await.is_none());
        drop(pending);
        assert_eq!(s.core.lock().unwrap().observing, 0);
        let v = f
            .expect(&id, json!({"observe":true,"continue":ids[1],"timeout_ms":50}))
            .await
            .unwrap();
        assert_eq!(v["call_id"], ids[1]);
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

fn plug(f: &Fixture, lines: &[&str]) {
    fs::write(f.dir.path().join("ports"), lines.join("\n")).unwrap();
}
fn register(f: &Fixture, name: &str, m: Value, extra: Value) -> Vec<String> {
    let mut v = json!({"name":name,"host":"dev","target":"","match":m});
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone()
    }
    crate::device::add(&f.api.0.paths, serde_json::from_value(v).unwrap())
        .unwrap()
        .1
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_inventory() {
    within(async {
        let f = Fixture::new();
        f.profile(ash());
        let mut other = ash();
        other["name"] = json!("ash2");
        f.profile(other);
        // REQ-03：两块相同 VID/PID 的板子按序列号登记，另有一个非 USB 端口
        plug(
            &f,
            &[
                "COM5|0403|6001|A1|0|FT232R|||1-1",
                "COM6|0403|6001|A2|0|FT232R|||1-2",
                "COM1",
            ],
        );
        let w = register(
            &f,
            "dut-a",
            json!({"usb":{"serial":"A1"}}),
            json!({"profile":"ash","serial":{"baud_rate":9600},"description":"AX3000 样机 #1"}),
        );
        assert!(w.is_empty(), "{w:?}");
        register(
            &f,
            "dut-b",
            json!({"usb":{"vid":"0403","serial":"A2"}}),
            json!({"serial":{"baud_rate":9600}}),
        );
        let w = register(
            &f,
            "dut-any",
            json!({"usb":{"vid":"0403","pid":"6001"}}),
            json!({}),
        );
        assert!(w[0].contains("CH340"), "{w:?}");
        let w = register(&f, "dut-x", json!({"usb":{"serial":"ZZ"}}), json!({}));
        assert!(w.is_empty());
        let w = register(&f, "dut-port", json!({"port":"com1"}), json!({}));
        assert!(w[0].contains("端口名"), "{w:?}");
        assert_eq!(
            crate::device::get(&f.api.0.paths, "dut-port")
                .unwrap()
                .matcher
                .port
                .as_deref(),
            Some("COM1")
        );
        // 按设备打开：设备默认参数生效，显式参数优先；结果给出设备和实际端口
        let a = f
            .api
            .dispatch("open", json!({"device":"dut-a","log_mode":"off"}))
            .await
            .unwrap();
        assert_eq!(
            (
                a["device"].clone(),
                a["port"].clone(),
                a["host"].clone(),
                a["profile"].clone()
            ),
            (json!("dut-a"), json!("COM5"), json!("dev"), json!("ash")),
            "{a}"
        );
        let sa = f.api.0.get(a["session_id"].as_str().unwrap()).unwrap();
        assert_eq!(sa.settings.baud, 9600);
        let b = f
            .api
            .dispatch(
                "open",
                json!({"device":"dut-b","baud_rate":57600,"log_mode":"off"}),
            )
            .await
            .unwrap();
        assert_eq!(b["port"], "COM6");
        assert_eq!(
            f.api
                .0
                .get(b["session_id"].as_str().unwrap())
                .unwrap()
                .settings
                .baud,
            57600
        );
        let overview = f.api.dispatch("status", json!({})).await.unwrap();
        assert_eq!(
            status_of(&overview, a["session_id"].as_str().unwrap())["device"],
            "dut-a"
        );
        assert_eq!(
            overview["devices"][0],
            json!({"name":"dut-a","host":"dev","description":"AX3000 样机 #1","profile":"ash"}),
            "{overview}"
        );
        // attach 按设备找到已有会话
        let again = f
            .api
            .dispatch("open", json!({"device":"dut-a","attach":true}))
            .await
            .unwrap();
        assert_eq!(
            (
                again["session_id"].clone(),
                again["attached"].clone(),
                again["port"].clone()
            ),
            (a["session_id"].clone(), json!(true), json!("COM5"))
        );
        for s in [&a, &b] {
            f.api
                .dispatch("close", json!({"session_id":s["session_id"]}))
                .await
                .unwrap();
        }
        // 交换插口后仍解析到原来的板子
        plug(
            &f,
            &[
                "COM5|0403|6001|A2|0|FT232R|||1-1",
                "COM6|0403|6001|A1|0|FT232R|||1-2",
                "COM1",
            ],
        );
        let a = f
            .api
            .dispatch("open", json!({"device":"dut-a","log_mode":"off"}))
            .await
            .unwrap();
        assert_eq!(a["port"], "COM6");
        // list：端口带元数据并标出设备；同一端口的设备 profile 优先于绑定
        crate::profile::bind(&f.api.0.paths, "dev", "COM5", "ash2").unwrap();
        crate::device::edit(&f.api.0.paths, "dut-b", |d| {
            d.profile = Some("ash".into());
            Ok(())
        })
        .unwrap();
        let list = f.api.dispatch("list", json!({"host":"dev"})).await.unwrap();
        let com5 = list["ports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["port"] == "COM5")
            .unwrap();
        assert_eq!(
            (
                com5["device"].clone(),
                com5["devices"].clone(),
                com5["profile"].clone()
            ),
            (Value::Null, json!(["dut-any", "dut-b"]), json!("ash2")),
            "多个设备匹配时不采用：{com5}"
        );
        let e = f
            .api
            .dispatch("open", json!({"device":"dut-any"}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.code, e.details["candidates"].as_array().unwrap().len()),
            ("DEVICE_AMBIGUOUS", 2)
        );
        crate::device::remove(&f.api.0.paths, "dut-any").unwrap();
        let list = f.api.dispatch("list", json!({"host":"dev"})).await.unwrap();
        let ports = list["ports"].as_array().unwrap();
        let com5 = ports.iter().find(|p| p["port"] == "COM5").unwrap();
        assert_eq!(
            (
                com5["device"].clone(),
                com5["profile"].clone(),
                com5["usb"]["vid"].clone(),
                com5["usb"]["serial"].clone(),
                com5["location"].clone()
            ),
            (
                json!("dut-b"),
                json!("ash"),
                json!("0403"),
                json!("A2"),
                json!("1-1")
            ),
            "{com5}"
        );
        assert_eq!(com5["usb"]["interface"], 0);
        let com1 = ports.iter().find(|p| p["port"] == "COM1").unwrap();
        assert_eq!(com1["device"], "dut-port");
        assert!(com1.get("usb").is_none());
        // 按主机和端口打开属于设备的端口：同样以设备为准
        let p = f
            .api
            .dispatch("open", json!({"host":"dev","port":"COM5","log_mode":"off"}))
            .await
            .unwrap();
        assert_eq!(p["profile"], "ash", "{p}");
        let overview = f.api.dispatch("status", json!({})).await.unwrap();
        assert_eq!(
            status_of(&overview, p["session_id"].as_str().unwrap())["device"],
            "dut-b"
        );
        // 没有匹配：DEVICE_NOT_FOUND，候选带元数据，不打开任何端口
        let before = f.api.0.sessions().len();
        let e = f
            .api
            .dispatch("open", json!({"device":"dut-x"}))
            .await
            .unwrap_err();
        assert_eq!(e.code, "DEVICE_NOT_FOUND");
        let candidates = e.details["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 3);
        assert_eq!(candidates[1]["usb"]["pid"], "6001", "{e:?}");
        assert_eq!(f.api.0.sessions().len(), before);
        // 参数：device 与 host、port 互斥；未登记的设备
        let e = f
            .api
            .dispatch("open", json!({"device":"dut-a","host":"dev"}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.code, e.details["field"].clone()),
            ("INVALID_ARGUMENT", json!("device"))
        );
        let e = f
            .api
            .dispatch("open", json!({"port":"COM4"}))
            .await
            .unwrap_err();
        assert_eq!(e.details["field"], "host");
        let e = f
            .api
            .dispatch("open", json!({"device":"nope"}))
            .await
            .unwrap_err();
        assert_eq!(e.code, "DEVICE_UNKNOWN");
        // 主机改登记到另一台机器：设备显示 stale，open 被拒绝，不连接主机
        let file = f.api.0.paths.config.join("hosts.json");
        let mut hosts: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        hosts["hosts"]["dev"]["address"] = json!("192.0.2.9");
        fs::write(&file, hosts.to_string()).unwrap();
        let execs = f.events("exec");
        let e = f
            .api
            .dispatch("open", json!({"device":"dut-a"}))
            .await
            .unwrap_err();
        assert_eq!(
            (e.code, e.details["stale"].clone()),
            ("DEVICE_UNKNOWN", json!(true))
        );
        assert_eq!(f.events("exec"), execs);
        let overview = f.api.dispatch("status", json!({})).await.unwrap();
        assert!(
            overview["devices"]
                .as_array()
                .unwrap()
                .iter()
                .all(|d| d["stale"] == true),
            "{overview}"
        );
        // edit 重新记录目标标识后恢复
        crate::device::edit(&f.api.0.paths, "dut-a", |_| Ok(())).unwrap();
        let overview = f.api.dispatch("status", json!({})).await.unwrap();
        assert!(overview["devices"][0].get("stale").is_none());
        // import-bindings：为绑定生成按端口名匹配的设备，再次运行时跳过
        let out = crate::device::import_bindings(&f.api.0.paths).unwrap();
        assert!(out[0].starts_with("已导入\tdev-COM5"), "{out:?}");
        let d = crate::device::get(&f.api.0.paths, "dev-COM5").unwrap();
        assert_eq!(
            (d.matcher.port.as_deref(), d.profile.as_deref()),
            (Some("COM5"), Some("ash2"))
        );
        assert!(crate::device::import_bindings(&f.api.0.paths).unwrap()[0].starts_with("跳过"));
        assert!(
            crate::profile::remove(&f.api.0.paths, "ash")
                .unwrap_err()
                .to_string()
                .contains("dut-a")
        );
        f.api.0.shutdown().await.unwrap();
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn respond_on_match() {
    within(async {
        let f = Fixture::new();
        f.profile(ash());
        let close = |id: String| {
            let api = f.api.clone();
            async move {
                api.dispatch("close", json!({"session_id":id}))
                    .await
                    .unwrap();
            }
        };
        let id = f.shell("", Some("ash"), "text").await;
        let s = f.api.0.get(&id).unwrap();
        let hit = json!([{"when":"Hit any key to stop autoboot","send":" "}]);
        // 参数错误时不发送任何字节
        for (args, field) in [
            (json!({"respond":[{"when":"Password:","send":" "}],"until":["x"]}), "respond[0].when"),
            (json!({"respond":[{"when":"re:(?i)pass","send":" "}],"until":["x"]}), "respond[0].when"),
            (json!({"respond":[{"when":"ok","send":"y"},{"when":"User login:","send":"y"}],"until":["x"]}), "respond[1].when"),
            (json!({"respond":[],"until":["x"]}), "respond"),
            (json!({"respond":[{"when":"a","send":""}],"until":["x"]}), "respond[0].send"),
            (json!({"respond":[{"when":"a","send":"zz","encoding":"hex"}],"until":["x"]}), "respond[0].send"),
            (json!({"respond":[{"when":"a","send":"y","times":17}],"until":["x"]}), "respond[0].times"),
            (json!({"respond":[{"when":"a","send":"y"}],"until":["x"],"observe":true}), "respond"),
            (json!({"respond":[{"when":"a","send":"y"}],"continue":format!("x_{}", "0".repeat(32))}), "respond"),
            (json!({"respond":[{"when":"a","send":"y"},{"when":"b","send":"y"}],"until":vec!["x"; 31]}), "respond"),
        ] {
            let e = f.expect(&id, args.clone()).await.unwrap_err();
            assert_eq!((e.code, e.details["field"].clone()), ("INVALID_ARGUMENT", json!(field)), "{args}");
        }
        assert_eq!(f.events("write"), 0);
        // 倒数每秒刷新一次尾行：倒数结束前只发送一次，最后以 until 结束
        let v = f
            .expect(&id, json!({"command":"uboot 3","respond":hit,"until":["=> "],"timeout_ms":8000}))
            .await
            .unwrap();
        assert_eq!((v["ok"].clone(), v["ended_by"].clone()), (json!(true), json!("until")), "{v}");
        let responses = v["responses"].as_array().unwrap();
        assert_eq!(responses.len(), 1, "{v}");
        assert_eq!(
            (responses[0]["when"].clone(), responses[0]["bytes"].clone()),
            (json!("Hit any key to stop autoboot"), json!(1))
        );
        assert!(responses[0]["at_ms"].as_u64().unwrap() < 1000, "{v}");
        assert!(v["output"].as_str().unwrap().contains("Hit any key"), "{v}");
        assert_eq!((f.events("write"), f.last_write()), (2, b" ".to_vec()));
        // 日志记一条应答的 Tx 与 op=respond 的 mark
        let log = s.path.clone().unwrap();
        close(id).await;
        let lines: Vec<Value> = fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(lines.iter().any(|l| l["dir"] == "tx" && l["data"] == " "), "{lines:?}");
        let marks: Vec<_> = lines.iter().filter(|l| l["dir"] == "mark" && l["op"] == "respond").collect();
        assert_eq!(marks.len(), 1, "{lines:?}");
        assert_eq!(
            (marks[0]["when"].clone(), marks[0]["bytes"].clone(), marks[0]["call"].clone()),
            (json!("Hit any key to stop autoboot"), json!(1), v["call_id"].clone())
        );

        // 调用起点之前已在接收环中的文本不触发
        let id = f.shell("", Some("ash"), "off").await;
        f.api
            .dispatch("write", json!({"session_id":id,"data":"echo Hit any key to stop autoboot","line_ending":"cr"}))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let writes = f.events("write");
        let v = f
            .expect(&id, json!({"respond":hit,"until":["never"],"timeout_ms":500}))
            .await
            .unwrap();
        assert_eq!(v["ended_by"], "timeout", "{v}");
        assert!(v.get("responses").is_none() && v["output"].as_str().unwrap().contains("Hit any key"), "{v}");
        assert_eq!(f.events("write"), writes);
        // 只等待时调用开始之后到达的行触发
        let delayed = |ms: u64| json!({"session_id":id,"data":format!("slow {ms} Hit any key to stop autoboot"),"line_ending":"cr"});
        f.api.dispatch("write", delayed(300)).await.unwrap();
        let v = f
            .expect(&id, json!({"respond":hit,"until":["never"],"timeout_ms":1000}))
            .await
            .unwrap();
        assert_eq!(v["responses"].as_array().unwrap().len(), 1, "{v}");
        // 超时时尚未出现，续等期间出现时按保存的规则触发
        f.api.dispatch("write", delayed(1000)).await.unwrap();
        let v = f
            .expect(&id, json!({"respond":hit,"until":["never"],"timeout_ms":300}))
            .await
            .unwrap();
        assert!(v.get("responses").is_none(), "{v}");
        let v = f
            .expect(&id, json!({"continue":v["call_id"],"timeout_ms":1500}))
            .await
            .unwrap();
        assert_eq!(v["responses"].as_array().unwrap().len(), 1, "{v}");
        tokio::time::sleep(Duration::from_millis(200)).await;

        // times=2 时出现三次只发送两次；超时后续等，已用完次数的规则不再触发，未用完的继续生效
        let writes = f.events("write");
        let v = f
            .expect(&id, json!({"command":"tick 3 100","respond":[{"when":"re:^t[0-9]$","send":" ","times":2}]}))
            .await
            .unwrap();
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["responses"].as_array().unwrap().len(), 2, "{v}");
        assert_eq!(f.events("write"), writes + 3);
        let writes = f.events("write");
        let v = f
            .expect(&id, json!({"command":"tick 4 400","timeout_ms":600,"respond":[{"when":"re:^t[0-9]$","send":" ","times":2},{"when":"t3","send":" "}]}))
            .await
            .unwrap();
        assert_eq!(v["ended_by"], "timeout", "{v}");
        let whens: Vec<_> = v["responses"].as_array().unwrap().iter().map(|r| r["when"].clone()).collect();
        assert_eq!(whens, [json!("re:^t[0-9]$"), json!("re:^t[0-9]$")], "{v}");
        let v = f
            .expect(&id, json!({"continue":v["call_id"],"timeout_ms":3000}))
            .await
            .unwrap();
        assert_eq!(v["ok"], true, "{v}");
        let whens: Vec<_> = v["responses"].as_array().unwrap().iter().map(|r| r["when"].clone()).collect();
        assert_eq!(whens, [json!("t3")], "{v}");
        assert_eq!(f.events("write"), writes + 4);
        close(id).await;

        // 应答写入的确认丢失：WRITE_UNCERTAIN，步骤为 respond，续等状态被清除
        let id = f.shell("", Some("ash"), "off").await;
        let s = f.api.0.get(&id).unwrap();
        let e = f
            .expect(&id, json!({"command":"uboot 3 mute","respond":hit,"until":["=> "],"timeout_ms":8000}))
            .await
            .unwrap_err();
        assert_eq!((e.code, e.details["step"].clone()), ("WRITE_UNCERTAIN", json!("respond")), "{e}");
        assert!(e.details["call_id"].as_str().unwrap().starts_with("x_"));
        assert!(s.core.lock().unwrap().waiting.is_none());
        f.api.0.shutdown().await.unwrap();
    })
    .await
}
