# Arkret Agent 频道

清空 Station 身份数据会生成新的 Station 身份，与同一 Station 上重新登录不同。
Savfox 本地频道目录不会随服务端清库而删除：即使 URL 相同，旧配对也不能授权新的
Station。运行时 discovery 在读取私钥或提交 Agent proof 前检查保存的 Station audience，
不匹配时报告 `station_identity_changed`。为当前 Station 配置新配对；该诊断不会撤销
或删除原配对的密钥材料。

新频道默认 `interactive_chat`；明确选择的 `task_delivery` 仍保留检查点交付。首次创建
自有 Agent 私聊时，普通聊天等待已接受的 participant binding 后才启用发送。
resolver 的 provisional 结果在 peer MLS admission 已 durable 时，只允许完成 founding
binding，不能继续发送 provisional 应用消息（v1 contact-and-direct-conversation §7.2）。
运行时仍须在 binding 前消费 Welcome，不能反过来等待首条聊天才入群。回归验收应使用
隔离的空数据库验证新配对及首次发送，测试不能手动更改默认回复模式或修补会话状态。

新建加密监听候选会明确申请 `ak.object.read` 和 `ak.event.read`，以读取当前会话快照所需的元数据。
这是全局上界，不是资源 grant。当前 key 缺项时须由控制器为同一 Agent 明确签发新的密钥授权；
运行时不会改写已接受范围，也不会通过 refresh 补回权限。

服务会话不授权所有内容资源。运行时用已绑定的资源会话、在同一冻结分页 cut 下读取的
正式 Account Realm 列表，以及精确的 controller Direct 解析定位候选 Realm，再用新的
签名意图申请独立的单 Realm 会话；签发方和资源服务端
仍检查当前授权。refresh 不能增加资源或恢复已移除的内容 action。签发结果不确定时
重试原请求。领取队列每次读取一项，受限会话不能跳过被阻断的队首，也不能确认尚未
处理的投递。
缓存的内容会话被收窄或失效后，运行时重新申请独立会话，不扩充旧 grant。

会话凭据为不透明值。运行时用原签请求核对公开签发结果中的精确 issuer、完整账号、
holder key 和 scope，不从凭据解析签发方私有元数据。主人 Direct 的回复可使用已验证、覆盖消息动作的内容会话提交。运行时核对私聊双方及原 Chat，治理 Station 在接纳时检查当前参与权限。公开群聊把第三方内容实际交给模型前仍须独立检查当前权限。

Agent 普通回复进入本地持久发件箱。写入结果不明时，重连后仅凭原 EventId 在所属 Station 核对原件及 Commit；取得匹配的 Commit 后才报告 Station 已接纳。查不到或暂无读权时保留未知，不自动重新发布。账号同步可补回有权读取的已接纳消息。群的 public/private 切换有 Realm Event，主人对单个 Chat 的私有参与设置没有对应的 Agent 消息流条目。



Windows 上的 Arkret runtime 私钥与加密状态 wrapping key 使用 SDK 已有的当前用户
DPAPI 保护加密仓库，不再占用 Windows Credential Manager 条目。`keyring` key reference
继续表示平台保护的存储位置，私钥不进入 channel JSON。旧 Windows 凭据库条目不导入，
需要重新配对以授权新的 runtime key。macOS、Linux 继续使用各自的原生 keyring。

配对核对码为八位数字，显示为两组四位，保留前导零。批准前应确认 Inkson 与 Savfox 显示相同核对码。权限用途和授权期限在主视图显示，授权引用、运行密钥标识与完整错误链位于可展开的技术详情中。

审批状态查询失败后，**Check approval** 恢复同一请求的查询；过期与否以 Station 的正式状态为准。手动停止等待不会撤销已批准请求或丢弃同一运行密钥，不必重发已消费的配对链接。

提交审批和轮询审批状态时，校验的是尚未获批的配对配置，不要求提前提供
`authorizedEventRef`。该引用在 Inkson 批准运行时密钥后返回；保存后的频道启动时
仍必须具备该引用。配对错误会显示具体的校验失败原因。

Agent 模式下粘贴 Inkson pairing link 后即可点击 **Start pairing**。Controller Account ID
和 Runtime key DID URL 是内部字段，由链接解析响应中的 `runtime_identity` 自动提供，
随后 Savfox 生成本地密钥并请求 Inkson 审批。若服务仍只返回旧的六字段 bootstrap，
需更新配对服务；界面会明确报告身份信息缺失，不要求手填身份，也不会让按钮一直禁用。
已有保存的完整绑定仍可使用。

Savfox 的 Arkret Agent 运行时处理已授权的消息订阅、回复和加密在线状态心跳。
Agent Signal 不携带设备 ID；当前运行时的原始 Ed25519 公钥摘要标识序列端点，
运行时密钥同时签署 Signal proof。每个 Realm 的 MLS nonce 与 payload sequence 都在
HTTP 提交前持久化，因此不确定的提交可以跳号，但不会复用 nonce 或倒退序列。

配对 bootstrap 的 `agent_id` 承载稳定的 `ak:did_core:*` 身份；运行时密钥 DID URL
是 Agent/controller 身份流程另行提供的完整 `did:<method>:...#<fragment>`。Savfox
通过共享 DID method adapter 校验该 DID controller 能投影到 bootstrap 的 `agent_id`，
不会把它拼成 `agent_id#device_id`，也不会把本地或会话设备标识当成 Agent MLS actor。

审批完成后，Agent MLS endpoint 精确绑定
`(agent_id, verificationMethod, authorizedEventRef)`。SessionGrant 以及所有
KeyPackage、claim、Welcome、receipt 和 consume 操作都必须保持该绑定；主体、运行时
密钥或授权 Event 任一不一致即拒绝，不回退到 human-device 身份。

新配对会申请 `ak.self.signal.command.send.v1`。Station 仍须验证 Agent 分类、生命周期、
唯一 controller、当前 runtime 与 session 授权，以及精确匹配的 MLS leaf；接收端仅按
经过验证的当前原始公钥摘要接受并投影在线状态。Agent 密钥不会合成设备 ID。

新配对请求的候选权限由共享 Arkret SDK 操作注册表与能力最低集合生成，包含
标准 committed-event stream 订阅、扫描及安全消息操作。服务权限使用精确的带版本操作 ID，例如
`ak.self.committed_event.read.scan.v1`；`ak.event.read` 等内容动作保持原名。普通在线聊天默认
不申请延迟发布 lease。

编辑已配对频道的交付模式等设置时，隐藏的旧核对码与密钥引用由服务器保留，不要求重新配对。选择 `interactive_chat` 接收聊天回复；`task_delivery` 用于任务交付。原权限数组保持不变；缺失、旧无版本名或 `query` 别名均明确拒绝，
不会自动升级。新候选也只是申请，Station 仍须独立检查出生身份、当前 key 上限
与精确 session grant。实际 session grant 必须保留配置所需的全部服务操作，并且不得
超出申请范围。没有资源授权时，授权方可以移除内容动作；消费已接受的原生 Sidecar
请求时，运行时刷新并核对 committed-event 读取操作、精确 Agent AccountId 与 audience。
资源 grant 和 action policy 仍独立约束写入与回复。缺失服务操作或超额授予均拒绝。最后成功 session 的缓存仅供诊断，不代表
当前 key 授权或出生身份凭据，也不能用于给已有 Agent 增加权限。

保存交付模式后，已有对话的后续入站消息也使用新模式。两个模式使用独立的本地执行会话，
仅共享已验证的远端对话历史。切换为聊天不会公开或续用旧任务的私有执行记录；切回任务模式
会继续原任务会话。

按服务返回的原因恢复：出生承诺无效时恢复已验证的原身份；key 缺项时由控制器为
同一 Agent 明确签发新的密钥授权，新授权可以超出出生申请，但不会扩张任何旧 key。
session 缺项时须在当前 key 上限内重新 issue；refresh 只能收窄前一 grant，不能补回
已移除的权限。这些检查不会迁移 Agent 身份或其治理权威。
无效的旧绑定不会被报告成解绑成功。若旧身份或权限阻止安全撤销，Savfox 保留本地
状态并要求 controller 侧恢复；只有真实解绑确认后才清除旧权限，并允许同一空频道
槽位生成新的配对候选。

清理旧配对的 KeyPackage 池时，仅读取密钥包清单并核对所属 Agent，旧文件中的过期
消息 ID 格式不会阻止新运行时启动。远端确认撤销后才写入本地退休标记；其他状态
和其他 Agent 的密钥保持原样。

自有 Agent 私聊必须先完成已验证的 MLS Welcome 入群，运行时才能解密消息或发布
加密在线状态。Savfox 验证治理闭包与 controller/Agent 成员密钥归属，将入群状态
持久化并回读后才签署接收端持久回执，并立即提交 KeyPackage consume。Direct Conversation binding 要等该 consume 完成，运行时不能反过来等待 binding 才确认 Welcome。内容加密方案由 accepted 治理绑定决定；
exporter AEAD 回复在提交前保留并持久化计数器，重启后也不会复用计数器。

Agent runtime 显式创建加密 Realm 时，先持久保存 SDK 封闭 creator intent，再提交原签 Create。`begin_creator_bootstrap`／`resume_creator_bootstrap` 在现有受保护 crypto store 内保留精确 runtime 授权、epoch-zero 私态恢复单元、public material 与原签 Genesis；native listener 在重启后续接未完成记录。只有 exact accepted 原件和完整耐久 artifact 安装完成后，才原子发布 ready 与发送门；读面不可用不改变当前步骤。ready／发送门还须匹配最新 accepted epoch、Commit、public tree 与已覆盖的 key-access revision；旧私态等待 native 恢复。superseded 必须独立取得 winner 私态，隔离记录保留原恢复材料。Sidecar 沿用独立握手。

Standard MLS 消息以完整 sender ActorId（包含 Station）作为 AAD 身份，不使用 device/runtime 验签方法的选择器。signed RealmGenesis purpose 识别私聊，普通消息无需提及即可触发。解密失败或尚无 binding 的新触发保留在持久 inbox，历史恢复仍验证正式 accepted stream。回复在加密和签名前携带 exact participant binding；重新入群使用同组 fresh verified Welcome 推进 epoch，不重置群组或复活过期领取。

待处理的接收项不阻断后续投递，但累计 ACK 和持久队列 cursor 不跨过首个未完成项。Welcome 分配先从本机可用库存扣除对应一次性 KeyPackage，因此过期领取也会触发补充。替换初始库存项时保留旧记录；缺失的公开记录只能根据已验证 claim 恢复，并要求本机已持有逐字匹配的私钥包。

## 治理 Station 上的 Native Public 回复

部署 Native Public 回复时，在治理 Coland 进程设置 `COLAND_ARKRET_RUNTIME_HOME`，
在 Savfox UI 网关设置 `SAVFOX_ARKRET_NATIVE_OWNER_HOME`，两者指向同一现有 Savfox
home。治理进程拥有该账户的 Arkret inbox 与 MLS 监听；UI 网关继续处理配对、配置和
发送请求。这两个进程必须共同使用显式部署模式。普通网关部署保留原有监听。

真实配对获批后，在 **Configure Arkret** 点击 **Save Changes**。首次保存记录已批准
的 Agent/controller 绑定，不启用模型消息流。加入共享 Realm 并取得所需的精确内容权限
后，再次保存配置，初始化实际已接受的共享消息流。重启必须读取已有记录；记录丢失或
损坏不能静默建立新 bootstrap 或重置原消息流位置。解绑先禁用该消费者并等待其停止，
然后才清除本地密钥与 MLS 状态。

共享 MessageCreate 必须明确提及完整 Agent AccountId，并通过 Station 当前 Public、
participation、session、controller 和内容权限检查。Public 分支仅生成一次文本回复，
不使用工具或私有执行上下文。Provider 结果不确定时，该来源保持终态抑制，恢复不会
再次调用模型；已保留的签名回复只能按原精确 payload 重试。Private 与 Direct 输入
继续使用原 Arkret 调度器及其平台审批消息。

## 回复模式、确认与故障恢复

`interactive_chat` 将模型回复正文发回原远端对话；`task_delivery` 将完整模型执行输出保留在
本地私有会话，只通过任务交付路径发布公开检查点。看不到普通模型正文不表示任务模式没有执行。
交付模式是 Savfox 的产品设置，不是 Arkret 权限、MLS 状态或新的协议 profile；切换模式不扩权，
也不会重投已经确认的历史消息。

普通消息经过“已认证独立 stream → 耐久 inbox → 可信路由预检 → coordinator 接纳 →
模型执行 → 回复提交”处理。路由预检必须包含 saved config、account、Realm、Strand、SDK
`stream_ref`、原请求 Event ID 和 sender；不能从展示标题或父 Realm 猜 private stream。
缺字段或 binding store 不可读时，必须在 coordinator 接纳前返回失败，保留 inbox 重试机会。
worker 复用同一验证。内存 coordinator 接纳不是模型完成，也不是另一份耐久执行队列；当前
路径不能据此承诺进程崩溃后的模型执行或回复“恰好一次”。检查模型会话与实际 accepted 回复，
不能只以 inbound/dispatched 计数判断完整链路成功。

本地 inbox 完成位点与 Arkret to-device 累计 ACK 是不同边界；后者遵循 v1 `client-sync` §10.1，
不能越过未耐久处理的 Welcome/DeviceMessage。不要把二者混成一个 receipt 或游标。

网关 WebSocket 先完成 typed `connectChallenge`/`connect` 认证，之后可直接发送顶层带 `jsonrpc`
的 JSON-RPC 请求，不需要 `type` 包装。JSON 字段顺序不影响分类；即使 `parameters` 很大或含非 ASCII
文本、`jsonrpc` 在最后也必须正常处理。嵌套对象或字符串里的同名内容不能选择 RPC 路由；1 MiB
帧上限、正式参数验证和权限检查仍保留。

| 现象 | 检查与恢复 |
| --- | --- |
| 重新配对后仍显示旧 session 错误或旧连接 | 运行状态只属于保存配对中的精确 account，退休账号不能让当前频道变成正常或异常。连接测试成功仅证明网络可达；仍须分别检查当前 listener 和实际已接受的回复。 |
| Inkson 提示 Encryption state moved while sending | 并发 MLS 迁移可能拒绝旧加密上下文。已验证当前状态就绪后，将恢复的明文草稿重新创作为新消息；不重投已拒绝的旧密文，也不重置群组。提交结果未知时则继续 pending，由原字节恢复路径确认。 |
| 路由报 `missing field streamRef`，尚未进入模型 | 保留不可读文件及诊断。不可凭空迁移其缺失坐标；由操作者归档明确废弃的旧开发数据后，按新入站原件建立路由。不要清 dedupe 来重放旧指令。 |
| 启动提示 keyring entry not found，channel 未监听 | 核对启动时的 Windows 用户、受保护存储命名空间和实际 `keyRef`。批准记录不包含私钥，重启或重新保存配置不会补出它。 |
| 原 runtime 私钥确实遗失 | 在 Inkson 对原 Agent 使用 Replace runtime，生成未用于该 Agent 的新 raw key，并完成 controller 批准。保持原权限上限、身份和生命周期；不要新建同名 Agent 冒充原身份。 |
| gateway 已发回复，页面停在 Verifying sender identity | 检查接收端 exact committed Agent 签名证据解析及 MLS leaf authorization。单条回复也应主动解析并更新待验消息，不依赖后续 Account 帧或刷新；不能先展示未验证正文。 |
| 公开 Agent 已执行模型，但回复提交因 `ak.message.create` 返回 `capability_denied` | Public 模式、全局 Reply as agent 与 participation 是独立门，都不会创建 Realm Capability Grant。获授权签发者需在该 Realm 的 Inkson Settings → Security & MLS → Manage permissions 中，向精确 Agent 账号显式授予 `ak.message.create`，保留其它权限上限。明确拒绝后以新请求验证回复，不重投被拒绝的旧密文。 |

公开群聊回复使用 SDK 校验过的提及节点，以包含 Station 的完整 `subject_account_id` 寻址。
在 Inkson 提及列表中选中 Agent；字面 `@me/aa` 或 Savfox 本地别名不构成寻址。
加密消息在 MLS 解密后保留这些目标，与明文消息共用提及触发判断。
当前 public 模式与既有 participation／authority 检查仍须通过，回复保留请求原共享讨论。
已授权 Realm snapshot 中精确存在的模式行可提供模式，不向已接受的 runtime scope
追加另一个 exact-current service operation；必须校验 selector、完整账号、Realm stream、
revision 与 head。snapshot 缺项不能证明 never-written 默认值。
暂时无法读取 exact mode 时，入站消息应保持待处理，不能按主动忽略提前确认；
之后改变模式不会重放已经确认的旧消息。

等权替换沿用原 Direct 的 group 与 binding，通过标准 Remove/Add/Welcome 收敛新 runtime endpoint，
不会替换其它 human device。它不恢复已经遗失的旧私钥或 MLS 私态，也不保证解开旧 wrapping key
保护的数据。保留身份、聊天历史、wrapped crypto 与恢复材料，不通过清库、重置 epoch 或重新
Genesis 消除 pending。仅在 controller 明确授权解绑且远端确认后执行原解绑清理。

### Applet 管理与执行身份

新增治理站点时，在 `trusted_station_domains` 中登记已验证的服务标识与信任域，例如 `{"ak:did_core:web:station.example":"ak:trust_domain:partner.example"}`。反向代理须保留 Applet 公开 Host。同域请求省略两个信任域头，跨域请求同时签署两者。

安装只接纳 Service，必须提供被 registration epoch 绑定的 HTTPS `baseUrl`，用于发现、主体 authoring 与签名 completion。该地址不能订阅群 Event／Signal。管理 transaction 接收方逐次验证 Station RFC9421 签名，不再要求 Applet bearer session；出站管理请求使用 SDK Service HTTP 签名，原生 Event producer proof 仍独立。

安装不创建默认 Bot。需要以 Bot 执行时，单个 runtime 配置独立接受的完整 `bot_actor_id`：`kind` 为 `realm`，`realm_actor_id` 包含 `realm_id` 和 `principal_id`。同一 Service 可管理多个 Realm 主体，各执行配置选择一个明确的 Bot。未配置 Bot 时只提供 Service 管理。Account 形式的 Bot 配置、仅有 Principal 的字符串和从 Service 拼接 Ghost DID 的机制均拒绝；尚未接线的 Ghost 查询不能广告虚假身份。

配置可解析的 `service_did`、对应 `serviceId`、`trust_domain`、`verification_method` 与真实私钥 `keyRef`。身份托管继续使用 `managed_actor_authoring` 的 `principal_endpoint`／`key_encryption_key_hex`。创建只证明身份来源，不授业务权限；群业务必须具有当前 Service parent／terminal child、独立 membership 与 accepted Device。Bot／Ghost subject 的子授权必须由实际 Bot／Ghost 消费；Service proof 不能通过 `executed_by` 代替该 Realm 主体。

Device 私钥及已接纳的 DeviceId 来自加密 runtime journal，不接受配置中的 `device_id`。静态 `signer_resolution_evidence_ref` 不能代替当前治理材料，在 Applet 配置中拒绝。普通 Account 与个人 Agent 的配置合同保持独立。

Applet模式在显式device.mls下接通独立Device reader、Welcome／群状态／consume／ACK与cursor耐久恢复；消息stream／Blob／原签回复、native resolution rotation installer和持续scope refresh仍需接线。旧管理 transaction 群 dispatch 已关闭；Account 模式 Agent 原生 MLS 路径保持独立，本轮不能证明 Applet 群业务 runtime 已打通。

正式 Applet author 地址复用共享 bridge runtime 的 Bot／Ghost Principal 托管。每个配置通过 publication journal 的原子耐久存储保管加密的历史 root、next-root 与独立 controller 私钥。配置 `managed_actor_authoring` 及精确可信 Station 验签公钥；加密密钥缺失或错误时拒绝。原请求、Service 原签 create_event 与 completion preparation 跨重试和重启保留；completion 同时验证本地冻结的逐字材料与当前治理站提供的完整材料。这条管理路径仅在显式配置后启动 Device 引导；`device.mls` 单独启用原生内容工作循环。

个人 Agent 回复始终使用其接纳的 Account 与原生 delivery binding；Applet namespace 声明不会把回复转给另一个 Bot 发送。

Applet host 同时提供受管 Principal 的原生 `/webvh/<local_id>/did.json` 与 `did.jsonl`。
配置的 Principal HTTPS origin 须路由到该 host；资源只包含已验证的公开 inception 与
controller method，私钥和 authoring ledger 不进入响应。native resolution rotation
仍是独立的 runtime 实施义务。

Applet host 可在验证 authoring completion 后，为本地创建的每个 Bot／Ghost
引导独立首 Device。显式配置 `managed_actor_authoring.device.actions`（非空 capability 列表）
与 `managed_actor_authoring.device.lifetime_seconds`（正数有限时长）；省略 `device`
则不自动引导。授权配对仅覆盖创建的 exact scope，授权不能跨 Realm 使用。
安装及 Device 接纳本身不提供业务权或 membership。

当 `device.mls` 已启用，且 `device.actions` 包含 `ak.message.create` 或
`ak.strand.create` 时，必须显式配置以下全部四个备份动作：

- `ak.self.keys.backups.resource.replace.v1`
- `ak.self.keys.backups.read.list.v1`
- `ak.self.keys.backups.unlock_challenge.command.issue.v1`
- `ak.self.keys.backups.command.unlock.v1`

该 Device 在相同 exact scope 的实际权限授予也必须包含这些相同动作。
配置列表不会授予权限，也不会自动补齐缺失动作。仅接收的 Device 不会因启用 MLS
而获得这些备份权限。

首次提交前，既有加密 authoring store 耐久保存独立 Device 签名私钥、HPKE 私钥、
Principal 原签授权和原创建 roots。重启复用原 Event、原 scope 和期限；
Station 已接纳但本地保存响应失败时也按原件恢复。错误 wrapping key、缺原 roots
或变更原计划均拒绝。本首代引导不续期过期授权、不轮换 Principal。
显式启用 `device.mls` 后，宿主持续运行原生 Welcome、MLS 与内容工作循环。

Bot／Ghost 历史创建回执复用共享耐久接收器：核验当前治理站及原 accepted 创建证据，跨重试与重启保留原结果，不要求业务安装仍有效。后续业务仍检查当前安装与具体权限；恢复按独立恢复授权。使用正式 `/_arkret/edge/applet/transactions` 路径，以签名覆盖的 `Destination-Service-Id` 选择 Applet。回执的登记 epoch 来自原创建证据，无需人工配置。

网关管理宿主必须配置部署环境变量 `SAVFOX_ARKRET_MANAGER_ARCHIVE_ROOT`。
每个完整 `(AppletId, ServiceId)` owner 使用独立目录：目录名为 SDK 对
`[applet_id, service_id]` 做 canonical JCS 后的 SHA-256 小写十六进制摘要，
不带 `sha256:` 前缀。部署方须在该目录预置独立的 `wrapping.key`，内容严格为
32 个原始密钥字节；宿主在同目录打开 `archive.redb`，不会自动生成密钥或目录。
根目录和密钥文件应由 manager 部署权限独占，并纳入 manager 的运维保管流程。
禁止复用 Service 签名 seed、日常 authoring key 或 Device 私钥，也不能让两个 owner
共用归档库。网关不回退到独立 Bridge 进程的全局归档环境变量。

归档路径和能力仅保留在管理宿主，Bot 内容 worker 继续只获得日常 runtime。
共享管理路由负责各 scope 的 series 维护。停用、删除或替换渠道会显式停止其
manager 维护，并取消尚在等待的本地 HTTP 处理，即使旧宿主仍有引用也会生效。
取消不能撤销远端已接受的事务；未知结果仍须通过已保留的不可变原件恢复确认。

Applet 启动还必须配置 `service_resolution_path`，指向包含 SDK `AuthenticatedServiceResolution` 的本地 JSON 文件，附带该 Service 完整的原生 WebVH 历史。共享宿主在注册前验证历史、角色、当前 assertion 方法与实际签名密钥。反向代理须开放正式 `/_arkret/describe`、`/_arkret/open/services/{service_id}/resolution`、Applet 管理地址，以及由 `service_did` 推导的原生 document／log／witness 地址。网关将原始请求交给共享宿主，包括配置执行，不另建签名或审批流程。

配置完整 `bot_actor_id` 后，原生消费者只处理对该 Bot 完整身份的直接提及，忽略自身回声；不会以发送者身份执行操作。回复使用配置的 Responses 模型单次文本请求，不执行工具，不读取附件正文。空正文或 JSON 编码后超过 32 KiB 的正文跳过模型处理，不阻塞后续输入。读取来源、设备实例及本地宿主生命周期在外部处理前重验，发布仍走 Bot 自身设备的当前权限和 MLS 加密。

原消息、模型配置和处理意图绑定保存在加密 custody 中。模型请求交付前耐久登记；结果未知不自动再调用。已完成输出先保存再发布，回复已接纳而原消息尚未 ACK 的恢复不会重复调用模型或再次发布。停用、删除或重配渠道立即停用旧消费者和其迟到网络结果。

模型处理期间发生 MLS 换钥时，已保存输出进入独立发布队列，输入消费确认不等待回复成功。工作循环继续验证和安装新的 MLS 状态，再按当前权限发布；重启沿用已保存输出。受管设备的收件队列仅承载 Welcome，频道内容走原生 Event 流。
