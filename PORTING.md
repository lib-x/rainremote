# 从未发布草案到 RRP v1

这是独立的 Rust SDK，不是对其他远程软件逐行翻译的移植。原 `proto/rainremote.proto` 是未发布草案（标题 RRP，包名 `lrp.v1`，前导 `LRP1`），未形成稳定线级契约。原注释另提到 nsgo-remote `a64c9c6`、glass-proto `d9b6fea`；不将其列为本次实读的行为依据。

## 设计前读取的行为与新实现

| 来源版本与定位（源仓库内相对路径） | 值得保留的行为 | RRP 选择和差异 |
|---|---|---|
| rustdesk-server `6e44d52`：`src/routing_auth.rs`、`src/rendezvous_server.rs`、`src/relay_server.rs`；关联 hbb_common `69cea8d`：`protos/rendezvous.proto`、`protos/message.proto` | 会合、转发与连接权限分开；控制转发预算和写超时 | 不实现该服务器、封包或账号体系。安全通道由外层选路；`Peer` 或 `Authenticator` 给权限上限，用户审批和控制槽在被控端 |
| lightos-remote-desktop `2aa4be5`：`crates/stream-scheduler/src/{lib,qos}.rs`、`src/server/{input_channel,control,media}.rs`、`src/server/media/{frame,metrics,transport}.rs` | 呈现反馈不等于 RTT；最新原始帧；输入顺序和桌面代次 | `advance` 注入时间，`capture_next` 主动拉取，窗口独立于帧率；隐私边界直接撤权并开新会话 |
| uu-remote-linux `ed3c39a`：`src/{video_governor,video,video_track,control_protocol}.rs`、`src/viewer/{media,desktop}.rs` | 区分远距离基线与持续拥塞，按序解码只画最新帧，依赖链失步要关键帧 | 不搬运其传输和消息号。独立延迟基线、共享字节节拍、件数和字节双限、累计呈现 ACK 与独立丢弃水位 |
| [SnowRemote `cc96fa3b`](https://github.com/SuInk/snowremote/tree/cc96fa3b12062a3933ea4d2cfb33f0487d6a947f)：`mobilecore/core.go`、`internal/host/abr.go` | 单窗口共享、弱网阅读优先降帧 | 仅参考功能；由本地 Portal 选择单窗口并严格只读；`DetailPolicy::Preserve` 保持协商的清晰度目标而非锁定原生尺寸，不增加协议字段 |

只比对场景和行为，不复用这些项目的实现或测试资产。它们没有共同的线级协议，不能以字节对照宣称互通。

## 草案迁移清单

1. 删除旧生成代码，改用 `proto/rainremote/v1/rainremote.proto`、包 `rainremote.v1`、魔数 `RRP1`。不做静默双栈。枚举遵循 Buf 命名前缀与 `UNSPECIFIED=0`。旧 `CAP_AUDIO=0` 等位号整体加 1 成为新枚举值，**位图位置不变**，使用 `Capability::mask()`，不要直接移位枚举值。
2. 外部认证继续可用，但不允许把自报身份传给 `accept`。登录采用 `LoginContinue/ Login`（29/30）固定一次方法；旧解锁消息 10/11/24/25 保留不用，不通过 RRP 传递系统凭据。`SessionState.approval_timeout_ms` 表示应用审批，与 OS 等待分开。`OpenSession.capabilities` 限制本次请求；最终以 `SessionReady.capabilities` 与 `read_only` 为准，Busy 后不能复用旧批准。
3. 移除仅 60/90/120 Hz 的假设，帧率 1..480、在途 1..64，增加总视频码率、刷新率毫赫兹、AV1/VP9、偏好调整、`NetworkFeedback` (15) 和 `Touch` (28)。`FrameAck` 只确认实际呈现；失步走 `KeyframeRequest.discard_through`。数据报旧设想单独归档在 [datagram-draft.md](docs/datagram-draft.md)，不可协商。可靠流先保证可验证的方向、顺序和资源上限。
4. 文件加入接收方 `FileAccept` (44)，批准前不得发送路径或内容。每方向一个未决传输，回执必须在相应请求出队后到达；剪贴板用独立 `id` 和 `response_to`，读取失败用 `Error.request_id`。不跨连接复用临时状态。
5. 旧实现若要平滑升级，应并行部署独立路由或端口，双方显式选择版本，验收后下线旧入口。不得拿真实输入或粘贴做双写比对。v1 之后用已发布标签的描述符作为 Buf `FILE` 比较基线；新增字段同时审查默认值和行为兼容性。

## 回归映射

下列函数除特别说明外在 `tests/sessions.rs`。模拟平台测试用确定性输入，不依赖真实账号、网络质量或实际桌面。

| 观察行为 / 故障 | 断言入口 |
|---|---|
| 固定字节、未知类型/字段、跨片、短写、EOF | `tests/wire.rs`、`tests/transport.rs`、`unknown_interleaved_fragments_never_reach_platform` |
| 真实本地非阻塞 socket 双向驱动，模拟设备 | `loopback_connection_drives_prompt_media_input_and_close` |
| 登录降级、过期、撤销、未预授权 token | `login_does_not_leak_in_hello_or_allow_downgrade`、`custom_auth_revocation_blocks_queued_input`、`bearer_login_still_requires_user_when_not_preapproved` |
| 同意/拒绝/限权/直连、旧 UI、超时、双控制者 | `policy_selects_unattended_only_for_authorized_scope`、`race_after_user_approval_requires_a_fresh_decision`、`cancel_timeout_and_expiry_invalidate_prompts_without_opening_os`、`concurrent_acquisition_has_one_winner` |
| 系统等待超时、抬键失败、撤权清空积压 | `platform_deadline_expires_despite_heartbeats_and_frees_controller`、`failed_release_fences_all_clones`、`permission_loss_purges_queued_video` |
| 高刷、动态码率、慢渲染、多流公平、坏帧恢复 | `high_refresh_with_eighty_ms_rtt`、`feedback_uses_baselines_persistence_and_monotone_ids`、`slow_presentation_reduces_fps_not_network_budget`、`two_streams_share_byte_budget_without_starvation`、`deferred_ack_and_decoder_recovery_unblock_full_window` |
| 文件落点、预先回执、危险路径、剪贴板重放 | `file_commit_requires_receipt_and_cancel_filters_inflight_data`、`premature_success_cannot_commit_queued_data`、`portable_paths_and_parents`、`clipboard_paste_ids_are_not_reusable` |
| JPEG 实解码；隔离 X11 真实采集、移动、按键和断线释放 | `tests/desktop.rs`，后者只允许在全新 Xvfb 运行 |

发布 SDK 不是对所有硬件和系统授权行为做了实机认证；部署门槛见 [review.md](docs/review.md)。

## 0.1.0 → 0.1.1：双角色桌面与可选适配器

本次继续对照同一组源版本：`rustdesk-server/src/relay_server.rs` 只说明中继的职责，不据此推断客户端解码能力；`lightos-remote-desktop` 的 `src/backend/portal.rs`、`src/backend/portal/authorization.rs`、`src/server/media/encoder.rs`、`crates/media-codec/src/selection.rs` 区分了权限、插件发现和实际启用；`uu-remote-linux` 的 `src/viewer/{decoder,decoder_cli}.rs`、`src/{portal,wayland}.rs`、`tests/portal_input.c` 用来核对解码重建、显示器逻辑坐标和输入范围。仅参考行为。这里使用独立的 Rust trait、ashpd 会话与固定 GStreamer 管线，不启动外部解码器，不复制实现或测试素材。

- RRP v1 描述符与 `v0.1.0` 相同。`desktop`、`NativeDesktop::new`、`JpegViewer` 和默认依赖保持原有选择。适配器和硬解候选均为可选；恢复 JPEG 时必须仍在双方协商范围，不能因缺少系统授权而悄悄更换桌面。
- 双角色应用在每张本地桌面共享 `Host`。把 `Client::new(viewer, req)` 换成 `host.context().client(verified_target, viewer, req)`，`Client::with_login` 同理换为 `client_with_login`。仅升级依赖不会自动关联独立 Client。混合版本时旧端看不到新端的上下文；逐台覆盖所有出站入口后才具备完整的本地保证。见[双角色桌面与回环](docs/protocol.md#双角色桌面与回环)。
- Client 的单次 Open 等待最多 425 秒；本地 OS 或输入清理失败时，该桌面拒绝新会话，包括只读和出站。处理 `Error::DesktopBusy` 与 `ClientStatus::Busy`，不能自动换成未绑定 Client 或绕开审批重连。
- 自定义 `HostPlatform` 注意：在 `Opening::Pending` 等待期间也会检查 `authorized()`。它表示**继续这次申请**是否仍然获准，不能把“用户还没点 OS 对话框”误报为已经撤销。撤销为终态。不满足者需调整该回调；不要延迟到 `Ready` 才处理锁屏。
- 选取 feature、系统依赖、强制硬解与实机测试见 [features.md](docs/features.md)。`private_portal_roundtrip` 仅在 `scripts/portal-fixture.py` 创建的私有环境运行；`native_codec_switch_preserves_negotiated_scope` 仅在隔离 Xvfb 运行。
