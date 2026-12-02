# 赛场能力缺口审查

2026-12-02 审查主线 `bf3d926`。按管理员开赛、故障处置和多机房运维流程对照需求。以下条目记录修复前的审查结果，开发分支交付见文末。

## 建议在下一版开赛前修复

1. **定时开赛失败后，管理员无法从原任务撤销评测端预置。** 预置会关闭 DOMjudge 自动开赛和提交。若到点时某台设备已经重连，或桌面执行失败，任务会进入 `failed`。取消接口只接受已安排任务和已预置的中断任务，页面也隐藏失败任务的恢复按钮。独立 PostgreSQL 中构造 `failed`、`armed=true` 和桌面失败原因，登录本机 release 服务后请求恢复原设置，得到 HTTP 409。该测试核验 WCCS 的恢复入口，评测端开关的影响依据扩展代码。建议允许裁判从失败任务核对并显式恢复原设置，保留远端版本检查。验收应覆盖预置后设备重连、应答丢失，以及裁判已在评测端改过设置。[调度与取消](../../crates/wccs-server/src/contest_control.rs) · [评测端预置](../../integrations/domjudge/WccsControlController.php) · [管理台](../../web/src/ContestControl.tsx)

2. **开赛桌面调整途中服务退出，缺少可跨进程恢复的文件移动记录。** 客户端为个人和公共桌面分别建立备份目录，已移动的项目及数量只保存在进程内存。进程退出会留下部分调整的桌面。即使进程仍在，反向移动失败也会被忽略，管理端只收到通用失败原因。文件可能仍在备份目录，工作人员缺少一份能定位原路径、核对现场内容的清单。建议按命令持久记录移动与回退结果，复用已有文件事务的恢复思路。用临时目录在移动一半后终止测试进程，重新启动后验证可恢复、可定位冲突，且保留选手新文件。此次通过代码审查确认，已有回归覆盖进程内报错回退。[桌面调整与测试](../../crates/wccs-agent/src/contest_desktop.rs) · [客户端回执](../../crates/wccs-agent/src/host.rs) · [已有文件事务](../../crates/wccs-agent/src/file_transaction.rs)

## 现场处置与多场复用

| 能力 | 当前行为及影响 | 建议验收场景 |
| --- | --- | --- |
| 批量开赛的实时进度 | 服务端在等待循环中将逐机回执写入内存，任务结束后才把这部分结果存入数据库。「比赛安排」轮询任务表，最后一台迟迟未完成时，该页不能指出还在等待哪台。其他等待控制页面可辅助排查。[执行循环](../../crates/wccs-server/src/contest_control.rs) · [逐机显示](../../web/src/ContestControl.tsx) | 合成三台设备，两台已完成、一台仍在执行。保持任务运行，在比赛安排页看到完成数、慢设备座位和最近回执。 |
| 历史资料选择与分发批次追查 | 资料目录截取最新 100 项，逐机任务截取最新 1,000 条。开赛资料选择使用同一目录。独立库预置 101 条已就绪的资料元数据，实际请求目录返回 100 条，最早一项未返回。300 台全场分发四轮可产生 1,200 条逐机任务，早期回执可能退出分发页。[分发查询](../../crates/wccs-server/src/distribution.rs) · [开赛资料选择](../../web/src/ContestControl.tsx) · [分发页](../../web/src/Distribution.tsx) | 能搜索并选择第 101 项资料，按批次查看首轮 300 台的所有结果，选中失败设备补发。 |
| 外设故障处置（REQ-07） | 管理端可选择禁止可移动存储和软件关机。架构还列有插拔事件和志愿者更换键鼠的验证。在设备协议、客户端和管理端中未找到插拔上报、对应座位告警及更换核对的完整流程。[需求](../requirements.md) · [架构](../architecture.md) · [策略实现](../../crates/wccs-agent/src/contest_policy.rs) | 在代表机更换故障键鼠，同时验证存储限制继续生效。按赛事实际需要明确哪些插拔要向志愿者显示，如何登记处置结果。 |

## 部署与验收证据

- 最近有记录的 Linux 发布为 2026-11-18 的 schema 19，审查主线为 schema 21。接管仍需在两台 Linux 主机验证旧机隔离、入口迁移、DOMjudge 状态与停赛时长。[路线图](../roadmap.md) · [接管手册](server-cutover.md)
- Windows 目标机待定，本轮排除 503-41。若采用统一镜像，需用两台选定设备核对整盘复原、重新注册及普通账户桌面。再由普通账户实际编译和提交，验证统一关机、复原后教学和失联时保留当前会话。锁屏后的比赛账户解锁另行验证。[镜像验收](image-deployment-field-guide.md) · [比赛账户边界](m2-contest-login.md)
- 开发机已有 500 个模拟客户端持续一小时的记录。300 台下载测量使用回环服务和缓存中的同一分块。目标 Linux、现场 HTTPS、实际文件落盘和多管理员并发仍需按正式环境验收。[性能测量条件](control-performance.md) · [容量验收](../validation.md)

## 本次检查

- `pwsh -NoProfile -File scripts/check-rust.ps1` 通过，包含 Windows release、格式、Clippy、常规测试和 Credential Provider 构建。
- 在独立临时 PostgreSQL 18 回环实例，运行上述构建生成的 `http-*.exe --ignored --skip concurrent_control_preview_commit_and_reconnect`，26 项通过。另用 release 服务、临时管理员和合成数据库记录核对恢复请求与资料目录。
- `npm.cmd --prefix web run check` 通过，38 项测试与生产构建完成。`python -m unittest discover -s scripts/tests -v` 通过 28 项。`python scripts/check_repo.py` 和 Git 空白检查通过。
- 本轮检查范围为仓库、Windows 开发机和临时回环服务。现场状态取最近一次部署记录，未登录生产系统或操作机房设备。

## 开发分支补全与验证

分支 `feat/contest-recovery-and-operations` 保持数据库 schema 21，复用请求回执、等待命令、分发任务、全局事件及处置权限。Windows agent 使用已锁定的 windows 包，启用设备通知 API。按用户要求，本轮在开发环境验收。

| 已接入的正常入口 | 本次实际验证 |
| --- | --- |
| 比赛安排 → 定时开赛 → 失败后取消并恢复 | 实际 WCCS 服务、合成 WSS 设备、回环 HTTPS 评测模拟端。从正常预览提交定时开赛，模拟评测端预置成功后丢失应答，只读取原回执即成功恢复。另一次预置后断开设备，让任务到点失败，显式恢复成功。独立注入场景验证 Edge 的恢复按钮、重复取消和裁判修改后的版本冲突。PHP 控制器在内存适配器验证四组原始开关、冲突和响应重放。 |
| 服务启动和下一次明确开赛 → 桌面恢复 | Windows 回归在临时目录实际启动子进程，完成第一次文件移动后直接退出。父进程加载磁盘日志，遇到同名新文件时保留两份文件及待处理记录。另存新文件后按逆序恢复成功。母机清理遇到待处理日志时保留安装和身份目录。 |
| 比赛安排 → 逐机结果 | 临时 PostgreSQL 数据库填入三台设备的在途命令，Edge 显示两台已完成及第三个座位仍在执行；数据库回归另核对逐机更新时间。 |
| 资料选择 → 历史分发批次 → 补发预览 | 在 101 项资料中按名选到最早一项。四批各 300 台的逐机历史中，首批查询返回全部 300 条，Edge 勾选了其中唯一失败设备。所有补发继续使用原有预览和授权提交。 |
| Windows 键鼠接口通知 → 事件 → 处置 | Windows 开发机实际注册并注销通知，用合成的拔出、接入回调验证两条独立记录。数据库验证当前宿主授权、接收时座位范围、重传去重、同号异内容拒绝、旧宿主拒绝和处置保存。Edge 显示鼠标接入及座位并保存已处理记录。 |

键鼠通知缓存在本次服务进程中，独立线程发送。队列容量为 256，监测注册失败、恢复和队列溢出有专门事件。跨服务重启的未发送插拔记录可能缺失，原有健康采样仍用于核对当前数量。通知仅订阅键盘和鼠标接口的到达与移除。注销在线程退出时等待挂起回调结束。[Windows 通知生命周期](https://learn.microsoft.com/en-us/windows/win32/api/cfgmgr32/nf-cfgmgr32-cm_unregister_notification)

### 本地回归结果

- `pwsh -NoProfile -File scripts/check-rust.ps1` 通过 Windows release、格式、Clippy、109 项常规测试及 Credential Provider 构建。
- 独立临时 PostgreSQL 18 实例运行 Windows 构建产生的 `http-*.exe --ignored --test-threads=4 --skip concurrent_control_preview_commit_and_reconnect`，27 项通过。首次将数据库回归和浏览器测试放在同一测试库并行，部分建表超时、控制器锁竞争。改用独立实例，并修正新外设测试的 WSS 关闭步骤后通过。
- `cargo check --locked -p wccs-server -p wccs-protocol --all-targets --target x86_64-unknown-linux-gnu` 使用本机 Clang、llvm-ar 和 Debian amd64 头文件通过。它覆盖目标编译检查。
- `npm.cmd --prefix web run check` 通过 38 项测试、类型检查、格式检查、lint 和生产构建。Vite 仍有主 JS 包超过 500 kB 的提示。`python -m unittest discover -s scripts/tests -v` 通过 28 项。PHP 语法、仓库检查及 Git 空白检查通过。
- 回环浏览器和调度验证入口为本机忽略目录下的 `node local/capability-dec02-browser.mjs` 和 `node local/capability-dec02-schedule.mjs`。交付后的现场操作见[管理员走查](admin-workflows.md#开赛故障和现场处置)。启用新版定时开赛前应先升级 [DOMjudge 扩展](../../integrations/domjudge/README.md)。
