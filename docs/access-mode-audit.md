# 2026-12-17 App 访问控制核查

范围为 Android 0.3.15 和 Rust Bridge 候选 6bb760f4。以下结论来自出站请求、状态机和启动代码。没有修改真实账户、审批策略或对生产会话执行权限测试。

## 核查结果

Android 的 SessionViewModel.updateRuntimeMode 在服务端返回前更新选中状态。恢复未完成、请求失败或返回空配置时都可能留下新选项。BridgeService.set_session_config 在只指定模式时直接调用 SingleSession.configure，更新内存并广播配置。没有检查已有任务是否正在运行，也没有收到 CLI 确认。界面选中值不能证明当前轮或下一轮已经按该模式执行。

| 驱动 | 新建和历史恢复 | App 单独切换后的行为 |
| --- | --- | --- |
| Codex | thread/start 和 thread/resume 没有覆盖审批策略和沙箱 | 四种模式构造的 turn/start 完全相同，运行中追加也没有传递新权限 |
| Claude | 初始化后可能发 set_permission_mode。受控审批不发送，两个自动选项均映射为 acceptEdits，失败未校验 | 本次不发控制请求。原地重启会再次使用内存中的选择，可能延迟生效 |
| OMP | 启动参数 --approval-mode 映射为 always-ask-cached、write 或 yolo | 当前进程不变。原地重启将按内存记录构造新参数 |
| Pi | 仅启动 RPC 和可选恢复参数 | 未下发权限切换，实际受 Pi 和扩展控制 |
| Agy、Devin、OpenCode、Grok | 使用各自 ACP 启动参数 | 可转发审批请求，但权限选项没有映射到原生权限配置 |

启动和恢复时 LaunchSpec.session_spec 未传入实际模式，SingleSession.new 对所有驱动统一宣告四个选项并默认显示受控审批。原地重启通过 maintenance.rs 取当前配置，历史恢复通过 sessions.rs 重新解析本地默认值。两种路径对未确认的选项处理不一致。

## 修复验收建议

1. 能力按驱动和实际握手结果发布。RPC 识别独立于支持的权限模式列表。没有可证明的权限状态时显示由 Agent 管理，拒绝伪造的设置请求。
2. 只展示可验证的模式，审批和沙箱范围分别核实。禁止把不询问直接解释为完全访问。历史选择未经确认不能自动放宽权限。
3. 切换前说明生效边界，运行中禁用无法即时执行的切换。以原生成功响应或后续有效配置为准，超时、拒绝或迟到的旧回复不改变当前选中状态。
4. 分别测试新建、恢复、空闲、运行中、下一轮、原地重启和收紧权限。用隔离目录及模拟 CLI 检查原生请求和拒绝路径，避免只断言 App 回显。

## 复现依据

隔离探针对八个驱动分别构造新建与恢复的 LaunchSpec，检查返回的模式与候选列表，再比较四种 Codex 模式的 turn/start 请求和 Claude 的模式映射。两组探针均复现上述问题。原始记录位于本机 /tmp/oms-inline.Jc2nmcPY/audit。未使用真实 CLI 逐个执行读写或检查系统级隔离。

## 修复后的行为

| 驱动 | 可见选项 | 生效及失败处理 |
| --- | --- | --- |
| Codex | 只读审批、工作区写入、完全访问 | 前两项分别使用 readOnly 和 workspaceWrite，均使用 on-request。完全访问同时要求 never 和 dangerFullAccess。空闲时提交设置，等待成功响应与同线程设置通知，影响下一次输入 |
| Claude | 默认审批、自动接受编辑、自动审批。仅原生进程已处于 bypassPermissions 时提供完全访问 | 通过 default、acceptEdits、auto 区分三类。核对 CLI 返回的 mode，不主动添加绕过权限的启动参数 |
| OMP | 只读显示启动设置 | 未显式配置时使用 always-ask-cached。启动支持 write 与 yolo，RPC 不提供已验证的热切换 |
| Pi、Agy、Devin、OpenCode、Grok | 由 Agent 管理 | 无通用权限开关，拒绝模式写入。原生提问和逐项审批继续独立处理 |

隔离空目录下的本机 CLI 验证了 Codex 从只读到工作区写入、完全访问再收紧到只读的设置通知。Claude 对 default、acceptEdits 和 auto 返回匹配值，对 bypassPermissions 返回拒绝。未用生产会话执行文件写入或命令授权。自动化检查覆盖恢复、运行中拒绝、不同线程通知、回执缺失及拒绝。CLI 拒绝保留已确认状态，无法确认时清除当前选择。下次恢复或重启按新的握手结果显示，不重放之前的授权。
