use super::*;

fn rules(prompt: Prompt) -> Rules {
    Rules {
        prompt,
        until: vec![],
        expect: vec![],
        reject: vec![],
        alerts: vec![
            Rule::profile("Kernel panic", "alerts").unwrap(),
            Rule::profile(r"(?i)\boops\b", "alerts").unwrap(),
        ],
        noise: vec![Rule::profile(r"^\[\s*\d+\.\d+\] ", "noise").unwrap()],
        continuation: Some(Rule::profile("^> $", "continuation").unwrap()),
        states: vec![],
        settle: Duration::from_millis(100),
        respond: vec![],
    }
}
fn ash() -> Rules {
    rules(Prompt::Regex(Rule::profile(r"[#$] $", "prompt").unwrap()))
}
fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
/// 依次送入分片（字节，送入前经过的毫秒），最后推进时间直到结束或超过 limit。
fn run(rules: &Rules, step: &mut Step, chunks: &[(&[u8], u64)], limit: u64) -> Instant {
    let mut now = Instant::now();
    for (data, delay) in chunks {
        // 分片之间按时间轮询，模拟稳定期内的检查
        let until = now + ms(*delay);
        while now < until {
            step.poll(rules, now);
            if step.end.is_some() {
                return now;
            }
            now += ms(10).min(until - now);
        }
        step.feed(rules, data, now);
        if step.end.is_some() {
            return now;
        }
    }
    let stop = now + ms(limit);
    while now < stop && step.end.is_none() {
        step.poll(rules, now);
        now += ms(10);
    }
    now
}
fn output(step: &Step) -> String {
    step.out.render(1 << 20).0
}

#[test]
fn view_strips_ansi_and_splits_lines() {
    // E14：ANSI 跨帧、非法 UTF-8、各种行尾
    let mut lines = Lines::default();
    let mut all = vec![];
    for chunk in [
        &b"\x1b[1;3"[..],
        b"2mred\x1b[0m \x1b]0;title\x07ok\r",
        b"\r\nnext\n\rprog 10%\rprog 20%\r\n",
        b"\xe4\xb8",
        b"\xad\xff\n",
    ] {
        all.extend(chunk.iter().filter_map(|&b| lines.push(b)));
    }
    assert_eq!(
        all,
        vec!["red ok", "next", "prog 10%", "prog 20%", "中\u{fffd}"]
    );
    let (lines, tail) = view(b"a\r\n\r\nb\n\n# ");
    assert_eq!(lines, vec!["a", "", "b", ""]);
    assert_eq!(tail, "# ");
    // 不完整的 UTF-8 后缀不进入尾行
    assert_eq!(view(b"# \xe4\xb8").1, "# ");
    // 超长行按 65536 字节强制切分
    let (lines, tail) = view(&vec![b'x'; LINE_MAX + 10]);
    assert_eq!((lines.len(), lines[0].len(), tail.len()), (1, LINE_MAX, 10));
}

#[test]
fn patterns_substring_and_regex() {
    // E6：子串不按正则解释，re: 按正则，无需额外转义
    let sub = Rule::user(r"a[1]\b/", "expect[0]").unwrap();
    assert!(sub.is_match(r"xa[1]\b/y") && !sub.is_match("a1"));
    let re = Rule::user(r"re:^\[\s*\d+", "expect[1]").unwrap();
    assert!(re.is_match("[  12.0] x") && !re.is_match("x [1"));
    assert!(
        Rule::user("re:(?i)oops|panic", "x")
            .unwrap()
            .is_match("OOPS")
    );
    // E14：非法、空、过长、超规模的模式
    for bad in ["re:(", "", "re:", &"a".repeat(1025), r"re:\w{1000}{1000}"] {
        let e = Rule::user(bad, "until[3]").unwrap_err();
        assert_eq!(e.details["field"], "until[3]");
        assert!(!e.to_string().contains("1000"));
    }
}

#[test]
fn history_prompt_and_echo() {
    // E1：写前的提示符不在扫描范围内；回显与末尾提示符不进入输出
    let r = ash();
    let mut step = Step::new(&r, Some("ls /"), None, 4096, Instant::now());
    run(
        &r,
        &mut step,
        &[(b"ls /\r\n", 0), (b"bin  etc\r\n# ", 5)],
        500,
    );
    assert_eq!(step.end, Some(End::Prompt));
    assert_eq!(output(&step), "bin  etc");
    assert!(step.ok(&r) && step.device_ready && !step.echo_unmatched());
}

#[test]
fn settle_period() {
    // E2：分片恰好停在 `abc # ` 50 ms 后继续，不按提示符结束
    let r = ash();
    let mut step = Step::new(&r, Some("cmd"), None, 4096, Instant::now());
    run(
        &r,
        &mut step,
        &[(b"cmd\r\nabc # ", 0), (b"def\r\n# ", 50)],
        500,
    );
    assert_eq!(step.end, Some(End::Prompt));
    assert_eq!(output(&step), "abc # def");
    // 停 150 ms 超过稳定期时按提示符结束
    let mut step = Step::new(&r, Some("cmd"), None, 4096, Instant::now());
    run(
        &r,
        &mut step,
        &[(b"cmd\r\nabc # ", 0), (b"def\r\n# ", 150)],
        500,
    );
    assert_eq!(output(&step), "");
}

#[test]
fn truncation() {
    // E3：300 KiB 输出，保留尾部和开头
    let r = ash();
    let mut step = Step::new(&r, None, None, 16384, Instant::now());
    let mut data = vec![];
    for i in 0..30000 {
        data.extend(format!("line {i:05}\r\n").as_bytes());
    }
    data.extend(b"# ");
    run(&r, &mut step, &[(&data, 0)], 500);
    assert_eq!(step.end, Some(End::Prompt));
    let (out, head, omitted) = step.out.render(16384);
    let head = head.unwrap();
    assert_eq!(head.len(), 4096);
    assert!(head.starts_with("line 00000\nline 00001"));
    assert!(out.ends_with("line 29998\nline 29999"));
    assert_eq!(out.len(), 16384 - 4096);
    assert_eq!(head.len() + out.len() + omitted, step.out.total);
    assert_eq!(step.out.total, 30000 * 11 - 1);
}

#[test]
fn noise_lines() {
    // E4：printk 插入输出中间和提示符前
    let mut r = ash();
    r.expect = vec![Rule::user("b", "expect[0]").unwrap()];
    r.reject = vec![Rule::user("WARN", "reject[0]").unwrap()];
    let mut step = Step::new(&r, Some("cat x"), None, 4096, Instant::now());
    run(
        &r,
        &mut step,
        &[(
            b"cat x\r\n[   12.345] WARN b\r\na\r\n[   12.346] usb\r\n# ",
            0,
        )],
        500,
    );
    assert_eq!(output(&step), "a");
    assert_eq!(step.noise, 2);
    assert!(!step.ok(&r));
    assert_eq!(
        step.failed_checks(&r),
        vec![json!({"kind":"expect_missing","pattern":"b"})]
    );
}

fn exit_step(r: &Rules, command: &str, device: &[u8]) -> Step {
    let marker = "__CF_0123456789ab".to_owned();
    let sent = format!("{command}; printf '\\n{marker}=%d\\n' $?");
    let mut step = Step::new(r, Some(&sent), Some(marker), 4096, Instant::now());
    let mut data = format!("{sent}\r\n").into_bytes();
    data.extend(device);
    run(r, &mut step, &[(&data, 0)], 3000);
    step
}

#[test]
fn exit_codes() {
    // E5：退出码、无换行输出、行尾注释、续行
    let r = ash();
    for code in [0, 1, 127] {
        let s = exit_step(
            &r,
            "x",
            format!("out\r\n\r\n__CF_0123456789ab={code}\r\n# ").as_bytes(),
        );
        assert_eq!(
            (s.end, s.exit_code, output(&s)),
            (Some(End::ExitCode), Some(code), "out".into())
        );
        assert_eq!(s.ok(&r), code == 0);
        assert!(s.device_ready);
    }
    let s = exit_step(&r, "printf x && false", b"x\r\n__CF_0123456789ab=1\r\n# ");
    assert_eq!((s.exit_code, output(&s)), (Some(1), "x".into()));
    // 输出本身以空行结尾时只撤回标记前的那一空行
    let s = exit_step(&r, "echo", b"\r\n\r\n__CF_0123456789ab=0\r\n# ");
    assert_eq!(s.out.total, 0);
    // 行尾注释吞掉标记：出现提示符却没有标记
    let s = exit_step(&r, "true # note", b"# ");
    assert_eq!(s.end, Some(End::Prompt));
    assert!(s.exit_code_unknown && !s.ok(&r));
    assert!(s.reason(&r).contains("无法判定"));
    // 未闭合引号
    let s = exit_step(&r, "echo 'a", b"> ");
    assert_eq!(s.end, Some(End::Continuation));
    assert!(!s.ok(&r) && !s.device_ready);
    // 取得标记后提示符迟迟不出现：1 秒后结束，设备未确认就绪
    let s = exit_step(&r, "x", b"\r\n__CF_0123456789ab=0\r\nbusy");
    assert_eq!(s.end, Some(End::ExitCode));
    assert!(s.ok(&r) && !s.device_ready);
}

#[test]
fn until_mode_ignores_prompt() {
    // E5：reboot 带 until，提示符先于 until 出现
    let mut r = ash();
    r.until = vec![Rule::user("login:", "until[0]").unwrap()];
    let mut step = Step::new(&r, Some("reboot"), None, 4096, Instant::now());
    let now = run(&r, &mut step, &[(b"reboot\r\n# ", 0)], 500);
    assert_eq!(step.end, None);
    assert!(step.device_ready);
    step.feed(
        &r,
        b"\r\nU-Boot 2020\r\nStarting kernel\r\nOpenWrt login: ",
        now,
    );
    step.poll(&r, now + ms(200));
    assert_eq!(step.end, Some(End::Until));
    assert!(step.ok(&r));
    assert!(output(&step).ends_with("OpenWrt login: "));
    // until 命中在完整行上立即结束，不等稳定期
    let mut step = Step::new(&r, None, None, 4096, Instant::now());
    assert_eq!(step.feed(&r, b"login: ok\r\nrest", Instant::now()), 10);
    assert_eq!(step.end, Some(End::Until));
}

#[test]
fn alerts_end_immediately() {
    // E12：输出中出现 Oops 立即结束
    let r = ash();
    let mut step = Step::new(&r, None, None, 4096, Instant::now());
    let n = step.feed(
        &r,
        b"a\r\nInternal error: Oops: 17\r\nmore\r\n# ",
        Instant::now(),
    );
    // 消费到结束该行的 CR，之后的字节留给后续读取
    assert_eq!(n, 28);
    assert_eq!(step.end, Some(End::Alert));
    assert_eq!(step.alerts[0].json()["where"], "output");
    assert!(!step.ok(&r));
    // 未读数据中的告警只报告
    let mut before = vec![];
    scan_alerts(
        &r,
        &view(b"Kernel panic - not syncing\r\nok\r\n").0,
        &mut before,
    );
    assert_eq!(
        before[0].json(),
        json!({"pattern":"Kernel panic","line":"Kernel panic - not syncing","where":"before"})
    );
}

#[test]
fn learned_prompts() {
    // E11：学习、cd 后路径变化、非就绪尾行不学习
    let r = rules(Prompt::Learn);
    let mut step = Step::new(&r, None, None, 4096, Instant::now());
    run(&r, &mut step, &[(b"\r\nroot@dev:~# ", 0)], 500);
    assert_eq!(step.learned.as_deref(), Some("root@dev:~# "));
    let r = rules(Prompt::Literal("root@dev:~# ".into()));
    let mut step = Step::new(&r, Some("cd /tmp"), None, 4096, Instant::now());
    run(&r, &mut step, &[(b"cd /tmp\r\nroot@dev:/tmp# ", 0)], 500);
    assert_eq!(step.end, None, "1 秒内不按末字符匹配");
    run(&r, &mut step, &[], 1500);
    assert_eq!(step.end, Some(End::Prompt));
    assert_eq!(step.learned.as_deref(), Some("root@dev:/tmp# "));
    let (states, continuation) = builtin_states();
    let r = Rules {
        states,
        continuation: Some(continuation),
        ..rules(Prompt::Learn)
    };
    for (tail, state) in [
        ("login: ", Some("login")),
        ("Password: ", Some("password")),
        ("=> ", Some("bootloader")),
        ("> ", Some("continuation")),
        ("ready>", None),
    ] {
        assert_eq!(r.not_ready(tail).as_deref(), state, "{tail}");
        assert!(r.prompt(tail, CONFIRM).is_none(), "{tail}");
    }
    assert!(r.prompt("$ ", ms(0)).is_some());
    assert!(r.prompt(&format!("{}# ", "x".repeat(127)), ms(0)).is_none());
}

#[test]
fn echo_variants() {
    let r = ash();
    // 回显被折成多行
    let mut step = Step::new(&r, Some("echo aaaa bbbb cccc"), None, 4096, Instant::now());
    run(
        &r,
        &mut step,
        &[(b"echo aaaa b\r\nbbb cccc\r\naaaa bbbb cccc\r\n# ", 0)],
        500,
    );
    assert_eq!(output(&step), "aaaa bbbb cccc");
    assert!(!step.echo_unmatched());
    // 设备不回显
    let mut step = Step::new(&r, Some("uptime"), None, 4096, Instant::now());
    run(&r, &mut step, &[(b"up 3 days\r\n# ", 0)], 500);
    assert_eq!(output(&step), "up 3 days");
    assert!(step.echo_unmatched());
    // 回显行包含告警词时不触发告警
    let mut step = Step::new(
        &r,
        Some("grep 'Kernel panic' log"),
        None,
        4096,
        Instant::now(),
    );
    run(&r, &mut step, &[(b"grep 'Kernel panic' log\r\n# ", 0)], 500);
    assert_eq!(step.end, Some(End::Prompt));
}

#[test]
fn output_render_quota() {
    let mut out = Output::new(10);
    for line in ["中文行", "abc", "defgh"] {
        out.push(line, "")
    }
    assert_eq!(out.render(100), ("中文行\nabc\ndefgh".into(), None, 0));
    let (tail, head, omitted) = out.render(8);
    assert_eq!(head.as_deref(), Some(""));
    assert_eq!(tail, "bc\ndefgh");
    assert_eq!(omitted, out.total - 8);
    assert!(out.exceeded());
}

#[test]
fn line_positions_and_timestamps() {
    // REQ-11：行首字节游标；时间取行首字节所在帧；索引缺项时为 [+?]；断言不受前缀影响
    let mut lines = Lines::default();
    let done: Vec<_> = b"ab\r\ncd\n\r\nef\n"
        .iter()
        .filter_map(|&b| lines.push(b).map(|l| (l, lines.done)))
        .collect();
    assert_eq!(
        done,
        [
            ("ab".into(), 0),
            ("cd".into(), 4),
            (String::new(), 7),
            ("ef".into(), 9)
        ]
    );
    let r = rules(Prompt::Regex(Rule::profile(r"# $", "prompt").unwrap()));
    let mut step = Step::new(&r, None, None, 4096, Instant::now());
    step.clock(Some(900));
    let times = vec![(0, 1000), (3, 1500), (7, 2250)];
    // 第一帧只有 "hel"，行的其余部分在下一帧
    step.seek(0, times.clone());
    step.feed(&r, b"hel", Instant::now());
    assert_eq!(step.times_from(3), Some(0));
    step.seek(3, times);
    step.feed(&r, b"lo\r\nwor\r\n\r\nx\r\n", Instant::now());
    assert_eq!(
        output(&step),
        "[+0.100] hello\n[+1.350] wor\n[+1.350]\n[+1.350] x"
    );
    assert_eq!(step.unknown_times(), 0);
    // 零点取第一行；索引已没有覆盖该行的项
    let mut step = Step::new(&r, None, None, 4096, Instant::now());
    step.clock(None);
    step.seek(10, vec![(12, 5000)]);
    step.feed(&r, b"old\r\nnew\r\n", Instant::now());
    assert_eq!(output(&step), "[+?] old\n[+0.000] new");
    assert_eq!(step.unknown_times(), 1);
    assert_eq!(time_prefix(Some(-12)), "[-0.012] ");
    // 未启用时间戳时不复制索引，输出不变
    let mut step = Step::new(&r, None, None, 4096, Instant::now());
    assert_eq!(step.times_from(5), None);
    step.feed(&r, b"plain\r\n", Instant::now());
    assert_eq!(output(&step), "plain");
}

/// 模拟扫描方：送入数据，命中应答时取走并扣减次数，返回各次应答的规则序号。
fn feed_all(r: &mut Rules, step: &mut Step, mut data: &[u8], now: Instant) -> Vec<usize> {
    let mut sent = vec![];
    loop {
        let used = step.feed(r, data, now);
        data = &data[used..];
        for i in std::mem::take(&mut step.fire) {
            r.respond[i].left -= 1;
            sent.push(i);
        }
        if data.is_empty() || step.end.is_some() {
            return sent;
        }
    }
}
#[test]
fn respond_rules() {
    let reply = |s: &str, left| Reply {
        rule: Rule::user(s, "respond[0].when").unwrap(),
        data: b" ".to_vec(),
        left,
    };
    let mut r = Rules {
        until: vec![Rule::user("=> ", "until").unwrap()],
        respond: vec![reply("Hit any key", 1)],
        ..rules(Prompt::Never)
    };
    // 倒数尾行稳定后触发一次；同一行刷新和结束成完整行都不再触发
    let t0 = Instant::now();
    let mut step = Step::new(&r, None, None, 4096, t0);
    assert!(feed_all(&mut r, &mut step, b"Hit any key to stop autoboot:  3", t0).is_empty());
    step.poll(&r, t0 + ms(50));
    assert!(step.fire.is_empty(), "未过稳定期不触发");
    step.poll(&r, t0 + ms(100));
    assert_eq!(std::mem::take(&mut step.fire), [0]);
    r.respond[0].left = 5;
    feed_all(&mut r, &mut step, b"\x08\x08\x08 2", t0 + ms(200));
    step.poll(&r, t0 + ms(400));
    assert!(step.fire.is_empty(), "同一行刷新不再触发");
    assert!(feed_all(&mut r, &mut step, b"\r\n", t0 + ms(500)).is_empty());
    feed_all(&mut r, &mut step, b"=> ", t0 + ms(600));
    step.poll(&r, t0 + ms(700));
    assert_eq!(step.end, Some(End::Until));

    // 起点之前的行不触发；之后的行触发
    r.respond = vec![reply("Hit any key", 2)];
    let mut step = Step::new(&r, None, None, 4096, t0);
    step.since(13);
    assert!(feed_all(&mut r, &mut step, b"Hit any key\r\n", t0).is_empty());
    assert_eq!(feed_all(&mut r, &mut step, b"Hit any key\r\n", t0), [0]);

    // times=2 时出现三次只触发两次
    r.respond = vec![reply("Hit", 2)];
    let mut step = Step::new(&r, None, None, 4096, t0);
    let sent = feed_all(&mut r, &mut step, b"Hit 1\r\nHit 2\r\nHit 3\r\n", t0);
    assert_eq!(sent, [0, 0]);
    assert_eq!(output(&step), "Hit 1\nHit 2\nHit 3");

    // 同一行同时命中 until 时以 until 结束，不应答
    r.respond = vec![reply("Hit", 1)];
    let mut step = Step::new(&r, None, None, 4096, t0);
    assert!(feed_all(&mut r, &mut step, b"Hit => \r\n", t0).is_empty());
    assert_eq!(step.end, Some(End::Until));
}
