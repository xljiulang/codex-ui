//! 两个测试模块共用的测试工具（仅测试期编译）。

use super::*;

/// 测试用代理状态：基址可指向本地 mock。
pub(crate) fn test_proxy_state(base_url: &str, log: ZenLog, trace: TraceSink) -> ProxyState {
    ProxyState {
        base_url: base_url.to_string(),
        client: reqwest::Client::new(),
        log,
        trace,
    }
}
