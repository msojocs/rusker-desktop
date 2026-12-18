# 容器代理：动态控制与分流方案取舍

> 状态：设计讨论。其中**按域名分流已按路径 B 以 eBPF 实现**，并参照 Proxifier 支持多代理服务器与按容器名/端口的规则（容器代理页面），见第 7 节与 [settings.md 的“容器透明代理”](settings.md#容器透明代理ebpf实验性)；其余方案尚未实施。本文记录在 v0.2.5「统一注入容器代理 + DooD 注入」之后，对后续演进方向的调研与取舍，供决策时参考。设置页中以环境变量注入的“容器代理”已移除，容器代理统一由 eBPF 透明代理（容器代理页面）提供；下文第 1–6 节对环境变量注入的描述仅作历史记录。

## 1. 现状与局限

v0.2.5 的容器代理通过**创建时改写请求**实现：

- Windows 入口 `\\.\pipe\rusker_engine` 转发 `POST /containers/create` 时，把容器代理合并进 `Env`（`HTTP_PROXY` / `HTTPS_PROXY` / `NO_PROXY` 及小写）。
- DooD：挂载 `/var/run/docker.sock` 的容器被改挂到 `/run/rusker/docker-proxy.sock`（常驻 forwarder → 会话中继 → Windows 改写器），其创建的子容器同样注入。

已知局限：

| 局限 | 原因 |
|---|---|
| 只在创建时生效，运行中无法开关 | 环境变量在进程启动时固定，Docker 不支持修改运行中容器的 `Env` |
| 只对读取代理环境变量的程序生效 | 本质是“建议”而非强制 |
| 代理地址为 `127.0.0.1` 时容器内不可达 | 容器内回环指容器自身，需改用局域网 IP 等可达地址 |
| WSL 内直连 Unix socket 创建的容器不注入 | `/var/run/docker.sock`、`/mnt/wsl/rusker/docker.sock` 由 dockerd 直接监听，不经过 Windows 改写器 |
| 不能按容器单独关闭 | 仅能在请求中显式把 6 个代理变量都设为空来绕过（`merge_env` 按变量名逐个保留） |

WSL 直连问题的修复方向（未实施）：dockerd 改为只监听私有路径（如 `/run/rusker/dockerd.sock`），`/var/run/docker.sock` 与 `/mnt/wsl/rusker/docker.sock` 改由常驻 forwarder 持有并统一经过 Windows 改写器；`--docker-api` helper 改连私有路径以免回环。代价是 WSL 内所有 Docker 调用多一次 WSL→Windows→WSL 往返。

## 2. 目标一：按容器动态控制是否走代理

### 方案 1：创建时 label 控制

- `inject_container_proxy` 读取 `Labels`，如 `dev.rusker.proxy=off|on` 决定是否注入；可配全局默认值与按镜像名的例外列表。
- DooD 继承：forwarder 通过 `SO_PEERCRED` 拿到对端 pid，经 `/proc/<pid>/cgroup` 反查来源容器，父容器 `off` 则子容器默认 `off`。
- 优点：改动小。缺点：仍只在创建时生效。

### 方案 2：注入固定中继地址，运行时切换（推荐优先实现）

- 所有容器注入同一个 VM 内中继，如 `http://proxy.rusker.internal:3128`，创建时通过 `ExtraHosts` 写入 `proxy.rusker.internal:host-gateway`（思路同 Docker Desktop 的 `http.docker.internal:3128`）。
- 中继按**来源容器 IP**（Docker API / events 维护 IP→容器 映射）查策略：走上游代理或直连。UI 开关立即生效，无需重建容器。
- 出口复用现有 Engine relay（`engine_proxy` + `http_proxy.rs`：VM→Windows→上游或直连，`NO_PROXY` 在 Windows 侧处理），因此**上游代理可继续使用 `127.0.0.1`**。
- 保留域名（客户端发 `CONNECT host:port`），Clash 等上游的域名规则照常生效。
- 局限：只对读取代理环境变量的程序生效。

### 方案 3：透明代理（iptables / TPROXY）

- VM 内按容器 IP 把流量重定向到中继，规则增删即开关；不读环境变量的程序也被代理。
- 代价：HTTPS 需靠 SNI 或上游透明代理支持；DNS/UDP 另行处理；与 Docker 的 nat/filter 规则共存；依赖内核模块。

### 方案 4：eBPF cgroup connect 钩子

每个容器有独立 cgroup。把程序挂到 `cgroup/connect4`、`cgroup/connect6`：

1. 在 BPF map 中查该 cgroup 是否需要代理；
2. 需要则把目标地址改写为中继地址，并用 `sockops` 记录“客户端源地址:端口 → 原始目标”；
3. 中继据此取回原始目标，向上游发 `CONNECT 原始IP:端口`；
4. 开关 = 更新 map 一项，运行中立即生效，且只影响新连接。

环境核查（开发机 WSL2 内核 `6.18.58.1-microsoft-standard-WSL2`）：cgroup v2，`CONFIG_CGROUP_BPF=y`、`CONFIG_BPF_SYSCALL=y`、`CONFIG_BPF_JIT=y`、`CONFIG_DEBUG_INFO_BTF=y`（`/sys/kernel/btf/vmlinux` 存在，可用 CO-RE）。

难点：

- **丢失域名**：connect 时 DNS 已解析完，上游只收到 IP，基于域名的分流规则失效；补救需嗅探 SNI/Host 或 fake-ip。
- **UDP/QUIC**：拦截本身可行：UDP `connect()` 同样触发 `connect4/6`，未连接套接字的每个数据报触发 `sendmsg4/6`，`recvmsg4/6` 负责把回包来源还原为原始目标（Cilium socket-LB 即如此）。难点在拦截之后：
  - 同一 UDP 套接字可发往多个目标，中继仅凭来源无法区分原始目标，需为每个目标分配中继端口或封装原始目标；
  - 回包方向需维护反向映射，且 UDP 无连接关闭，只能靠超时回收；
  - 上游协议：HTTP CONNECT 只承载 TCP，需 SOCKS5 UDP ASSOCIATE（或少见的 CONNECT-UDP / RFC 9298），VM→Windows 的多路复用通道也要增加数据报帧。
  - 因此初期取舍为在 `sendmsg4/6` 中拦截 UDP 443，迫使 QUIC 回退 TCP。
- **构建发布**：helper 当前零依赖静态 musl；引入 `aya`（BPF 侧需 nightly + `bpf-linker`）或 libbpf 预编译 `.o`，构建明显变重。
- **兜底**：挂载点、map 生命周期、helper 重启后的状态恢复；加载失败必须回退到环境变量注入，不能断网。
- **cgroup 与容器的对应**：需从 Docker events 拿容器 ID 并定位 `docker-<id>.scope`，不同 cgroup driver 路径不同。

### 对比

| | 环境变量注入（现状/方案 1） | 中继（方案 2） | iptables 透明（方案 3） | eBPF connect（方案 4） |
|---|---|---|---|---|
| 运行中切换 | ❌ | ✅ | ✅ | ✅ |
| 不读环境变量的程序 | ❌ | ❌ | ✅ | ✅ |
| 容器识别 | 不需要 | 来源 IP | 来源 IP | cgroup（最准，换 IP / host 网络都可） |
| 与 Docker 网络规则冲突 | 无 | 无 | 有（nat/conntrack） | 基本无（socket 层） |
| 上游拿到域名 | ✅ | ✅ | ⚠️ 需嗅探 | ❌ 仅 IP |
| 成本 | 低 | 中 | 高 | 高 |

## 3. 目标二：按域名分流（不区分容器）

网络层只有 IP，域名只出现在三处：DNS 查询；HTTP 代理请求目标（`CONNECT host:port` / 绝对 URL）；流量首部明文（TLS SNI、HTTP Host）。**不存在完美方案**，业界最接近的是 mihomo / sing-box TUN 模式的组合：**fake-ip DNS + 透明引流 + SNI 嗅探兜底**。

```text
容器 DNS 查询 example.com
  → VM 内 fake DNS 返回 198.18.0.42，记录 198.18.0.42 ↔ example.com
容器 connect(198.18.0.42:443)
  → 透明引流（eBPF connect4 仅改写 198.18/15，或对该网段 iptables 重定向）
  → 中继按 IP 反查 example.com
  → 按域名规则：直连，或向上游 CONNECT example.com:443
```

- 在 `daemon.json` 的 `dns` 中指向 fake DNS，默认 bridge 与自定义网络（内嵌 DNS 127.0.0.11 会转发给它）都会生效。
- 域名全程保留，上游 Clash 的域名规则可直接复用；规则修改对新连接立即生效。

无法消除的边界：

| 情况 | 后果 | 补救 |
|---|---|---|
| 程序自带 DoH/DoT 或写死 IP | 绕过 fake DNS | 对 80/443 嗅探 SNI/Host，其余按 IP/GEOIP 规则 |
| TLS ECH | 嗅探不到 SNI | 只能退回 IP 规则（ECH 正在普及） |
| 服务端先发数据的协议（SSH、SMTP）直连 IP | 无域名信息 | 只能按 IP 规则 |
| QUIC/HTTP3、UDP | HTTP CONNECT 无法承载 | 拦截 UDP 443 回退 TCP，或上游 SOCKS5 UDP |
| 程序长期缓存 fake IP | 中继重启后映射丢失 | 映射持久化、较长 TTL |
| 需要真实 IP 的场景 | 得到 198.18.x.x | 为这些域名配置 fake-ip 例外 |

落地路径：

- **A. 零开发验证**：Windows 上 Clash/mihomo 开 TUN + DNS 劫持 + fake-ip。WSL2 NAT 模式流量经 Windows 路由，理论上会被 TUN 接管。需实测：WSL `dnsTunneling`、mirrored 网络模式、Docker DNS 配置都可能使 DNS 劫持失效；且会接管整机流量。
- **B. Rusker 内实现（仅 Docker）**：helper 内置 fake DNS 并经 `daemon.json` 下发；eBPF 或 iptables 把 fake 网段引到中继；中继反查域名后交 Windows 侧（扩展 `http_proxy.rs` 为“域名规则 → 直连/代理”）；SNI/Host 嗅探与 UDP 443 拦截兜底。

若程序都读取代理环境变量，现状（注入 + 上游 Clash 域名规则）已经是“按域名”的效果，缺的只是对不读环境变量程序的覆盖。

## 4. 目标三：指定容器全部流量走代理（不区分域名）

不关心域名，就免去了 fake-ip / SNI 等复杂度。**推荐：VM 内按来源策略路由 + TUN。**

```text
容器(172.18.0.5) ─veth→ br-xxx / docker0
   │ mangle PREROUTING：src ∈ ipset rusker_proxied 且为新连接
   │   → 打 fwmark（CONNMARK 保存到连接）
   ▼
ip rule fwmark → 独立路由表 → 默认路由 tun0
   ▼
tun2socks（VM 内，MIT）→ Engine relay 127.0.0.1:23128
   → named pipe → Windows → 用户代理（可为 127.0.0.1:7890）
```

- **动态开关**：`ipset add/del rusker_proxied <容器IP>`，立即生效。
- **只影响新连接**：靠 conntrack 标记，开关不打断已建立的连接。
- **全部 TCP**：不依赖环境变量。
- **排除**：容器间、容器到宿主、私有网段（10/8、172.16/12、192.168/16 等）不进 TUN。
- **IP 变化**：监听 Docker events，按容器 ID 维护“容器 → 当前 IP”并同步 ipset；开关状态按容器 ID / 名称 / label 持久化。

与 eBPF 对比：

| | 策略路由 + TUN | eBPF connect4 |
|---|---|---|
| 容器识别 | 来源 IP（随 events 同步） | cgroup（最准） |
| TCP | ✅ | ✅ |
| UDP / DNS | ✅ 可进 TUN，tun2socks 已实现 UDP 会话与 SOCKS5 UDP（上游需支持，否则直连或拦截） | 可拦截（sendmsg/recvmsg 钩子），但 UDP 会话状态与转发需自行实现；上游同样需 SOCKS5 UDP |
| 只影响新连接 | conntrack 实现 | 天然 |
| `--network host` 容器 | ❌ 无法按 IP 区分 | ✅ |
| 成本 | 中：iptables/ipset/ip rule + 现成 tun2socks | 高：BPF 工具链、加载与兜底 |
| 与 Docker 规则冲突 | 小（仅 mangle + 独立路由表） | 几乎无 |

注意事项：

1. **DNS 仍在本地解析**：自定义网络容器的 DNS 经 `127.0.0.11` 由 dockerd 在宿主网络转发，不走 TUN。本地 DNS 若被污染，代理收到的是错误 IP。补救：TUN 层开启 SNI 嗅探按域名 CONNECT（如改用 sing-box），或把被代理容器的 DNS 指向经代理的解析器。
2. **UDP**：Engine relay 仅支持 HTTP CONNECT（TCP）。UDP 可直连、拦截（QUIC 回退 TCP），或让 tun2socks 直连上游 SOCKS5（需可达地址）。
3. **组件与许可**：tun2socks 为 MIT，可随 helper 安装；sing-box 为 GPLv3，与本项目 Apache-2.0 一同分发需谨慎。实施前需确认 WSL 内核的 `CONFIG_TUN`、ipset、策略路由支持。
4. **交互**：容器列表增加“走代理”开关；创建时可用 label `dev.rusker.proxy=on` 给默认值；DooD 子容器可沿用方案 1 的 label 继承。

## 5. 参考：Rancher Desktop 的做法

Rancher Desktop（Windows）在 Preferences → WSL → Proxy 中提供代理设置（实验性，配置项 `experimental.virtualMachine.proxy.*`），采用**透明代理**，不向容器注入环境变量，相当于本文方案 3 作用于整个发行版、不区分容器：

1. 在其 WSL 发行版内以服务方式运行 [moproxy](https://github.com/sorz/moproxy)（Rust 实现的透明 TCP → HTTP/SOCKS5 代理）；
2. iptables 将出站 **TCP 80/443** REDIRECT 到 moproxy；
3. moproxy 以 HTTP CONNECT 把每条连接交给用户配置的上游（地址、端口、可选认证）；
4. 配置写入 `/etc/moproxy/proxy.ini`（后端 `writeProxySettings()`）；绕过列表支持 IP、CIDR、域名与通配符，默认包含 `0.0.0.0/8, 10/8, 127/8, 169.254/16, 172.16/12, 192.168/16, 224/4, 240/4`。

已知限制（来自其 issue）：

- 仅代理 80/443，其他端口与 UDP 不经过代理。
- **DNS 不走代理**：连接前的解析发往 host-switch 的 DNS（`192.168.127.1`），实际使用 Windows 解析器；在“只有代理能出网”的环境中 Windows 无法解析外网域名，透明代理随之失效（[#11280](https://github.com/rancher-sandbox/rancher-desktop/issues/11280)）。
- 不向 dockerd 传递代理设置；维护者提议为 dockerd、containerd、k3s 补充 `HTTP(S)_PROXY`。
- 稳定性：启动时代理不生效需关闭再开启（[#6793](https://github.com/rancher-sandbox/rancher-desktop/issues/6793)）；`proxy.ini` 中 `[proxy]`、`[noproxy]` 缺失（[#8018](https://github.com/rancher-sandbox/rancher-desktop/issues/8018)）。
- 未核实：规则挂在 `OUTPUT` 还是也挂在 `PREROUTING`，即容器转发流量是否一定被拦截；可在 `rdctl shell` 中执行 `iptables -t nat -S` 确认。

与 Rusker 现状对比：

| | Rancher Desktop | Rusker（v0.2.5） |
|---|---|---|
| 方式 | 透明代理（iptables + moproxy） | 注入环境变量；Engine 自身出站走 relay |
| 不读环境变量的程序 | ✅（仅 80/443） | ❌ |
| 其他端口、UDP | ❌ | 由程序决定（遵守代理变量的程序都会走） |
| 按容器控制 | ❌ 整个发行版 | ❌（见方案 1、2） |
| 上游为 `127.0.0.1` | 需从发行版可达 | Engine 侧可以（relay 在 Windows 侧发出）；容器侧暂不可 |
| DNS | 本地解析，“仅代理出网”环境失效 | 本地解析；但走 HTTP 代理的程序发送 `CONNECT 域名`，由代理解析，不受影响 |
| 分流规则 | moproxy noproxy 列表（支持域名） | Windows 侧 NO_PROXY 与上游 Clash 规则 |

启示：其 DNS 问题正是 4 节注意事项 1 所述的陷阱。若 Rusker 实现透明代理（策略路由 + TUN 或 eBPF），必须同时处理 DNS（经代理解析、SNI 嗅探按域名 CONNECT，或 fake-ip），否则在“仅代理出网”环境中会同样失效。

参考资料：[WSL Proxy 文档](https://docs.rancherdesktop.io/ui/preferences/wsl/proxy/)、[Non-GUI Settings](https://docs.rancherdesktop.io/references/non-gui-settings/)、[#4013](https://github.com/rancher-sandbox/rancher-desktop/issues/4013)、[#4603](https://github.com/rancher-sandbox/rancher-desktop/issues/4603)、[DeepWiki：WSL Backend](https://deepwiki.com/rancher-sandbox/rancher-desktop/4.2-wsl-backend-implementation)。

## 6. 建议路线

1. **方案 2（固定中继 + 运行时策略）**：解决运行中开关、`127.0.0.1` 不可达、代理变更需重建容器三个问题，保留域名。
2. **目标三的策略路由 + TUN**：需要“不读环境变量的程序也强制走代理”时引入，中继、策略存储与 UI 可与方案 2 复用。先做最小原型：VM 内手动配置 ipset + 策略路由 + tun2socks，选一个容器动态开关，验证 TCP 连通与已有连接不中断；原型阶段即需覆盖 DNS（见第 5 节 Rancher Desktop 的教训）。
3. **eBPF**：仅当需要支持 host 网络容器或按 cgroup 精确识别时，再替换引流层；加载失败回退到上一层。
4. **按域名分流**：优先验证 Windows 侧 Clash TUN + fake-ip（零开发）；不可行再评估在 Rusker 内实现 fake-ip。

## 7. 实现：eBPF 透明代理（目标二，路径 B）

参考 [proxifier-linux](https://github.com/msojocs/proxifier-linux) 的 cgroup socket 钩子思路，落地为“fake-ip DNS + eBPF connect 改写 + 用户态中继”，出口复用 Engine relay。

| 组件 | 位置 | 作用 |
|---|---|---|
| eBPF 程序 | `helpers/vm-proxy/src/tproxy/bpf.rs` | 运行时手工组装字节码并用 `bpf(2)` 加载；`connect4/6`、`sendmsg4/6`、`recvmsg4/6`、`sock_ops` 经 `bpf_link` 挂到 cgroup v2 根 |
| DNS | `tproxy/dns.rs` | 可能走代理/阻止的域名返回 198.18.0.0/16 假地址（TTL 1），AAAA/HTTPS/SVCB 返回空；确定直连的转发给 `/etc/resolv.conf` |
| 中继 | `tproxy/mod.rs` | 监听 `198.19.0.1:23129`；按 `{源 IP, 源端口}` 从 eBPF 表取原目标；假地址反查域名，或嗅探 SNI/Host；按容器名、域名/地址、端口匹配规则；代理经 `127.0.0.1:23128` 发 `CONNECT 域名:端口`（`Proxy-Rusker-Profile: server <id>`），直连由 VM 连接；每条连接经 stdout 回报 `open`/`up`/`stat`/`close` 事件 |
| 容器名 | `tproxy/containers.rs` | 经 `/var/run/docker.sock` 的 `GET /containers/json` 建立“地址 → 容器名”缓存（最小 JSON 解析，零依赖） |
| 规则 | `tproxy/rules.rs` | Proxifier 风格：容器、目标（域名通配、IPv4 地址/范围/CIDR）、端口 → `DIRECT`/`BLOCK`/`PROXY <id>`，首条命中生效；推导 DNS 决策与内核地址表；桌面端经 `#[path]` 共用同一文件做保存前校验 |
| Windows 侧 | `src/runtime_host/transparent_proxy.rs` | 启停 `rusker-vm-proxy --tproxy` 会话、经 stdin 下发规则、汇报状态、汇总连接列表 |
| Windows 出口 | `http_proxy.rs` / `engine_proxy.rs` | 识别 `Proxy-Rusker-Profile` 头（转发前删除），连接所选代理服务器：HTTP/HTTPS 上游转发 `CONNECT`（附 Basic 认证），SOCKS5 上游做 RFC 1928/1929 握手 |
| 界面 | `src/app/container_proxy.rs` | 左侧“容器代理”页面：实时连接、规则、代理服务器 |

与第 2 节方案 4 的难点逐条对应：

- **丢失域名**：由 fake-ip 解决；直接访问 IP 的连接在默认动作为代理时进入中继，靠 SNI/Host 嗅探补回域名。
- **获取原目标**：`connect4` 以 socket cookie 记录原目标，`sock_ops` 在 `TCP_CONNECT_CB`（源端口已分配、SYN 未发出）把它转存到以 `{源 IP, 源端口}` 为键的表，中继 `accept` 后按对端地址查表。容器流量经路由送达 VM 本地地址，不经过 SNAT，对端地址即容器地址。
- **只作用于容器**：程序比较 `bpf_get_netns_cookie` 与 helper 自身的网络命名空间 cookie，宿主网络命名空间（helper 自身直连、`--network host`）放行，也就无需 SO_MARK 防环。例外：Docker 内嵌 DNS 在上游为宿主本机地址（WSL 的 `10.255.255.254`）时从宿主命名空间转发，实测会绕过拦截，因此宿主命名空间中 `comm == dockerd` 的 53 端口流量也交给 DNS，宿主发往假地址段的 TCP 交给中继。挂在 cgroup 根而不是 `docker/` 子树，是为了覆盖 dockerd 内嵌 DNS 在容器网络命名空间里发出的上游查询（该线程属于 dockerd 的 cgroup）。
- **UDP/QUIC**：按第 2 节的初期取舍，发往假地址的 UDP 直接拒绝；DNS 是唯一被改写的 UDP，回包由 `recvmsg` 还原来源。
- **构建发布**：不引入 aya/libbpf/clang；程序只访问稳定 UAPI 结构 `bpf_sock_addr`、`bpf_sock_ops` 的固定偏移，helper 仍为零依赖静态 musl 程序。
- **兜底**：所有挂载都是 `bpf_link`，helper 退出（包括崩溃、会话结束、关闭开关）即自动卸载，不残留拦截；加载失败把校验器日志末尾报给设置页，容器网络保持原样。

按容器区分目前在用户态中继中按源地址查容器名实现，因此只对进入中继的连接有效；DNS 遇到带容器或端口条件的规则时一律返回假地址，把决定推迟到中继。

未做：内核态按容器区分（可在程序里增加 cgroup id 过滤表，对应目标一/方案 4）、UDP 代理（SOCKS5 UDP ASSOCIATE）、假地址表持久化、代理链与负载均衡。
