# DNS 场景需求定义（v0.1 草案）

> 日期：2026-12-13 · 状态：待评审 · 上游文档：[network-reliability-survey.md](network-reliability-survey.md)
>
> 本文档先定义场景与需求，优先级由需求推导（文末），取代 survey 文档第八节中未经需求推导的优先级表。

## 一、定位与约束（产品决策已确认）

1. **catcher 是 infra 库**：部署环境不做取舍——国内/海外/企业网/弱网都要能工作，复杂网络基础环境是本库的立身之本
2. **解析对象是任意第三方域名**：不能假设服务端配合（无 IP 列表下发、无专属 HTTPDNS），必须以通用客户端能力解决问题
3. **HTTPDNS 不绑定云厂商**：定义 provider trait，协议兼容腾讯云/阿里云，端点可自建
4. **可用性优先是出厂默认值，信任是配置项**：通道信任级与域名接受策略全部可配；出厂默认取可用性优先（信任通道失败回退 NDNS，opportunistic），集成方按需改配置

## 二、场景枚举（部署环境 × 运行阶段）

### 2.1 网络环境（可能叠加）

| 编号 | 环境 | DNS 特征 | 主要失效模式 |
|---|---|---|---|
| E1 | 国内家庭/办公宽带 | 运营商 NDNS，劫持/广告插入/污染风险 | F1 劫持、F3 超时、F5 调度偏 |
| E2 | 国内蜂窝 | NDNS 较干净，RTT 波动大 | F3 超时、F5 调度偏 |
| E3 | 海外宽带/蜂窝 | NDNS 相对可信 | F3 偶发、隐私诉求 |
| E4 | 企业网 | PAC/强制代理、内网私有域名、出口审计 | F7 透明代理拦截 DoH、内网域名公共解析必错 |
| E5 | Captive portal（酒店/机场，未认证） | DNS 全被劫持到 portal | F8 所有解析返回 portal IP |
| E6 | VPN 开启 | DNS 走隧道；VPN 断开后残留配置 | F9 环境切换期解析紊乱 |
| E7 | 弱网/高丢包 | NDNS 超时率高 | F3 超时 |
| E8 | 用户中途开关代理 | 系统代理配置运行时变化 | DNS/业务通道配置失效 |

### 2.2 失效模式分类（F 模式）

| 编号 | 模式 | 表现 | 可检测信号 |
|---|---|---|---|
| F1 | 劫持/广告插入 | 返回错误 IP（可达但不是目标） | 跨通道答案不一致；连接后主机名/TLS 校验 |
| F2 | 污染（境外域名假 IP） | 返回保留段/已知污染 IP | 答案黑名单（保留段）、跨通道比对 |
| F3 | 无响应/超时 | NDNS 不回包 | 通道级超时统计 |
| F4 | Servfail/Refused | 明确错误码 | 响应码 |
| F5 | 调度偏 | 真实 IP 但非就近 | 连接层测速/竞速（已有隐式覆盖） |
| F6 | 记录过期 | 服务端切流量后客户端持旧 IP | TTL 遵守 + networkChanged 失效 + 连接失败触发重解析 |
| F7 | 透明代理拦截 | DoH(443) 被 MITM/拦截，UDP 53 反而通 | 通道健康探测（DoH 成功率骤降） |
| F8 | Portal 劫持 | 一切解析返回 portal IP | generate_204 探测 + RFC 8910/8908 信号 |
| F9 | 环境切换紊乱 | 代理开关/VPN 断开瞬间解析路径不一致 | netwatch/OS 事件 + 主动重探测 |

### 2.3 运行阶段（叠加在环境上）

| 阶段 | 要求 |
|---|---|
| 冷启动（进程刚起，缓存空） | 首次解析延迟受控；并发竞速天然覆盖 |
| 稳态 | 缓存命中为主，TTL 到期后台刷新 |
| 网络切换瞬间（Wi-Fi↔蜂窝/代理开关） | 立即失效旧缓存、重探测通道健康、重建连接（已有） |
| 故障恢复 | 通道恢复后自动回归高优先级通道（不再停留在降级通道） |

---

## 三、需求清单

### 功能需求

| 编号 | 需求 | 描述 | 覆盖场景 | 验收标准 |
|---|---|---|---|---|
| DNS-R1 | 多协议解析通道 | 支持 UDP/TCP/DoT/DoH（DoQ 可选 P2）；通道独立配置地址/端口/TLS 参数 | 全部 | 各协议对公共 resolver 解析成功；DoH 走自定义端点成功 |
| DNS-R2 | 多上游并发竞速与回退 | race（并发取最先成功，全败才报错）/ fallback（按序）；race 时对慢通道设截断超时 | E1/E2/E7/E8 | 模拟 NDNS 100% 超时 + DoH 正常：解析成功率不下降、延迟取 DoH 通道 |
| DNS-R3 | 可配置的降级阶梯 | 通道带信任级（trust_class: trusted/opportunistic/untrusted），阶梯由信任级排序生成（出厂默认：DoH/DoT → HTTPDNS → NDNS UDP → stale 缓存）；阶梯末端强制保留 stale 缓存兜底，任何配置不得导致全断 | 全部（底线需求） | 修改信任级配置后阶梯顺序生效；逐个禁用通道（含 DoH 被墙），解析始终有出路；移除末端兜底的配置被拒绝 |
| DNS-R4 | 按域名/后缀的策略与信任路由 | 规则表：域名后缀 → 通道选择 + 接受策略。接受策略三档：`trusted-only`（信任通道失败即失败，即 strict）/ `prefer-trusted`（信任通道优先、失败回退任意通道，即 opportunistic，默认）/ `any`（无信任要求，如内网域直走 NDNS） | E4/E6 | 内网域配 any+NDNS 不经公共 DoH；关键域配 trusted-only：模拟信任通道全挂，前者可用、后者报错；默认域 prefer-trusted 生效 |
| DNS-R5 | 通道健康探测与动态摘除 | 每通道滚动成功率/延迟；低于阈值降权或摘除，恢复后自动回归 | E1/E3/E7 | 注入某通道持续超时：N 秒内不再优先该通道；恢复后 M 秒内回归 |
| DNS-R6 | HTTPDNS provider trait | trait 抽象（请求/响应/签名/缓存语义），内置腾讯云/阿里云协议实现，端点可自建；失败按普通通道参与降级 | 全部（用户决策 3） | 协议兼容用例通过；端点不可达时按 R3 降级不影响整体 |
| DNS-R7 | 劫持/污染检测 | 跨通道答案一致性比对（抽样）+ 保留段/黑名单启发式；对可疑结果可选做一次 TCP/TLS 探测连接并缓存结论（配置项 `probe_suspicious`，默认关，见决策记录 Q4） | E1/E5 | 注入劫持通道（答错 IP）：检测到并降权，最终解析仍可用 |
| DNS-R8 | Captive portal 检测 | generate_204 探测 + RFC 8910/8908 信号读取；识别 portal 后暂停重试风暴、暴露状态 API | E5 | 模拟 portal 环境：识别成功、解析降级策略生效、认证恢复后自动回归 |
| DNS-R9 | 缓存策略完善 | 正/负缓存、TTL 宽限（已有）；网络变化/代理开关失效策略明确化；可选缓存持久化（P2） | 全部 | networkChanged 后旧 IP 不复用；负缓存防打爆 |
| DNS-R10 | 可观测性 | 通道级 metrics（成功率/延迟/降级事件）；决策日志（哪个通道、为何） | infra 定位刚需 | metrics 可查；日志可回放定位降级原因 |

### 信任模型配置示例（R3/R4 的目标形态）

```toml
# 通道定义：每个通道声明信任级
[[channel]]
name = "doh-main"
protocol = "doh"
addr = "https://dns.example.com/dns-query"
trust_class = "trusted"          # trusted / opportunistic / untrusted

[[channel]]
name = "ndns"
protocol = "udp"
addr = "system"                  # 系统 NDNS
trust_class = "untrusted"

# 阶梯：由 trust_class 排序派生，也可显式覆盖；末端 stale-cache 强制保留
ladder = ["trusted", "opportunistic", "untrusted", "stale-cache"]

# 域名策略
[[rule]]
suffix = "corp.example.com"      # 内网域：无信任要求，直走 NDNS
channels = ["ndns"]
accept = "any"

[[rule]]
suffix = "payments.example.com"  # 关键业务域：只接受信任通道
accept = "trusted-only"

# 未命中规则的默认策略（出厂默认，即可用性优先）
default_accept = "prefer-trusted"
```

### 非功能需求

| 编号 | 需求 | 描述 |
|---|---|---|
| DNS-N1 | 零配置可用 | 默认配置 = NDNS + 公共 DoH 候选（opportunistic），不配任何东西即可获得加密通道收益 |
| DNS-N2 | 解析延迟预算 | 稳态缓存命中 < 1ms；冷解析 race 总超时可配（默认如 800ms），到点取已到达的最优结果或回退 |
| DNS-N3 | 环境只读 | 库永不修改系统 DNS/代理设置；只探测、只适配 |
| DNS-N4 | 资源占用 | 无解析流量时零后台流量（探测间隔可关） |
| DNS-N5 | 可解释性 | 每次解析可回答：用了哪个通道、为什么（命中规则/降级原因） |

### 明确不做（本阶段）

- trusted-only（strict）作为**出厂默认**：默认仍为 prefer-trusted（可用性优先）；strict 是配置能力（DNS-R4），不做默认值
- DNSSEC 校验（生态与性能成本，观察）
- ODoH（代理匿名解析，无场景压力）
- 自建 DoH 服务器（hickory-server 能做，非库职责）

---

## 四、由需求推导的优先级

| 优先级 | 需求 | 理由 | 方案依据（survey） |
|---|---|---|---|
| P0 | DNS-R1 多协议通道（UDP/DoT/DoH 先行，DoQ 后置） | R3 降级阶梯与一切策略的载体；hickory 开箱即得 | survey §1.2 hickory |
| P0 | DNS-R2 race/fallback + DNS-R3 可配置阶梯 | 信任模型是配置项（出厂默认=可用性优先）；阶梯与域名策略是所有场景的载体 | dnsproxy 并行查询语义 |
| P0 | DNS-R4 域名路由规则 | infra 库必然遇到内网域名（E4），缺它 DoH 会破坏用户环境 | mosdns 分流 + Firefox TRR 语义 |
| P1 | DNS-R5 通道健康探测（已实现） | 降级阶梯的自动化前提；无它降级靠全局超时，慢。实现说明：**降位默认关闭**（health.enabled=false，保持既有解析顺序，统计仍记录），显式开启才生效；race 组级超时计入连续失败 | dnsproxy/SmartDNS |
| P1 | DNS-R8 captive portal 检测 | E5 场景没有它重试风暴不可控；改动小 | RFC 8910/8908 |
| P1 | DNS-R10 可观测性 | infra 定位（用户决策 1）排障刚需 | — |
| P2 | DNS-R6 HTTPDNS provider trait | 用户决策 3 已定（协议兼容可自建）；DoH 通道成熟后再加，避免两条新链路同时上 | 阿里云 C SDK 协议 |
| P2 | DNS-R7 劫持/污染检测 | 有价值但复杂（需连接层验证配合），先靠 R5 的通道统计兜底 | SmartDNS 测速思路 |
| P2 | DNS-R9 缓存持久化 | 冷启动收益，设备重启场景 | — |

### 与 survey 第八节差异说明

survey 中 P0「HTTPDNS provider trait」降为 P2：任意第三方域名（用户决策 2）场景下 HTTPDNS 覆盖有限，且 DoH 通道（P0）已提供加密可达性；HTTPDNS 的核心价值（国内 NDNS 劫持）先由 DoH + 降级阶梯兜底，trait 随后补上。netwatch 自动感知、captive portal 维持 P1 不变。

---

## 五、决策记录（2026-12-13，已确认）

| 问题 | 决策 | 影响 |
|---|---|---|
| DoQ 是否进 P0 | **放 P2** | P0 通道矩阵 = UDP/TCP/DoT/DoH；hickory `quic` feature 到 P2 再开 |
| 域名路由规则配置来源 | **先本地配置，trait 留下发 hook** | R4 只做配置解析引擎；远端下发协议（含签名）P2 另议，格式不冻结 |
| IoT 是否一等公民 | **二等** | 资源预算不设硬指标；移动/桌面为主，IoT 以可编译可跑为界；预算类需求等真实设备案例再收紧 |
| 劫持检测的连接层验证 | **折中** | 默认只做跨通道答案比对 + 保留段/黑名单启发式；对可疑结果的 TCP/TLS 探测做成配置项（默认关），触发一次并缓存结果 |

P0 范围据此冻结：R1（UDP/TCP/DoT/DoH）+ R2（race/fallback）+ R3（可配置阶梯）+ R4（本地规则 + hook）。
