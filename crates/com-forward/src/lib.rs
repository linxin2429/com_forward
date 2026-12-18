mod call;
pub mod channel;
mod cli;
mod config;
mod console;
mod credentials;
mod device;
mod exec;
mod expect;
mod http;
mod install;
mod log;
mod profile;
mod rx;
mod session;
mod snapshot;
mod ssh;
mod terminal;
pub use cli::run;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Clone, Debug, Serialize)]
pub struct Error {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub details: Value,
}

impl Error {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: Value::Null,
        }
    }
    fn stage(code: &'static str, stage: &str, message: impl Into<String>) -> Self {
        Self::new(code, message).with(json!({"stage":stage}))
    }
    fn with(mut self, details: Value) -> Self {
        self.details = details;
        self
    }
    fn field(name: impl Into<String>) -> Self {
        Self::new("INVALID_ARGUMENT", "参数无效").with(json!({"field":name.into()}))
    }
    fn timeout(stage: &str) -> Self {
        Self::stage("OPERATION_TIMEOUT", stage, "操作超时")
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {} {}", self.code, self.message, self.details)
    }
}
impl std::error::Error for Error {}
type Result<T> = std::result::Result<T, Error>;

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn timestamp(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn random<const N: usize>() -> String {
    let mut data = [0; N];
    getrandom::fill(&mut data).expect("系统随机数不可用");
    hex::encode(data)
}
fn valid_id(s: &str, prefix: &str) -> bool {
    s.strip_prefix(prefix).is_some_and(|s| {
        s.len() == 32
            && s.bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    })
}
