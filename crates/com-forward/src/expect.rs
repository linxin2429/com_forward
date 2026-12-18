use crate::{Error, Result, rx::Stamp};
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

/// 单次调用合计的规则上限。
pub const MAX_RULES: usize = 32;
const MAX_PATTERN: usize = 1024;
const LINE_MAX: usize = 65536;
/// 尾行参与匹配的最大字节数。
const TAIL_MATCH: usize = 4096;
const LEARN_MAX: usize = 128;
/// 取得退出标记后确认提示符、学习值容错匹配的稳定时间。
pub const CONFIRM: Duration = Duration::from_millis(1000);
const MAX_ALERTS: usize = 8;

/// 编译正则，限制规模，错误只给字段路径，不回显模式。
pub fn regex(pattern: &str, field: &str) -> Result<Regex> {
    if pattern.is_empty() || pattern.chars().count() > MAX_PATTERN {
        return Err(Error::field(field));
    }
    RegexBuilder::new(pattern)
        .size_limit(256 << 10)
        .dfa_size_limit(1 << 20)
        .build()
        .map_err(|_| Error::field(field))
}

#[derive(Clone, Debug)]
pub struct Rule {
    pub raw: String,
    re: Regex,
}
impl Rule {
    /// Agent 传入的模式：默认区分大小写的子串，`re:` 前缀为正则。
    pub fn user(s: &str, field: &str) -> Result<Self> {
        let re = match s.strip_prefix("re:") {
            Some(p) => regex(p, field)?,
            None if s.is_empty() || s.chars().count() > MAX_PATTERN => {
                return Err(Error::field(field));
            }
            None => regex(&regex::escape(s), field)?,
        };
        Ok(Self { raw: s.into(), re })
    }
    /// profile 中的模式全部为正则。
    pub fn profile(s: &str, field: &str) -> Result<Self> {
        Ok(Self {
            raw: s.into(),
            re: regex(s, field)?,
        })
    }
    pub fn is_match(&self, s: &str) -> bool {
        self.re.is_match(s)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
enum Esc {
    #[default]
    Text,
    Start,
    Csi,
    Osc,
    /// OSC 中遇到 ESC，等待 `\` 结束
    OscEnd,
}
/// 规范化视图：删除 ANSI 转义，按 CR、LF 分行，超长行强制切分。
#[derive(Clone, Default, Debug)]
pub struct Lines {
    esc: Esc,
    line: Vec<u8>,
    // 上一个字节是结束了非空行的 CR，随后的 LF 与其组成同一个行尾
    cr: bool,
    /// 下一个字节的接收环游标
    pub pos: u64,
    /// 当前行首字节的游标，尚无字节时为 None
    start: Option<u64>,
    /// 上一次 push 返回的那一行的首字节游标
    pub done: u64,
}
impl Lines {
    /// 消费一个字节，结束一行时返回该行。
    pub fn push(&mut self, b: u8) -> Option<String> {
        let at = self.pos;
        self.pos += 1;
        // 紧跟 CR 的 LF 属于上一行的行尾，不开始新行
        if self.start.is_none() && !(b == b'\n' && self.cr) {
            self.start = Some(at)
        }
        let line = self.consume(b)?;
        self.done = self.start.unwrap_or(at);
        // 强制切分时余下的字节属于下一行
        self.start = (!self.line.is_empty()).then(|| self.pos - self.line.len() as u64);
        Some(line)
    }
    /// 尾行首字节的游标。
    pub fn tail_start(&self) -> Option<u64> {
        self.start
    }
    fn consume(&mut self, b: u8) -> Option<String> {
        match self.esc {
            Esc::Text => {}
            Esc::Start => {
                self.esc = match b {
                    b'[' => Esc::Csi,
                    b']' => Esc::Osc,
                    _ => Esc::Text,
                };
                return None;
            }
            Esc::Csi => {
                // 序列中出现行尾或新的 ESC 时视为序列损坏，按普通字节处理
                if !matches!(b, b'\r' | b'\n' | 0x1b) {
                    if (0x40..=0x7e).contains(&b) {
                        self.esc = Esc::Text
                    }
                    return None;
                }
                self.esc = Esc::Text
            }
            Esc::Osc => {
                match b {
                    0x07 => self.esc = Esc::Text,
                    0x1b => self.esc = Esc::OscEnd,
                    b'\r' | b'\n' => self.esc = Esc::Text,
                    _ => {}
                }
                if !matches!(b, b'\r' | b'\n') {
                    return None;
                }
            }
            Esc::OscEnd => {
                self.esc = if b == b'\\' { Esc::Text } else { Esc::Osc };
                return None;
            }
        }
        match b {
            0x1b => {
                self.esc = Esc::Start;
                None
            }
            // 空行上的 CR 只回到行首，不产生新行，这样 CRLF、CRCRLF、LFCR 都只结束一行
            b'\r' if self.line.is_empty() => None,
            b'\r' => {
                self.cr = true;
                Some(self.take())
            }
            b'\n' if self.cr => {
                self.cr = false;
                None
            }
            b'\n' => Some(self.take()),
            b'\t' | 0x20..=0x7e | 0x80..=0xff => {
                self.cr = false;
                self.line.push(b);
                (self.line.len() >= LINE_MAX).then(|| self.split())
            }
            _ => None,
        }
    }
    fn take(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.line)).into_owned()
    }
    fn split(&mut self) -> String {
        let rest = match std::str::from_utf8(&self.line) {
            Err(e) if e.error_len().is_none() => self.line.split_off(e.valid_up_to()),
            _ => vec![],
        };
        let line = self.take();
        self.line = rest;
        line
    }
    /// 尾行：末尾未结束的文本，不含不完整的 UTF-8 后缀，至多 4096 字节。
    pub fn tail(&self) -> String {
        let mut bytes = &self.line[..];
        if let Err(e) = std::str::from_utf8(bytes)
            && e.error_len().is_none()
        {
            bytes = &bytes[..e.valid_up_to()]
        }
        let mut from = bytes.len().saturating_sub(TAIL_MATCH);
        while from < bytes.len() && bytes[from] & 0xc0 == 0x80 {
            from += 1
        }
        String::from_utf8_lossy(&bytes[from..]).into_owned()
    }
}
/// 按规范化视图切分一段字节，返回完整行与尾行。
pub fn view(data: &[u8]) -> (Vec<String>, String) {
    let mut lines = Lines::default();
    let all = data.iter().filter_map(|&b| lines.push(b)).collect();
    (all, lines.tail())
}
/// 最后至多 3 行、512 字节，用于 DEVICE_NOT_READY。
pub fn last_lines(data: &[u8]) -> String {
    let (lines, tail) = view(&data[data.len().saturating_sub(512)..]);
    let mut all: Vec<_> = lines.into_iter().filter(|l| !l.is_empty()).collect();
    if !tail.is_empty() {
        all.push(tail)
    }
    all[all.len().saturating_sub(3)..].join("\n")
}

/// 无 profile 时可学习为提示符的尾行。
pub fn learnable(tail: &str) -> bool {
    let core = tail.strip_suffix(' ').unwrap_or(tail);
    tail.len() <= LEARN_MAX && core.ends_with(['#', '$', '%'])
}
fn last_visible(s: &str) -> Option<char> {
    s.trim_end().chars().last()
}

#[derive(Clone, Debug)]
pub enum Prompt {
    Regex(Rule),
    /// 学习得到的字面量，精确匹配
    Literal(String),
    /// 尚未学习，按候选规则识别
    Learn,
    /// 旁观：不识别提示符，提示符不结束等待
    Never,
}
#[derive(Clone, Debug)]
pub struct Rules {
    pub prompt: Prompt,
    pub until: Vec<Rule>,
    pub expect: Vec<Rule>,
    pub reject: Vec<Rule>,
    pub alerts: Vec<Rule>,
    pub noise: Vec<Rule>,
    pub continuation: Option<Rule>,
    /// 非就绪状态名与模式，按顺序匹配
    pub states: Vec<(String, Rule)>,
    pub settle: Duration,
    /// 命中即应答的规则，剩余次数随续等状态保存
    pub respond: Vec<Reply>,
}
/// 一条应答规则：命中 rule 时发送 data，最多再触发 left 次。
#[derive(Clone, Debug)]
pub struct Reply {
    pub rule: Rule,
    pub data: Vec<u8>,
    pub left: u8,
}
impl Rules {
    fn noise(&self, line: &str) -> bool {
        self.noise.iter().any(|r| r.is_match(line))
    }
    /// 尾行命中的非就绪状态。
    pub fn not_ready(&self, tail: &str) -> Option<String> {
        if let Some((state, _)) = self.states.iter().find(|(_, r)| r.is_match(tail)) {
            return Some(state.clone());
        }
        self.continuation
            .as_ref()
            .is_some_and(|r| r.is_match(tail))
            .then(|| "continuation".into())
    }
    /// 尾行是否为提示符；学习或更新学习值时返回新值。
    pub fn prompt(&self, tail: &str, stable: Duration) -> Option<Option<String>> {
        if tail.is_empty() {
            return None;
        }
        match &self.prompt {
            Prompt::Regex(r) => r.is_match(tail).then_some(None),
            Prompt::Literal(s) if s == tail => Some(None),
            Prompt::Literal(s) => (stable >= CONFIRM
                && learnable(tail)
                && self.not_ready(tail).is_none()
                && last_visible(s) == last_visible(tail))
            .then(|| Some(tail.to_owned())),
            Prompt::Learn => {
                (learnable(tail) && self.not_ready(tail).is_none()).then(|| Some(tail.to_owned()))
            }
            Prompt::Never => None,
        }
    }
}
/// 内置非就绪模式，无 profile 时使用。
pub fn builtin_states() -> (Vec<(String, Rule)>, Rule) {
    let rule = |s: &str| Rule::profile(s, "states").unwrap();
    (
        vec![
            ("login".into(), rule(r"(?i)(login|username)\s*: ?$")),
            ("password".into(), rule(r"(?i)password\s*: ?$")),
            ("bootloader".into(), rule(r"^(=>|ath>|U-Boot>) ?$")),
        ],
        rule(r"^> ?$"),
    )
}

/// 有上限的输出：保留开头 cap 字节和结尾至少 cap 字节。
#[derive(Clone, Debug)]
pub struct Output {
    head: String,
    tail: String,
    pub total: usize,
    cap: usize,
    lines: usize,
    /// 延后写入的空行，各带自己的时间前缀
    empty: Vec<String>,
}
fn floor(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1
    }
    i
}
fn ceil(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i += 1
    }
    i
}
impl Output {
    pub fn new(cap: usize) -> Self {
        Self {
            head: String::new(),
            tail: String::new(),
            total: 0,
            cap,
            lines: 0,
            empty: vec![],
        }
    }
    fn append(&mut self, s: &str) {
        self.total += s.len();
        let room = self.cap.saturating_sub(self.head.len());
        if self.tail.is_empty() && room > 0 {
            let n = floor(s, room.min(s.len()));
            self.head.push_str(&s[..n]);
            self.tail.push_str(&s[n..]);
        } else {
            self.tail.push_str(s);
        }
        if self.tail.len() > 2 * self.cap.max(1) {
            let cut = ceil(&self.tail, self.tail.len() - self.cap);
            self.tail.drain(..cut);
        }
    }
    fn piece(&mut self, s: &str) {
        if self.lines > 0 {
            self.append("\n")
        }
        self.append(s);
        self.lines += 1;
    }
    /// 空行延后写入，退出标记前的那一空行可以撤回。prefix 为时间前缀，不参与匹配。
    pub fn push(&mut self, line: &str, prefix: &str) {
        if line.is_empty() {
            self.empty.push(prefix.to_owned());
            return;
        }
        for p in std::mem::take(&mut self.empty) {
            self.piece(p.trim_end())
        }
        self.piece(&format!("{prefix}{line}"))
    }
    fn unpush_empty(&mut self) {
        self.empty.pop();
    }
    /// 按配额输出：未超出时为全文，否则 output 为尾部，output_head 为开头 1/4。
    pub fn render(&self, quota: usize) -> (String, Option<String>, usize) {
        let kept = self.head.len() + self.tail.len();
        if self.total <= quota && kept == self.total {
            return (format!("{}{}", self.head, self.tail), None, 0);
        }
        let hq = floor(&self.head, (quota / 4).min(self.head.len()));
        let head = self.head[..hq].to_owned();
        let want = quota - hq;
        let rest = format!("{}{}", &self.head[hq..], self.tail);
        let from = ceil(&rest, rest.len().saturating_sub(want));
        let tail = rest[from..].to_owned();
        let omitted = self.total - head.len() - tail.len();
        (tail, Some(head), omitted)
    }
    /// 是否超过上限（状态采集按 too_large 处理）。
    pub fn exceeded(&self) -> bool {
        self.total > self.cap
    }
    pub fn full(&self) -> Option<String> {
        (self.head.len() + self.tail.len() == self.total)
            .then(|| format!("{}{}", self.head, self.tail))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum End {
    Prompt,
    ExitCode,
    Until,
    Alert,
    Continuation,
    Timeout,
    Closed,
    Interrupted,
    DataLost,
}
impl End {
    pub fn name(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::ExitCode => "exit_code",
            Self::Until => "until",
            Self::Alert => "alert",
            Self::Continuation => "continuation",
            Self::Timeout => "timeout",
            Self::Closed => "closed",
            Self::Interrupted => "interrupted",
            Self::DataLost => "data_lost",
        }
    }
}
#[derive(Clone, Debug)]
pub struct Alert {
    pub pattern: String,
    pub line: String,
    pub before: bool,
}
impl Alert {
    pub fn json(&self) -> Value {
        json!({"pattern":self.pattern,"line":clip(&self.line,256),"where":if self.before{"before"}else{"output"}})
    }
}
pub fn clip(s: &str, n: usize) -> String {
    s[..floor(s, n.min(s.len()))].to_owned()
}
/// 扫描未读数据中的告警行。
pub fn scan_alerts(rules: &Rules, lines: &[String], out: &mut Vec<Alert>) {
    for line in lines {
        if out.len() >= MAX_ALERTS {
            return;
        }
        if let Some(r) = rules.alerts.iter().find(|r| r.is_match(line)) {
            out.push(Alert {
                pattern: r.raw.clone(),
                line: line.clone(),
                before: true,
            })
        }
    }
}

#[derive(Clone, Debug)]
enum Echo {
    Off,
    Pending {
        target: String,
        acc: String,
        /// 暂存的行、时间前缀与行首游标
        lines: Vec<(String, String, u64)>,
        count: usize,
    },
    Done,
    Unmatched,
}
/// 按行时间戳：零点与无法确定时间的行数。
#[derive(Clone, Debug)]
struct Clock {
    /// Worker 时钟的零点，None 时取第一行的时间
    zero: Option<i64>,
    unknown: usize,
}
/// 游标所在帧的 Worker 时间戳，索引中已没有覆盖该位置的项时为 None。
fn stamp_at(times: &[Stamp], pos: u64) -> Option<i64> {
    let i = times.partition_point(|s| s.0 <= pos);
    (i > 0).then(|| times[i - 1].1)
}
/// 相对零点的时间前缀，如 `[+1.412] `。
pub fn time_prefix(ms: Option<i64>) -> String {
    match ms {
        None => "[+?] ".into(),
        Some(d) => format!(
            "[{}{}.{:03}] ",
            if d < 0 { "-" } else { "+" },
            d.unsigned_abs() / 1000,
            d.unsigned_abs() % 1000
        ),
    }
}
fn squeeze(s: &str) -> String {
    s.chars().filter(|c| !c.is_ascii_whitespace()).collect()
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Until,
    ExitCode,
    Prompt,
}

/// 一条命令（或一次等待、中断）的扫描状态。纯同步逻辑，时间由调用方传入。
#[derive(Clone, Debug)]
pub struct Step {
    echo: Echo,
    marker: Option<String>,
    lines: Lines,
    pub out: Output,
    expect_hit: Vec<bool>,
    reject_hit: Option<(String, String)>,
    pub alerts: Vec<Alert>,
    pub noise: usize,
    pub exit_code: Option<u16>,
    marker_at: Option<Instant>,
    tail: String,
    tail_since: Instant,
    pub end: Option<End>,
    pub learned: Option<String>,
    pub exit_code_unknown: bool,
    pub device_ready: bool,
    pub lost: u64,
    clock: Option<Clock>,
    /// 本轮扫描区间的接收时间索引，只在启用时间戳时由扫描方提供
    times: Vec<Stamp>,
    /// 只有含此游标及之后字节的行和尾行可以触发应答
    since: u64,
    /// 上一次触发应答的行的行首游标，同一行（尾行结束后成为完整行）不再触发
    fired: Option<u64>,
    /// 待发送的应答规则序号，由扫描方取走并发送
    pub fire: Vec<usize>,
}
impl Step {
    /// 设置应答的起点：调用开始前已在接收环中的行不触发。
    pub fn since(&mut self, pos: u64) {
        self.since = pos
    }
    /// 一行或已稳定的尾行命中应答规则时记入 fire，每行只触发一次。
    fn respond(&mut self, rules: &Rules, line: &str, start: u64) {
        if self.lines.pos <= self.since || self.fired == Some(start) {
            return;
        }
        for (i, r) in rules.respond.iter().enumerate() {
            let queued = self.fire.iter().filter(|j| **j == i).count();
            if usize::from(r.left) > queued && r.rule.is_match(line) {
                self.fire.push(i);
                self.fired = Some(start);
            }
        }
    }
    /// 启用按行时间戳，zero 为 Worker 时钟的零点，None 时取第一行的时间。
    pub fn clock(&mut self, zero: Option<i64>) {
        self.clock = Some(Clock { zero, unknown: 0 })
    }
    /// 无法确定时间的行数（索引中已没有对应项）。
    pub fn unknown_times(&self) -> usize {
        self.clock.as_ref().map_or(0, |c| c.unknown)
    }
    /// 需要的时间索引起点：未结束的行可能始于更早的分片。未启用时间戳时为 None。
    pub fn times_from(&self, pos: u64) -> Option<u64> {
        self.clock
            .as_ref()
            .map(|_| self.lines.tail_start().unwrap_or(pos).min(pos))
    }
    /// 扫描方在送入 pos 起的数据前调用，同步游标与时间索引。
    pub fn seek(&mut self, pos: u64, times: Vec<Stamp>) {
        self.lines.pos = pos;
        self.times = times;
    }
    fn prefix(&mut self, start: Option<u64>) -> String {
        let Some(clock) = &mut self.clock else {
            return String::new();
        };
        match start.and_then(|p| stamp_at(&self.times, p)) {
            Some(ts) => time_prefix(Some(ts - *clock.zero.get_or_insert(ts))),
            None => {
                clock.unknown += 1;
                time_prefix(None)
            }
        }
    }
    /// sent 为实际发送的文本（不含行尾），用于剔除回显；marker 为退出标记前缀。
    pub fn new(
        rules: &Rules,
        sent: Option<&str>,
        marker: Option<String>,
        cap: usize,
        now: Instant,
    ) -> Self {
        Self {
            echo: match sent {
                Some(s) => Echo::Pending {
                    target: squeeze(s),
                    acc: String::new(),
                    lines: vec![],
                    count: 0,
                },
                None => Echo::Off,
            },
            marker,
            lines: Lines::default(),
            out: Output::new(cap),
            expect_hit: vec![false; rules.expect.len()],
            reject_hit: None,
            alerts: vec![],
            noise: 0,
            exit_code: None,
            marker_at: None,
            tail: String::new(),
            tail_since: now,
            end: None,
            learned: None,
            exit_code_unknown: false,
            device_ready: false,
            lost: 0,
            clock: None,
            times: vec![],
            since: 0,
            fired: None,
            fire: vec![],
        }
    }
    pub fn mode(&self, rules: &Rules) -> Mode {
        if !rules.until.is_empty() {
            Mode::Until
        } else if self.marker.is_some() {
            Mode::ExitCode
        } else {
            Mode::Prompt
        }
    }
    /// 续等时只返回新增输出。
    /// 续等或中断前调用：清空已报告的输出和告警，撤销超时结束，扫描状态保留。
    pub fn reset_output(&mut self) {
        self.out = Output::new(self.out.cap);
        self.alerts.clear();
        if let Some(c) = &mut self.clock {
            c.unknown = 0
        }
        if self.end == Some(End::Timeout) {
            self.end = None
        }
    }
    pub fn tail(&self) -> &str {
        &self.tail
    }
    /// 消费数据，结束时返回已消费的字节数，其余字节留给后续读取。
    pub fn feed(&mut self, rules: &Rules, data: &[u8], now: Instant) -> usize {
        if self.end.is_some() {
            return 0;
        }
        for (i, &b) in data.iter().enumerate() {
            if let Some(line) = self.lines.push(b) {
                let start = self.lines.done;
                let prefix = self.prefix(Some(start));
                self.line(rules, line, prefix, start, now);
                // 结束或需要应答时停下，余下字节在应答发送后继续扫描
                if self.end.is_some() || !self.fire.is_empty() {
                    self.tail = self.lines.tail();
                    if self.end.is_none() {
                        self.tail_since = now
                    }
                    return i + 1;
                }
            }
        }
        if !data.is_empty() {
            self.tail = self.lines.tail();
            self.tail_since = now;
        }
        data.len()
    }
    fn line(&mut self, rules: &Rules, line: String, prefix: String, start: u64, now: Instant) {
        if let Echo::Pending {
            target,
            acc,
            lines,
            count,
        } = &mut self.echo
        {
            if rules.noise(&line) {
                self.noise += 1;
                return;
            }
            let part = squeeze(&line);
            lines.push((line, prefix, start));
            if part.is_empty() {
                return;
            }
            acc.push_str(&part);
            *count += 1;
            if acc == target {
                self.echo = Echo::Done;
                return;
            }
            if target.starts_with(acc.as_str()) && *count < 4 {
                return;
            }
            self.unmatched(rules, now);
            return;
        }
        self.output(rules, line, &prefix, start, now)
    }
    fn unmatched(&mut self, rules: &Rules, now: Instant) {
        if let Echo::Pending { lines, .. } = std::mem::replace(&mut self.echo, Echo::Unmatched) {
            for (line, prefix, start) in lines {
                self.output(rules, line, &prefix, start, now);
                if self.end.is_some() {
                    return;
                }
            }
        }
    }
    fn check(&mut self, rules: &Rules, line: &str) {
        for (hit, r) in self.expect_hit.iter_mut().zip(&rules.expect) {
            *hit = *hit || r.is_match(line)
        }
        if self.reject_hit.is_none()
            && let Some(r) = rules.reject.iter().find(|r| r.is_match(line))
        {
            self.reject_hit = Some((r.raw.clone(), clip(line, 256)))
        }
    }
    fn output(&mut self, rules: &Rules, line: String, prefix: &str, start: u64, now: Instant) {
        if rules.noise(&line) {
            self.noise += 1;
            return;
        }
        if let Some(r) = rules.alerts.iter().find(|r| r.is_match(&line)) {
            if self.alerts.len() < MAX_ALERTS {
                self.alerts.push(Alert {
                    pattern: r.raw.clone(),
                    line: line.clone(),
                    before: false,
                })
            }
            self.check(rules, &line);
            self.out.push(&line, prefix);
            self.end = Some(End::Alert);
            return;
        }
        if let Some(m) = &self.marker
            && self.exit_code.is_none()
            && let Some(code) = line
                .strip_prefix(m.as_str())
                .and_then(|s| s.strip_prefix('='))
                .filter(|s| (1..=3).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
        {
            self.exit_code = code.parse().ok();
            self.marker_at = Some(now);
            self.out.unpush_empty();
            return;
        }
        self.check(rules, &line);
        self.out.push(&line, prefix);
        // 同一行同时命中 until 时以 until 结束，不再应答
        if rules.until.iter().any(|r| r.is_match(&line)) {
            self.end = Some(End::Until)
        } else {
            self.respond(rules, &line, start)
        }
    }
    /// 回显尚未结束且尾行仍是回显前缀时，不按尾行判定。
    fn echo_tail(&self) -> bool {
        match &self.echo {
            Echo::Pending { target, acc, .. } => {
                let tail = squeeze(&self.tail);
                !tail.is_empty() && target.starts_with(&format!("{acc}{tail}"))
            }
            _ => false,
        }
    }
    /// 判定尾行与时间条件。返回下一次需要检查的时间，结束或只需等待新数据时为 None。
    pub fn poll(&mut self, rules: &Rules, now: Instant) -> Option<Instant> {
        if self.end.is_some() {
            return None;
        }
        let mode = self.mode(rules);
        let mut wake = None;
        if mode == Mode::ExitCode
            && let Some(at) = self.marker_at
        {
            if now >= at + CONFIRM {
                self.end = Some(End::ExitCode);
                return None;
            }
            wake = Some(at + CONFIRM);
        }
        if self.tail.is_empty() || self.echo_tail() {
            return wake;
        }
        let settled = self.tail_since + rules.settle;
        if now < settled {
            return Some(wake.map_or(settled, |w: Instant| w.min(settled)));
        }
        let tail = self.tail.clone();
        if rules.until.iter().any(|r| r.is_match(&tail)) {
            self.finish_echo(rules, now);
            self.check(rules, &tail);
            let prefix = self.prefix(self.lines.tail_start());
            self.out.push(&tail, &prefix);
            self.end = Some(End::Until);
            return None;
        }
        if let Some(start) = self.lines.tail_start() {
            self.respond(rules, &tail, start);
            if !self.fire.is_empty() {
                return None;
            }
        }
        if rules
            .continuation
            .as_ref()
            .is_some_and(|r| r.is_match(&tail))
        {
            self.finish_echo(rules, now);
            self.end = Some(End::Continuation);
            return None;
        }
        if let Some(learned) = rules.prompt(&tail, now - self.tail_since) {
            if mode != Mode::Until {
                self.finish_echo(rules, now);
                self.learned = learned;
                self.device_ready = true;
                self.end = Some(if mode == Mode::Prompt {
                    End::Prompt
                } else if self.exit_code.is_some() {
                    End::ExitCode
                } else {
                    self.exit_code_unknown = true;
                    End::Prompt
                });
                return None;
            }
            self.device_ready = true;
            if learned.is_some() {
                self.learned = learned
            }
        } else if let Prompt::Literal(_) = rules.prompt {
            let at = self.tail_since + CONFIRM;
            if now < at {
                wake = Some(wake.map_or(at, |w: Instant| w.min(at)));
            }
        }
        wake
    }
    fn finish_echo(&mut self, rules: &Rules, now: Instant) {
        if matches!(self.echo, Echo::Pending { count, .. } if count > 0) {
            self.unmatched(rules, now)
        }
    }
    /// 以超时、断开、数据丢失等原因结束。尾行除超时外计入输出。
    pub fn stop(&mut self, rules: &Rules, end: End, now: Instant) {
        if self.end.is_some() {
            return;
        }
        self.finish_echo(rules, now);
        if end != End::Timeout && !self.tail.is_empty() && !self.echo_tail() {
            let tail = self.tail.clone();
            self.check(rules, &tail);
            let prefix = self.prefix(self.lines.tail_start());
            self.out.push(&tail, &prefix);
        }
        self.end = Some(end);
    }
    pub fn echo_unmatched(&self) -> bool {
        matches!(self.echo, Echo::Unmatched)
    }
    /// 按 0013 §3.6 判定成功。
    pub fn ok(&self, rules: &Rules) -> bool {
        let checks = self.reject_hit.is_none() && self.expect_hit.iter().all(|h| *h);
        self.lost == 0
            && checks
            && match self.end {
                Some(End::Until) => self.exit_code.is_none_or(|c| c == 0),
                Some(End::ExitCode) => self.exit_code == Some(0),
                Some(End::Prompt) => !self.exit_code_unknown && self.mode(rules) == Mode::Prompt,
                _ => false,
            }
    }
    pub fn failed_checks(&self, rules: &Rules) -> Vec<Value> {
        let mut all = vec![];
        if let Some(code) = self.exit_code.filter(|c| *c != 0) {
            all.push(json!({"kind":"exit_code","exit_code":code}))
        }
        for (hit, r) in self.expect_hit.iter().zip(&rules.expect) {
            if !hit {
                all.push(json!({"kind":"expect_missing","pattern":r.raw}))
            }
        }
        if let Some((pattern, line)) = &self.reject_hit {
            all.push(json!({"kind":"reject_hit","pattern":pattern,"line":line}))
        }
        for a in self.alerts.iter().filter(|a| !a.before) {
            all.push(json!({"kind":"alert","pattern":a.pattern}))
        }
        all
    }
    /// 一句话说明失败原因，供 summary 拼接。
    pub fn reason(&self, rules: &Rules) -> String {
        let mut parts = vec![];
        match self.end {
            Some(End::Timeout) => parts.push("等待超时".to_owned()),
            Some(End::Closed) => parts.push("会话已断开".to_owned()),
            Some(End::DataLost) => parts.push(format!("扫描前有 {} 字节被覆盖", self.lost)),
            Some(End::Continuation) => parts.push("shell 在等待续行".to_owned()),
            Some(End::Interrupted) => parts.push("已中断".to_owned()),
            Some(End::Alert) => {
                if let Some(a) = self.alerts.iter().find(|a| !a.before) {
                    parts.push(format!("输出出现告警 \"{}\"", a.pattern))
                }
            }
            _ => {}
        }
        if self.exit_code_unknown {
            parts.push(
                "出现提示符但未取得退出标记，无法判定（可去掉行尾注释，或用 exit_code:false 并以 expect 断言）"
                    .into(),
            )
        }
        if let Some(code) = self.exit_code.filter(|c| *c != 0) {
            parts.push(format!("退出码 {code}"))
        }
        for (hit, r) in self.expect_hit.iter().zip(&rules.expect) {
            if !hit {
                parts.push(format!("未出现 \"{}\"", r.raw))
            }
        }
        if let Some((pattern, _)) = &self.reject_hit {
            parts.push(format!("出现 \"{pattern}\""))
        }
        if self.end == Some(End::Prompt) && self.mode(rules) == Mode::Until {
            parts.push("未命中 until".into())
        }
        parts.join("，")
    }
}

#[cfg(test)]
#[path = "expect_tests.rs"]
mod tests;
