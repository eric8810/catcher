# 设备网络访问可靠性：参考项目全景调研

> 调研日期：2026-12-13 · 范围：VPN、代理、DoH/DoT/DoQ、HTTPDNS、连接建立与迁移、网络状态感知、故障注入
> 视角：面向 catcher（Rust 多端网络库，napi / uniffi / dart FFI，运行在移动与桌面设备上）

---

## 0. catcher 现状基线（调研对照起点）

| 能力 | catcher 现状 |
|---|---|
| 应用层容错 | 重试（退避/抖动）、熔断器、多端点竞速、优先级队列、自适应超时 ✅ |
| DNS | 本地缓存 + 自定义 nameservers + TTL 过期宽限（stale-while-revalidate） |
| 代理 | socks5（按 socks5h 处理）/ HTTP 代理 + 认证；三平台系统代理探测 + networkChanged() 手动重建 |
| 传输 | HTTP/1.1、H2（reqwest/hyper）、WS（yawc + rustls）、msgpack、SSE |
| 缺口 | DoH/DoT/DoQ、HTTPDNS、PAC、代理健康检查、captive portal、OS 网络事件自动感知、h3/连接迁移 |

---

## 一、DNS 解析可靠性

**设备侧痛点**：Local DNS 劫持/污染（运营商）、解析失败率高、跨网调度不准（解析出非就近 CDN IP）、TTL 被无视、NDNS 自身故障。

### 1.1 协议与 RFC

| RFC | 内容 | 要点 |
|---|---|---|
| RFC 8484 | DoH | 走 443/HTTPS，与业务流量同通道，最难被劫持 |
| RFC 7858 | DoT | 853/TLS，独立端口易被掐 |
| RFC 9250 | DoQ | QUIC 上的 DNS，低延迟 + 加密 |
| RFC 9460 | SVCB/HTTPS 记录 | 按记录发现 h3/ALPN/ECH，客户端可提前知道域名支持 HTTP/3 |
| RFC 9462 | DDR | 发现网络指定的 DoH 服务器（Discovery of Designated Resolvers） |

Firefox 的 TRR mode 语义值得照抄：**mode 2（opportunistic，DoH 失败回退 Local DNS）vs mode 3（strict，DoH 失败即失败）**。设备端默认 opportunistic，敏感域名可按域名表升级 strict。

### 1.2 参考项目

| 项目 | 语言 | 机制 | 对 catcher 的价值 |
|---|---|---|---|
| [hickory-dns](https://github.com/hickory-dns/hickory-dns)（原 trust-dns） | Rust | resolver 支持 DoT（`tls`）、DoH（`https-rustls`/`https-aws-lc-rs`）、DoQ（`quic`）、DoH3（`h3`）feature；Envoy 也用它做 DNS 扩展 | **直接集成首选**。catcher 的 DnsConfig 加 protocol 字段（udp/tcp/dot/doh/doq）即可 |
| [AdGuard dnsproxy](https://github.com/AdguardTeam/dnsproxy) | Go | 多上游**并行查询**（race）、fallback、DNSCrypt、ODoH | 多上游并发竞速 + 首个可用结果返回的语义参考 |
| [SmartDNS](https://github.com/pymumu/smartdns) | C | 多上游查询后**对返回 IP 测速择优**（ping/TCP 测速）、域名分组、双栈优选 | 解析结果测速是设备端就近调度的关键；catcher 可在竞速建连时隐式实现同等效果 |
| [mosdns](https://github.com/IrineSistiances/mosdns) | Go | 插件化 DNS 路由/分流 | 分流策略参考（国内域名走 HTTPDNS、国外走 DoH） |
| [阿里云 HTTPDNS C SDK](https://github.com/aliyun/alibabacloud-httpdns-c-sdk) | C | HTTP(S) 协议解析、防劫持、精准调度、预取缓存；官方多端 SDK | HTTPDNS provider 协议参考 |
| [腾讯云 HTTPDNS](https://cloud.tencent.com/product/httpdns) / [智营防劫持 SDK 镜像](https://github.com/binIoter/httpdns-android-sdk) | Java/Kotlin | HTTP 解析 + 加密鉴权 + 缓存策略 | HTTPDNS 是国内设备端绕劫持的事实标准 |

**落地形态建议**（catcher DnsConfig v2）：

- `upstreams`: 数组，每项 `{ protocol, addr, priority }`
- 解析策略：`race`（并发全部上游取最先成功，对最慢上游设超时）/ `fallback`（顺序）/ `strict-doh`
- `providers`: HTTPDNS provider trait（腾讯云/阿里云/自定义 endpoint）
- 结果后处理：按域名缓存 + TTL 宽限（已有）+ 可选 IP 测速

---

## 二、代理层

**设备侧痛点**：企业网 PAC、代理需要认证、代理本身不可达、多代理容灾。

| 项目 | 语言 | 机制 | 对 catcher 的价值 |
|---|---|---|---|
| [pacparser](https://github.com/manugarg/pacparser) | C | PAC 文件解析事实标准（Chromium 系出身），JS 引擎执行 FindProxyForURL | PAC 支持的成熟实现；代价是嵌入一个 JS 引擎 |
| [rama-pac](https://docs.rs/rama-pac) | Rust | 纯 Rust PAC 执行器 | Rust 侧可选实现 |
| [sysproxy-rs](https://github.com/zzzgydi/sysproxy-rs) | Rust | Windows/macOS/Linux(gsettings/kconfig) 系统代理读写 | catcher 已做探测，方向一致；读写能力是桌面客户端才需要 |
| [sing-box urltest](https://sing-box.sagernet.org/configuration/outbound/urltest/) | Go | 出站组健康检查：测试 URL、interval、tolerance（容忍抖动防频繁切换）、interruptExistingConnections | **代理健康检查语义的最好参考** |
| mihomo（clash.meta）proxy-group | Go | `url-test` / `fallback` / `load-balance` 三种组策略 | 三种代理组策略的完整语义 |
| [hev-socks5-tunnel](https://github.com/heiher/hev-socks5-tunnel) / [xjasonlyu/tun2socks](https://github.com/xjasonlyu/tun2socks) | C/Go | tun2socks：设备级 VPN 场景把全部流量导入 SOCKS5 | catcher 若以独立隧道进程部署的参考 |

**落地建议**：catcher 的 ProxyConfig v2 加

- `health_check: { url, interval, timeout, tolerance }`，多代理时自动摘除不可达代理（url-test 语义）
- `strategy: url-test / fallback / first`
- PAC 支持放 P3（企业网场景，依赖 JS 引擎，收益看目标客户）

---

## 三、VPN / 隧道

设备端 catcher 大概率与 VPN 共存（用户开着 VPN 时 App 也在跑），关注点不是做 VPN，而是共存与感知。

| 项目/机制 | 说明 | 对 catcher 的价值 |
|---|---|---|---|
| [netwatch](https://crates.io/crates/netwatch)（n0 团队，iroh 同款） | Rust 跨平台监听网卡与路由变化（netlink/NWPathMonitor 封装） | **直接集成首选**：把 networkChanged() 从应用层手动调升级为 OS 事件自动触发 |
| [iroh](https://github.com/n0-computer/iroh) | Rust | 接口/路由变化自动重连、QUIC multipath draft 多路径、hole punch 失败回退 relay | 设备端链路变化自动恢复的完整工程范例 |
| [boringtun](https://github.com/cloudflare/boringtun) | Rust | Cloudflare 的 WireGuard 实现 | 若产品要做 VPN/隧道能力 |
| VPN 检测 | — | iOS：getifaddrs 扫 utun/ipsec 接口；Android：NetworkCapabilities 含 TRANSPORT_VPN；Windows：适配器类型 | 探测到 VPN 时提供策略开关：跳过系统代理探测 / 关闭 IP 测速 / 收敛重试 |

---

## 四、连接建立与传输迁移

| 机制 | 参考 | 现状与价值 |
|---|---|---|---|
| Happy Eyeballs v2（RFC 8305） | hyper-util `HttpConnector::set_happy_eyeballs_timeout`（reqwest 底层已内置，[hyper issue #2450](https://github.com/hyperium/hyper/issues/2450) 讨论了 v2 语义）；独立 crate [happy-eyeballs](https://docs.rs/happy-eyeballs)（TcpStream::connect 替代品） | catcher-http 走 reqwest 即已获得双栈竞速；注意 connect timeout 会均分到多个 IP，自定义 timeout 时需考虑 |
| QUIC 连接迁移 | Cronet [ConnectionMigrationOptions](https://developer.android.com/develop/connectivity/cronet/reference/org/chromium/net/ConnectionMigrationOptions)（Android 官方：Wi-Fi↔蜂窝切换连接不断，迁移 OkHttp→Cronet 的应用网络错误率降约 50%）；quinn 支持被动迁移（NAT rebinding），主动迁移 API 有限；iroh 在 QUIC 栈内实现 multipath draft | catcher 若上 h3/QUIC，迁移是设备端最大收益点；短期用网络变化即重建（已有）+ 0-RTT resumption 缩短重连 |
| MPTCP（RFC 8684） | Linux 内核 5.6+ 原生支持，应用侧 IPPROTO_MPTCP；Apple（Siri）在用 | 生态早期，P3 观望 |
| 连接预热 | Chrome preconnect、OkHttp 连接池、gRPC keepalive | catcher 可加 prewarm(endpoints) API：建连+TLS 握手入池，业务零感知 |
| TLS 会话复用 / 0-RTT | rustls session resumption；QUIC 0-RTT | rustls 默认带会话复用；0-RTT 有重放风险，只用于幂等请求 |

---

## 五、网络状态感知

| 机制 | 参考 | 价值 |
|---|---|---|---|
| 接口/路由监听 | [netwatch](https://crates.io/crates/netwatch)（跨平台）；底层 [netlink-packet-route](https://github.com/rust-netlink/netlink-packet-route) | catcher 自动感知的第一优先级 |
| OS 原语 | iOS `NWPathMonitor`（含 isExpensive/Constrained 弱网标记）、Android `ConnectivityManager.NetworkCallback`、Windows NetworkListManager | uniffi 层把它们映射到 networkChanged()；建议写进 SDK 接入手册 |
| Captive portal | 探测 generate_204（Android/Chrome 惯例：期望 204，收到 302/200 即 portal）；RFC 8910（DHCP/RA 下发 portal URI）+ RFC 8908（portal API） | 加 `probe_captive_portal()` 原语：识别 portal 后暂停重试风暴、提示用户认证，避免无意义重试打满退避 |
| 弱网量化 | iOS isExpensive（计费网络）/isConstrained（低数据模式）；RTT P90 趋势 | catcher 已有自适应超时（P90 驱动），方向一致 |

---

## 六、服务端配合的容灾（微信 Mars STN 模式）

国内设备端网络可靠性的标杆是[腾讯 Mars](https://github.com/Tencent/mars) 的 STN 模块（微信信令网络组件）：

- **双通道**：长连接（高实时）+ 短连接（普通请求），上层业务无感
- **host 容灾**：服务端下发多 host/多 IP/多 Port 列表，客户端按失败计数动态切换；官方数据：部分服务器出灾时 15 分钟内 95%+ 用户切到可用服务器
- **DNS**：HTTPDNS 类新 DNS + 本地缓存 + 备 IP 直连
- **智能重连**：前后台切换、网络变化立即重连

对 catcher：多端点竞速已有，缺的是**服务端下发候选端点配置**的格式约定（端点 + 权重 + 探测 URL + TTL）。这是零网络成本、纯应用层的容灾增强。

---

## 七、故障注入与验证

| 工具 | 用途 |
|---|---|
| [toxiproxy](https://github.com/Shopify/toxiproxy)（Shopify） | TCP 代理注入超时/断连/带宽限制/数据篡改，验证无单点故障；catcher 的集成测试可直接挂它 |
| tc/netem | Linux 内核级延迟/丢包/乱序 |
| fail-rs | Rust 代码内故障点（概率性失败注入） |
| catcher-ws `lifecycle-test-hooks` | 已有自研受控故障注入（受控 Sink 暂停），同类思路 ✅ |

建议：catcher-http 的 421/竞速/重试矩阵加一组 toxiproxy 场景测试（连接被掐断在 SYN/TLS 握手/发送后三种时刻）。

---
## 八、落地建议（按 ROI 排序）

| 优先级 | 事项 | 依赖 | 工作量 |
|---|---|---|---|
| P0 | DNS 通道升级：集成 hickory-resolver，DnsConfig 支持 DoT/DoH/DoQ + 多上游 race/fallback 策略 + strict/opportunistic 语义 | hickory-resolver（features: tls/https-rustls/quic/h3） | 中 |
| P0 | HTTPDNS provider trait（腾讯云/阿里云协议 + 自定义 endpoint），配置预取 + 缓存 | 自研，协议公开 | 中 |
| P1 | netwatch 接入：接口/路由变化自动触发 networkChanged（保留手动 API） | netwatch | 小 |
| P1 | captive portal 检测原语：generate_204 + RFC 8910/8908 | 自研 | 小 |
| P2 | 代理健康检查 + fallback/url-test 组语义 | 自研（复用现有竞速/探测） | 中 |
| P2 | 服务端下发端点候选列表（端点+权重+探测 URL+TTL） | 自研 | 小 |
| P2 | 端点 outlier detection：按错误率逐出（Envoy outlier detection 语义） | 自研 | 中 |
| P3 | PAC 支持（rama-pac） | rama-pac | 中 |
| P3 | h3/HTTP3 + QUIC 连接迁移 | reqwest h3 未稳定 / quinn | 大 |
| P3 | MPTCP | 内核/生态 | 观望 |

---

## 九、风险与边界

- **HTTPDNS 依赖服务**：腾讯云/阿里云 HTTPDNS 是付费云服务；自有设备可自建同协议 endpoint。HTTPDNS 本身也可能被劫持，需 HTTPS + 请求签名
- **strict DoH 的可用性风险**：DoH 服务器不可达时网络全断；设备端默认 opportunistic
- **VPN 共存**：VPN 全局代理下，系统代理/IP 测速结果失真；探测到 VPN 时建议收敛策略
- **企业 PAC**：FindProxyForURL 可包含任意 JS，纯 Rust 实现覆盖不全，pacparser 才是全兼容
- **iOS 后台限制**：长连接与网络监听受后台运行约束，SDK 接入文档需覆盖

---

## 附：引用链接

- hickory-dns: https://github.com/hickory-dns/hickory-dns
- dnsproxy: https://github.com/AdguardTeam/dnsproxy
- SmartDNS: https://github.com/pymumu/smartdns
- 阿里云 HTTPDNS C SDK: https://github.com/aliyun/alibabacloud-httpdns-c-sdk
- 腾讯云 HTTPDNS: https://cloud.tencent.com/product/httpdns
- pacparser: https://github.com/manugarg/pacparser
- sysproxy-rs: https://github.com/zzzgydi/sysproxy-rs
- sing-box urltest: https://sing-box.sagernet.org/configuration/outbound/urltest/
- hev-socks5-tunnel: https://github.com/heiher/hev-socks5-tunnel
- netwatch: https://crates.io/crates/netwatch
- iroh: https://github.com/n0-computer/iroh
- Mars: https://github.com/Tencent/mars
- toxiproxy: https://github.com/Shopify/toxiproxy
- Cronet ConnectionMigrationOptions: https://developer.android.com/develop/connectivity/cronet/reference/org/chromium/net/ConnectionMigrationOptions
- hyper-util HttpConnector: https://docs.rs/hyper-util/latest/hyper_util/client/legacy/connect/struct.HttpConnector.html
- RFC 8305 / 8484 / 9250 / 9460 / 9462 / 8910 / 8908 / 8684
