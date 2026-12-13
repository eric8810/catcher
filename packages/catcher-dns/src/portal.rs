//! Captive portal 检测（DNS-R8）。
//!
//! 设备接入 hotel/机场 Wi-Fi 等未认证网络时，所有 DNS 解析会被劫持到
//! portal。此模块通过 HTTP 204 探测端点识别该状态：
//! - 任一端点返回 204 → 网络通畅（`NoPortal`）
//! - 任一端点返回 3xx/200 → 被重定向到 portal（`Detected`）
//! - 全部端点超时/失败 → 无法结论（`Unknown`）
//!
//! 典型用法：网络变化后（networkChanged）调用一次；Detected 时上层应
//! 暂停重试风暴并引导用户完成认证。

use std::time::Duration;

use serde::Serialize;

/// 探测配置。
#[derive(Debug, Clone)]
pub struct CaptivePortalProbeConfig {
    /// 探测 URL 列表：应全部指向返回 204 的可信端点；任一返回 204 即判定无 portal。
    pub urls: Vec<String>,
    /// 单端点超时（毫秒）。
    pub timeout_ms: u64,
}

impl Default for CaptivePortalProbeConfig {
    fn default() -> Self {
        Self {
            urls: vec![
                "http://connectivitycheck.gstatic.com/generate_204".into(),
                "http://www.gstatic.com/generate_204".into(),
                "http://connect.rom.miui.com/generate_204".into(),
                "http://wifi.vivo.com.cn/generate_204".into(),
            ],
            timeout_ms: 3000,
        }
    }
}

/// 检测结论。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum CaptivePortalStatus {
    /// 未探测或无法结论（全部端点超时/失败）。
    Unknown,
    /// 至少一个端点返回 204：网络通畅。
    NoPortal,
    /// 被重定向/劫持到 portal。
    Detected { portal_url: Option<String> },
}

/// 并发探测全部端点并聚合结论：NoPortal 优先于 Detected，全失败为 Unknown。
pub async fn detect(config: CaptivePortalProbeConfig) -> CaptivePortalStatus {
    let client = match reqwest::Client::builder()
        // 关闭重定向：portal 的 302 正是我们要捕获的信号
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(config.timeout_ms))
        .build()
    {
        Ok(c) => c,
        Err(_) => return CaptivePortalStatus::Unknown,
    };

    let probes = config.urls.iter().map(|url| probe_one(&client, url));
    let results = futures_util::future::join_all(probes).await;

    let mut detected = None;
    for status in results {
        match status {
            CaptivePortalStatus::NoPortal => return CaptivePortalStatus::NoPortal,
            CaptivePortalStatus::Detected { .. } if detected.is_none() => detected = Some(status),
            _ => {}
        }
    }
    detected.unwrap_or(CaptivePortalStatus::Unknown)
}

async fn probe_one(client: &reqwest::Client, url: &str) -> CaptivePortalStatus {
    let Ok(resp) = client.get(url).send().await else {
        return CaptivePortalStatus::Unknown;
    };
    match resp.status().as_u16() {
        // 端点自身确认：网络通畅
        204 => CaptivePortalStatus::NoPortal,
        // 204 端点不会返回这些状态：说明被 portal/劫持接管
        200 | 301 | 302 | 307 | 308 => CaptivePortalStatus::Detected {
            portal_url: resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok().map(String::from)),
        },
        _ => CaptivePortalStatus::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn returns_no_portal_on_204() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/generate_204"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let cfg = CaptivePortalProbeConfig {
            urls: vec![format!("{}/generate_204", server.uri())],
            timeout_ms: 2000,
        };
        assert_eq!(detect(cfg).await, CaptivePortalStatus::NoPortal);
    }

    #[tokio::test]
    async fn detects_portal_on_redirect() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/generate_204"))
            .respond_with(
                ResponseTemplate::new(302)
                    .append_header("Location", "http://portal.example.com/login"),
            )
            .mount(&server)
            .await;
        let cfg = CaptivePortalProbeConfig {
            urls: vec![format!("{}/generate_204", server.uri())],
            timeout_ms: 2000,
        };
        match detect(cfg).await {
            CaptivePortalStatus::Detected { portal_url } => {
                assert_eq!(portal_url.as_deref(), Some("http://portal.example.com/login"));
            }
            other => panic!("expected Detected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn unknown_when_all_endpoints_fail() {
        let cfg = CaptivePortalProbeConfig {
            urls: vec!["http://127.0.0.1:1/generate_204".into()],
            timeout_ms: 500,
        };
        assert_eq!(detect(cfg).await, CaptivePortalStatus::Unknown);
    }
}
