use std::time::Duration;

// 服务与 Worker 共用的时间约定。取值依据见 docs/0002-architecture.md 的“时间与容量常量”。

/// 单次工具调用在服务内的总预算。须小于已实测的客户端工具调用超时并留出传输余量。
pub const CALL_BUDGET: Duration = Duration::from_secs(50);
/// CALL_BUDGET 的毫秒值，供参数校验和 schema 使用。
pub const CALL_BUDGET_MS: u64 = 50_000;
/// Worker 单次 Write 的上限。确认必须能在同一次调用的预算内返回，所以不能超过 CALL_BUDGET。
pub const WRITE_LIMIT: Duration = CALL_BUDGET;
/// 服务发送 Ping 的间隔。
pub const PING_INTERVAL: Duration = Duration::from_secs(10);
/// 服务端最早未应答的 Ping、Worker 端最后一条合法入站消息，超过此时长即判定失联。至少覆盖三个 Ping 间隔。
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(30);

const _: () = {
    assert!(CALL_BUDGET.as_millis() == CALL_BUDGET_MS as u128);
    assert!(WRITE_LIMIT.as_millis() <= CALL_BUDGET.as_millis());
    assert!(HEARTBEAT_TIMEOUT.as_millis() >= 3 * PING_INTERVAL.as_millis());
};
