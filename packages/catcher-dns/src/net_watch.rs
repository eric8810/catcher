//! 系统网卡/路由变化 → 自动 network_changed()（feature = netwatch）。
//!
//! 基于 [netwatch](https://crates.io/crates/netwatch)（n0 团队，iroh 同款），
//! 跨平台监听接口与路由变化；事件做 200ms 防抖合并。

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use crate::{CatcherError, DnsResolver};

/// 自动感知句柄：`stop()` 显式停止；句柄被丢弃不会停止任务，
/// 建议持有到进程退出或在关闭流程中显式 stop。
pub struct NetworkWatchHandle {
    cancel: Arc<Notify>,
    task: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl NetworkWatchHandle {
    /// 停止监听任务。
    pub fn stop(&self) {
        self.cancel.notify_waiters();
        if let Some(task) = self.task.lock().take() {
            task.abort();
        }
    }
}

impl std::fmt::Debug for NetworkWatchHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkWatchHandle")
            .field("running", &self.task.lock().is_some())
            .finish()
    }
}

/// 启动监听任务：接口/路由变化 → network_changed()（清缓存 + 重建通道）。
pub(super) async fn spawn(resolver: Arc<DnsResolver>) -> Result<NetworkWatchHandle, CatcherError> {
    let monitor = netwatch::netmon::Monitor::new()
        .await
        .map_err(|e| CatcherError::DnsError {
            host: "system".to_string(),
            reason: format!("netwatch monitor: {e}"),
        })?;
    let cancel = Arc::new(Notify::new());
    let cancel_task = cancel.clone();
    let task = tokio::spawn(async move {
        loop {
            let change = monitor.network_change();
            tokio::select! {
                _ = cancel_task.notified() => break,
                r = change => {
                    if r.is_err() {
                        // 监控内部错误：退避后继续，避免忙转
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    // 事件风暴防抖：切换瞬间常伴随多条事件
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    let _ = resolver.network_changed();
                }
            }
        }
    });
    Ok(NetworkWatchHandle {
        cancel,
        task: parking_lot::Mutex::new(Some(task)),
    })
}
