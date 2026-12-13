//! 多通道 DNS 路由（需求 DNS-R1/R2/R3/R4）。
//!
//! 语义定义见 `docs/research/dns-scenarios-requirements.md`：
//! - 通道带信任级（trust_class），降级阶梯由信任级排序派生，可配置；
//! - 域名规则：后缀匹配（最长后缀优先），映射到通道子集 + 接受策略；
//! - 接受策略：`trusted-only`（strict）/`prefer-trusted`（默认，可用性优先）/`any`；
//! - 组内查询：race（并发取最先成功，带总超时）或 fallback（按序）；
//! - 阶梯末端（stale 缓存）由上层缓存逻辑强制保留，不在本模块。

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use catcher_core::CatcherError;
use serde::{Deserialize, Serialize};

// ── 配置类型 ──

/// 解析通道协议（DNS-R1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DnsProtocol {
    /// 传统 UDP 53。
    Udp,
    /// TCP 53（大响应/截断兜底）。
    Tcp,
    /// DNS over TLS（RFC 7858），需要 `dns-over-tls` feature。
    Dot,
    /// DNS over HTTPS（RFC 8484），需要 `dns-over-https` feature。
    Doh,
}

/// 通道信任级：决定降级阶梯中的顺序（trusted 最先，untrusted 最后）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DnsTrustClass {
    /// 加密/可信通道（DoH、DoT 等），阶梯首位。需显式配置。
    Trusted,
    /// 次级通道（如 HTTPDNS、可信代理解析）。
    Opportunistic,
    /// 系统 NDNS / 传统 UDP，阶梯末位。配置缺省即 untrusted。
    #[default]
    Untrusted,
}

impl DnsTrustClass {
    /// 阶梯排序权重：越小越优先。
    pub fn rank(self) -> u8 {
        match self {
            DnsTrustClass::Trusted => 0,
            DnsTrustClass::Opportunistic => 1,
            DnsTrustClass::Untrusted => 2,
        }
    }
}

/// 域名接受策略（DNS-R4）：对"解析结果来自哪一级信任通道"的要求。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DnsAccept {
    /// 只接受信任通道的结果；信任通道全部失败即失败（即 strict）。
    #[serde(alias = "trusted-only")]
    TrustedOnly,
    /// 信任通道优先，失败按阶梯回退（即 opportunistic）。出厂默认。
    #[default]
    #[serde(alias = "prefer-trusted")]
    PreferTrusted,
    /// 无信任要求，全部通道并发竞速。
    /// 注意：竞速不区分先后，健康冷却的降位语义在该策略下不生效
    /// （失败仍计入统计）；需要冷却降位时使用 prefer-trusted。
    #[serde(alias = "any")]
    Any,
}

/// 单个解析通道配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DnsChannelConfig {
    /// 通道名；域名规则的 channels 字段按此引用。需唯一。
    pub name: String,
    pub protocol: DnsProtocol,
    /// udp/tcp：`ip[:port]`（默认 53）；dot：`ip[:853]`；doh：`ip[:443]`。
    /// 必须是 IP：resolver 自身不做 bootstrap 解析，域名形式的上游请配合
    /// `server_name` + 事件驱动的 network_changed 重建（P2 支持域名自动解析）。
    pub addr: String,
    /// 信任级。默认 untrusted。
    #[serde(alias = "trustClass", default)]
    pub trust_class: DnsTrustClass,
    /// DoT/DoH 的 TLS SNI 与证书校验名。dot/doh 协议必填。
    #[serde(alias = "serverName", default)]
    pub server_name: Option<String>,
    /// DoH 完整端点 URL。缺省为 `https://{host}[:port]/dns-query`。
    #[serde(alias = "endpoint", default)]
    pub endpoint: Option<String>,
}

/// 域名路由规则：最长后缀优先。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DnsRouteRule {
    /// 匹配的后缀（如 `corp.example.com` 匹配该域及其子域）。
    pub suffix: String,
    /// 限定使用的通道名列表；缺省 = 全部通道。
    #[serde(default)]
    pub channels: Option<Vec<String>>,
    /// 接受策略；缺省 = `default_accept`。
    #[serde(default)]
    pub accept: Option<DnsAccept>,
}

/// 组内查询策略（DNS-R2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DnsStrategy {
    /// 同组通道并发查询，取最先成功者；组级总超时 `race_timeout_ms`。
    #[default]
    Race,
    /// 同组通道按配置顺序逐个尝试。
    Fallback,
}

/// 通道健康策略（DNS-R5）：连续失败进入冷却，冷却通道被排到阶梯末位；
/// 全部通道冷却时不做降位（避免空阶梯）；冷却到期自动恢复优先级；
/// 冷却通道在末位被调用成功后立即恢复。
///
/// 降位默认关闭（enabled 默认 false）：关闭时不改变解析顺序，
/// 仅记录统计（DNS-R10 仍可用）。集成方按需显式开启。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DnsHealthPolicy {
    /// 是否启用冷却降位。默认 false：保持既有解析顺序，仅记录统计。
    #[serde(alias = "enabled", default)]
    pub enabled: bool,
    /// 连续失败多少次进入冷却。0 = 关闭健康降位（永不冷却）。
    #[serde(alias = "failureThreshold", default = "default_health_failure_threshold")]
    pub failure_threshold: u32,
    /// 冷却时长（毫秒）。
    #[serde(alias = "cooldownMs", default = "default_health_cooldown_ms")]
    pub cooldown_ms: u64,
}

fn default_health_failure_threshold() -> u32 {
    3
}

fn default_health_cooldown_ms() -> u64 {
    30_000
}

impl Default for DnsHealthPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            failure_threshold: default_health_failure_threshold(),
            cooldown_ms: default_health_cooldown_ms(),
        }
    }
}

/// 单通道运行统计（DNS-R10 可观测性）。
#[derive(Debug, Clone, Serialize)]
pub struct ChannelStat {
    pub name: String,
    pub trust_class: DnsTrustClass,
    pub successes: u64,
    pub failures: u64,
    pub consecutive_failures: u32,
    pub last_latency_us: Option<u64>,
    pub in_cooldown: bool,
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 无锁版冷却判定（stats 快照路径复用）。
fn is_cooling_entry(
    consecutive_failures: u32,
    last_failure_epoch_ms: u64,
    policy: &DnsHealthPolicy,
    now_ms: u64,
) -> bool {
    if !policy.enabled || policy.failure_threshold == 0 {
        return false;
    }
    if consecutive_failures < policy.failure_threshold {
        return false;
    }
    let since = now_ms.saturating_sub(last_failure_epoch_ms);
    since < policy.cooldown_ms
}

/// 各通道健康状态存储（router 克隆间共享）。
#[derive(Clone, Default)]
struct HealthStore {
    entries: Arc<Mutex<HashMap<String, HealthEntry>>>,
}

#[derive(Default)]
struct HealthEntry {
    successes: AtomicU64,
    failures: AtomicU64,
    consecutive_failures: AtomicU32,
    last_latency_us: AtomicU64,
    last_failure_epoch_ms: AtomicU64,
}

impl HealthStore {
    fn record(&self, name: &str, ok: bool, latency_us: u64, now_ms: u64) {
        let mut entries = self.entries.lock();
        let e = entries.entry(name.to_string()).or_default();
        if ok {
            e.successes.fetch_add(1, Ordering::Relaxed);
            e.consecutive_failures.store(0, Ordering::Relaxed);
        } else {
            e.failures.fetch_add(1, Ordering::Relaxed);
            e.consecutive_failures.fetch_add(1, Ordering::Relaxed);
            e.last_failure_epoch_ms.store(now_ms, Ordering::Relaxed);
        }
        if latency_us > 0 {
            e.last_latency_us.store(latency_us, Ordering::Relaxed);
        }
    }

    fn is_cooling(&self, name: &str, policy: &DnsHealthPolicy, now_ms: u64) -> bool {
        if policy.failure_threshold == 0 {
            return false;
        }
        let entries = self.entries.lock();
        let Some(e) = entries.get(name) else {
            return false;
        };
        let consecutive = e.consecutive_failures.load(Ordering::Relaxed);
        let last_failure = e.last_failure_epoch_ms.load(Ordering::Relaxed);
        drop(entries);
        is_cooling_entry(consecutive, last_failure, policy, now_ms)
    }

    fn stats(
        &self,
        channels: &[Arc<dyn ChannelQuery>],
        policy: &DnsHealthPolicy,
        now_ms: u64,
    ) -> Vec<ChannelStat> {
        // 一次性取快照后立刻释放锁；in_cooldown 判定不得在持锁状态下进行
        // （is_cooling_entry 无锁，但保持单一加锁路径更直观）
        let snapshot: HashMap<String, (u64, u64, u32, u64, u64)> = {
            let entries = self.entries.lock();
            entries
                .iter()
                .map(|(k, e)| {
                    (
                        k.clone(),
                        (
                            e.successes.load(Ordering::Relaxed),
                            e.failures.load(Ordering::Relaxed),
                            e.consecutive_failures.load(Ordering::Relaxed),
                            e.last_failure_epoch_ms.load(Ordering::Relaxed),
                            e.last_latency_us.load(Ordering::Relaxed),
                        ),
                    )
                })
                .collect()
        };
        channels
            .iter()
            .map(|c| {
                let (successes, failures, consecutive_failures, last_failure_ms, latency_us) =
                    snapshot.get(c.name()).copied().unwrap_or((0, 0, 0, 0, 0));
                let in_cooldown =
                    is_cooling_entry(consecutive_failures, last_failure_ms, policy, now_ms);
                ChannelStat {
                    in_cooldown,
                    trust_class: c.trust_class(),
                    name: c.name().to_string(),
                    successes,
                    failures,
                    consecutive_failures,
                    last_latency_us: if latency_us == 0 { None } else { Some(latency_us) },
                }
            })
            .collect()
    }
}

// ── 通道抽象 ──

/// 单通道查询抽象。生产实现基于 hickory resolver，测试可注入 stub。
pub trait ChannelQuery: Send + Sync {
    fn name(&self) -> &str;
    fn trust_class(&self) -> DnsTrustClass;
    /// 查询域名 A/AAAA 记录，返回地址列表（端口为 0，由调用方填充）。
    /// 空地址列表视为失败。
    fn query<'a>(
        &'a self,
        host: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, String>> + Send + 'a>>;
    /// 网络变化时重建底层连接（默认 no-op）。
    fn rebuild(&self) {}
}

// ── 路由引擎 ──

/// 通道路由器：规则匹配 → 信任阶梯 → race/fallback。
pub struct ChannelRouter {
    channels: Vec<Arc<dyn ChannelQuery>>,
    rules: Vec<DnsRouteRule>,
    default_accept: DnsAccept,
    strategy: DnsStrategy,
    race_timeout: Duration,
    health: DnsHealthPolicy,
    health_store: HealthStore,
    success_count: AtomicU64,
    failure_count: AtomicU64,
}

impl Clone for ChannelRouter {
    fn clone(&self) -> Self {
        Self {
            channels: self.channels.clone(),
            rules: self.rules.clone(),
            default_accept: self.default_accept,
            strategy: self.strategy,
            race_timeout: self.race_timeout,
            health: self.health.clone(),
            health_store: self.health_store.clone(),
            success_count: AtomicU64::new(0),
            failure_count: AtomicU64::new(0),
        }
    }
}

impl std::fmt::Debug for ChannelRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelRouter")
            .field("channels", &self.channel_names())
            .field("default_accept", &self.default_accept)
            .field("strategy", &self.strategy)
            .field("health", &self.health)
            .finish()
    }
}

impl ChannelRouter {
    /// 创建路由器。要求通道名唯一（重复名返回 InvalidConfig）。
    pub fn new(
        channels: Vec<Arc<dyn ChannelQuery>>,
        rules: Vec<DnsRouteRule>,
        default_accept: DnsAccept,
        strategy: DnsStrategy,
        race_timeout_ms: u64,
        health: DnsHealthPolicy,
    ) -> Result<Self, CatcherError> {
        let mut seen = std::collections::HashSet::new();
        for ch in &channels {
            if !seen.insert(ch.name().to_string()) {
                return Err(CatcherError::InvalidConfig(format!(
                    "duplicate dns channel name '{}'",
                    ch.name()
                )));
            }
        }
        Ok(Self {
            channels,
            rules,
            default_accept,
            strategy,
            race_timeout: Duration::from_millis(race_timeout_ms),
            health,
            health_store: HealthStore::default(),
            success_count: AtomicU64::new(0),
            failure_count: AtomicU64::new(0),
        })
    }

    /// 各通道运行统计（DNS-R10）。
    pub fn stats(&self) -> Vec<ChannelStat> {
        self.health_store
            .stats(&self.channels, &self.health, now_epoch_ms())
    }

    /// 解析主机名：规则匹配 → 信任阶梯 → 组内策略。
    pub async fn resolve(&self, host: &str) -> Result<Vec<SocketAddr>, CatcherError> {
        let rule = select_rule(&self.rules, host);
        let accept = rule.and_then(|r| r.accept).unwrap_or(self.default_accept);
        let subset = match rule.and_then(|r| r.channels.clone()) {
            Some(names) => {
                let picked: Vec<Arc<dyn ChannelQuery>> = names
                    .iter()
                    .filter_map(|n| self.channels.iter().find(|c| c.name() == n).cloned())
                    .collect();
                if picked.is_empty() {
                    // 规则引用的通道全部未定义：回退全集（记为 failure 计数旁路）
                    self.channels.clone()
                } else {
                    picked
                }
            }
            None => self.channels.clone(),
        };

        let groups = accept_groups(&subset, accept);
        if groups.is_empty() {
            return Err(CatcherError::DnsError {
                host: host.to_string(),
                reason: "no channels allowed by accept policy".to_string(),
            });
        }

        // DNS-R5：冷却中的通道降位到阶梯末位；全部冷却时保持原阶梯
        let ladder = build_ladder_with_health(&groups, &self.health_store, &self.health, now_epoch_ms());

        let mut errors: Vec<String> = Vec::new();
        for group in &ladder {
            let outcome = match self.strategy {
                DnsStrategy::Race => race_group(group, host, self.race_timeout, &self.health_store).await,
                DnsStrategy::Fallback => fallback_group(group, host, &self.health_store).await,
            };
            match outcome {
                Ok(addrs) => {
                    self.success_count.fetch_add(1, Ordering::Relaxed);
                    return Ok(addrs);
                }
                Err(e) => errors.push(e),
            }
        }
        self.failure_count.fetch_add(1, Ordering::Relaxed);
        Err(CatcherError::DnsError {
            host: host.to_string(),
            reason: format!("all dns channels failed: {}", errors.join("; ")),
        })
    }

    /// 网络变化时重建全部通道。
    pub fn rebuild(&self) {
        for ch in &self.channels {
            ch.rebuild();
        }
    }

    /// 已配置通道名（按阶梯顺序）。
    pub fn channel_names(&self) -> Vec<String> {
        self.channels.iter().map(|c| c.name().to_string()).collect()
    }
}

/// 最长后缀匹配；未命中返回 None。
fn select_rule<'a>(rules: &'a [DnsRouteRule], host: &str) -> Option<&'a DnsRouteRule> {
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    rules
        .iter()
        .filter(|r| {
            let suffix = r.suffix.strip_suffix('.').unwrap_or(&r.suffix).to_ascii_lowercase();
            host == suffix || host.ends_with(&format!(".{suffix}"))
        })
        .max_by_key(|r| r.suffix.len())
}

/// 按接受策略把通道切成分组的阶梯（Trusted → Opportunistic → Untrusted 顺序）。
fn accept_groups(
    channels: &[Arc<dyn ChannelQuery>],
    accept: DnsAccept,
) -> Vec<Vec<Arc<dyn ChannelQuery>>> {
    match accept {
        // any：不区分信任级，全部通道并发竞速
        DnsAccept::Any => vec![channels.to_vec()],
        // trusted-only：只允许信任通道
        DnsAccept::TrustedOnly => {
            let group: Vec<_> = channels
                .iter()
                .filter(|c| c.trust_class() == DnsTrustClass::Trusted)
                .cloned()
                .collect();
            if group.is_empty() {
                Vec::new()
            } else {
                vec![group]
            }
        }
        // prefer-trusted（默认）：按阶梯顺序，组间回退
        DnsAccept::PreferTrusted => {
            let mut groups = Vec::new();
            for rank in 0..=2u8 {
                let group: Vec<_> = channels
                    .iter()
                    .filter(|c| c.trust_class().rank() == rank)
                    .cloned()
                    .collect();
                if !group.is_empty() {
                    groups.push(group);
                }
            }
            groups
        }
    }
}

/// DNS-R5：健康通道保持阶梯位置，冷却中的通道降位到阶梯末位；
/// 全部通道冷却时保持原阶梯（避免空阶梯死锁）。
fn build_ladder_with_health(
    groups: &[Vec<Arc<dyn ChannelQuery>>],
    health: &HealthStore,
    policy: &DnsHealthPolicy,
    now_ms: u64,
) -> Vec<Vec<Arc<dyn ChannelQuery>>> {
    // 未启用（默认）时保持原阶梯，解析顺序不变
    if !policy.enabled {
        return groups.to_vec();
    }
    let mut healthy_ladder = Vec::new();
    let mut cooling: Vec<Arc<dyn ChannelQuery>> = Vec::new();
    for group in groups {
        let mut h = Vec::new();
        let mut c = Vec::new();
        for ch in group {
            if health.is_cooling(ch.name(), policy, now_ms) {
                c.push(ch.clone());
            } else {
                h.push(ch.clone());
            }
        }
        if !h.is_empty() {
            healthy_ladder.push(h);
        }
        cooling.extend(c);
    }
    if healthy_ladder.is_empty() {
        return groups.to_vec();
    }
    if !cooling.is_empty() {
        healthy_ladder.push(cooling);
    }
    healthy_ladder
}

/// 组内并发竞速：取最先成功（非空地址）的通道；组级总超时后返回失败。
/// 每次查询结果（成功/失败/超时未完成）记入通道健康（DNS-R5）。
async fn race_group(
    channels: &[Arc<dyn ChannelQuery>],
    host: &str,
    timeout: Duration,
    health: &HealthStore,
) -> Result<Vec<SocketAddr>, String> {
    if channels.is_empty() {
        return Err("empty channel group".to_string());
    }
    let owned = host.to_string();
    let now = now_epoch_ms();
    type RaceFuture =
        Pin<Box<dyn Future<Output = (String, Result<Vec<SocketAddr>, String>, u64)> + Send>>;
    let futures: Vec<RaceFuture> =
        channels
            .iter()
            .map(|c| -> RaceFuture {
                let c = c.clone();
                let host = owned.clone();
                Box::pin(async move {
                    let started = std::time::Instant::now();
                    let r = c.query(&host).await;
                    let latency_us = started.elapsed().as_micros() as u64;
                    (c.name().to_string(), r, latency_us)
                })
            })
            .collect();

    let attempt = async {
        let mut remaining = futures;
        let mut errors = Vec::new();
        loop {
            if remaining.is_empty() {
                return Err(format!("all channels failed: {}", errors.join("; ")));
            }
            let ((name, outcome, latency_us), _, rest) =
                futures_util::future::select_all(remaining).await;
            remaining = rest;
            match outcome {
                Ok(addrs) if !addrs.is_empty() => {
                    health.record(&name, true, latency_us, now);
                    return Ok(addrs);
                }
                Ok(_) => {
                    health.record(&name, false, latency_us, now);
                    errors.push(format!("{}: empty answer", name));
                }
                Err(e) => {
                    health.record(&name, false, latency_us, now);
                    errors.push(format!("{}: {e}", name));
                }
            }
        }
    };
    match tokio::time::timeout(timeout, attempt).await {
        Ok(result) => result,
        Err(_) => {
            // 组级超时：所有未完成的通道各计一次失败（DNS-R5 冷却依据）
            for c in channels {
                health.record(c.name(), false, 0, now_epoch_ms());
            }
            Err(format!(
                "race timeout after {}ms across {} channels",
                timeout.as_millis(),
                channels.len()
            ))
        }
    }
}

/// 组内按序尝试：第一个成功者返回。
async fn fallback_group(
    channels: &[Arc<dyn ChannelQuery>],
    host: &str,
    health: &HealthStore,
) -> Result<Vec<SocketAddr>, String> {
    let mut errors = Vec::new();
    for c in channels {
        let started = std::time::Instant::now();
        match c.query(host).await {
            Ok(addrs) if !addrs.is_empty() => {
                health.record(c.name(), true, started.elapsed().as_micros() as u64, now_epoch_ms());
                return Ok(addrs);
            }
            Ok(_) => {
                health.record(c.name(), false, started.elapsed().as_micros() as u64, now_epoch_ms());
                errors.push(format!("{}: empty answer", c.name()));
            }
            Err(e) => {
                health.record(c.name(), false, started.elapsed().as_micros() as u64, now_epoch_ms());
                errors.push(format!("{}: {e}", c.name()));
            }
        }
    }
    Err(format!("all channels failed: {}", errors.join("; ")))
}

// ── hickory 通道实现（feature = hickory-dns） ──

#[cfg(feature = "hickory-dns")]
pub mod hickory_channel {
    use super::*;

    use hickory_proto::xfer::Protocol;
    use hickory_resolver::config::{NameServerConfig, ResolverConfig, ResolverOpts};
    use hickory_resolver::name_server::TokioConnectionProvider;
    use hickory_resolver::TokioResolver;
    use parking_lot::RwLock;

    /// 基于 hickory resolver 的通道。
    #[derive(Clone)]
    pub struct HickoryChannel {
        pub config: DnsChannelConfig,
        resolver: Arc<RwLock<TokioResolver>>,
    }

    impl std::fmt::Debug for HickoryChannel {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("HickoryChannel").field("config", &self.config).finish()
        }
    }

    impl HickoryChannel {
        /// 构建通道（含 hickory resolver）。
        pub fn new(config: DnsChannelConfig) -> Result<Self, CatcherError> {
            let resolver = build_channel_resolver(&config)?;
            Ok(Self {
                config,
                resolver: Arc::new(RwLock::new(resolver)),
            })
        }

        /// 网络变化时重建底层 resolver（重置连接与缓存）。
        pub fn rebuild(&self) {
            if let Ok(new_resolver) = build_channel_resolver(&self.config) {
                *self.resolver.write() = new_resolver;
            }
        }

    }

    impl ChannelQuery for HickoryChannel {
        fn name(&self) -> &str {
            &self.config.name
        }

        fn trust_class(&self) -> DnsTrustClass {
            self.config.trust_class
        }

        fn query<'a>(
            &'a self,
            host: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, String>> + Send + 'a>> {
            Box::pin(async move {
                let resolver = self.resolver.read().clone();
                let lookup = resolver.lookup_ip(host).await.map_err(|e| e.to_string())?;
                let addrs: Vec<SocketAddr> =
                    lookup.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect();
                if addrs.is_empty() {
                    return Err("empty answer".to_string());
                }
                Ok(addrs)
            })
        }

        fn rebuild(&self) {
            HickoryChannel::rebuild(self)
        }
    }

    /// 解析 `ip[:port]`；不带端口时使用协议默认端口。
    fn parse_addr(addr: &str, protocol: DnsProtocol) -> Result<SocketAddr, CatcherError> {
        let default_port = match protocol {
            DnsProtocol::Udp | DnsProtocol::Tcp => 53,
            DnsProtocol::Dot => 853,
            DnsProtocol::Doh => 443,
        };
        if let Ok(sa) = addr.parse::<SocketAddr>() {
            return Ok(sa);
        }
        let ip: IpAddr = addr.parse().map_err(|_| {
            CatcherError::InvalidConfig(format!(
                "dns channel addr '{addr}' must be an IP (optionally with :port)"
            ))
        })?;
        Ok(SocketAddr::new(ip, default_port))
    }

    /// 按协议构建 hickory resolver。
    pub fn build_channel_resolver(ch: &DnsChannelConfig) -> Result<TokioResolver, CatcherError> {
        let socket_addr = parse_addr(&ch.addr, ch.protocol)?;
        let server_name = |what: &str| -> Result<String, CatcherError> {
            ch.server_name.as_deref().map(str::to_string).ok_or_else(|| {
                CatcherError::InvalidConfig(format!(
                    "dns channel '{}' ({what}) requires server_name for TLS validation",
                    ch.name
                ))
            })
        };

        let ns = match ch.protocol {
            DnsProtocol::Udp => NameServerConfig {
                socket_addr,
                protocol: Protocol::Udp,
                tls_dns_name: None,
                trust_negative_responses: false,
                bind_addr: None,
                http_endpoint: None,
            },
            DnsProtocol::Tcp => NameServerConfig {
                socket_addr,
                protocol: Protocol::Tcp,
                tls_dns_name: None,
                trust_negative_responses: false,
                bind_addr: None,
                http_endpoint: None,
            },
            #[cfg(feature = "dns-over-tls")]
            DnsProtocol::Dot => {
                let name = server_name("dot")?;
                NameServerConfig {
                    socket_addr,
                    protocol: Protocol::Tls,
                    tls_dns_name: Some(name.clone()),
                    trust_negative_responses: false,
                    bind_addr: None,
                    http_endpoint: None,
                }
            }
            #[cfg(not(feature = "dns-over-tls"))]
            DnsProtocol::Dot => {
                return Err(CatcherError::InvalidConfig(
                    "dns channel with dot protocol requires the 'dns-over-tls' feature".to_string(),
                ));
            }
            #[cfg(feature = "dns-over-https")]
            DnsProtocol::Doh => {
                let name = server_name("doh")?;
                let host = match socket_addr.port() {
                    443 => name.to_string(),
                    port => format!("{name}:{port}"),
                };
                let endpoint = match &ch.endpoint {
                    Some(url) => url.clone(),
                    None => format!("https://{host}/dns-query"),
                };
                NameServerConfig {
                    socket_addr,
                    protocol: Protocol::Https,
                    tls_dns_name: Some(name),
                    trust_negative_responses: false,
                    bind_addr: None,
                    http_endpoint: Some(endpoint),
                }
            }
            #[cfg(not(feature = "dns-over-https"))]
            DnsProtocol::Doh => {
                return Err(CatcherError::InvalidConfig(
                    "dns channel with doh protocol requires the 'dns-over-https' feature".to_string(),
                ));
            }
        };

        let mut resolver_config = ResolverConfig::new();
        resolver_config.add_name_server(ns);
        let mut opts = ResolverOpts::default();
        // 通道内不重复做负缓存（通道级缓存在上层统一处理）
        opts.negative_max_ttl = Some(Duration::from_secs(0));
        Ok(
            TokioResolver::builder_with_config(resolver_config, TokioConnectionProvider::default())
                .with_options(opts)
                .build(),
        )
    }

    /// 由通道配置构建 router 通道集合；`legacy_nameservers` 非空时
    /// 追加为一个 untrusted UDP 通道（对应传统 `nameservers` 配置）。
    pub fn build_channels_from_config(
        channels: &[DnsChannelConfig],
        legacy_nameservers: &[String],
    ) -> Result<Vec<Arc<dyn ChannelQuery>>, CatcherError> {
        let mut out: Vec<Arc<dyn ChannelQuery>> = Vec::new();
        for ch in channels {
            out.push(Arc::new(HickoryChannel::new(ch.clone())?));
        }
        if !legacy_nameservers.is_empty() {
            out.push(Arc::new(LegacyNameserversChannel::from_addrs(
                legacy_nameservers,
            )?));
        }
        Ok(out)
    }

    /// 传统 `nameservers` 列表 → 一个 untrusted UDP 通道。
    #[derive(Clone)]
    pub struct LegacyNameserversChannel {
        resolver: Arc<RwLock<TokioResolver>>,
    }

    impl LegacyNameserversChannel {
        pub fn from_addrs(addrs: &[String]) -> Result<Self, CatcherError> {
            let mut configs = Vec::new();
            for ns in addrs {
                let sa: SocketAddr = ns.parse().map_err(|_| {
                    CatcherError::InvalidConfig(format!("invalid nameserver '{ns}'"))
                })?;
                configs.push(NameServerConfig {
                    socket_addr: sa,
                    protocol: Protocol::Udp,
                    tls_dns_name: None,
                    trust_negative_responses: false,
                    bind_addr: None,
                    http_endpoint: None,
                });
            }
            let mut resolver_config = ResolverConfig::new();
            for c in configs {
                resolver_config.add_name_server(c);
            }
            let _ = addrs;
            let resolver = TokioResolver::builder_with_config(
                resolver_config,
                TokioConnectionProvider::default(),
            )
            .build();
            Ok(Self {
                resolver: Arc::new(RwLock::new(resolver)),
            })
        }

        pub fn name(&self) -> String {
            "nameservers".to_string()
        }
    }

    impl ChannelQuery for LegacyNameserversChannel {
        fn name(&self) -> &str {
            "nameservers"
        }

        fn trust_class(&self) -> DnsTrustClass {
            DnsTrustClass::Untrusted
        }

        fn query<'a>(
            &'a self,
            host: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, String>> + Send + 'a>> {
            Box::pin(async move {
                let resolver = self.resolver.read().clone();
                let lookup = resolver.lookup_ip(host).await.map_err(|e| e.to_string())?;
                let addrs: Vec<SocketAddr> =
                    lookup.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect();
                if addrs.is_empty() {
                    return Err("empty answer".to_string());
                }
                Ok(addrs)
            })
        }
    }

    impl ChannelRouter {
        /// 由 DnsConfig 构建路由器。channels 与 nameservers 均为空时返回 None
        /// （保持传统系统解析路径）。legacy_nameservers 会追加为一个 untrusted
        /// UDP 通道（名 "nameservers"）。
        pub fn from_config(config: &crate::DnsConfig) -> Result<Option<Self>, CatcherError> {
            if config.channels.is_empty() && config.nameservers.is_empty() {
                return Ok(None);
            }
            let channels = build_channels_from_config(&config.channels, &config.nameservers)?;
            Ok(Some(ChannelRouter::new(
                channels,
                config.rules.clone(),
                config.default_accept,
                config.strategy,
                config.race_timeout_ms,
                config.health.clone(),
            )?))
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    struct Stub {
        name: String,
        trust: DnsTrustClass,
        delay: Duration,
        fail: bool,
    }

    impl Stub {
        fn ok(name: &str, trust: DnsTrustClass, delay_ms: u64) -> Arc<dyn ChannelQuery> {
            Arc::new(Stub { name: name.into(), trust, delay: Duration::from_millis(delay_ms), fail: false })
        }
        fn failing(name: &str, trust: DnsTrustClass) -> Arc<dyn ChannelQuery> {
            Arc::new(Stub { name: name.into(), trust, delay: Duration::from_millis(5), fail: true })
        }
        fn hanging(name: &str, trust: DnsTrustClass, delay_ms: u64) -> Arc<dyn ChannelQuery> {
            Arc::new(Stub { name: name.into(), trust, delay: Duration::from_millis(delay_ms), fail: false })
        }
    }

    impl ChannelQuery for Stub {
        fn name(&self) -> &str {
            &self.name
        }

        fn trust_class(&self) -> DnsTrustClass {
            self.trust
        }

        fn query<'a>(
            &'a self,
            _host: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, String>> + Send + 'a>> {
            Box::pin(async move {
                tokio::time::sleep(self.delay).await;
                if self.fail {
                    return Err(format!("{}: injected failure", self.name));
                }
                Ok(vec![SocketAddr::from(([127, 0, 0, 1], 0))])
            })
        }
    }

    fn build_router(
        channels: Vec<Arc<dyn ChannelQuery>>,
        rules: Vec<DnsRouteRule>,
        accept: DnsAccept,
        strategy: DnsStrategy,
        timeout_ms: u64,
    ) -> ChannelRouter {
        build_router_with_policy(channels, rules, accept, strategy, timeout_ms, DnsHealthPolicy::default())
    }

    fn build_router_with_policy(
        channels: Vec<Arc<dyn ChannelQuery>>,
        rules: Vec<DnsRouteRule>,
        accept: DnsAccept,
        strategy: DnsStrategy,
        timeout_ms: u64,
        health: DnsHealthPolicy,
    ) -> ChannelRouter {
        ChannelRouter::new(channels, rules, accept, strategy, timeout_ms, health).unwrap()
    }

    /// 前 `fail_first_n` 次失败、之后成功的通道（验证冷却到期自动恢复）。
    struct FlakyStub {
        name: String,
        trust: DnsTrustClass,
        fail_first_n: u32,
        delay_ms: u64,
        calls: AtomicU32,
    }

    impl FlakyStub {
        fn new(name: &str, trust: DnsTrustClass, fail_first_n: u32, delay_ms: u64) -> Arc<Self> {
            Arc::new(Self {
                name: name.into(),
                trust,
                fail_first_n,
                delay_ms,
                calls: AtomicU32::new(0),
            })
        }
    }

    impl ChannelQuery for FlakyStub {
        fn name(&self) -> &str {
            &self.name
        }

        fn trust_class(&self) -> DnsTrustClass {
            self.trust
        }

        fn query<'a>(
            &'a self,
            _host: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, String>> + Send + 'a>> {
            Box::pin(async move {
                let n = self.calls.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
                if n < self.fail_first_n {
                    return Err(format!("{}: flaky failure #{n}", self.name));
                }
                Ok(vec![SocketAddr::from(([127, 0, 0, 1], 0))])
            })
        }
    }

    #[tokio::test]
    async fn prefer_trusted_descends_on_trusted_failure() {
        let router = build_router(
            vec![Stub::failing("doh", DnsTrustClass::Trusted), Stub::ok("ndns", DnsTrustClass::Untrusted, 1)],
            vec![],
            DnsAccept::PreferTrusted,
            DnsStrategy::Race,
            500,
        );
        let addrs = router.resolve("example.com").await.unwrap();
        assert_eq!(addrs.len(), 1);
    }

    #[tokio::test]
    async fn trusted_only_is_strict() {
        let router = build_router(
            vec![Stub::failing("doh", DnsTrustClass::Trusted), Stub::ok("ndns", DnsTrustClass::Untrusted, 1)],
            vec![],
            DnsAccept::TrustedOnly,
            DnsStrategy::Race,
            500,
        );
        let err = router.resolve("example.com").await.unwrap_err();
        assert!(matches!(err, CatcherError::DnsError { .. }));
    }

    #[tokio::test]
    async fn race_timeout_descends_to_next_group() {
        let router = build_router(
            vec![
                Stub::hanging("doh", DnsTrustClass::Trusted, 5_000),
                Stub::ok("httpdns", DnsTrustClass::Opportunistic, 5),
            ],
            vec![],
            DnsAccept::PreferTrusted,
            DnsStrategy::Race,
            50,
        );
        let addrs = router.resolve("example.com").await.unwrap();
        assert_eq!(addrs.len(), 1);
    }

    #[tokio::test]
    async fn any_races_all_channels_ignoring_trust_order() {
        let router = build_router(
            vec![Stub::ok("ndns", DnsTrustClass::Untrusted, 30), Stub::ok("doh", DnsTrustClass::Trusted, 1)],
            vec![],
            DnsAccept::Any,
            DnsStrategy::Race,
            500,
        );
        let addrs = router.resolve("example.com").await.unwrap();
        assert_eq!(addrs.len(), 1);
    }

    #[tokio::test]
    async fn fallback_tries_in_order() {
        let router = build_router(
            vec![Stub::failing("a", DnsTrustClass::Trusted), Stub::ok("b", DnsTrustClass::Trusted, 1)],
            vec![],
            DnsAccept::TrustedOnly,
            DnsStrategy::Fallback,
            500,
        );
        router.resolve("example.com").await.unwrap();
    }

    #[tokio::test]
    async fn longest_suffix_rule_wins() {
        let rules = vec![
            DnsRouteRule {
                suffix: "example.com".into(),
                channels: Some(vec!["slow".into()]),
                accept: Some(DnsAccept::Any),
            },
            DnsRouteRule {
                suffix: "corp.example.com".into(),
                channels: Some(vec!["fast".into()]),
                accept: Some(DnsAccept::Any),
            },
        ];
        let router = build_router(
            vec![Stub::ok("slow", DnsTrustClass::Untrusted, 200), Stub::ok("fast", DnsTrustClass::Trusted, 1)],
            rules,
            DnsAccept::PreferTrusted,
            DnsStrategy::Race,
            100,
        );
        // 命中更长后缀 corp.example.com → fast 通道；若误用 slow 通道会超时
        let addrs = router.resolve("a.corp.example.com").await.unwrap();
        assert_eq!(addrs.len(), 1);
    }

    #[tokio::test]
    async fn rule_unknown_channels_fall_back_to_all() {
        let rules = vec![DnsRouteRule {
            suffix: "example.com".into(),
            channels: Some(vec!["ghost".into()]),
            accept: Some(DnsAccept::Any),
        }];
        let router = build_router(
            vec![Stub::ok("ndns", DnsTrustClass::Untrusted, 1)],
            rules,
            DnsAccept::PreferTrusted,
            DnsStrategy::Race,
            500,
        );
        router.resolve("example.com").await.unwrap();
    }


    /// DNS-R5：连续失败达到阈值后通道进入冷却，被降位到阶梯末位，
    /// 健康通道优先；冷却到期后自动恢复。
    #[tokio::test]
    async fn cooling_channel_demoted_then_recovers() {
        // trusted 挂起 5s：race 组级超时 300ms 后计失败并回退 untrusted
        let policy = DnsHealthPolicy { enabled: true, failure_threshold: 2, cooldown_ms: 300 };
        let router = build_router_with_policy(
            vec![
                Stub::hanging("doh", DnsTrustClass::Trusted, 5_000),
                Stub::ok("httpdns", DnsTrustClass::Opportunistic, 5),
                Stub::ok("ndns", DnsTrustClass::Untrusted, 5),
            ],
            vec![],
            DnsAccept::PreferTrusted,
            DnsStrategy::Race,
            300,
            policy.clone(),
        );

        // 前两次解析：trusted 组 race 超时（300ms）→ 回退
        for _ in 0..2 {
            router.resolve("example.com").await.unwrap();
        }
        let stats = router.stats();
        let doh_stat = stats.iter().find(|s| s.name == "doh").unwrap();
        assert!(doh_stat.in_cooldown, "two failures should trigger cooldown");

        // 冷却期内第三次解析不再等 trusted（应远快于 race 超时 300ms）
        let started = std::time::Instant::now();
        router.resolve("example.com").await.unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(280),
            "cooled trusted channel should be demoted to ladder tail",
        );

        // 冷却到期（300ms）后自动恢复优先级
        tokio::time::sleep(Duration::from_millis(320)).await;
        let stats = router.stats();
        let doh_stat = stats.iter().find(|s| s.name == "doh").unwrap();
        assert!(!doh_stat.in_cooldown, "cooldown should expire automatically");
    }

    /// DNS-R5：冷却通道在末位被调用成功后立即恢复（consecutive 清零）。
    #[tokio::test]
    async fn cooldown_channel_recovers_after_success() {
        let policy = DnsHealthPolicy { enabled: true, failure_threshold: 1, cooldown_ms: 200 };
        let flaky = FlakyStub::new("httpdns", DnsTrustClass::Opportunistic, 1, 1);
        let router = ChannelRouter::new(
            vec![flaky.clone(), Stub::ok("ndns", DnsTrustClass::Untrusted, 5)],
            vec![],
            DnsAccept::PreferTrusted,
            DnsStrategy::Race,
            500,
            policy.clone(),
        )
        .unwrap();

        // 第一次：httpdns 失败（flaky）→ ndns 成功，httpdns 进入冷却
        router.resolve("example.com").await.unwrap();
        let stats = router.stats();
        let s = stats.iter().find(|s| s.name == "httpdns").unwrap();
        assert_eq!(s.consecutive_failures, 1);
        assert!(s.in_cooldown);

        // 冷却到期后（200ms）httpdns 恢复成功 → consecutive 清零，退出冷却
        tokio::time::sleep(Duration::from_millis(220)).await;
        router.resolve("example.com").await.unwrap();
        let stats = router.stats();
        let s = stats.iter().find(|s| s.name == "httpdns").unwrap();
        assert_eq!(s.consecutive_failures, 0);
        assert!(!s.in_cooldown);
    }

    /// DNS-R10：stats 暴露成功/失败计数与延迟。
    #[tokio::test]
    async fn stats_expose_success_and_failure_counts() {
        let policy = DnsHealthPolicy { enabled: false, failure_threshold: 10, cooldown_ms: 0 };
        let router = build_router_with_policy(
            vec![Stub::failing("doh", DnsTrustClass::Trusted), Stub::ok("ndns", DnsTrustClass::Untrusted, 1)],
            vec![],
            DnsAccept::PreferTrusted,
            DnsStrategy::Race,
            500,
            policy,
        );
        router.resolve("example.com").await.unwrap();
        let stats = router.stats();
        let doh = stats.iter().find(|s| s.name == "doh").unwrap();
        let ndns = stats.iter().find(|s| s.name == "ndns").unwrap();
        assert_eq!((doh.failures, doh.successes), (1, 0));
        assert_eq!((ndns.successes, ndns.failures), (1, 0));
    }

    /// enabled=false（默认）：健康降位关闭，第二次解析不会因冷却变快，
    /// 两次都经历同样的 race 超时（行为与旧版本一致）。
    #[tokio::test]
    async fn health_disabled_keeps_original_ladder() {
        let policy = DnsHealthPolicy {
            enabled: false,
            failure_threshold: 1,
            cooldown_ms: 60_000,
        };
        let router = build_router_with_policy(
            vec![Stub::hanging("doh", DnsTrustClass::Trusted, 5_000), Stub::ok("ndns", DnsTrustClass::Untrusted, 5)],
            vec![],
            DnsAccept::PreferTrusted,
            DnsStrategy::Race,
            300,
            policy,
        );
        let started = std::time::Instant::now();
        router.resolve("example.com").await.unwrap();
        let first = started.elapsed();
        let started = std::time::Instant::now();
        router.resolve("example.com").await.unwrap();
        let second = started.elapsed();
        assert!(first.as_millis() >= 280 && second.as_millis() >= 280,
            "disabled health must not change ladder: first={:?} second={:?}", first, second);
    }

    /// enabled=true：首次 race 超时后 doh 进入冷却，第二次解析不再等待它。
    #[tokio::test]
    async fn health_enabled_demotes_after_failures() {
        let policy = DnsHealthPolicy {
            enabled: true,
            failure_threshold: 1,
            cooldown_ms: 60_000,
        };
        let router = build_router_with_policy(
            vec![Stub::hanging("doh", DnsTrustClass::Trusted, 5_000), Stub::ok("ndns", DnsTrustClass::Untrusted, 5)],
            vec![],
            DnsAccept::PreferTrusted,
            DnsStrategy::Race,
            300,
            policy,
        );
        let started = std::time::Instant::now();
        router.resolve("example.com").await.unwrap();
        assert!(started.elapsed().as_millis() >= 280, "first resolve hits race timeout");
        let started = std::time::Instant::now();
        router.resolve("example.com").await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(150),
            "cooled doh should be demoted, second resolve must be fast");
    }

    #[test]
    fn duplicate_channel_names_rejected() {
        let channels: Vec<Arc<dyn ChannelQuery>> = vec![
            Stub::ok("a", DnsTrustClass::Trusted, 0),
            Stub::ok("a", DnsTrustClass::Untrusted, 0),
        ];
        assert!(ChannelRouter::new(channels, vec![], DnsAccept::PreferTrusted, DnsStrategy::Race, 100, DnsHealthPolicy::default()).is_err());
    }

    #[cfg(all(feature = "dns-over-tls", feature = "dns-over-https"))]
    #[test]
    fn build_dot_and_doh_channel_resolvers() {
        let dot = DnsChannelConfig {
            name: "dot".into(),
            protocol: DnsProtocol::Dot,
            addr: "1.1.1.1".into(),
            trust_class: DnsTrustClass::Trusted,
            server_name: Some("cloudflare-dns.com".into()),
            endpoint: None,
        };
        let doh = DnsChannelConfig {
            name: "doh".into(),
            protocol: DnsProtocol::Doh,
            addr: "104.16.248.249".into(),
            trust_class: DnsTrustClass::Trusted,
            server_name: Some("cloudflare-dns.com".into()),
            endpoint: Some("https://cloudflare-dns.com/dns-query".into()),
        };
        hickory_channel::build_channel_resolver(&dot).unwrap();
        hickory_channel::build_channel_resolver(&doh).unwrap();

        // DoT/DoH 缺 server_name 应报错（TLS 证书校验需要）
        let bad_dot = DnsChannelConfig { server_name: None, ..dot.clone() };
        assert!(hickory_channel::build_channel_resolver(&bad_dot).is_err());
        let bad_doh = DnsChannelConfig { server_name: None, ..doh };
        assert!(hickory_channel::build_channel_resolver(&bad_doh).is_err());
    }

    #[test]
    fn trusted_only_without_trusted_channels_yields_empty_groups() {
        let router = build_router(vec![Stub::ok("ndns", DnsTrustClass::Untrusted, 1)], vec![], DnsAccept::TrustedOnly, DnsStrategy::Race, 100);
        // trusted-only 但无信任通道：accept_groups 为空 → 报错
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt.block_on(router.resolve("example.com")).unwrap_err();
        assert!(matches!(err, CatcherError::DnsError { .. }));
    }
}
