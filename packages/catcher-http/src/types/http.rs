use catcher_core::types::default_true;
pub use catcher_core::types::network::{ProxyAuth, ProxyConfig, TlsConfig, TlsVersion};
use catcher_core::types::resilience::{CircuitBreakerConfig, RetryConfig};
pub use catcher_dns::{DnsConfig, DnsMode};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// HTTP 方法
///
/// 已标记 `#[non_exhaustive]`：后续新增方法（如 WebDAV 扩展）属于非破坏性变更，
/// 下游 `match` 需保留通配分支。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[non_exhaustive]
pub enum HttpMethod {
    #[default]
    GET,
    POST,
    PUT,
    DELETE,
    PATCH,
    /// WebDAV 集合查询（RFC 4918）。请求体为 DAV XML，响应常见 `207 Multi-Status`。
    /// XML 解析由调用方负责。
    PROPFIND,
    /// 报告方法（RFC 3253 / CalDAV CardDAV 同步等）。请求体为 XML，
    /// 响应常见 `207 Multi-Status`。XML 解析由调用方负责。
    REPORT,
}

/// HTTP 请求（内部使用）
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HttpRequest {
    #[serde(default)]
    pub method: HttpMethod,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Vec<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// 请求优先级 (A-01)，用于优先级队列调度
    #[serde(default = "default_priority")]
    pub priority: catcher_core::types::observability::Priority,
    /// Multipart form data (B-02). When set, overrides `body` and `content_type`.
    #[serde(skip)]
    pub multipart: Option<crate::transport::multipart::MultipartForm>,
    /// 禁止传输层自动重放本请求（覆盖重试中间件与 421 自动恢复重发）。
    ///
    /// 有副作用的请求（条件写 `If-Match` / `If-None-Match`、DELETE 等）应设置此项：
    /// 返回 5xx / 421、暂时性错误或发送后连接断开时，请求只发出一次，
    /// 结果不确定时由调用方读回核对，而不是由传输层重发。
    /// 遇 421 时连接池仍会重建（返回 421 的连接被退役），原结果原样返回。
    ///
    /// 注意：重定向跟随是客户端级配置且默认开启，跟随 3xx 时 reqwest 会把请求
    /// 重发到跳转目标（307/308 保持原方法，301/302/303 改为 GET），此标记约束
    /// 不到该重发。需要严格"只发出一次"时，配合 `RedirectConfig { follow: false }`。
    ///
    /// 默认 `false`（保持既有行为：配置了 `retry` 时按策略自动重试）。
    #[serde(default)]
    pub no_auto_replay: bool,
    /// 响应体字节预算。流式执行（`execute_stream`）中累计接收超出预算时，
    /// 传输层停止读取并断开连接（不缓冲整个响应），回调收到 `Error` 事件、
    /// 方法返回错误。非流式执行（`execute`）中超出预算同样返回错误而非截断 body。
    /// 两种执行方式均返回 [`catcher_core::CatcherError::ResponseTooLarge`]，
    /// 携带 HTTP 状态码：错误响应（4xx / 5xx）超出预算时调用方仍可区分状态。
    /// 默认 `None`（不限制，保持既有行为）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<u64>,
}

fn default_priority() -> catcher_core::types::observability::Priority {
    catcher_core::types::observability::Priority::Normal
}

/// HTTP 响应（内部使用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub elapsed_ms: u64,
}

/// 流式 HTTP 响应事件（N-02）
#[derive(Debug, Clone)]
pub enum StreamEvent {
    Headers {
        status: u16,
        headers: HashMap<String, String>,
    },
    Chunk(bytes::Bytes),
    Done,
    Error(String),
}

/// 连接池配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolConfig {
    /// 每个 host 最大空闲连接数
    #[serde(alias = "maxIdlePerHost", default = "default_max_idle_per_host")]
    pub max_idle_per_host: usize,
    /// 空闲连接超时（秒）— 连接空闲超过此时间将被淘汰
    /// 降低此值可减少 retry 时复用已死连接的风险 (G-01/G-02)
    #[serde(alias = "idleTimeoutSecs", default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    /// 是否启用 TCP keepalive
    #[serde(alias = "keepAlive", default = "default_true")]
    pub keep_alive: bool,
    /// keepalive 间隔（秒）— 更短的间隔能更快检测死连接 (G-02)
    #[serde(
        alias = "keepAliveIntervalSecs",
        default = "default_keep_alive_interval"
    )]
    pub keep_alive_interval_secs: u64,
}

fn default_max_idle_per_host() -> usize {
    10
}
fn default_idle_timeout_secs() -> u64 {
    30
}
fn default_keep_alive_interval() -> u64 {
    20
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_idle_per_host: default_max_idle_per_host(),
            idle_timeout_secs: default_idle_timeout_secs(),
            keep_alive: default_true(),
            keep_alive_interval_secs: default_keep_alive_interval(),
        }
    }
}

/// 重定向配置 (G6)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedirectConfig {
    /// 是否跟随重定向. Default: true
    #[serde(default = "default_true")]
    pub follow: bool,
    /// 最大重定向次数. Default: 5
    #[serde(alias = "maxRedirects", default = "default_max_redirects")]
    pub max_redirects: u32,
}

fn default_max_redirects() -> u32 {
    5
}

impl Default for RedirectConfig {
    fn default() -> Self {
        Self {
            follow: true,
            max_redirects: default_max_redirects(),
        }
    }
}

/// HTTP 客户端配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpClientConfig {
    /// 基础 URL
    #[serde(alias = "baseUrl", default)]
    pub base_url: String,

    /// 连接超时（毫秒）
    #[serde(alias = "connectTimeoutMs", default = "default_connect_timeout")]
    pub connect_timeout_ms: u64,

    /// 响应超时（毫秒）
    #[serde(alias = "responseTimeoutMs", default = "default_response_timeout")]
    pub response_timeout_ms: u64,

    /// 连接池配置
    #[serde(default)]
    pub pool: PoolConfig,

    /// TLS 配置
    #[serde(default)]
    pub tls: TlsConfig,

    /// DNS 配置
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dns: Option<DnsConfig>,

    /// 重试配置
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryConfig>,

    /// 熔断器配置
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circuit_breaker: Option<CircuitBreakerConfig>,

    /// 最大并发请求数 (NOTE: not yet enforced at the transport layer — queuing is handled by TS/UniFFI wrappers)
    #[serde(alias = "maxConcurrency", default = "default_max_concurrency")]
    pub max_concurrency: u32,

    /// 默认请求头（每次请求自动携带，per-request headers 优先级更高）
    #[serde(alias = "defaultHeaders", default)]
    pub default_headers: HashMap<String, String>,

    /// Hostname 覆写（HTTP DNS 场景：连接 IP 但 Host header 用域名）
    /// NOTE: not yet wired into reqwest; configure via default_headers "Host" field as workaround.
    #[serde(alias = "hostnameOverride", skip_serializing_if = "Option::is_none")]
    pub hostname_override: Option<String>,

    // --- G4: Proxy ---
    /// 代理配置
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyConfig>,

    // --- G6: Redirect ---
    /// 重定向配置
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect: Option<RedirectConfig>,

    // --- G12: Auth ---
    /// Basic 认证
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<ProxyAuth>,

    /// Bearer token
    #[serde(alias = "bearerToken", skip_serializing_if = "Option::is_none")]
    pub bearer_token: Option<String>,

    /// 启用 msgpack 编解码 — body 自动 JSON↔msgpack 转码
    #[serde(default)]
    pub msgpack: bool,
}

fn default_connect_timeout() -> u64 {
    10_000
}
fn default_response_timeout() -> u64 {
    30_000
}
fn default_max_concurrency() -> u32 {
    50
}

impl Default for HttpClientConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            connect_timeout_ms: default_connect_timeout(),
            response_timeout_ms: default_response_timeout(),
            pool: PoolConfig::default(),
            tls: TlsConfig::default(),
            dns: None,
            retry: None,
            circuit_breaker: None,
            max_concurrency: default_max_concurrency(),
            default_headers: HashMap::new(),
            hostname_override: None,
            proxy: None,
            redirect: None,
            auth: None,
            bearer_token: None,
            msgpack: false,
        }
    }
}
