# Rust Bridge 与 App 的 V3 设计

本文件决定 Rust 实验分支的应用协议和目录边界。旧审查记录描述问题来源，实际交付状态见 [进度](progress.md)。HTTP 路径、Relay L1 注册、Noise 密钥与 L2 密文路由独立演进。禁止在生产连接上试切协议。

## 为什么更改

中断时发送方构造 V3，生成器仍只接受版本 2。启动目标在调用方与生成代码里名称不同。当前审批接口只传字符串，ACP 甚至会把未知决策替换为唯一可选项。必须保证非法输入在触发进程或写入前失败。

## 协议决策

沿用 protobuf 包名和文件路径，避免把语言命名空间当作协商字段。应用版本只取 Frame.version，必须为 3。首个请求是 Hello，必须声明 chat_identity_v2，表示消息身份规则。握手成功前禁止读取历史和执行操作。重复 Hello、倒退或重复请求号均拒绝。握手失败允许用更大的请求号重试。断线后创建新的连接状态。

| 方向 | id | reply_to | 处理 |
|---|---|---|---|
| App 请求 | 正数递增 | 0 | 先验证再执行，同连接拒绝重放 |
| Bridge 响应 | 正数 | 请求号 | Ack 只表示对应操作已成功 |
| Bridge 会话事件 | 0 | 0 | 按连接和会话递增 event_seq |
| App 单向 Presence | 0 | 0 | 不占请求号 |

消息 seq 属于 conversation_id。草稿 revision 属于 turn_id。重连清除事件水位，按已提交消息 seq 续订。出现缺口先补历史，禁止自动重发用户输入。同一请求跨连接没有恰好一次保证。

| 请求 | 必填分支 | 错误与恢复 |
|---|---|---|
| GetMessages | cursor 为 after_seq 或 before_seq。before_seq 为 0 表示首屏 | 返回 latest_seq 和 reset_reason。游标超过最新位置时丢弃旧水位重新取首屏 |
| StartSession | target 为 native、attach_existing 或 pty。尺寸仅在 pty 内，行列各限 1 到 1000，暂只启动新终端 | 挂接要求工具、规范工作区、对话同时匹配且只有一个活跃实例。找不到时禁止自动新建 |
| RespondRuntimeRequest | response 为 approval、answers 或 cancel | 按 session_id 和 request_id 取待处理项，检查问题和允许选项，写入成功才结清。取消仅作用于一个请求 |

为防止两个互斥动作被不同解码器解释成不同结果，Bridge 在解码时拒绝同一请求中重复出现的 oneof 字段。缺少必填分支返回 INVALID_ARGUMENT。未实现的后端返回 UNSUPPORTED。失败响应不得泄露路径、令牌、原始问题或答案。保留已删除字段号。协议源是 proto/sidekick/v1/remote.proto，通过 make gen-frames 生成。App 在独立分支从同一源生成绑定，先完成 Hello 再恢复订阅。

## 目录和所有权

| 目录或文件 | 负责 | 依赖限制 |
|---|---|---|
| src/frames.rs 与 frames/validation.rs | 生成的编解码和手写的应用校验 | 禁止依赖网络、进程或 Bridge |
| src/relayclient | 限长、压缩、Noise、重连 | 传入解密后的帧，单写者发送，不保存业务状态 |
| src/bridge/remote_handler.rs | 请求映射与错误转换 | 通过后端接口调用服务，禁止直接操作子进程 |
| src/bridge/remote_handler/connection.rs | 握手、请求水位、按会话管理订阅 | 每条连接独占，断开释放所有订阅 |
| src/bridge/remote_handler/subscription.rs | 过滤、事件身份与有界配额 | 只合并同轮草稿，关闭和异常需向调用方报告 |
| src/bridge/service.rs | 工作区授权、选取实例、Agent 生命周期 | 取出句柄后释放全局表锁，再执行 I/O |
| src/runtime/response.rs 与各驱动 | 问题建模、校验、生成 Provider 响应 | 不持有连接引用，禁止推测审批选项 |
| src/session.rs | 消息、草稿、待处理请求 | 保持单一状态源，订阅上限由 Bridge 管理 |

保留单 crate。连接持有订阅，订阅持有配额，释放顺序由 Drop 保证。全局最多 32 个远端订阅、16 个受管 Agent。连接以双端队列轮流读取订阅。替换同一会话时复用配额，先建立新订阅，成功后才释放旧订阅。每次写操作以实际结果为准，失败不得产生已解决事件。生成文件之外的业务规则可独立审查。

## 实施与验收顺序

1. 分离生成与校验，统一版本，调整现有样本。分别检查缺版本、旧版本、超长明文与压缩输入。
2. 拆分连接与订阅，拒绝握手前请求、重放与重复握手。确认旧连接退出不影响新连接。
3. 对齐分页、启动和答复分支。核对首屏、断线追赶、挂接冲突、未提供的选项、重复答复和取消。
4. 串行执行受限生成、格式、静态检查与 lint。测试阶段单独使用隔离的模拟 Agent 和回环连接验证，记录峰值、漏帧和恢复耗时。
5. App 与 Bridge 成对切换。真实 WebSocket、配对、终端流和设备验收独立记录。上线前可切回原 Go 与 App 组合，禁止在同一连接降级。

## R3.6 出站连接

先接隔离环境已有固定公钥的设备。启用参数为 `serve --relay-dir /tmp/独立目录`。目录独立存放 device.json、credentials.json、identity.key、peers.json。Relay 地址必须与设备登记一致。仅允许显式回环 IP 和端口，外部地址和 WSS 不降级。未传参数时本地控制面单独运行。

1. net/ws.rs 负责 RFC 6455 两端掩码、分片、控制帧和消息上限。101 响应只发送 Upgrade 连接头。失败短写或超时必须终止有序流。
2. relayclient/transport.rs 负责 /ws/device 升级、L1 注册、心跳和退避。Bridge 只在本地监听就绪后启动它。断开销毁所有 Noise 和订阅状态，下次连接重新加载凭据。
3. relayclient/router.rs 只接受固定身份的 KK，握手完成后建立独立 RemoteConnection。按 UUID 分流，先解密重组再解压并验证 V3。回复和订阅共用一个写入者。每轮限制事件数量，避免占满读取时间。
4. 每连接最多 8 个设备，每设备未重组的明文总量上限 8 MiB。App 离线释放对应资源，停止服务唤醒退避。隔离验收覆盖握手、分片间超时、重放、断线清理和写失败。首次配对、外部 TLS 和令牌轮换单独验收。

## 本地控制面

ctl 沿用本地 Unix socket 的 JSON 契约。CLI 解析参数后复用 ControlRequest 和响应编码，capture 输出 ANSI，其他会话命令输出 JSON，status 保持已有输出。ctl stop 必须指定会话 ID，进程退出仅通过顶层 stop。客户端在读取时限制响应为 16 MiB，禁止先分配任意长度的字符串再判断。

## ACP 长轮次

Bridge 写入 session/prompt 后即可确认投递。轮次完成由原 stdout 读取线程按请求 ID 收尾，接收循环必须能继续处理权限请求与取消。每个 ACP 实例只允许一轮在途，忙时拒绝新输入，禁止自动重试。首个关联事件先提交用户输入，工具前提交已生成文本，结束时提交剩余文本。轮次一直保留到对应响应或进程关闭，允许人工中断。握手结果须绑定到 SingleSession，恢复时拒绝不同的对话 ID。

同一对话、同一轮次中，单独的工具调用和结果以消息 ID、角色和 call_id 确认归属。收到后续快照时沿用原 seq，未提供的名称和参数继承原值，完成后不回到运行中。跨用户消息禁止复用工具位置。

## R3.7 恢复与分页一致性

复现基线为 c784050 加 R3.6 工作树。用 550 条合成记录请求 after=10、limit=20，旧注册表给 latest_seq=30，before=31 则给 0。原生恢复传空历史，下一条消息从 1 开始，订阅与磁盘分页可能互相覆盖。

- history 的各 Provider 只生成有序快照。Registry 在同一快照上取窗口及最后序号。增量缓存用共享只读快照，命中需同时核对文件身份、长度、修改时间。逐行读取限制单行 16 MiB，保留未完成末行的起始偏移。
- BridgeService 负责启动占位。同一个工具与对话只能由一个原生会话恢复。启动前核对可恢复标记、规范化工作目录、对话和从 1 连续递增的序号。单次恢复最多 16384 条，按缓存相同口径估算最多 8 MiB。超限明确拒绝恢复，仍允许分页浏览。不得截尾重编号。失败释放占位，关闭的进程不占新启动名额。
- SingleSession 在启动读线程前接收历史。ACP 加载期间忽略重复回放的对话内容，保留用量更新。新消息接续历史序号。运行时由同一状态机提供订阅、ctl 和 V3 分页，停止后由 Provider 提供。分页默认 100 条，上限 500。去掉尚未实现的 terminal 能力声明。
- 验收覆盖尾页、向前、向后、追平、超前、恢复后第一条提交与加载回放。历史解析仍为同步操作，预算限制恢复时的常驻副本，不保证 Provider 解析峰值或后续会话内存。跨进程重启后若工具改写历史仍需另行设计快照代际。

订阅快照在同一把会话锁内取最后一条用户消息的序号。after_seq 可能指向工具结果，不能充当草稿轮次。首屏默认 100 条，上限 500。游标超前或增量超过 500 条时，先发 Reset 再送尾窗，客户端通过 before_seq 补早期历史。重订阅同轮不能回退草稿修订号。单份缓存估算超过 24 MiB 时只返回给本次调用者，不留在 LRU。

草稿在用户消息之前到达时，临时轮次只供展示。真实用户序号独立保存，后续即使小于临时轮次也应接管。重用同一 SID 时核对 conversation_id，换对话时清空轮次并保持连接事件号连续。停止会话先关闭进程再按实例身份移除，防止旧停止请求移除已重启的会话。

## A1 历史改写与断线恢复

判定改写不能只看 `latest_seq`：550→550 等长替换后水位不变，旧游标会静默拼接两条不同的链；同轮工具状态推进又会误报改写。

- **消息锚点**：`MessageAnchor { seq, message_id }` 是客户端已确认的「在 seq 处看到的消息身份」。`GetMessagesRequest.anchor` 必填（全新协议，不兼容旧客户端）：缺失或 seq/id 为空的请求返回 `INVALID_ARGUMENT`，不做旧链静默拼接。服务端从同一份快照校验：seq 处存在且 `id` 相同才算链延续；seq 缺失或 `id` 不同即判定改写，返回 `RESET_REASON_HISTORY_REWRITE` 与当前尾窗（默认 100、上限 500 条，`has_more` 表示更早可补），客户端必须丢弃旧响应并用尾窗替换本地链。
- **不误报**：普通追加只延长尾部，锚点仍在；同轮工具状态更新保留消息 `id`（只改 parts），不算改写；只有 `id` 变化或缺失才算。截断（550→120）使锚点 seq 超出水位，带锚点时归为改写而不是 `CURSOR_AHEAD`。
- **跨进程**：锚点由磁盘快照重算，不依赖内存代际，进程重启后同样成立。增量缓存的文件身份/长度/修改时间校验只用于缓存命中，不参与改写判定。
- **失败场景**：改写前发出的旧分页请求在改写后到达 → 锚点不匹配 → 响应带 `HISTORY_REWRITE` 与当前尾窗，旧请求不能覆盖新链。同 SID 换对话由 `conversation_id` 戳在消息与订阅上区分；会话内轮次在对话变化后重置，连接 `event_seq` 保持连续。
- **断线恢复输入**：`Input` 确认仅在收到 Ack 后 `commit_input`；投递结果不明（超时/断线）时不自动重发，保持未知，由用户重新发起。
- **不改线**：`SubscribeRequest.after_seq` 仍按 `SingleSession` 游标判定（超前或缺口 > 500 先发 `Reset` 再送尾窗），会话内草稿与待决审批随尾窗恢复。

## A2 慢任务与心跳

复现：`Router::binary` 在 Relay 读循环里直接调用 `RemoteConnection::process_request` → `BridgeService`，磁盘解析、启动握手的同步子进程（最多 30 s）会占住整条 WS 读循环，同一连接上的心跳与其他设备的事件一起停摆。

- **不在读循环里做慢操作**：`RemoteConnection::process_request` 只做帧校验、请求号递增与快帧（Hello/Ack/Presence/Unsubscribe/Keys/PtyWrite/RespondRuntimeRequest 等）。慢帧（`GetMessages`、`ListHistory`、`GetMedia`、文件/工作区读取、`StartSession`、`HandoverSession`、`CompactSession`、`BtwQuery`、`ListCommands`）进入每连接的 dispatch 队列，`process_request` 立即返回 `None`。
- **单一写者**：只有读循环线程写 `WsStream`。worker 不持 WS，结果通过 `(连接实例键, request_id)` 结果表回到读循环，由读循环转成响应帧发送。连接实例键沿用 `peer_id#N`，旧实例的结果在键不匹配时丢弃，不会送入新连接。
- **有界队列与截止时间**：队列按条数与字节数双重上限（16 条 / 1 MiB，超出返回 `UNAVAILABLE`「request queue full」）；每个慢请求按 `frame_timeout` 取截止时间（120 s / 30 s），到点由读循环回 `Error(TimedOut)`，worker 完成后若已过期或已取消则丢弃结果。
- **取消与生命周期**：断开连接把该实例未完成的请求标记取消（worker 开始前与完成回送时各检查一次）；已启动的可恢复会话仍归 `BridgeService` 所有，不随连接丢失而杀进程。同会话写操作保持有序：同一连接的慢请求串行（按入队顺序），跨会话并行。
- **心跳**：读循环保持 20 s 主动 ping、55 s 无入站判定超时；慢请求不再影响心跳与其他设备的事件投递。
- **验收**：模拟 Agent 阻塞超过一个心跳周期时，另一对端仍能收到 Ack、事件与心跳；队满返回明确错误；旧连接结果不进入新连接；启动失败释放 SID 与占位。ACP 缺失完成响应要有超时与中断用例，且超时不能推断「输入未送达」。

## A3 长会话内存

复现：长会话（10 万条消息）叠加多订阅者与一个不读的客户端时，订阅队列此前经 `sync_channel(128)` 中转，通道里的 128 条大工具输出不受任何字节预算约束；`SingleSession.messages` 也没有上限。

- **预算**：消息保留 `SESSION_MESSAGE_COUNT_LIMIT=10_000` 条、`SESSION_MESSAGE_BYTES_BUDGET=32 MiB`（按 protobuf 编码 + 96 B 固定开销估算）；订阅队列 `SUBSCRIBER_BYTES_BUDGET=4 MiB`；缓存沿用 24 MiB。阈值按「单会话可完整重放一屏以上、仍小于一个按 100 条/500 条分页的窗口」估算，不依赖机器内存。
- **拒绝而非截断**：超预算的 `append` 返回 `None`、`seed` 整体拒绝，已提交消息的 `seq` 不变；订阅队列超预算丢弃非终态事件、计数并补 `Reset`，客户端重拉快照或按 `before_seq` 补页。任何路径都不截尾重编号。
- **旧页可恢复**：live 会话的内存消息不做淘汰（拒绝继续积压）；磁盘历史始终由 Provider 分页重读，因此「不留在内存」的那部分仍是权威副本。
- **队列直达**：`Subscription` 从会话队列直接读取（`Condvar` 超时），删除每订阅一个 drain 线程与 128 条通道，预算统计覆盖全部积压；`memory_usage()` 暴露消息条数/字节、订阅数、队列字节与丢弃数。
- **并发读取合并**：`TranscriptCache` 对同一文件只允许一个在途解析，其余调用者等待后重新命中缓存；不同文件并行。解析在全局缓存锁外进行（`take_for_append` 只独占条目），不持锁读盘。
- **未测**：真实设备上的 RSS、线程数与首屏耗时没有测量数据；预算阈值在长历史/大工具输出下未做压力验证。

## B1 配对公钥保存失败

复现：`SessionManager::finalize_xx` 忽略 `peers.pin` 的结果，`peers` 为 `None`（没有存储路径）时也返回 `Paired`；`PeerStore::pin` 先把公钥写进内存再落盘，写盘失败时内存与磁盘不一致——重启后固定公钥丢失，但本次连接已按「已配对」继续转发业务帧。

- **落盘优先**：`PeerStore::pin` 计算新映射 → 写盘成功后才替换内存；无路径、目录不可写、写入失败都返回错误且内存不变。
- **失败即清理**：`finalize_xx` 在静态公钥长度不是 32、没有存储、或写盘失败时移除半建立 Noise 会话、清零一次性 PSK、返回 `Rejected`，并丢弃本应发给对端的完成包（对端不会误以为配对成功）。
- **一次性凭据**：PSK 使用一次即消费——成功、失败都清零；过期的 PSK 在拒绝时立即擦除。
- **重启**：只有固定成功的设备能通过 KK；错误身份返回 `PinMismatch`。
- **未测**：真实磁盘满/只读挂载只以 `/proc` 不可写路径模拟；多设备并发固定同一文件未做压力测试。

## B3 Relay 背压与退出

复现：`Hub::broadcast_status` 与 `route_binary` 在 `Mutex<Hub>` 内直接调用 `transport.send`，慢设备的写阻塞会占住锁，其他设备的路由与广播一起停摆；服务端没有主动心跳、没有写队列上限，进程也没有退出路径。

- **锁内只取句柄**：`Hub::status_broadcast` 返回 `(载荷, 目标列表)`，`Hub::plan_route` 返回 `Forward{目标,帧}`/`Offline{提示}`；发送全部在读循环的锁外完成，慢设备不影响其他连接。`route_binary` 保留为单线程便捷入口，测试直接覆盖 4429 路径。
- **有界写队列**：每连接一个写线程与 `SyncSender` 队列（默认 256 条），`send` 不阻塞；队列满（`try_send` Full）或连接已关闭时按 `CLOSE_BACKPRESSURE=4429` 标记关闭，写失败按 `1001`。写线程在退出前尽力发出关闭帧（`write_timeout` 默认 5 s）。
- **服务端心跳**：20 s 主动 `ping`，55 s 无入站关闭为 `1001 idle timeout`；读循环按 200 ms 轮询，兼顾心跳精度与退出延迟。参数由 `RelayLimits` 注入（测试用小值）。
- **退出**：`RelayState::shutdown` 置位后 `serve` 停止接入（nonblocking accept + 20 ms 轮询），连接线程在一个读轮询周期内以 `1001 server shutting down` 关闭，`wait_idle(5 s)` 等待线程退出，端口立即可复用。
- **验收**：`tests/relay_backpressure.rs` 覆盖「对端断开后正常设备不阻塞且收到 `peer_offline`」「替换连接后旧连接退出不误删新连接」「shutdown 后连接线程清零且端口可重绑」；慢消费者 4429 由 `tests/relayhub_routing.rs` 的记录型传输覆盖。
- **未测**：真实慢读客户端（TCP 接收缓冲耗尽）未做端到端压力验证；WSS/TLS 与多用户并发未覆盖。

## C2 远端运行时接线

复现：远端 `GetSessionConfig/SetSessionConfig/ListCommands/BtwQuery/CompactSession/Get/Set/ClearAgentDefault` 与 `ListSessions.quotas_only` 全部落到 `_ => unsupported`，App 面板能发出的操作在 Bridge 侧根本没有调用路径。

- **契约**：`LocalBackend` 为这 9 个能力提供默认 `unsupported` 方法，`BridgeService` 覆盖实现；错误带类型化 `ErrorCode`（NOT_FOUND / FORBIDDEN / INVALID_ARGUMENT / UNAVAILABLE）。
- **配置**：`GetSessionConfig` 返回 live 会话的实时配置；`SetSessionConfig` 只更新非空字段（模型、思考级别、运行时模式），未知会话返回 NOT_FOUND。
- **压缩**：`CompactSession` 在 live 会话上走 `SingleSession::begin_compact`；忙时返回 `started=false` 加状态文案，关闭/未知会话返回 NOT_FOUND。
- **Agent 默认**：读写状态目录的 `agent-defaults.json`（`agent_defaults_rpc`），工具不在允许名单返回 FORBIDDEN，写盘失败上报 UNAVAILABLE。
- **旁白**：`BtwQuery` 校验问题与会话工具，复用 `runtime::btw::execute_btw`（ProcessRunner）；空问题 INVALID_ARGUMENT、未启用工具 FORBIDDEN。
- **额度**：`quotas_only` 返回 `tool_quotas()`（无 Provider 时为空数组），不从模型或用量推断套餐。
- **命令目录**：`AgentSession` 缓存 Agent 声明的斜杠命令（`DriverEvent::Commands`，整体替换含清空）；ACP 解析 `available_commands_update.availableCommands`，Claude 解析 `initialize` 响应的 `response.commands`，非法名称（空/含空白）被过滤；`ListCommands` 返回该快照。
- **未完成**：Pi/OMP 原生驱动仍未迁移；旁白真实 CLI 与额度 Provider 实例未做端到端验证；Codex 没有命令声明协议。

## C3 终端输入与尺寸（第一部分）

复现：`PtyWrite`/`PtyResize` 帧此前落到 `_ => unsupported`，终端面板的键入与尺寸变化无法到达会话。

- **契约**：`LocalBackend` 增加 `pty_write` / `pty_resize`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 转成 `Ack` 或类型化错误帧。
- **写入**：复用器会话只接受文本（走 `mux.input` 字面粘贴）；含控制字节（除 `\t`/`\n`）时明确返回 `UNSUPPORTED`，不把控制序列当文本写入。原生 PTY 写入尚未接入。
- **尺寸**：`pty_resize` 按 `clamp_pty_dimensions` 夹取后调用 `Tmux::resize_window`；`force` 目前只参与协议，不改变行为。
- **未完成**：Screen/PTY 订阅、HandoverSession/SwitchToTerminal、写入所有者与只读观察者、断线释放、zellij 尺寸；在完成这些与端到端验证前不声明 terminal 能力。

## C4 工作区浏览（第一部分）

复现：`ListDir`/`ReadFile` 之前落到 `_ => unsupported`，App 的文件浏览与只读查看没有调用路径。

- **契约**：`LocalBackend` 增加 `list_dir` / `read_file`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `ListDirResp`/`ReadFileResp` 或类型化错误帧。
- **边界**：先用 `BridgeConfig::validate_workspace` 校验请求的 `cwd`（工作区外返回 `FORBIDDEN`），再交给 `workspace_browse` 的解析器；`../` 逃逸、符号链接指向工作区外、非目录/非普通文件都由该模块拒绝。
- **读取**：`read_file` 的 `limit` 语义沿用浏览模块（0 为默认块、>= sentinel 为整包下载），越界偏移与缺失文件分别返回 `INVALID_ARGUMENT`/`NOT_FOUND`。
- **未完成**：ListFiles（工作区索引）、GetWorkspaceContext（git/nvim 进程）、GetMedia/UploadMedia、BrowseHostDirs/AddWorkspace、OpenInNvim；这些能力在完成与端到端验证前不声明。

## C4 媒体上传与读取（第二部分）

复现：`GetMedia`/`UploadMedia` 之前落到 `_ => unsupported`，App 上传附件与取回媒体没有调用路径。

- **契约**：`LocalBackend` 增加 `get_media` / `upload_media`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `Media`/`UploadMediaResp` 或类型化错误。
- **上传**：`upload_media` 从 `session_id` 解析会话 cwd（live Agent 优先，其次状态目录记录），再用 `validate_workspace` 校验；分块、总大小、偏移、并发块与 sha256 校验全部由 `UploadStaging::receive_upload_chunk` 负责，提交到 `.sidekick/attachments/` 且同名文件带哈希前缀避免覆盖。
- **读取**：`get_media` 走 `MediaStore::get_chunk`（按偏移分块），未知 id 返回 `NOT_FOUND`。
- **文件索引**：`ListFiles` 先校验 cwd，再走 `workspace_index::scan_workspace_files`（git 可用时 `git ls-files`，否则目录遍历，最多 4000 条），查询用 `filter_and_rank_files` 过滤排序，`limit` 默认 200、上限 1000。
- **工作区上下文**：`GetWorkspaceContext` 校验 cwd 后跑 `git status --porcelain=v1 -z --branch`、`git diff [--cached] --numstat -z` 与（按需）两段 diff，经 `merge_git_workspace` 合并未跟踪文件预览；nvim 服务器按 `state_dir` 匹配，未连接时 `nvim_connected=false`。
- **未完成**：BrowseHostDirs/AddWorkspace/OpenInNvim；媒体 id 注册链路（消息内联图片 → MediaStore）未接；nvim 当前文件快照未查询。

## C3 屏幕订阅（第二部分）

复现：`Subscribe` 里 `streams=[SCREEN]` 之前直接返回 `UNSUPPORTED`，App 的终端面板没有数据源。

- **契约**：`LocalBackend` 增加 `capture_screen(id, lines)`（默认 `UNSUPPORTED`），`BridgeService` 用 `mux.capture` 返回 `Screen`。
- **订阅**：`RemoteConnection` 为每个 `session_id` 维护一条屏幕订阅；`Subscribe` 里只要 `plan.want_screen` 就登记，若同时没有 messages/notify 流则只回 Ack（不占消息订阅配额）。`Unsubscribe` 同时移除屏幕订阅。
- **轮询与去重**：每 120 ms 抓一次屏幕，按 ANSI 内容 FNV-1a 哈希去重；内容变化才发 `SessionEvent::Screen` 并递增 `revision`（从 1 起单调递增）。事件仍走 `ChatSeqTracker` 盖 `event_seq`，并做 V3 身份校验。
- **未完成**：`STREAM_PTY` 真字节流（需要原生 PTY 会话与所有者模型）、HandoverSession/SwitchToTerminal、只读观察者/写入所有者与断线释放；`BridgeService::capture_screen` 的 tmux 端到端未测。

## C4 主机目录浏览（第三部分）

复现：`BrowseHostDirs` 之前落到 `_ => unsupported`，App 的「添加工作区」流程无法浏览主机目录。

- **契约**：`LocalBackend::browse_host_dirs`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `BrowseHostDirsResp`。
- **允许根**：`workspace_manage::allowed_host_browse_roots` 只给 home 与已登记工作区（解析软链接、去重、只留目录）；空路径回落到 home 或首个根，越界路径返回 `FORBIDDEN`。
- **条目**：只列目录，默认跳过隐藏目录（`include_hidden` 可开），`is_workspace` 按允许根匹配，`is_git_repo` 看 `.git` 存在。
- **未完成**：`AddWorkspace`（需要可变配置/持久化）与 `OpenInNvim`（外部 nvim 进程）；主机浏览的权限边界仍以 home/工作区为准。

## D1 管理端静态界面

复现：基线把 Next.js 静态导出嵌进 Go 二进制并挂在 `/admin/ui/*`；Rust 侧该前缀落到普通路由（404/501 或 bearer 校验），管理界面直接不可达。

- **挂载**：`dispatch` 在任何鉴权/管理员校验之前识别 `/admin/ui` 及其子路径（前缀边界按 `/` 判断，`/admin/uix` 不算），静态资源不参与 bearer 校验（与基线 `r.Any` 挂载一致）。
- **缺少资源**：Rust 二进制暂未打包前端，所有路径返回与基线一致的「admin UI 未构建」说明页（`200 text/html`），不读文件系统，因此路径穿越不会泄露主机文件。
- **未完成**：真正的 `dist` 资源嵌入（需要 `make admin-ui` 的静态导出与 build 脚本接入）；当前只保证路由可见与安全行为。

## D1 进程信号与优雅退出

复现：`sidekick-relay` 进程没有信号处理，SIGTERM 直接终止进程，既不停止接入也不等待连接收尾；bridge 的 ctl stop 有路径，但外部信号无效。

- **relay**：SIGINT/SIGTERM 经 `signal-hook` 转到 `RelayState::shutdown()`；`serve` 停止 nonblocking accept、连接在 200 ms 读轮询内以 `1001 server shutting down` 关闭，`wait_idle(5 s)` 后进程正常退出（退出码 0）。
- **bridge**：信号转到 `SocketServer::close()`，主线程的本地 socket 服务返回后 drop stop 通道，relay worker 退出；与 `ctl stop` 走同一收尾路径。
- **依赖**：新增 `signal-hook =0.3.18`（仅二进制用，库层不依赖），审查记录见 [依赖准入](tech-stack.md#d1-signal-hook-依赖审查2026-12-15)。
- **验收**：`tests/relay_signal.rs` 启动真实 relay 进程、等端口可用后 `kill -TERM`，断言 10 s 内以 0 退出。

## C4 在 nvim 中打开（第四部分）

复现：`OpenInNvim` 落到 `_ => unsupported`，App 的「在编辑器中打开」不可用。

- **契约**：`LocalBackend::open_in_nvim`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `OpenInNvimResp`。
- **行为**：先按 `validate_workspace` 校验 cwd；用 `matching_nvim_servers` 在 `state_dir` 里找匹配 server。没有实例时返回 `opened=false` + 提示文案（不是错误，客户端据此引导用户先开编辑器）。有实例时生成 resume 命令与 Lua 打开模板（`render_open_command`），执行 `nvim --server <sock> --remote-send`，失败按 `UNAVAILABLE` 上报。
- **未完成**：请求去重单飞（并发/重试共享一次打开）、`stop_remote_rpc` 的交接语义、nvim 返回结果的解析（当前只看进程退出码）。

## C4 添加工作区（第五部分）

复现：`AddWorkspace` 落到 `_ => unsupported`，App 无法创建新目录并把它加入工作区列表。

- **契约**：`LocalBackend::add_workspace`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `AddWorkspaceResp`。
- **目录**：`folder_name` 非空时按 `parent_path` + 名字创建（`..`/`.`/含 `/` 拒绝、已存在返回 `created_dir=false`）；只给 `path` 时必须是允许根下的现有目录。
- **登记**：`register_workspace` 且路径未登记时追加到运行时列表并同步媒体白名单；`with_config_path` 设置的配置文件会写回（保留其他 TOML 字段），写回失败回滚内存并上报 `INTERNAL`。
- **运行时列表**：`validate_workspace` 改走动态 `workspaces` 快照，`AddWorkspace` 立即对新目录生效（含 `ListDir`/`ReadFile`/`ListFiles`/上下文/主机浏览）。
- **未完成**：Go 的并发单飞（同一目录并发登记）与审计动作未做；写回是整表重写。

## C3 PTY 字节流（第三部分）

复现：`STREAM_PTY` 之前直接返回 `UNSUPPORTED`，App 的原生终端渲染没有字节源。

- **契约**：`LocalBackend` 增加 `open_pty`/`read_pty`/`close_pty`（默认 `UNSUPPORTED`/空）；`BridgeService` 用 `PtyAttachment` 为每个 `session_id` 打开真实 PTY（cwd 来自 live Agent 或状态记录并校验工作区，shell 由 `resolve_default_shell` 决定）。
- **订阅**：`Subscribe` 的 `want_pty` 先 `open_pty`（失败回错误帧），再登记每会话一条 PTY 订阅；`Unsubscribe` 与连接 drop 都会 `close_pty`。
- **读取**：20 ms 轮询 `read_pty`（每次最多 64 KiB），读到数据即发 `SessionEvent::PtyOutput{data, cols, rows}`（经 `ChatSeqTracker` 盖戳与 V3 校验）；读失败丢弃订阅。
- **写入/尺寸**：`PtyWrite` 优先写 PTY（无 PTY 时回退到复用器字面粘贴）；`PtyResize` 优先 `PtyAttachment::resize`（`resolve_resize` 夹取），无 PTY 时回退 `resize-window`。
- **未完成**：多观察者/写入所有者模型、本地 attach 计数（`PtyAttachCounts`）与断线释放策略、shell 注入与终端模式细节。

## C3 会话交接（第四部分）

复现：`HandoverSession` 之前落到 `_ => unsupported`，App 无法把当前工作交给另一个工具会话。

- **契约**：`LocalBackend::handover_session`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `HandoverSessionResp`。
- **校验**：`source_session_id` 必填；`target_tool` 与 `target_session_id` 至少一个；目标不得等于源；备注上限 32 KiB。
- **源解析**：先查 live Agent（tool/conversation/cwd），否则查状态目录记录；cwd 必须通过工作区校验（越界 `FORBIDDEN`）。
- **目标**：指定 `target_session_id` 时必须存在且可恢复；否则按 `target_tool` 启动新会话（工具必须启用，否则 `FORBIDDEN`）。
- **提示**：备注 +（`include_context` 时）源会话最近 200 条消息的上下文；两者都空则 `INVALID_ARGUMENT`；提示通过 `input` 投递。
- **未完成**：请求单飞去重（重试不重新启动）、`write_agent_reference` 参考文件与审计、`SwitchToTerminal`、所有者/观察者与断线释放；完整交接需要真实 Agent 进程，当前只覆盖校验与选择路径。

## C2 Pi/OMP 原生驱动

复现：`start_session` 只识别 codex/claude/ACP，`pi`/`omp` 会话走到 `ACP driver unavailable`；App 的 Pi 会话无法启动。

- **命令行**：`pi --mode rpc [--session <resume>]`；`omp --mode rpc --approval-mode <yolo|write|always-ask-cached> [--resume <resume>]`，approval-mode 由本会话运行时模式映射（FullAccess→yolo、Auto*→write、其余 always-ask-cached）。
- **驱动**：`PiDriver` 翻译 RPC 事件——`agent_start/end`（Running + 草稿起止）、`message_start`（模型）、`message_update`（thinking/text 增量 → 草稿）、`message_end`（content blocks → 助手消息，`toolCall` 转工具部件、`errorMessage` 转 Error）、`available_commands_update`（命令目录）、`extension_ui_request`（confirm→审批、其余→用户输入）。
- **写入**：提示 `{"type":"prompt","message":…,"streamingBehavior":"steer"}`；中断 `{"type":"abort"}`；UI 答复 `{"type":"extension_ui_response","id":…,"confirmed"|"value"|"cancelled"}`（由通用 `respond_once` 调用）。
- **发现**：启动时依次发 `get_available_thinking_levels`、`get_available_models`、`get_state`，把思考级别、模型列表（含 provider/推理/efforts）与当前模型写回会话配置，`sessionId` 绑定为对话；请求通过 `response_key` 按 id 关联。
- **未完成**：stats/context usage 刷新、扩展注入（`pi-sidekick-rpc.ts`）、`/compact` 与旁白命令的特殊处理、工具结果块配对、idle settle；需要真实 `pi`/`omp` 进程验证。

## C3 切换到终端（第五部分）

复现：`SwitchToTerminal` 之前落到 `_ => unsupported`，App 无法把 headless RPC 会话变成可 attach 的原生终端。

- **契约**：`LocalBackend::switch_to_terminal`（默认 `UNSUPPORTED`），`BridgeService` 覆盖；`RemoteHandler` 回 `SwitchToTerminalResp`。
- **已是终端会话**：若 `list_sessions` 里存在同 id 的非 live 会话，直接返回现状，不重启。
- **热切换**：live Agent 正在运行 → `UNAVAILABLE`（切换会杀进程，不能静默丢弃本轮）；否则校验工具与工作区（错误原样透传），停止 RPC 进程、等待写锁释放（250 ms 宽限 + 最多 1.5 s 轮询 `writerlock::status`）、生成新随机 instance 的 sid，再用交互式命令（codex `resume`、claude `--resume`、pi `--session`、omp `--resume`）在 tmux 里重建会话并直接返回启动结果（不二次查询列表）。
- **未完成**：`waitWriterLockReleased` 的 etc/锁等待、`PtyAttachCounts` 本地 attach 计数、远端观察者与写入所有者模型、审计动作；tmux 端到端需要真实 tmux。
