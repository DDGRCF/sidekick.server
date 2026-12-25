# Rig 委派与验收

## 已实现的边界

任务簿 Book 记录一轮请求，Worker 驱动对话决策，Dispatch 管理这一轮唯一在途的成员调用。创建新成员和给已有成员追加任务共用发送前的消息序号和回执判断。任务预算最多三个新会话，不能在一次决策中启动多个成员。停止或超时不会自动杀掉原生会话。

本轮出现未确认的结果时，Dispatch 进入 Blocked。转为独立会话后，Rig 不再跟踪该成员。未决的派工凭证跨轮次生效。收到新答复还要通过独立验收。

## 参考的实现

- [Hermes WaveGate](https://github.com/NousResearch/hermes-agent/blob/789b19489a7006db4804c1f92ba24b3995e10291/agent/subagents/waves.py#L107-L253) 将名额分配、失败结算和执行者退出分开。[超时测试](https://github.com/NousResearch/hermes-agent/blob/789b19489a7006db4804c1f92ba24b3995e10291/tests/agent/subagents/test_wave_slot_worker_exit.py) 要求清理完成后才允许复用名额。Docklet 原生会话可重复使用，对应边界是该次执行结束，不要求销毁整个会话。
- [Hermes 派工回执](https://github.com/NousResearch/hermes-agent/blob/789b19489a7006db4804c1f92ba24b3995e10291/agent/subagents/dispatch_receipts.py#L335-L375) 结合所有者和调用标识识别重试。已经派出但缺少确认时，不能直接再发一次。相同目标文本可能是两个合法请求。
- [Hermes 检查回执](https://github.com/NousResearch/hermes-agent/blob/789b19489a7006db4804c1f92ba24b3995e10291/agent/subagents/receipts.py#L222-L300) 根据真实工具结果记录检查结论，后续编辑和共享目录写入可能使通过结果过期。[验收测试](https://github.com/NousResearch/hermes-agent/blob/789b19489a7006db4804c1f92ba24b3995e10291/tests/agent/subagents/test_delegate_check_receipts.py) 覆盖不能证明单项检查成功的组合命令。
- [Codex 多 Agent 等待](https://github.com/openai/codex/blob/e5704dc1557174665ce8721e68004e06707ae34c/codex-rs/core/src/tools/handlers/multi_agents_v2/wait.rs#L88-L119) 区分消息、用户追加和超时。等待返回本身不提供验收结论。

## 派工、恢复与验收

Ledger 在本地工作区的 .dispatch.json 文件中原子登记轮次与原生工具调用编号的摘要、会话绑定、发送前的消息序号、前置步骤、返工来源、结论和可选的产物摘要。发送前必须落盘成功。最多保留 768 次尝试，超限按整轮淘汰，文件上限 1 MiB。不在凭证中保存指令、文件路径、模型回复或工具输出。相同轮次的重复调用被拒绝，重启后不自动重放。已超时的成员仍在运行时，后续轮次只能只读。原会话迟到的回复可解除占用，但不能补认验收通过。无法确认时由手机用户核对是否允许继续，计划任务不能自行解锁。

同一轮采用串行依赖链，每次新委派依赖前一步通过验收。未通过时不能换成员，只有对同一会话的追加请求可在审批后返工，保留原验收要求。转独立会话解除控制且不给后续步骤提供验收凭证。

验收使用当前模型的独立无工具推理。只传递本步要求、成员最终回复、成功工具结果数量，以及可选的工作区文本产物路径和最多 8192 字节的内容。失败或截断的工具结果、缺失的指定文件直接要求返工。无法判定、审批失效或模型出错时停止派工。超过 256 条消息或 16 KiB 的回复无法自动验收。后续派工前及整轮结束前复核指定文件摘要，变化后旧验收过期。只读文件检查沿用工作区路径限制，不运行模型建议的验收命令。

## 验收范围

当前不并行启动多个写入者。模型评审存在误判可能，工具成功计数不能证明特定测试套件通过。只对显式声明的单个文本文件核对完整内容摘要，未声明的文件、二进制文件和外部服务状态无自动版本保证。模型断线后重新采样会产生额外请求，不能保证提供商只计费一次。
