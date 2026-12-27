//! JSON-RPC 2.0 helpers for the Komari v2 agent protocol.

pub const JSONRPC_VERSION: &str = "2.0";

pub const METHOD_AGENT_EXEC: &str = "agent.exec";
pub const METHOD_AGENT_PING: &str = "agent.ping";
pub const METHOD_AGENT_TERMINAL_REQUEST: &str = "agent.terminal.request";

pub const METHOD_AGENT_BASIC_INFO: &str = "agent.basicInfo";
pub const METHOD_AGENT_REPORT: &str = "agent.report";
pub const METHOD_AGENT_TASK_RESULT: &str = "agent.taskResult";
pub const METHOD_AGENT_PING_RESULT: &str = "agent.pingResult";

/// Build a JSON-RPC notification (a request without an `id`).
///
/// `params` must already contain a serialized JSON object.
pub fn notification(method: &str, params: &str) -> String {
    format!(
        "{{\"jsonrpc\":\"{}\",\"method\":{},\"params\":{}}}",
        JSONRPC_VERSION,
        miniserde::json::to_string(method),
        params
    )
}
