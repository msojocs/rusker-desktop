# 设置与 Docker Engine 代理

## 设置界面

设置页仿照 Docker Desktop 新版设置：左侧为按分区纵向排列的内容，右侧为分区导航（点击跳转，滚动时高亮当前分区），底部为“放弃更改 / 应用”栏并显示是否有未保存的更改。分区如下：

- 常规：外观（跟随系统、浅色、深色）与语言（跟随系统、English、简体中文），选择后立即预览，点击“应用”后持久化；“放弃更改”恢复已保存的主题和语言。“跟随系统”时系统语言为中文（`zh-*`）使用简体中文，否则使用英文。切换语言后界面、托盘菜单和输入框提示立即更新；已显示的通知、错误等消息保持产生时的语言。
- 软件更新：从 GitHub Releases 手动检查稳定版或滚动预览版，显示当前版本、可用版本和发布说明；支持 Windows x64 安装包下载、进度、取消、大小与 SHA-256 校验。下载完成后使用“安装包另存为”保存到下载目录等位置，再退出应用运行安装包。下载缓存会在退出、切换通道或重新检查时清理；另存文件保留。通道选择仅在本次会话有效，预览构建默认选择预览版；该操作独立于设置草稿和 Engine 连接，无需点击“应用”。不会自动安装或重启。
- VM 资源：WSL 2 后端说明（CPU、内存、交换空间由 Windows 的 `.wslconfig` 管理）、磁盘镜像位置，以及 WSL2 运行环境的状态与安装/启动/停止操作。
- 资源节省：开关与阈值（30 秒到 60 分钟，默认开启、300 秒）。
- 代理：Docker Engine 拉取代理开关、`HTTP_PROXY`、`HTTPS_PROXY`、`NO_PROXY`；Engine 不由 Rusker 管理时可导出 `daemon.json` 的 `proxies` 片段。Windows 受管 Engine 另有“容器透明代理（eBPF）”，在左侧导航的“容器代理”页面中按规则代理容器流量（见下文）。
- WSL 集成（仅 Windows）：其他 WSL2 发行版的 Docker CLI 集成开关，点击“应用”后生效。
- Docker Engine（仅 Windows）：编辑受管 Engine 的 `daemon.json`；查看 Docker CLI 当前上下文，切换到 `rusker` 或切回之前的上下文（立即生效，无需点击“应用”，见 [WSL2 文档](wsl2.md)）。
- 容器导入（仅 Windows）：选择 Docker Desktop 或 Rancher Desktop 来源，扫描其 Linux 容器，勾选已停止且符合条件的容器，确认后复制到 Rusker 管理的 Engine；显示实时进度和完整逐项结果。导入说明默认收起，点击标题右侧的问号图标以浮层查看。此操作独立于设置草稿，无需点击“应用”。

### 从 Docker Desktop / Rancher Desktop 导入容器

这是**复制导入**，不是迁移、同步或接管 Docker Desktop。源容器及原卷数据保持不变。导入复制容器使用的**原始镜像**（含分层与标签，相当于 `docker save`/`docker load`）、容器配置和本地卷数据，然后在目标 Engine 中基于原始镜像重建容器。**不导出容器文件系统**：数据应保存在命名卷或 bind 挂载中，写在容器可写层（卷之外）的更改不会迁移。目标已有同标签镜像时，仅在分层内容一致时直接复用；内容不同则阻止导入，不会覆盖。源容器镜像的原标签已被重新拉取或改指其他镜像时，会改用仍指向该镜像的其他标签；完全没有标签的镜像会阻止导入，请先在源引擎中为其打标签。不会覆盖目标同名容器，也不会自动启动新容器。

1. 启动源桌面引擎：Docker Desktop 使用 Linux 容器；Rancher Desktop 在 Container Engine 中选择 **dockerd (moby)**（不支持 containerd/nerdctl 后端）。停止要导入的源容器，在导入结束前不要重新启动或修改这些容器及其卷数据。
2. 在 Rusker 的“设置 → 容器导入”中选择 Docker Desktop 或 Rancher Desktop，然后点击对应的扫描按钮。切换来源会清除此前的扫描、勾选和结果，必须重新扫描；扫描或导入中禁止切换来源。扫描只读取源容器信息，不要求 Rusker 的目标 Engine 已连接。扫描失败时，弹窗显示原因并保留已有列表和勾选，可以修复源引擎状态后重新扫描。

   Rancher Desktop 使用 Windows 的 `npipe:////./pipe/docker_engine`。该管道可能被其他桌面引擎占用，因此 Rusker 会通过 `wsl.exe --distribution rancher-desktop --exec docker --host unix:///var/run/docker.sock info --format {{.ID}}` 读取 Rancher 自身的 daemon ID，与管道返回的 ID 比较；不一致或无法验证时拒绝扫描和导入。不会依赖当前 Docker context 或 `DOCKER_HOST`，也不会回退到其他引擎。Docker Desktop 与 Rancher Desktop 同时运行导致管道冲突时，请先退出占用管道的其他引擎。
3. 列表显示源容器名称、完整 ID、镜像和状态。不符合条件的容器不能勾选，并显示具体阻止原因；可逐项勾选或全选可导入项。停止源容器或解决依赖后，需要重新扫描。
4. 确认 Rusker 的受管 Engine 已启动并连接，目标磁盘有足够空间；镜像归档还会临时占用系统盘空间，系统盘也必须预留空间。设置了 `DOCKER_HOST` 的外部 Engine 不支持作为导入目标。运行环境操作、设置应用、扫描或其他 Engine 修改尚未结束时不能开始导入。
5. 点击“导入所选”，核对确认对话框中的容器列表、复制范围与限制后确认。导入可能耗时较长，页面持续显示后端进度。
6. 完成后，进度弹窗切换为成功与失败的**完整逐项结果**，需手动关闭；结果和错误仅在弹窗显示，不在设置页或通知中重复展示。目标列表会在成功、部分失败或整体错误后刷新。成功创建的容器保持停止，请在容器页检查后手动启动。失败（包括部分失败）后保留来源列表和勾选，重试前请检查目标容器和卷，已有同名容器或 Compose 项目仍会阻止重复导入；全部成功后清空来源列表，再次导入前需要重新扫描。

限制与安全约束：

- 仅支持已停止的源容器；运行中、暂停中或其他不安全状态会被阻止。后端在执行时再次验证，不能以扫描时的状态代替执行时检查。
- bind 挂载目录、自定义网络及容器依赖会明确阻止导入，不会静默丢弃这些配置后继续。请先在源桌面引擎中处理后重新扫描。
- 源卷正在被其他运行中的容器使用时拒绝导入，需先停止使用该卷的容器。同一批所选容器共享的源卷会映射到同一个新卷，保留批内共享关系。
- 卷复制不会改写原卷数据，但会创建并清理只读辅助容器，并可能准备 `busybox` 镜像；“源保持不变”指原容器和原卷数据，不代表源桌面引擎中完全没有临时资源活动。
- 目标已有同名容器时不会覆盖，应先处理名称冲突。整体错误时目标可能已留下部分创建的数据，请检查目标容器和卷再重试；不要将复制导入视为原子事务或备份机制。
- 导入中禁止其他目标 Engine 修改、运行环境安装/修复/启动/停止、设置应用和正常退出（包括托盘退出）；请等待任务完成。关闭窗口有托盘时仅最小化，不终止导入。不要强制结束进程或关闭系统。
- 扫描、勾选、进度和结果只保留在当前会话中，不写入 `settings.json`，也不改变设置草稿。未保存的设置更改不会因为导入而被应用或丢弃。

### 磁盘镜像位置

Docker 数据磁盘 `docker-data.vhdx` 所在目录，存放镜像、容器和卷，与 Docker Desktop 的 `docker_data.vhdx` 相同。`rusker` 发行版自身的系统盘（`ext4.vhdx`）由 Rusker 系统镜像导入（见 [WSL2 系统镜像](wsl2-rootfs.md)），只包含 Docker 与 NVIDIA 运行时，固定位于应用数据目录；升级或修复时整体替换。

- 数据磁盘在首次启动 Engine 时创建（动态扩展，上限 1 TiB），位置与磁盘 ID 记录在 `runtime-host/data-disk.json`。
- 每次启动 Engine 时，Rusker 用 `wsl --mount --vhd <文件> --bare` 把数据磁盘挂到 WSL2 虚拟机，在 `rusker` 内按磁盘 WWID 找到设备，首次使用时格式化为 ext4，再绑定挂载到 `/var/lib/docker` 和 `/var/lib/containerd`。旧版本保存在系统盘上的数据会在首次挂载时自动迁移。
- 选择新目录并点击“应用”后，Rusker 停止 Engine、终止 `rusker`、用 `wsl --unmount` 只卸载这块数据磁盘，然后移动文件（同一分区内为重命名，跨分区时复制后删除原文件），更新记录并恢复 Engine。其他 WSL 发行版不受影响，也不需要 `wsl --shutdown`。目标目录中不能已有 `docker-data.vhdx`；移动失败时设置不会保存，数据磁盘仍在原位置。
- 不使用 `wsl --manage --move`：WSL 在虚拟机运行期间不会释放已停止发行版的系统盘，移动会报 `ERROR_SHARING_VIOLATION`。
- 手动停止 Engine 或退出 Rusker 时会卸载数据磁盘，文件随即可被备份或移动；进入资源节省模式时仍保持挂载，不能据此备份或移动磁盘文件。

### 资源节省

Windows WSL2 后端开启后，受管 Engine 在**没有运行中的容器、没有 Windows 管道客户端连接且未启用任何 WSL 集成**达到阈值时，向 `dockerd` 及其直接管理的 `containerd` 发送 `SIGSTOP`，状态栏显示“资源节省模式”。这是暂停而非冷停：保留长期 WSL 会话、`rusker` 发行版和数据 VHD 挂载，不终止发行版、不卸载磁盘。

- 通过 `npipe:////./pipe/rusker_engine` 到达的下一请求（`docker.exe`、Rusker 自身刷新等）会在全局操作锁下发送 `SIGCONT` 恢复暂停的进程，等待 Docker API 就绪后再转发原请求。
- 拉取镜像、`docker logs -f` 等仍在进行的管道连接会阻止进入资源节省模式。
- 手动“停止”或退出 Rusker 仍正常优雅关闭 Engine、终止发行版并卸载数据磁盘；手动停止后，客户端请求不会自动启动 Engine。
- 启用任意 WSL 集成时不自动进入资源节省模式：集成发行版直连 `/mnt/wsl/rusker/docker.sock`，不能触发 Windows 侧唤醒，其长时间操作也不计入 Windows 管道活动连接。
- 修改开关或阈值后点击“应用”立即生效，不会重启 Engine；关闭资源节省开关会恢复已暂停的 Engine。
- 暂停可减少空闲 CPU 活动，但不保证释放 WSL 内存。建议按需配置 WSL 的 `autoMemoryReclaim`；Rusker 不会自动修改用户全局 `.wslconfig`。

该行为对齐 Docker 官方 Windows WSL 后端的 Resource Saver 语义（暂停 Engine，而非关闭整个 WSL 环境）；`SIGSTOP`/`SIGCONT` 是 Rusker 的实现方式，不代表 Docker 官方采用相同实现。

### 其他
默认配置目录由操作系统决定，可通过 `RUSKER_CONFIG_DIR` 覆盖。目录内包含：

- `settings.json`：Rusker 自身设置。
- `docker-proxies.json`：导出的 Engine 代理片段。

Unix 下新写入的设置文件权限为 `0600`。代理地址不支持内嵌用户名或密码，避免在明文凭据配置中保存秘密。

## 受管 Engine：与 Docker Desktop 相同的代理结构

Windows 上未设置 `DOCKER_HOST` 时，Engine 是 Rusker 自己的 WSL2 Engine（见 [WSL2 文档](wsl2.md)）。Docker Desktop 不会把用户填写的代理地址交给 VM 内的 dockerd：`docker info` 始终显示 `HTTP/HTTPS Proxy: http.docker.internal:3128`，这是 VM 内的入口，连接到达 Windows 上的 `com.docker.backend`，由它内置的 HTTP 代理按设置逐个请求决定走上游代理还是直连。Rusker 采用同样的结构：

```text
dockerd（rusker 发行版）
  → http://127.0.0.1:23128           VM 内转发入口（rusker-vm-proxy，仅监听 VM 回环）
  → 长期 wsl.exe 会话的 stdin/stdout  多路复用帧，不经过网络
  → RuntimeHostService（Windows）     完整的 HTTP 正向代理，逐请求决定路由
  → 上游代理（如 Windows 本机 127.0.0.1:7890）或直接连接目标
```

### dockerd 一侧

- `daemon.json` 的 `proxies` 固定为 `http-proxy`/`https-proxy` = `http://127.0.0.1:23128`，与代理模式无关（“不使用代理”时也一样，请求由 Windows 直接发出）；`docker info` 中的 HTTP/HTTPS Proxy 显示该地址。
- 不写 `no-proxy`：与 Docker Desktop 相同，`NO_PROXY` 在 Windows 一侧判断。localhost 与回环地址由 dockerd 自身直连。
- Rusker 在启动 Engine 前把 `proxies` 合并进 `/etc/docker/daemon.json`，只替换该键，保留 NVIDIA runtime 等其他配置；文件不是合法 JSON 对象时拒绝修改并报错。旧版本写入的原始代理地址会在第一次启动时被替换（此时重启一次 dockerd）。
- 因此**修改代理设置不会改动 `daemon.json`，也不会重启 Engine**，点击“应用”后下一个请求就使用新设置。

### Windows 一侧（逐请求）

- 每个请求都重新解析当前设置；“系统代理”模式每次重新读取 Windows 系统代理，系统代理的开关和地址变化立即生效。
- `NO_PROXY` 按 Go 的规则匹配：`*`；IP 与 CIDR；`example.com` 匹配自身和子域名，`.example.com`/`*.example.com` 只匹配子域名；条目可带 `:端口`。
- `CONNECT host:port`（访问 `https://` 仓库）：有 HTTPS 上游时把 `CONNECT` 交给上游，由上游应答；没有上游或被 `NO_PROXY` 排除时由 Windows 直接建立隧道并回复 `200`。
- 纯 HTTP 请求（`GET http://host/...`）：有 HTTP 上游时原样转给上游；否则改写为普通路径形式、去掉 `Proxy-*` 与逐跳头后直接连接目标。客户端连接保持长连接，同一连接上的请求可以发往不同主机；连续发往同一目的地时复用出站连接。
- 上游代理支持 `http://` 与 `https://`（与代理之间使用 TLS，按 Windows 证书存储校验，企业根证书可用）。
- 转发与 WSL 网络模式（NAT/mirrored）无关，不开放 Windows 端口，不需要代理软件开启“允许局域网连接”，也不需要防火墙规则或管理员权限（Docker Desktop 使用 Hyper-V socket，Rusker 改用 `wsl.exe` 标准输入输出）。
- 上游或目标不可达时，dockerd 收到 `502 Bad Gateway`（拉取报错中可见）；转发进程异常退出时，设置页显示警告并自动重启。
- 该转发只用于 Engine 自身的出站请求（拉取、推送、登录、构建时拉取基础镜像）。容器内的代理环境变量（“容器代理”）仍原样注入，容器内的 `127.0.0.1` 指容器自身。

## 容器透明代理（eBPF，实验性）

仅 Windows 受管 WSL2 Engine，在左侧导航的**容器代理**页面中配置与查看（不在设置页，也不需要点击“应用”）。参照 Proxifier：先添加**代理服务器**，再添加**代理规则**，规则按容器、目标主机、目标端口决定直连、阻止或经某个代理服务器发出。开启后，Rusker 在 `rusker` 发行版内加载 cgroup eBPF 程序接管容器的出站连接；不依赖 `HTTP_PROXY` 等环境变量，不读取代理变量的程序同样生效。所有拥有独立网络命名空间的容器（bridge 与自定义网络、Compose、构建容器）都受规则约束。每次修改立即保存并生效，运行中的容器也生效，不重启 Engine 或容器；关闭开关后立即恢复正常网络。

页面内容：

- 顶部：启用开关、运行状态，以及“添加代理服务器”“添加代理规则”按钮；helper 出错时显示原因（含校验器日志末尾）。
- **连接**：经中继处理的连接实时列表（每秒刷新）：容器、目标域名:端口、命中的规则、动作（直连/阻止/代理服务器）、已发送与已接收字节、当前速度、状态或时长；失败的连接显示错误原因。可显示或清除最近关闭的连接（保留 200 条），上方汇总活动连接数、累计连接数与收发总量。在内核中直接放行的直连流量不经过中继，不会列出。
- **规则**：有序列表，可启用/停用、上移/下移、编辑、删除；最后一行是不可删除的“默认”规则，处理其余连接。
- **代理服务器**：协议（HTTP、HTTPS、SOCKS5）、地址、可选用户名与密码；正被规则使用的服务器不能删除。

```text
容器 getaddrinfo("example.com")
  → eBPF 把 DNS 查询（53 端口，127.0.0.0/8 除外）交给 Rusker 的 DNS
  → 可能走代理或被阻止的域名：返回假地址 198.18.x.y（TTL 1 秒），记下“假地址 → 域名”
    一定直连的域名：转发给发行版 /etc/resolv.conf 中的 DNS，返回真实地址
容器 connect(198.18.x.y:443)
  → eBPF 改写到 VM 内中继 198.19.0.1:23129，sock_ops 记录原目标
  → 中继取回 example.com，按容器名（源地址经 Docker API 查得）、域名、端口匹配规则
  → 代理：经 Engine 中继（127.0.0.1:23128）发送 CONNECT example.com:443，并指明代理服务器
    → Windows 连接该代理服务器（HTTP/HTTPS 用 CONNECT，SOCKS5 用远程解析），把域名交给代理
  → 直连：VM 解析真实地址后直接连接；阻止：关闭连接
```

规则字段（多个值用 `;` 分隔，留空表示任意）：

| 字段 | 写法 |
|---|---|
| 容器 | 容器名，支持 `*`、`?` 通配，如 `web; api-*` |
| 目标主机 | 域名（`example.com`、`*.example.com`、`*google*`），或 IPv4 地址、范围、通配、CIDR（`10.1.2.3`、`10.0.0.1-10.0.0.99`、`192.168.*.*`、`10.0.0.0/8`） |
| 目标端口 | `80; 443; 8000-9000` |
| 动作 | 直连、阻止，或某个代理服务器 |

- **匹配顺序**：自上而下，第一条命中的已启用规则生效，否则按“默认”规则。域名模式匹配连接的域名（来自假地址，或在 300 ms 内嗅探到的 TLS SNI / HTTP Host）；地址模式匹配直接访问 IPv4 地址的连接。
- **始终直连**：`0/8`、`10/8`、`100.64/10`、`127/8`、`169.254/16`、`172.16/12`、`192.168/16`、`198.19/16`、`224/4`、`240/4`，即容器之间、容器到 Windows 主机与局域网的流量，“任意目标”的规则不会作用于它们；目标中明确写出这些地址的规则仍然生效。
- **DNS 与内核快路径**：DNS 应答时还不知道容器与端口。若某域名第一条可能命中的规则带容器或端口条件，就先返回假地址，由中继按完整条件决定（结果可能是直连，此时由 VM 代为连接）；能确定直连的域名返回真实地址，流量完全留在内核。地址规则同样编译进内核表，带条件的地址规则交给中继判断。
- **阻止**：可确定阻止的域名返回 NXDOMAIN；其余在连接时拒绝或关闭，并在连接列表中显示。
- **代理服务器**：由 Windows 连接，`127.0.0.1` 指 Windows 本机（如 Clash 的 `127.0.0.1:7890`）。HTTP 即 Proxifier 中的“HTTPS”代理（`CONNECT` 隧道），HTTPS 另对到代理的连接使用 TLS（按 Windows 证书库校验），SOCKS5 支持用户名/密码认证；代理收到的始终是**域名**（没有域名时为地址），Clash 等上游的域名规则照常生效，也适用于“只有代理能出网、本地无法解析外网域名”的环境。用户名与密码以明文保存在设置文件中。

实现要点：

- eBPF 程序由 `rusker-vm-proxy`（与 Engine 代理同一个嵌入的静态程序）用 `bpf(2)` 直接组装加载，不依赖 clang、nightly Rust 或 BTF；通过 `bpf_link` 挂到 cgroup v2 根，主要处理**与 helper 不同网络命名空间**的套接字（容器）。宿主网络命名空间只接管两类流量：`dockerd` 发出的 DNS 查询（见下条），以及发往假地址段的 TCP；其余（Docker CLI、其他 WSL 发行版自身、`--network host` 容器）不受影响。helper 由一个长期 `wsl.exe` 会话运行，规则经其标准输入下发，连接事件（`open`/`up`/`stat`/`close`，每秒最多一次字节统计）经标准输出回报；进程退出时程序随 link 自动卸载，不会残留拦截。
- 容器名由 helper 读取 VM 内 `/var/run/docker.sock` 的 `GET /containers/json` 获得（按容器地址缓存，遇到未知地址时最多每秒刷新一次）。
- 中继与 DNS 监听 `198.19.0.1`（helper 启动时加到 VM 的 `lo`），容器经默认网关访问；端口 TCP 23129、DNS 23053（UDP/TCP）。
- DNS 回包经 `recvmsg` 钩子还原为容器原本询问的服务器地址（musl 等解析器会校验）。Docker 内嵌 DNS（`127.0.0.11`，自定义网络与 Compose 容器使用）不被改写。它向上游转发查询时，若上游是宿主本机地址（WSL 的 `10.255.255.254` 就是，容器 `resolv.conf` 中显示为 `ExtServers: [host(...)]`），会从**宿主**网络命名空间发出，因此程序按进程名额外接管 `dockerd` 发往 53 端口的查询。副作用是 dockerd 自身的域名解析也会得到假地址，它随后连向假地址的 TCP 同样经中继处理（无容器名，只命中不带容器条件的规则）。
- 需要 Linux 5.14+（`SO_NETNS_COOKIE`、`bpf_get_netns_cookie`、cgroup `bpf_link`），WSL2 内核满足。加载失败时容器代理页与运行环境警告显示原因，容器网络保持不变。

限制：

- 只接管 TCP。发往假地址的 UDP 被拒绝（`EPERM`），QUIC/HTTP3 回退到 TCP；其他 UDP 照常直连。
- 走中继的域名不返回 AAAA/HTTPS 记录，客户端改用 IPv4；纯 IPv6 目标不经过规则。
- 自定义 DNS（`--dns`、`daemon.json` 的 `dns`）发出的查询同样被接管，但非假地址查询统一转发给发行版 `/etc/resolv.conf` 中的服务器。
- 程序自带 DoH/DoT 或写死 IP 时得不到假地址，只能靠地址规则或默认规则把连接送到中继，再按 SNI 匹配域名规则；TLS ECH 下嗅探不到域名。
- 容器名条件只对经过中继的连接有效；直接访问地址且地址规则不带条件、可在内核中决定的连接不区分容器。
- helper 重启后假地址表与连接列表清空；仍持有旧假地址的连接会被关闭，客户端重新解析（TTL 1 秒）后恢复。
- 其他 WSL 发行版中自行运行的 Docker 容器也处于独立网络命名空间，开启期间同样会被接管。
- 与环境变量注入的“容器代理”（设置页）可同时使用：读取代理变量的程序直接连接代理地址（局域网地址始终直连），不受影响。

## 外部 Engine：手动应用

Linux、macOS，或 Windows 上设置了 `DOCKER_HOST` 时，Engine 不由 Rusker 管理，Rusker 不会修改系统 daemon 配置或重启服务，导出的片段也是填写的原始地址（不经上述转发）；该 Engine 运行在 VM 中时，地址需要从 VM 内可达。此时需要手动完成：

1. 导出 `docker-proxies.json`。
2. 将其中的 `proxies` 对象合并到 Docker `daemon.json`，保留其他已有配置。
3. 检查 JSON 语法。
4. 按正常运维流程重启 Docker Engine。
5. 在 Rusker 中重新拉取镜像验证网络。

示例片段：

```json
{
  "proxies": {
    "http-proxy": "http://127.0.0.1:8080",
    "https-proxy": "http://127.0.0.1:8080",
    "no-proxy": "localhost,127.0.0.1,::1"
  }
}
```

禁用代理时导出的片段为：

```json
{
  "proxies": {}
}
```

合并时应替换整个 `proxies` 对象，而不是覆盖整个 `daemon.json`。

## Linux

本机 Docker Engine 常见配置路径为 `/etc/docker/daemon.json`。请先备份，再使用编辑器合并配置：

```bash
sudo cp /etc/docker/daemon.json /etc/docker/daemon.json.backup
sudoedit /etc/docker/daemon.json
sudo systemctl restart docker
```

如果文件不存在，应确认发行版的 Docker 配置方式；不要直接覆盖已有文件。使用 Podman 时，此 JSON 不适用，需要配置 Podman 自身的网络环境。

## Windows（外部 Engine）

设置 `DOCKER_HOST` 连接其他 Engine 时，独立 Docker Engine 常见配置路径为 `C:\ProgramData\Docker\config\daemon.json`。Docker Desktop、Rancher Desktop 或其他兼容 Engine 可能使用各自的配置界面和虚拟机网络，不应直接假设该路径有效。

请通过对应产品的受支持方式合并代理并重启 Engine。Rusker 只修改自己的 `rusker` 发行版，不会修改 Windows 服务、注册表或其他 WSL2 发行版的 Docker 配置。

## 代理字段

- `HTTP_PROXY` / `HTTPS_PROXY`：仅支持带主机名的 `http://`、`https://` 地址，不允许路径、查询参数、片段或内嵌凭据。
- `NO_PROXY`：逗号分隔的主机名、域名、IP 或 CIDR，例如 `localhost,127.0.0.1,::1,.internal.example.com`。
- 启用代理时，HTTP 和 HTTPS 地址至少填写一个。

这些设置面向 **Docker Engine 的出站请求**，不是 Rusker 应用代理，也不会自动注入已有或新建容器的环境变量。受管 Engine 中，这些地址由 Rusker 在 Windows 上使用（见上文“受管 Engine”）。
