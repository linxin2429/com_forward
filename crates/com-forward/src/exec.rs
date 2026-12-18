use crate::{
    Error, Result,
    expect::{self, Alert, End, MAX_RULES, Prompt, Reply, Rule, Rules, Step, builtin_states, clip},
    profile::{self, Compiled},
    random,
    rx::Encoding,
    session::{Ending, Session, too_large},
};
use com_forward_protocol::CALL_BUDGET_MS;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    sync::OwnedSemaphorePermit,
    time::{Instant, timeout_at},
};

const SCAN_CHUNK: usize = 1 << 16;
const DEFAULT_SETTLE: Duration = Duration::from_millis(100);
const DEFAULT_READY: Duration = Duration::from_millis(1500);

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Commands {
    One(String),
    Many(Vec<String>),
}
#[derive(Clone, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Interrupt {
    All(bool),
    Call(String),
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    /// open 返回的会话 ID
    #[schemars(regex(pattern = r"^s_[0-9a-f]{32}$"))]
    pub session_id: String,
    /// 一条命令或 1～16 条命令，按顺序执行，失败即停
    pub command: Option<Commands>,
    /// 每条命令输出中必须出现的模式，子串或 re: 正则
    pub expect: Option<Vec<String>>,
    /// 出现即失败的模式
    pub reject: Option<Vec<String>>,
    /// 等到这些模式之一，提示符不结束等待
    pub until: Option<Vec<String>>,
    /// 本次调用总等待，默认 10000
    #[schemars(range(min = 1, max = CALL_BUDGET_MS))]
    pub timeout_ms: Option<u64>,
    /// 超时结果的 call_id，继续等待
    #[serde(rename = "continue")]
    #[schemars(regex(pattern = r"^x_[0-9a-f]{32}$"))]
    pub resume: Option<String>,
    /// call_id 或 true，发送中断并等提示符
    pub interrupt: Option<Interrupt>,
    /// false 关闭退出码
    pub exit_code: Option<bool>,
    /// 输出上限，默认 16384
    #[schemars(range(min = 4096, max = 262144))]
    pub max_output_bytes: Option<usize>,
    /// 临时提示符，通常不填
    pub prompt: Option<String>,
    /// 临时 profile，通常不填
    pub profile: Option<String>,
    /// 输出每行前加 [+秒] 到达时间（Worker 时钟），零点为该步命令写入时
    pub timestamps: Option<bool>,
    /// 旁观等待：不占用会话、不移动读位置、不发送
    pub observe: Option<bool>,
    /// 旁观起点，默认 now
    pub from: Option<Origin>,
    /// 本次调用中输出命中 when 即发送 send（如打断自动启动），不能用于口令
    #[schemars(length(min = 1, max = 4))]
    pub respond: Option<Vec<Respond>>,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Respond {
    pub when: String,
    /// 1～256 字节
    pub send: String,
    pub encoding: Option<Encoding>,
    pub line_ending: Option<Ending>,
    /// 默认 1
    #[schemars(range(min = 1, max = 16))]
    pub times: Option<u8>,
}
/// 口令提示词与典型登录、口令提示：when 含这些词或能命中这些提示时拒绝（启发式）。
const CREDENTIAL_WORDS: [&str; 7] = [
    "password",
    "passwd",
    "passphrase",
    "login",
    "username",
    "密码",
    "口令",
];
const CREDENTIAL_PROMPTS: [&str; 6] = [
    "Password:",
    "password: ",
    "login:",
    "Login: ",
    "Username:",
    "Passphrase:",
];
impl Respond {
    fn compile(&self, i: usize, states: &[(String, Rule)]) -> Result<Reply> {
        let field = |name: &str| format!("respond[{i}].{name}");
        let rule = Rule::user(&self.when, &field("when"))?;
        let lower = self.when.to_lowercase();
        let credential = CREDENTIAL_WORDS.iter().any(|w| lower.contains(w))
            || match self.when.strip_prefix("re:") {
                // 正则无法分析写法，只能检查是否命中典型的登录、口令提示
                Some(_) => CREDENTIAL_PROMPTS.iter().any(|p| rule.is_match(p)),
                // 子串：3 个字符以上的片段出现在典型提示中，或字面文本命中内置与 profile 的登录、口令状态模式
                None => {
                    let part = lower.trim();
                    let builtin = builtin_states().0;
                    (part.chars().count() >= 3
                        && CREDENTIAL_PROMPTS
                            .iter()
                            .any(|p| p.to_lowercase().contains(part)))
                        || states
                            .iter()
                            .chain(&builtin)
                            .filter(|(name, _)| matches!(name.as_str(), "login" | "password"))
                            .any(|(_, r)| r.is_match(&self.when))
                }
            };
        if credential {
            return Err(invalid(
                &field("when"),
                "respond 不能用于登录或口令提示：when 含口令提示词或会命中登录、口令提示，请由人处理登录",
            ));
        }
        let mut data = self
            .encoding
            .unwrap_or_default()
            .decode(&self.send, &field("send"))?;
        if !(1..=256).contains(&data.len()) {
            return Err(invalid(&field("send"), "send 须为 1～256 字节"));
        }
        data.extend(self.line_ending.unwrap_or_default().bytes());
        let times = self.times.unwrap_or(1);
        if !(1..=16).contains(&times) {
            return Err(Error::field(field("times")));
        }
        Ok(Reply {
            rule,
            data,
            left: times,
        })
    }
}
#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Origin {
    Cursor(u64),
    Named(Start),
}
#[derive(Clone, Copy, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Start {
    Now,
    Unread,
}
/// 每会话保存的旁观续等状态上限与回收时间。
pub const OBSERVED_MAX: usize = 8;
const OBSERVED_IDLE: Duration = Duration::from_secs(600);

/// 一次执行的规则与命令，超时后随续等状态保存。
#[derive(Clone, Debug)]
pub struct Plan {
    pub rules: Rules,
    pub commands: Vec<String>,
    pub multi: bool,
    pub exit_code: bool,
    pub max_output: usize,
    pub ending: &'static [u8],
    pub interrupt: Vec<u8>,
    pub ready_timeout: Duration,
    pub prompt_source: &'static str,
    /// 输出按行加到达时间前缀
    pub timestamps: bool,
    /// 旁观等待
    pub observe: bool,
}
impl Plan {
    /// 合并参数与 profile。规则总数、模式写法错误在发送任何字节前返回。
    pub fn new(
        profile: Option<&Compiled>,
        prompt: Option<&str>,
        learned: Option<&str>,
        lists: [(&str, &[String]); 3],
    ) -> Result<Self> {
        let mut count = usize::from(prompt.is_some());
        let mut compiled = vec![];
        for (name, list) in lists {
            count += list.len();
            if count > MAX_RULES {
                return Err(Error::field(name));
            }
            compiled.push(
                list.iter()
                    .enumerate()
                    .map(|(i, s)| Rule::user(s, &format!("{name}[{i}]")))
                    .collect::<Result<Vec<_>>>()?,
            );
        }
        let reject = compiled.pop().unwrap();
        let expect = compiled.pop().unwrap();
        let until = compiled.pop().unwrap();
        let (prompt, source) = match (prompt, profile.and_then(|p| p.prompt.clone()), learned) {
            (Some(p), _, _) => (Prompt::Regex(Rule::user(p, "prompt")?), "param"),
            (None, Some(r), _) => (Prompt::Regex(r), "profile"),
            (None, None, Some(l)) => (Prompt::Literal(l.into()), "learned"),
            (None, None, None) => (Prompt::Learn, "learned"),
        };
        let (states, continuation) = match profile {
            Some(p) => (p.states.clone(), p.continuation.clone()),
            None => {
                let (s, c) = builtin_states();
                (s, Some(c))
            }
        };
        Ok(Self {
            rules: Rules {
                prompt,
                until,
                expect,
                reject,
                alerts: profile.map(|p| p.alerts.clone()).unwrap_or_default(),
                noise: profile.map(|p| p.noise.clone()).unwrap_or_default(),
                continuation,
                states,
                settle: profile.map_or(DEFAULT_SETTLE, |p| p.settle),
                respond: vec![],
            },
            commands: vec![],
            multi: false,
            exit_code: profile.is_some_and(|p| p.posix),
            max_output: 16384,
            ending: profile.map_or(b"\r", |p| p.ending),
            interrupt: profile.map_or(vec![3], |p| p.interrupt.clone()),
            ready_timeout: profile.map_or(DEFAULT_READY, |p| p.ready_timeout),
            prompt_source: source,
            timestamps: false,
            observe: false,
        })
    }
}
/// 续等状态：调用超时后保存在会话中，continue 和定向 interrupt 按 call_id 取用。
#[derive(Clone, Debug)]
pub struct Waiting {
    pub call_id: String,
    plan: Plan,
    index: usize,
    command: Option<String>,
    exit_skipped: bool,
    step: Step,
    pos: u64,
    /// 原调用的 raw 起点，续等结果沿用，已扫描区间被覆盖时据此给出 lost_bytes
    cursor: u64,
}
/// 旁观续等状态：与命令续等分开保存，按 call_id 取用，超过 OBSERVED_IDLE 未使用即回收。
#[derive(Clone, Debug)]
pub struct Observed {
    pub call_id: String,
    plan: Plan,
    step: Step,
    pos: u64,
    cursor: u64,
    used: Instant,
}
/// 回收超过 OBSERVED_IDLE 未使用的旁观状态。
pub fn reclaim(observed: &mut Vec<Observed>, now: Instant) {
    observed.retain(|o| o.used + OBSERVED_IDLE > now)
}
/// 进行中的旁观调用：计入会话的旁观者数；结束或调用被取消时放回续等状态。
struct Watch<'a> {
    s: &'a Session,
    keep: Option<Observed>,
}
impl Drop for Watch<'_> {
    fn drop(&mut self) {
        let mut c = self.s.core.lock().unwrap();
        c.observing -= 1;
        if let Some(mut o) = self.keep.take() {
            o.used = Instant::now();
            c.observed.push(o)
        }
        c.touch();
    }
}
/// 一步的执行结果，skipped 时没有 step。
pub struct Done {
    pub index: usize,
    pub command: Option<String>,
    pub step: Option<Step>,
    pub skipped: Option<&'static str>,
    pub exit_skipped: bool,
}
impl Done {
    fn skip(index: usize, command: &str, reason: &'static str) -> Self {
        Self {
            index,
            command: Some(command.into()),
            step: None,
            skipped: Some(reason),
            exit_skipped: false,
        }
    }
}
/// 追加退出标记的命令文本；命令含换行或以续接符结尾时不追加。
pub fn with_marker(command: &str, enabled: bool) -> (String, Option<String>, bool) {
    let skip =
        command.contains(['\r', '\n']) || command.trim_end().ends_with(['&', ';', '|', '\\']);
    if !enabled || skip {
        return (command.into(), None, enabled && skip);
    }
    let marker = format!("__CF_{}", random::<6>());
    (
        format!("{command}; printf '\\n{marker}=%d\\n' $?"),
        Some(marker),
        false,
    )
}
fn not_ready(session: &str, state: &str, tail: String) -> Value {
    let next = match state {
        "login" | "password" => json!([{"why":"设备在等待登录，需要人来处理"}]),
        "continuation" | "busy" => {
            json!([{"arguments":{"session_id":session,"interrupt":true},"why":"发送中断回到提示符"}])
        }
        "unknown" => {
            json!([{"why":"无法识别提示符：传 prompt（子串或 re:），或由人登记并绑定 profile"}])
        }
        _ => json!([{"why":"设备不在 shell 提示符，请确认设备状态"}]),
    };
    json!({"state":state,"tail":tail,"next":next})
}

impl Session {
    /// 从 pos 起扫描接收环，直到该步结束、截止、断开或扫描前的数据被覆盖。
    pub async fn scan(&self, step: &mut Step, rules: &Rules, pos: &mut u64, deadline: Instant) {
        let mut changed = self.changed.subscribe();
        loop {
            changed.borrow_and_update();
            let now = Instant::now();
            let (data, closed, lost, times) = {
                let c = self.core.lock().unwrap();
                let lost = c.ring.base().saturating_sub(*pos);
                *pos += lost;
                let data = c.ring.copy(*pos, SCAN_CHUNK);
                // 只在启用时间戳时复制本段的时间索引
                let times = step
                    .times_from(*pos)
                    .map(|from| c.ring.times(from, *pos + data.len() as u64))
                    .unwrap_or_default();
                (data, c.reason.is_some(), lost, times)
            };
            if lost > 0 {
                step.lost += lost;
                step.stop(rules, End::DataLost, now);
                return;
            }
            step.seek(*pos, times);
            *pos += step.feed(rules, &data, now) as u64;
            // 命中应答规则时交还调用方发送，发送后再从 pos 继续
            if step.end.is_some() || !step.fire.is_empty() {
                return;
            }
            if data.len() == SCAN_CHUNK {
                continue;
            }
            let wake = step.poll(rules, now);
            if step.end.is_some() || !step.fire.is_empty() {
                return;
            }
            if closed {
                step.stop(rules, End::Closed, now);
                return;
            }
            if now >= deadline {
                step.stop(rules, End::Timeout, now);
                return;
            }
            let _ = timeout_at(
                wake.map_or(deadline, |w| w.min(deadline)),
                changed.changed(),
            )
            .await;
        }
    }
    /// 设备最近 1 秒内是否仍有输出。
    pub fn busy_output(&self) -> bool {
        self.core.lock().unwrap().ring.last + Duration::from_secs(1) > Instant::now()
    }
}

/// 持有操作许可的一次调用，供 expect 与设备状态采集共用。
pub struct Run<'a> {
    pub s: &'a Session,
    pub op: &'static str,
    pub call_id: String,
    pub deadline: Instant,
    permit: Option<OwnedSemaphorePermit>,
    /// 本次调用的扫描位置，结束时提交为共享读位置
    pub pos: u64,
    entry: u64,
    pub cursor: Option<u64>,
    pub alerts: Vec<Alert>,
    unread: Option<(u64, usize)>,
    /// 已发送过命令（不含就绪检查的行尾和中断）
    pub sent: bool,
    pub learned: Option<String>,
    /// 已完成步骤的 ok，写入未确认时随错误返回
    pub completed: Vec<Value>,
    /// 最近一次写入确认的 Worker 时间戳，作为该步时间前缀的零点
    last_ts: i64,
    /// 调用开始的时刻，应答的 at_ms 相对于它
    pub started: Instant,
    /// 调用开始时的接收尾，只等待时此前的数据不触发应答
    since: u64,
    /// 本次调用发送的应答
    responses: Vec<Value>,
}
impl<'a> Run<'a> {
    pub fn new(
        s: &'a Session,
        op: &'static str,
        deadline: Instant,
        permit: OwnedSemaphorePermit,
    ) -> Self {
        Self::build(s, op, deadline, Some(permit))
    }
    /// 旁观调用不持有操作许可，不写入也不提交共享读位置。
    fn observer(s: &'a Session, deadline: Instant) -> Self {
        Self::build(s, "observe", deadline, None)
    }
    fn build(
        s: &'a Session,
        op: &'static str,
        deadline: Instant,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Self {
        let (entry, since) = {
            let c = s.core.lock().unwrap();
            (c.ring.position, c.ring.end)
        };
        Self {
            s,
            op,
            call_id: format!("x_{}", random::<16>()),
            deadline,
            permit,
            pos: entry,
            entry,
            cursor: None,
            alerts: vec![],
            unread: None,
            sent: false,
            learned: None,
            completed: vec![],
            last_ts: 0,
            started: Instant::now(),
            since,
            responses: vec![],
        }
    }
    /// 扫描到该步结束；应答规则命中时在两次扫描之间经共享写入路径发送，确认后继续扫描。
    /// 调用方此时没有其他写入在途，应答不会插入命令或就绪检查的写入中。
    async fn watch(&mut self, plan: &mut Plan, step: &mut Step, deadline: Instant) -> Result<()> {
        loop {
            self.s
                .scan(step, &plan.rules, &mut self.pos, deadline)
                .await;
            let fire = std::mem::take(&mut step.fire);
            if fire.is_empty() || step.end.is_some() {
                return Ok(());
            }
            for i in fire {
                let reply = &mut plan.rules.respond[i];
                reply.left -= 1;
                let (when, data) = (reply.rule.raw.clone(), reply.data.clone());
                let at_ms = self.started.elapsed().as_millis() as u64;
                too_large(&self.s.settings, data.len(), self.deadline)?;
                let bytes = data.len();
                self.write(data, json!("respond"), false).await?;
                self.mark("respond", json!({"op":"respond","when":when,"bytes":bytes}));
                self.responses
                    .push(json!({"when":when,"at_ms":at_ms,"bytes":bytes}));
            }
        }
    }
    /// 经共享写入路径发送；写入未确认或被控制台仲裁拒绝时补充 call_id、步骤与已完成步骤。
    pub async fn write(&mut self, data: Vec<u8>, step: Value, command: bool) -> Result<u64> {
        let permit = self.permit.take().expect("调用期间始终持有许可");
        match self.s.submit(data, self.deadline, permit, true).await {
            Ok(ack) => {
                self.permit = ack.permit;
                self.sent |= command;
                self.last_ts = ack.ts;
                Ok(ack.start)
            }
            Err(mut e) => {
                // CONSOLE_CONTROL 可能发生在命令列表中途，已执行的步骤须告诉调用方
                if matches!(e.code, "WRITE_UNCERTAIN" | "CONSOLE_CONTROL") {
                    e.details["call_id"] = json!(self.call_id);
                    e.details["step"] = step;
                    e.details["completed"] = json!(self.completed);
                }
                Err(e)
            }
        }
    }
    fn learn(&mut self, plan: &mut Plan, learned: Option<String>) {
        if let Some(l) = learned {
            plan.rules.prompt = Prompt::Literal(l.clone());
            self.learned = Some(l)
        }
    }
    /// 就绪检查（0013 §3.4）：扫描未读告警，尾行是提示符时不发送，否则发送一次行尾再等提示符。
    /// 未就绪时返回 Ok(Err(details))，不发送命令。
    pub async fn ready(&mut self, plan: &mut Plan) -> Result<std::result::Result<(), Value>> {
        let now = Instant::now();
        let (unread, from, lost, tail_bytes, last) = {
            let c = self.s.core.lock().unwrap();
            let base = c.ring.base();
            let from = self.pos.max(base);
            let tail_from = c.ring.end.saturating_sub(8192).max(base);
            (
                c.ring.copy(from, usize::MAX),
                from,
                base.saturating_sub(self.pos),
                c.ring.copy(tail_from, 8192),
                c.ring.last,
            )
        };
        let (lines, _) = expect::view(&unread);
        expect::scan_alerts(&plan.rules, &lines, &mut self.alerts);
        if self.unread.is_none() && !unread.is_empty() {
            self.unread = Some((unread.len() as u64 + lost, lines.len()))
        }
        self.pos = from + unread.len() as u64;
        let tail = expect::view(&tail_bytes).1;
        if now >= last + plan.rules.settle && !tail.is_empty() {
            if let Some(learned) = plan.rules.prompt(&tail, now - last) {
                self.learn(plan, learned);
                return Ok(Ok(()));
            }
            if let Some(state) = plan.rules.not_ready(&tail) {
                return Ok(Err(not_ready(
                    &self.s.id,
                    &state,
                    expect::last_lines(&tail_bytes),
                )));
            }
        }
        let start = self
            .write(plan.ending.to_vec(), json!("ready"), false)
            .await?;
        let mut rules = plan.rules.clone();
        rules.until.clear();
        rules.expect.clear();
        rules.reject.clear();
        rules.alerts.clear();
        rules.respond.clear();
        let mut step = Step::new(&rules, None, None, 4096, Instant::now());
        self.pos = start;
        let deadline = self.deadline.min(Instant::now() + plan.ready_timeout);
        self.s
            .scan(&mut step, &rules, &mut self.pos, deadline)
            .await;
        let state = match step.end {
            Some(End::Prompt) => {
                self.learn(plan, step.learned.take());
                return Ok(Ok(()));
            }
            Some(End::Closed) => return Err(self.s.closed_error().unwrap()),
            Some(End::Continuation) => "continuation".to_owned(),
            _ => rules.not_ready(step.tail()).unwrap_or_else(|| {
                if self.s.busy_output() {
                    "busy"
                } else {
                    "unknown"
                }
                .into()
            }),
        };
        let tail = {
            let c = self.s.core.lock().unwrap();
            let from = c.ring.end.saturating_sub(512).max(c.ring.base());
            c.ring.copy(from, 512)
        };
        Ok(Err(not_ready(
            &self.s.id,
            &state,
            expect::last_lines(&tail),
        )))
    }
    /// 发送一条命令并扫描到结束或 deadline，返回该步。
    pub async fn command(
        &mut self,
        plan: &mut Plan,
        command: &str,
        label: Value,
        max: usize,
        deadline: Instant,
    ) -> Result<(Step, bool)> {
        let (sent, marker, exit_skipped) = with_marker(command, plan.exit_code);
        let mut data = sent.clone().into_bytes();
        data.extend(plan.ending);
        let start = self.write(data, label, true).await?;
        self.cursor.get_or_insert(start);
        self.pos = start;
        let mut step = Step::new(&plan.rules, Some(&sent), marker, max, Instant::now());
        if plan.timestamps {
            step.clock(Some(self.last_ts))
        }
        self.watch(plan, &mut step, deadline).await?;
        self.learn(plan, step.learned.take());
        Ok((step, exit_skipped))
    }
    /// 按顺序执行 from 起的命令，失败或超时即停，余下命令记为 skipped。
    async fn commands(
        &mut self,
        plan: &mut Plan,
        from: usize,
        done: &mut Vec<Done>,
    ) -> Result<Option<Waiting>> {
        let all = plan.commands.clone();
        for (i, cmd) in all.iter().enumerate().skip(from) {
            let rest = |done: &mut Vec<Done>, from: usize, why| {
                done.extend(
                    all.iter()
                        .enumerate()
                        .skip(from)
                        .map(|(j, c)| Done::skip(j, c, why)),
                )
            };
            if let Err(details) = self.ready(plan).await? {
                if !self.sent {
                    return Err(
                        Error::new("DEVICE_NOT_READY", "设备未就绪，未发送命令").with(details)
                    );
                }
                rest(done, i, "not_ready");
                return Ok(None);
            }
            let (text, _, _) = with_marker(cmd, plan.exit_code);
            if let Err(e) = too_large(
                &self.s.settings,
                text.len() + plan.ending.len(),
                self.deadline,
            ) {
                if !self.sent {
                    return Err(e);
                }
                rest(done, i, "budget");
                return Ok(None);
            }
            let (step, exit_skipped) = self
                .command(plan, cmd, json!(i + 1), plan.max_output, self.deadline)
                .await?;
            let ok = step.ok(&plan.rules);
            self.completed.push(json!(ok));
            let end = step.end;
            done.push(Done {
                index: i,
                command: Some(cmd.clone()),
                step: Some(step.clone()),
                skipped: None,
                exit_skipped,
            });
            if end == Some(End::Timeout) {
                rest(done, i + 1, "after_timeout");
                return Ok(Some(Waiting {
                    call_id: self.call_id.clone(),
                    plan: plan.clone(),
                    index: i,
                    command: Some(cmd.clone()),
                    exit_skipped,
                    step,
                    pos: self.pos,
                    cursor: self.cursor.unwrap_or(self.entry),
                }));
            }
            if !ok {
                rest(done, i + 1, "after_failure");
                return Ok(None);
            }
        }
        Ok(None)
    }
    /// 提交共享读位置、续等状态和学习到的提示符，返回 raw 游标。
    pub fn commit(&mut self, waiting: Option<Waiting>) -> Value {
        let mut c = self.s.core.lock().unwrap();
        c.ring.position = self.pos;
        c.waiting = waiting.map(Box::new);
        if let Some(l) = self.learned.take() {
            c.learned = Some(l)
        }
        c.touch();
        let cursor = self.cursor.unwrap_or(self.entry);
        let mut raw = json!({"cursor":cursor,"next_cursor":self.pos});
        if cursor < c.ring.base() {
            raw["lost_bytes"] = json!(c.ring.base() - cursor)
        }
        if cursor > self.entry {
            raw["skipped_bytes"] = json!(cursor - self.entry)
        }
        if c.ring.end > self.pos {
            raw["pending_bytes"] = json!(c.ring.end - self.pos)
        }
        raw
    }
    pub fn mark(&self, phase: &str, extra: Value) {
        let end = self.s.core.lock().unwrap().ring.end;
        let mut v = json!({"op":self.op,"call":self.call_id,"phase":phase,"rx_cursor":end});
        if let Some(extra) = extra.as_object() {
            v.as_object_mut().unwrap().extend(extra.clone())
        }
        self.s.mark(v)
    }
}

/// 各步输出配额：每步至少 min(1024, 总量/步数)，余量优先给失败步骤。
fn quotas(total: usize, steps: &[(usize, bool)]) -> Vec<usize> {
    if steps.is_empty() {
        return vec![];
    }
    let base = 1024.min(total / steps.len());
    let mut q: Vec<usize> = steps.iter().map(|(len, _)| (*len).min(base)).collect();
    let mut left = total.saturating_sub(q.iter().sum());
    for failed in [true, false] {
        for (i, (len, f)) in steps.iter().enumerate() {
            if *f == failed {
                let add = (len - q[i]).min(left);
                q[i] += add;
                left -= add;
            }
        }
    }
    // 截断的步骤至少保留 4 字节，output_head 取配额的 1/4
    q.iter()
        .zip(steps)
        .map(|(q, (len, _))| if q < len { (*q).max(4) } else { *q })
        .collect()
}

fn invalid(field: &str, message: &str) -> Error {
    let mut e = Error::field(field);
    e.message = message.into();
    e
}
fn check_limits(a: &Expect) -> Result<(u64, usize)> {
    let timeout = a
        .timeout_ms
        .unwrap_or(if a.interrupt.is_some() { 3000 } else { 10000 });
    if !(1..=CALL_BUDGET_MS).contains(&timeout) {
        return Err(Error::field("timeout_ms"));
    }
    let max_output = a.max_output_bytes.unwrap_or(16384);
    if !(4096..=262144).contains(&max_output) {
        return Err(Error::field("max_output_bytes"));
    }
    Ok((timeout, max_output))
}

impl Session {
    /// 旁观等待（0015 REQ-06）：不取操作许可、不移动共享读位置、不使命令续等失效、不发送任何字节。
    async fn observe(&self, a: Expect, start: Instant) -> Result<Value> {
        let exclusive = [
            ("command", a.command.is_some()),
            ("interrupt", a.interrupt.is_some()),
            ("prompt", a.prompt.is_some()),
            ("exit_code", a.exit_code.is_some()),
            ("respond", a.respond.is_some()),
        ];
        if let Some((name, _)) = exclusive.iter().find(|(_, set)| *set) {
            return Err(invalid(name, "observe 只旁观等待，不接受该参数"));
        }
        if a.resume.is_some() {
            let rules = [
                ("until", a.until.is_some()),
                ("expect", a.expect.is_some()),
                ("reject", a.reject.is_some()),
                ("max_output_bytes", a.max_output_bytes.is_some()),
                ("timestamps", a.timestamps.is_some()),
                ("profile", a.profile.is_some()),
                ("from", a.from.is_some()),
            ];
            if let Some((name, _)) = rules.iter().find(|(_, set)| *set) {
                return Err(invalid(name, "continue 沿用原旁观调用的规则，不接受该参数"));
            }
        }
        let (timeout, max_output) = check_limits(&a)?;
        // 新旁观先编译规则，参数错误时不占用名额
        let fresh = match &a.resume {
            Some(_) => None,
            None => {
                let registry = self
                    .registry
                    .upgrade()
                    .ok_or_else(|| Error::stage("SERVICE_STOPPING", "shutdown", "服务正在停止"))?;
                let name = a.profile.clone().or_else(|| self.profile.clone());
                let compiled = match &name {
                    Some(n) => Some(profile::compiled(&registry.paths, n).await?),
                    None => None,
                };
                let lists = [
                    ("until", a.until.as_deref().unwrap_or_default()),
                    ("expect", a.expect.as_deref().unwrap_or_default()),
                    ("reject", a.reject.as_deref().unwrap_or_default()),
                ];
                let mut plan = Plan::new(compiled.as_ref(), None, None, lists)?;
                // 提示符和续行不结束旁观，结束条件只有 until、告警、超时和断开
                plan.rules.prompt = Prompt::Never;
                plan.rules.continuation = None;
                plan.observe = true;
                plan.max_output = max_output;
                plan.timestamps = a.timestamps == Some(true);
                Some(plan)
            }
        };
        if let Some(e) = self.closed_error() {
            return Err(e);
        }
        let deadline = start + Duration::from_millis(timeout);
        let mut run = Run::observer(self, deadline);
        let (plan, mut step, mut pos, cursor, keep) = {
            let mut c = self.core.lock().unwrap();
            reclaim(&mut c.observed, Instant::now());
            let picked = match (&a.resume, fresh) {
                (Some(id), _) => {
                    let Some(i) = c.observed.iter().position(|o| &o.call_id == id) else {
                        return Err(invalid(
                            "continue",
                            "没有可续等的旁观：已结束、超过 10 分钟未使用被回收，或正由另一调用续等",
                        ));
                    };
                    // 取出的状态占用的名额转给本次调用，结束或取消时放回
                    let o = c.observed.remove(i);
                    run.call_id = o.call_id.clone();
                    let mut step = o.step.clone();
                    step.reset_output();
                    (o.plan.clone(), step, o.pos, o.cursor, Some(o))
                }
                (None, Some(plan)) => {
                    if c.observed.len() + c.observing >= OBSERVED_MAX {
                        return Err(Error::new(
                            "RESOURCE_LIMIT",
                            "本会话的旁观调用与旁观续等状态已达 8 份：先续等已有的 call_id，未使用的状态 10 分钟后回收",
                        )
                        .with(json!({"resource":"observers","limit":OBSERVED_MAX})));
                    }
                    let pos = match a.from {
                        None | Some(Origin::Named(Start::Now)) => c.ring.end,
                        Some(Origin::Named(Start::Unread)) => c.ring.position,
                        Some(Origin::Cursor(n)) if n <= c.ring.end => n,
                        Some(Origin::Cursor(_)) => {
                            return Err(invalid("from", "游标超出接收尾，取值不能大于 end_cursor"));
                        }
                    };
                    let mut step =
                        Step::new(&plan.rules, None, None, plan.max_output, Instant::now());
                    if plan.timestamps {
                        // 零点为调用开始的时刻，换算到 Worker 时钟
                        step.clock(c.ring.worker_now())
                    }
                    (plan, step, pos, pos, None)
                }
                (None, None) => unreachable!("新旁观总是先编译规则"),
            };
            c.observing += 1;
            picked
        };
        let mut watch = Watch { s: self, keep };
        run.mark("begin", json!({}));
        self.scan(&mut step, &plan.rules, &mut pos, deadline).await;
        let timed_out = step.end == Some(End::Timeout);
        watch.keep = timed_out.then(|| Observed {
            call_id: run.call_id.clone(),
            plan: plan.clone(),
            step: step.clone(),
            pos,
            cursor,
            used: Instant::now(),
        });
        drop(watch);
        let raw = {
            let c = self.core.lock().unwrap();
            let mut raw = json!({"cursor":cursor,"next_cursor":pos});
            if cursor < c.ring.base() {
                raw["lost_bytes"] = json!(c.ring.base() - cursor)
            }
            if c.ring.end > pos {
                raw["pending_bytes"] = json!(c.ring.end - pos)
            }
            raw
        };
        let done = [Done {
            index: 0,
            command: None,
            step: Some(step),
            skipped: None,
            exit_skipped: false,
        }];
        let mut value = self.report(&run, &plan, &done, timed_out, false, start);
        value["raw"] = raw;
        run.mark(
            "end",
            json!({"ended_by":value["ended_by"],"ok":value["ok"]}),
        );
        Ok(value)
    }

    pub async fn expect(&self, a: Expect, start: Instant) -> Result<Value> {
        if a.observe == Some(true) {
            return self.observe(a, start).await;
        }
        if a.from.is_some() {
            return Err(invalid("from", "from 只用于 observe:true"));
        }
        let has_rules = [
            ("until", a.until.is_some()),
            ("expect", a.expect.is_some()),
            ("reject", a.reject.is_some()),
            ("exit_code", a.exit_code.is_some()),
            ("max_output_bytes", a.max_output_bytes.is_some()),
            ("timestamps", a.timestamps.is_some()),
            ("respond", a.respond.is_some()),
        ];
        let modes = usize::from(a.command.is_some())
            + usize::from(a.resume.is_some())
            + usize::from(a.interrupt.is_some());
        if modes > 1 {
            return Err(Error::field(if a.interrupt.is_some() {
                "interrupt"
            } else {
                "continue"
            }));
        }
        if a.resume.is_some() || a.interrupt.is_some() {
            let resume = a.resume.is_some();
            let others = [
                ("prompt", a.prompt.is_some() && resume),
                ("profile", a.profile.is_some() && resume),
            ];
            let extra = has_rules.iter().chain(&others).find(|(_, set)| *set);
            if let Some((name, _)) = extra {
                let mut e = Error::field(*name);
                e.message = "continue 与 interrupt 沿用原调用的规则，不接受该参数".into();
                return Err(e);
            }
        }
        if matches!(a.interrupt, Some(Interrupt::All(false))) {
            return Err(Error::field("interrupt"));
        }
        let (timeout, max_output) = check_limits(&a)?;
        let (commands, multi) = match a.command {
            None => (vec![], false),
            Some(Commands::One(c)) => (vec![c], false),
            Some(Commands::Many(list)) => {
                if !(1..=16).contains(&list.len()) {
                    return Err(Error::field("command"));
                }
                (list, true)
            }
        };
        for (i, c) in commands.iter().enumerate() {
            if c.trim().is_empty()
                || c.chars()
                    .any(|ch| ch.is_control() && !matches!(ch, '\r' | '\n' | '\t'))
            {
                return Err(Error::field(if multi {
                    format!("command[{i}]")
                } else {
                    "command".into()
                }));
            }
        }
        let registry = self
            .registry
            .upgrade()
            .ok_or_else(|| Error::stage("SERVICE_STOPPING", "shutdown", "服务正在停止"))?;
        let name = a.profile.clone().or_else(|| self.profile.clone());
        let compiled = match &name {
            Some(n) => Some(profile::compiled(&registry.paths, n).await?),
            None => None,
        };
        let learned = self.core.lock().unwrap().learned.clone();
        let lists = [
            ("until", a.until.as_deref().unwrap_or_default()),
            ("expect", a.expect.as_deref().unwrap_or_default()),
            ("reject", a.reject.as_deref().unwrap_or_default()),
        ];
        let mut plan = Plan::new(
            compiled.as_ref(),
            a.prompt.as_deref(),
            learned.as_deref(),
            lists,
        )?;
        plan.commands = commands;
        plan.multi = multi;
        plan.max_output = max_output;
        plan.timestamps = a.timestamps == Some(true);
        if let Some(list) = &a.respond {
            if !(1..=4).contains(&list.len()) {
                return Err(invalid("respond", "respond 须为 1～4 条规则"));
            }
            // when 计入单次调用的规则上限
            let count = usize::from(a.prompt.is_some())
                + [&a.until, &a.expect, &a.reject]
                    .iter()
                    .map(|l| l.as_ref().map_or(0, Vec::len))
                    .sum::<usize>()
                + list.len();
            if count > MAX_RULES {
                return Err(Error::field("respond"));
            }
            plan.rules.respond = list
                .iter()
                .enumerate()
                .map(|(i, r)| r.compile(i, &plan.rules.states))
                .collect::<Result<_>>()?;
        }
        if let Some(on) = a.exit_code {
            plan.exit_code = on
        }
        if plan.commands.is_empty()
            && a.resume.is_none()
            && a.interrupt.is_none()
            && plan.rules.until.is_empty()
            && matches!(plan.rules.prompt, Prompt::Learn)
        {
            let mut e = Error::field("prompt");
            e.message = "无法确定提示符：传 prompt 或 until，或由人登记并绑定 profile".into();
            return Err(e);
        }
        let permit = self.permit("expect")?;
        if let Some(e) = self.closed_error() {
            return Err(e);
        }
        let deadline = start + Duration::from_millis(timeout);
        let mut run = Run::new(self, "expect", deadline, permit);
        run.started = start;
        let zero = self.core.lock().unwrap().ring.worker_now();
        // continue、interrupt 须与当前续等状态一致，否则不发送任何字节
        let waiting = {
            let c = self.core.lock().unwrap();
            let current = c.waiting.as_deref().cloned();
            let wanted = match (&a.resume, &a.interrupt) {
                (Some(id), _) => Some(("continue", id.clone())),
                (_, Some(Interrupt::Call(id))) => Some(("interrupt", id.clone())),
                _ => None,
            };
            match wanted {
                Some((field, id)) => match current {
                    Some(w) if w.call_id == id => Some(w),
                    other => {
                        let mut e = Error::field(field);
                        e.message = if c.observed.iter().any(|o| o.call_id == id) {
                            "该 call_id 属于旁观调用，续等须同时传 observe:true".into()
                        } else if other.is_some() {
                            "call_id 与当前续等状态不一致：已被另一次执行替换".into()
                        } else {
                            "没有可续等的执行：已完成、已失效或已被其他写入清除".into()
                        };
                        return Err(e);
                    }
                },
                None => None,
            }
        };
        if let Some(w) = &waiting {
            run.call_id = w.call_id.clone()
        }
        run.mark("begin", json!({}));
        let mut done = vec![];
        let mut save = None;
        let interrupted = a.interrupt.is_some();
        let result: Result<()> = async {
            if interrupted {
                let original = waiting.as_ref().map_or(plan.clone(), |w| w.plan.clone());
                // 中断续等中的执行时沿用原调用的时间戳设置，结果据此标注时间来源
                plan.timestamps = original.timestamps;
                let mut plan = original;
                plan.rules.until.clear();
                // 中断是为了回到提示符，不再应答
                plan.rules.respond.clear();
                run.write(plan.interrupt.clone(), json!("interrupt"), false)
                    .await
                    .map(|start| {
                        run.cursor = Some(waiting.as_ref().map_or(start, |w| w.pos));
                        run.pos = run.cursor.unwrap();
                    })?;
                let (mut step, index, command, exit_skipped) = match &waiting {
                    Some(w) => {
                        let mut step = w.step.clone();
                        step.reset_output();
                        (step, w.index, w.command.clone(), w.exit_skipped)
                    }
                    None => (
                        Step::new(&plan.rules, None, None, plan.max_output, Instant::now()),
                        0,
                        None,
                        false,
                    ),
                };
                self.scan(&mut step, &plan.rules, &mut run.pos, deadline)
                    .await;
                let at_prompt = matches!(step.end, Some(End::Prompt | End::ExitCode));
                if step.end != Some(End::Closed) {
                    step.device_ready = at_prompt;
                    step.exit_code_unknown = false;
                    step.end = Some(End::Interrupted);
                }
                done.push(Done {
                    index,
                    command,
                    step: Some(step),
                    skipped: None,
                    exit_skipped,
                });
                plan.multi = false;
                return Ok(());
            }
            if let Some(w) = waiting.clone() {
                let mut step = w.step;
                step.reset_output();
                plan = w.plan;
                run.pos = w.pos;
                run.cursor = Some(w.cursor);
                run.sent = true;
                // 应答规则与剩余次数随续等状态中的 plan 恢复
                run.watch(&mut plan, &mut step, deadline).await?;
                run.learn(&mut plan, step.learned.take());
                let (end, ok) = (step.end, step.ok(&plan.rules));
                run.completed.push(json!(ok));
                done.push(Done {
                    index: w.index,
                    command: w.command.clone(),
                    step: Some(step.clone()),
                    skipped: None,
                    exit_skipped: w.exit_skipped,
                });
                let rest = |done: &mut Vec<Done>, from: usize, why| {
                    done.extend(
                        plan.commands
                            .iter()
                            .enumerate()
                            .skip(from)
                            .map(|(j, c)| Done::skip(j, c, why)),
                    )
                };
                if end == Some(End::Timeout) {
                    rest(&mut done, w.index + 1, "after_timeout");
                    save = Some(Waiting {
                        step,
                        pos: run.pos,
                        plan: plan.clone(),
                        ..w
                    });
                } else if !ok {
                    rest(&mut done, w.index + 1, "after_failure");
                } else if !plan.commands.is_empty() {
                    save = run.commands(&mut plan, w.index + 1, &mut done).await?;
                }
                return Ok(());
            }
            if plan.commands.is_empty() {
                let mut step = Step::new(&plan.rules, None, None, plan.max_output, Instant::now());
                if plan.timestamps {
                    // 只等待时以调用开始的时刻为零点，按最近一帧的时钟差换算到 Worker 时钟
                    step.clock(zero)
                }
                // 调用开始前已在接收环中的数据不触发应答
                step.since(run.since);
                run.cursor = Some(run.pos);
                run.watch(&mut plan, &mut step, deadline).await?;
                run.learn(&mut plan, step.learned.take());
                if step.end == Some(End::Timeout) {
                    save = Some(Waiting {
                        call_id: run.call_id.clone(),
                        plan: plan.clone(),
                        index: 0,
                        command: None,
                        exit_skipped: false,
                        step: step.clone(),
                        pos: run.pos,
                        cursor: run.cursor.unwrap(),
                    });
                }
                done.push(Done {
                    index: 0,
                    command: None,
                    step: Some(step),
                    skipped: None,
                    exit_skipped: false,
                });
                return Ok(());
            }
            save = run.commands(&mut plan, 0, &mut done).await?;
            Ok(())
        }
        .await;
        if let Err(e) = result {
            run.mark("end", json!({"error":e.code}));
            return Err(e);
        }
        let raw = run.commit(save.clone());
        let mut value = self.report(&run, &plan, &done, save.is_some(), interrupted, start);
        value["raw"] = raw;
        run.mark(
            "end",
            json!({"ended_by":value["ended_by"],"ok":value["ok"]}),
        );
        Ok(value)
    }

    fn report(
        &self,
        run: &Run,
        plan: &Plan,
        done: &[Done],
        waiting: bool,
        interrupted: bool,
        start: Instant,
    ) -> Value {
        let rules = &plan.rules;
        let executed: Vec<&Done> = done.iter().filter(|d| d.step.is_some()).collect();
        let sizes: Vec<_> = executed
            .iter()
            .map(|d| {
                let s = d.step.as_ref().unwrap();
                (s.out.total, !s.ok(rules))
            })
            .collect();
        let quotas = quotas(plan.max_output, &sizes);
        let mut truncated = false;
        let mut steps = vec![];
        let mut alerts: Vec<Value> = run.alerts.iter().map(Alert::json).collect();
        let mut q = quotas.iter();
        for d in done {
            let mut v = json!({});
            if let Some(c) = &d.command {
                v["command"] = json!(c)
            }
            let Some(s) = &d.step else {
                v["skipped"] = json!(d.skipped.unwrap());
                steps.push(v);
                continue;
            };
            v["ok"] = json!(s.ok(rules));
            if let Some(code) = s.exit_code {
                v["exit_code"] = json!(code)
            }
            let (output, head, omitted) = s.out.render(*q.next().unwrap());
            v["output"] = json!(output);
            if let Some(head) = head {
                truncated = true;
                v["output_head"] = json!(head);
                v["omitted_bytes"] = json!(omitted);
            }
            let checks = s.failed_checks(rules);
            if !checks.is_empty() {
                v["failed_checks"] = json!(checks)
            }
            if s.echo_unmatched() {
                v["echo"] = json!("unmatched")
            }
            if d.exit_skipped {
                v["exit_code_skipped"] = json!(true)
            }
            if s.exit_code_unknown {
                v["exit_code_unknown"] = json!(true)
            }
            if s.lost > 0 {
                v["incomplete"] = json!({"lost_bytes":s.lost})
            }
            if s.end == Some(End::Timeout) && !s.tail().is_empty() {
                v["tail"] = json!(clip(s.tail(), 512))
            }
            for a in &s.alerts {
                if alerts.len() < 8 {
                    alerts.push(a.json())
                }
            }
            steps.push(v);
        }
        let last = executed.last().and_then(|d| d.step.as_ref());
        let end = last.and_then(|s| s.end);
        let ok = !interrupted
            && done
                .iter()
                .all(|d| d.step.as_ref().is_some_and(|s| s.ok(rules)));
        let total = plan.commands.len().max(1);
        let position = |d: &Done| {
            if plan.multi {
                format!("第 {}/{} 步", d.index + 1, total)
            } else {
                String::new()
            }
        };
        let mut summary = if interrupted {
            match last {
                Some(s) if s.end == Some(End::Closed) => "中断后会话已断开".to_owned(),
                Some(s) if s.device_ready => "已中断，设备回到提示符".to_owned(),
                _ => "已中断，未确认回到提示符".to_owned(),
            }
        } else if ok {
            let what = match end {
                Some(End::ExitCode) => "，退出码 0",
                Some(End::Until) => "，命中 until",
                _ => "",
            };
            if plan.multi {
                format!("{total}/{total} 步成功{what}")
            } else {
                format!("成功{what}")
            }
        } else if let Some(d) = done.iter().find(|d| {
            d.skipped.is_some()
                && d.step.is_none()
                && !matches!(d.skipped, Some("after_failure" | "after_timeout"))
        }) {
            let why = if d.skipped == Some("budget") {
                "剩余时间不足，未发送"
            } else {
                "设备未就绪，未发送"
            };
            format!("{}{why}", position(d))
        } else if let Some(d) = executed
            .iter()
            .find(|d| !d.step.as_ref().unwrap().ok(rules))
        {
            let s = d.step.as_ref().unwrap();
            if s.end == Some(End::Timeout) && plan.observe {
                "旁观超时，未命中 until 或告警；可按 next 继续旁观".to_owned()
            } else if s.end == Some(End::Timeout) {
                let state = if self.busy_output() {
                    "设备仍在输出"
                } else {
                    "设备无新输出"
                };
                format!("{}等待超时，{state}；可按 next 继续等待或中断", position(d))
            } else {
                let reason = s.reason(rules);
                let mut text = if reason.is_empty() {
                    format!("{}失败", position(d))
                } else {
                    format!("{}失败：{reason}", position(d))
                };
                if s.end == Some(End::DataLost) {
                    text.push_str("，结果不完整，请重新执行或缩短调用间隔")
                }
                text
            }
        } else {
            "失败".to_owned()
        };
        if truncated {
            summary.push_str("；输出已截断，可用 raw 游标和 read 查看全文")
        }
        if !run.alerts.is_empty() {
            summary.push_str("；执行前的未读数据中有告警，见 alerts")
        }
        let mut r = json!({"ok":ok,"summary":summary});
        if let Some(end) = end {
            r["ended_by"] = json!(end.name())
        }
        if plan.multi {
            r["steps"] = json!(steps)
        } else if let Some(Value::Object(fields)) = steps.into_iter().next() {
            for (k, v) in fields {
                if k != "command" {
                    r[k] = v
                }
            }
        }
        if !alerts.is_empty() {
            r["alerts"] = json!(alerts)
        }
        if let Some((bytes, lines)) = run.unread {
            r["unread_before"] = json!({"bytes":bytes,"lines":lines})
        }
        if !run.responses.is_empty() {
            r["responses"] = json!(run.responses)
        }
        if plan.observe {
            // 旁观不识别提示符，不给 device_ready
            r["observed"] = json!(true)
        } else {
            r["device_ready"] = json!(last.is_some_and(|s| s.device_ready));
        }
        r["elapsed_ms"] = json!(start.elapsed().as_millis() as u64);
        r["call_id"] = json!(run.call_id);
        if plan.prompt_source == "learned" {
            r["prompt_source"] = json!("learned")
        }
        if plan.timestamps {
            r["time_source"] = json!("worker");
            let unknown: usize = executed
                .iter()
                .map(|d| d.step.as_ref().unwrap().unknown_times())
                .sum();
            if unknown > 0 {
                r["timestamps_unknown"] = json!(unknown)
            }
        }
        let id = &self.id;
        let shell = |args: &str, why: &str| {
            let registry = self.registry.upgrade()?;
            let bin = registry.paths.bin().join("com-forward");
            let bin = format!("'{}'", bin.display().to_string().replace('\'', r"'\''"));
            Some(json!({"shell":format!(
                "i=0; while [ \"$i\" -lt 12 ]; do {bin} expect --session-id {id}{args} --continue {} --timeout-ms 50000; rc=$?; [ \"$rc\" -ne 3 ] && exit \"$rc\"; i=$((i + 1)); done; exit 3",
                run.call_id
            ),"why":why}))
        };
        let next = match end {
            Some(End::Timeout) if waiting && plan.observe => {
                let resume = json!({"arguments":{"session_id":id,"observe":true,"continue":run.call_id},"why":"继续旁观，规则与扫描位置由服务端保存"});
                let mut next = vec![resume];
                next.extend(shell(
                    " --observe",
                    "预计还要等 1 分钟以上时在后台运行，约 10 分钟，结束后读取输出；期间会话可照常使用",
                ));
                next
            }
            Some(End::Timeout) if waiting => {
                let resume = json!({"arguments":{"session_id":id,"continue":run.call_id},"why":"继续等待，规则和已命中的断言由服务端保存，不要重发命令"});
                let stop = json!({"arguments":{"session_id":id,"interrupt":run.call_id},"why":"发送中断，回到提示符"});
                let mut next = if self.busy_output() {
                    vec![resume, stop]
                } else {
                    vec![stop, resume]
                };
                next.extend(shell(
                    "",
                    "预计还要等 1 分钟以上时在后台运行，约 10 分钟，结束后读取输出；退出码 7 表示连不上服务，改用 continue",
                ));
                next
            }
            Some(End::Continuation) => {
                vec![
                    json!({"arguments":{"session_id":id,"interrupt":true},"why":"shell 在等待续行，发送中断退出"}),
                ]
            }
            _ => vec![],
        };
        if !next.is_empty() {
            r["next"] = json!(next)
        }
        if end == Some(End::Closed) {
            r["state"] = json!("closed");
            if let Some(e) = self.core.lock().unwrap().reason.clone() {
                r["reason"] = json!(e)
            }
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn observed_reclaim() {
        // 10 分钟未使用的旁观状态回收，其余保留
        let plan = Plan::new(
            None,
            None,
            None,
            [("until", &[]), ("expect", &[]), ("reject", &[])],
        )
        .unwrap();
        let now = Instant::now();
        let state = |id: &str, used: Instant| Observed {
            call_id: id.into(),
            step: Step::new(&plan.rules, None, None, 4096, now),
            plan: plan.clone(),
            pos: 0,
            cursor: 0,
            used,
        };
        let mut all = vec![
            state("old", now),
            state("new", now + Duration::from_secs(1)),
        ];
        reclaim(&mut all, now + OBSERVED_IDLE);
        let left: Vec<_> = all.iter().map(|o| o.call_id.as_str()).collect();
        assert_eq!(left, ["new"]);
    }
    #[test]
    fn output_quotas() {
        // 未超出时全给；超出时失败步骤优先
        assert_eq!(quotas(16384, &[(100, false), (200, true)]), vec![100, 200]);
        assert_eq!(
            quotas(4096, &[(10000, false), (10000, true)]),
            vec![1024, 3072]
        );
        assert_eq!(
            quotas(4096, &[(3000, false), (10000, false)]),
            vec![3000, 1096]
        );
    }
}
