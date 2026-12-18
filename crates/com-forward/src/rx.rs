use crate::{Error, Result};
use com_forward_protocol::CALL_BUDGET_MS;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::VecDeque, time::Duration};
use tokio::time::Instant;

pub const SAFE: u64 = (1 << 53) - 1;
#[derive(Clone, Copy, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Encoding {
    #[default]
    Utf8,
    Hex,
}
impl Encoding {
    pub fn decode(self, value: &str, field: &str) -> Result<Vec<u8>> {
        if self == Self::Utf8 {
            return Ok(value.as_bytes().to_vec());
        }
        let mut data = Vec::new();
        for part in value.split_ascii_whitespace() {
            data.extend(hex::decode(part).map_err(|_| Error::field(field))?);
        }
        Ok(data)
    }
}
#[derive(Deserialize, Default, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Wait {
    /// 等待毫秒数，有 until 或在 write 中默认 3000，否则 0
    #[schemars(range(min = 0, max = CALL_BUDGET_MS))]
    pub timeout_ms: Option<u64>,
    /// 等到任一模式出现，子串或 re: 正则
    #[schemars(length(min = 1, max = 32))]
    pub until: Option<Vec<String>>,
    /// 最多返回字节数，默认 8192
    #[schemars(range(min = 1, max = 65536))]
    pub max_bytes: Option<usize>,
    /// 返回数据与 until 的编码，默认 utf8
    pub encoding: Option<Encoding>,
}
struct Pattern {
    raw: String,
    bytes: Vec<u8>,
    prefix: Vec<usize>,
    matched: usize,
}
impl Pattern {
    fn new(raw: String, bytes: Vec<u8>) -> Self {
        let mut prefix = vec![0; bytes.len()];
        for i in 1..bytes.len() {
            let mut k = prefix[i - 1];
            while k > 0 && bytes[k] != bytes[i] {
                k = prefix[k - 1]
            }
            if bytes[k] == bytes[i] {
                k += 1
            }
            prefix[i] = k;
        }
        Self {
            raw,
            bytes,
            prefix,
            matched: 0,
        }
    }
    fn feed(&mut self, b: u8) -> bool {
        while self.matched > 0 && self.bytes[self.matched] != b {
            self.matched = self.prefix[self.matched - 1]
        }
        if self.bytes[self.matched] == b {
            self.matched += 1
        }
        self.matched == self.bytes.len()
    }
}

pub struct Query {
    pub timeout: Duration,
    encoding: Encoding,
    patterns: Vec<Pattern>,
    limit: usize,
    start: u64,
    scanned: usize,
}
impl Wait {
    pub fn query(self, write: Option<Encoding>) -> Result<Query> {
        let field = |s: &str| {
            if write.is_some() {
                format!("wait.{s}")
            } else {
                s.to_owned()
            }
        };
        let timeout = self
            .timeout_ms
            .unwrap_or(if self.until.is_some() || write.is_some() {
                3000
            } else {
                0
            });
        if timeout > CALL_BUDGET_MS {
            return Err(Error::field(field("timeout_ms")));
        }
        let encoding = self.encoding.or(write).unwrap_or_default();
        let limit = self.max_bytes.unwrap_or(8192);
        if !(if encoding == Encoding::Hex { 1 } else { 4 }..=65536).contains(&limit) {
            return Err(Error::field(field("max_bytes")));
        }
        let mut patterns = vec![];
        if let Some(until) = self.until {
            if !(1..=32).contains(&until.len()) {
                return Err(Error::field(field("until")));
            }
            let mut total = 0;
            for (i, s) in until.into_iter().enumerate() {
                let path = field(&format!("until[{i}]"));
                let bytes = encoding.decode(&s, &path)?;
                total += bytes.len();
                if bytes.is_empty() || total > 65536 {
                    return Err(Error::field(path));
                }
                if bytes.len() > limit {
                    let mut e = Error::field(path);
                    e.details["min_max_bytes"] = json!(bytes.len());
                    return Err(e);
                }
                patterns.push(Pattern::new(s, bytes))
            }
        }
        Ok(Query {
            timeout: Duration::from_millis(timeout),
            encoding,
            patterns,
            limit,
            start: u64::MAX,
            scanned: 0,
        })
    }
}
pub struct Ring {
    bytes: VecDeque<u8>,
    cap: usize,
    pub end: u64,
    pub position: u64,
    /// 最近一次收到数据的时间
    pub last: Instant,
}
impl Ring {
    pub fn new(cap: usize) -> Self {
        // 按实际接收量增长，容量只是覆盖阈值，空闲会话不预占内存
        Self {
            bytes: VecDeque::new(),
            cap,
            end: 0,
            position: 0,
            last: Instant::now(),
        }
    }
    pub fn base(&self) -> u64 {
        self.end - self.bytes.len() as u64
    }
    /// 复制 from 起至多 max 字节，from 须在 base 与 end 之间。
    pub fn copy(&self, from: u64, max: usize) -> Vec<u8> {
        let offset = (from - self.base()) as usize;
        let end = self.bytes.len().min(offset.saturating_add(max));
        self.bytes.range(offset..end).copied().collect()
    }
    pub fn push(&mut self, data: &[u8]) -> Result<()> {
        if self.end + data.len() as u64 > SAFE {
            return Err(
                Error::new("RESOURCE_LIMIT", "游标超过安全范围").with(json!({"resource":"cursor"}))
            );
        }
        self.end += data.len() as u64;
        self.last = Instant::now();
        let keep = self.cap.saturating_sub(data.len());
        self.bytes.drain(..self.bytes.len().saturating_sub(keep));
        self.bytes
            .extend(&data[data.len().saturating_sub(self.cap)..]);
        Ok(())
    }
    pub fn poll(
        &mut self,
        q: &mut Query,
        r: u64,
        skipped: Option<u64>,
        deadline: Instant,
        reason: Option<&Error>,
    ) -> std::result::Result<Value, Instant> {
        let start = r.max(self.base());
        if start != q.start {
            q.start = start;
            q.scanned = 0;
            for p in &mut q.patterns {
                p.matched = 0
            }
        }
        let offset = (start - self.base()) as usize;
        let len = q.limit.min(self.bytes.len() - offset);
        let mut matched = None;
        let mut take = len;
        if !q.patterns.is_empty() {
            'scan: while q.scanned < len {
                let b = self.bytes[offset + q.scanned];
                q.scanned += 1;
                for p in &mut q.patterns {
                    if p.feed(b) {
                        matched = Some(p.raw.clone());
                        take = q.scanned;
                        break 'scan;
                    }
                }
            }
        }
        let quiet = self.last + Duration::from_millis(100);
        let can_wait =
            matched.is_none() && len < q.limit && reason.is_none() && Instant::now() < deadline;
        if can_wait && (!q.patterns.is_empty() || len == 0) {
            return Err(deadline);
        }
        if matched.is_none() && (reason.is_none() || offset + len < self.bytes.len()) {
            take -= q.patterns.iter().map(|p| p.matched).max().unwrap_or(0);
            if q.encoding == Encoding::Utf8 {
                let from = len.saturating_sub(3);
                let tail: Vec<_> = self
                    .bytes
                    .range(offset + from..(offset + len + 3).min(self.bytes.len()))
                    .copied()
                    .collect();
                for i in 0..len - from {
                    let width = match tail[i] {
                        0xc2..=0xdf => 2,
                        0xe0..=0xef => 3,
                        0xf0..=0xf4 => 4,
                        _ => continue,
                    };
                    if from + i + width <= len {
                        continue;
                    }
                    let part = &tail[i..(i + width).min(tail.len())];
                    if std::str::from_utf8(part)
                        .map_or_else(|e| e.error_len().is_none() && reason.is_none(), |_| true)
                    {
                        take = take.min(from + i);
                    }
                }
            }
        }
        if can_wait {
            if take == 0 {
                return Err(deadline);
            }
            if Instant::now() < quiet {
                return Err(deadline.min(quiet));
            }
        }
        let bytes: Vec<_> = self.bytes.range(offset..offset + take).copied().collect();
        let data = match q.encoding {
            Encoding::Utf8 => String::from_utf8_lossy(&bytes).into_owned(),
            Encoding::Hex => hex::encode(bytes),
        };
        self.position = start + take as u64;
        let mut value = json!({"data":data,"matched":matched,"cursor":start,"next_cursor":self.position,"lost_bytes":start-r,"pending_bytes":self.end-self.position,"state":if reason.is_some(){"closed"}else{"open"}});
        if let Some(e) = reason {
            value["reason"] = json!(e)
        }
        if let Some(n) = skipped {
            value["skipped_bytes"] = json!(n)
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn read(ring: &mut Ring, cursor: u64, args: Value, closed: bool) -> Value {
        let mut q = serde_json::from_value::<Wait>(args)
            .unwrap()
            .query(None)
            .unwrap();
        ring.poll(
            &mut q,
            cursor,
            None,
            Instant::now(),
            closed.then(|| Error::new("WORKER_EXITED", "断开")).as_ref(),
        )
        .unwrap()
    }
    #[tokio::test]
    async fn page_and_match() {
        let mut ring = Ring::new(8);
        ring.push(b"0123456789AB").unwrap();
        let value = read(&mut ring, 1, json!({"max_bytes":4}), false);
        assert_eq!(
            value,
            json!({"data":"4567","cursor":4,"next_cursor":8,"lost_bytes":3,"pending_bytes":4,"state":"open","matched":null})
        );
        for (input, patterns, limit, first, second) in [
            ("abcdeLogin:", vec!["Login:"], 8, "abcde", "Login:"),
            ("abc中", vec!["c中"], 4, "ab", "c中"),
            ("abc中Z", vec!["x"], 4, "abc", "中Z"),
            ("A\r\nOK!", vec!["OK", "K"], 8, "A\r\nOK", "!"),
            ("alogin:", vec!["login:", "in:"], 6, "a", "login:"),
        ] {
            let mut r = Ring::new(32);
            r.push(input.as_bytes()).unwrap();
            let args = json!({"until":patterns,"max_bytes":limit});
            let a = read(&mut r, 0, args.clone(), false);
            assert_eq!(a["data"], first);
            if input.ends_with('!') {
                assert_eq!(a["matched"], "OK")
            }
            assert_eq!(
                read(&mut r, a["next_cursor"].as_u64().unwrap(), args, true)["data"],
                second
            );
        }
    }
    #[tokio::test]
    async fn prefixes_and_overwrite() {
        let mut r = Ring::new(5);
        r.push(b"log").unwrap();
        assert_eq!(
            read(&mut r, 0, json!({"until":["login:"]}), false)["next_cursor"],
            0
        );
        assert_eq!(
            read(&mut r, 0, json!({"until":["login:"]}), true)["data"],
            "log"
        );
        r.push(&[0xe4, 0xb8]).unwrap();
        assert_eq!(read(&mut r, 3, json!({}), false)["data"], "");
        r.push(&[0xad]).unwrap();
        assert_eq!(read(&mut r, 3, json!({}), false)["data"], "中");
        r.push(&[255, 0, 1, 2]).unwrap();
        r.push(b"1234567").unwrap();
        let mut q = Wait::default().query(Some(Encoding::Utf8)).unwrap();
        let v = r.poll(&mut q, 10, Some(7), Instant::now(), None).unwrap();
        assert_eq!(
            (
                v["cursor"].as_u64(),
                v["lost_bytes"].as_u64(),
                v["skipped_bytes"].as_u64()
            ),
            (Some(12), Some(2), Some(7))
        );
        assert!(
            serde_json::from_value::<Wait>(json!({"until":["login:"],"max_bytes":4}))
                .unwrap()
                .query(None)
                .is_err()
        );
    }
}
