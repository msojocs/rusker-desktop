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