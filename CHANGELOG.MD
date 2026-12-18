## Unreleased
- feat: 容器透明代理（eBPF，实验性）：fake-ip DNS + cgroup 钩子接管容器流量，无需环境变量，运行中即时生效；出口复用 Engine 代理通道
- feat: 左侧新增“容器代理”页面（参照 Proxifier）：实时连接列表（容器、目标、规则、动作、流量与速度），添加/编辑代理服务器（HTTP、HTTPS、SOCKS5，可选认证）与有序代理规则（容器、目标主机、端口 → 直连/阻止/指定代理）
- refactor: 移除设置页中以 HTTP_PROXY 等环境变量注入的“容器代理”，容器代理统一使用左侧“容器代理”页面；不再写入 Docker 客户端配置 `config.json` 的 `proxies.default`，旧版本写入的该项需手动删除

## v0.2.4 / 2026-12-16
- feat: 容器导入支持 /var/run/docker.sock（DooD）挂载
- feat: 更新检查改为无限流直读清单并支持镜像回退
- chore: 升级 gpui-kit 至 1.0.0（迁移至正式版 gpui 0.3.0）

## v0.2.3 / 2026-12-10
- perf: 容器导入改为复制原始镜像并重建容器，不再导出容器文件系统
- perf: 调整导入提示显示
- feat: 更新包下载支持多线程分块并发下载

## v0.2.2 / 2026-12-02
- fix: 修复 HTTP 代理帧读取与流控、省电模式冲突及运行时锁竞争
- refactor: 细化 EngineError 分类、统一共享 Tokio Runtime、重构设置应用链并拆分设置模块
- refactor: 下沉 Inspect JSON 解析、卸载 UI 阻塞 I/O、事件推送替代轮询并拆分 wsl 模块与增强诊断日志
- docs: README 添加界面预览截图

## v0.2.1 / 2026-11-19
- perf: 关闭窗口缩小到托盘
- perf: 优化卷界面显示

## v0.2.0 / 2026-11-18
- feat: 检查更新支持

## v0.1.0 / 2026-11-13
- update: initial release