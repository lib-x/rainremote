# Rust review：RRP v1 与可嵌入会话 SDK

**结论**：原草案的有序传输、能力协商、桌面代次和按流反馈值得保留。最关键的修正是把身份、用户许可、设备控制权拆成三个不同的决定。下列缺陷已在对应版本中处理，测试与 Clippy 检查见 [CI](../.github/workflows/ci.yml) 和 [回归映射](../PORTING.md)。这是单进程单桌面权威的 SDK，不是带中继、系统权限管理和硬编驱动的完整产品。

审查依据：[DDIA 第二版](https://ddia.vonng.com/) 第 2 章「定义非功能性需求」、第 5 章「编码与演化」、第 8 章「事务」、第 9 章「分布式系统的麻烦」、第 10 章「一致性与共识」、第 12–13 章流处理与端到端约束、第 14 章「做正确的事情」；以及 [Rust API Guidelines](https://rust-lang.github.io/api-guidelines/)。这些是推演依据，不是特定产品性能保证。

## Must fix（已修复）

### 1. 有凭据不能直接取得控制权（`src/auth.rs:89`、`src/host.rs:411`、`src/consent.rs:84`）

**规则**：DDIA 第 14 章，授权必须有明确主体、范围和撤销路径；Rust API Guidelines `C-CUSTOM-TYPE`。**失败时序**：连接已通过 token 验证 → 客户端声明控制 → 若跳过本地策略或把 OS 授权当作人的同意，可越权打开桌面。**修复**：先求允许的范围，再由本地策略选择询问、预授权或拒绝，默认询问。一次性句柄绑定到申请，旧点击不能影响新连接。

```rust
session.read_only |= peer.access == Access::View;
if self.pending_consent().is_none_or(|r| r.id != *id) {
    return Err(Error::StaleConsent);
}
```

回归：`tests/sessions.rs:912,980,1012,1216`。过期和跨会话允许均不能打开 OS；限制批准不能增加先前没有的能力。

### 2. 同时允许与旧控制者释放失败（`src/host.rs:491,742`）

**规则**：DDIA 第 8–10 章，检查后再写不具备互斥性，超时不能证明旧写者停止。**失败时序**：A、B 都看见空闲 → 先后点允许 → 若只看弹窗前状态，两边都能注入；若直接交接，A 的延迟抬键又会干扰 B。**修复**：批准后原子竞争，忙则丢弃批准；恢复成功才放行，不能确认就隔离。0.1.1 起控制权和方向在同一把锁下更新，不能再分别判断。

```rust
state.check(session.direction, access)?;
let session = state.sessions.get_mut(&self.id).ok_or(Error::Closed)?;
session.access = access;
session.phase = DesktopPhase::Opening;
```

回归：`concurrent_acquisition_has_one_winner`、`race_after_user_approval_requires_a_fresh_decision`、`failed_release_fences_all_clones`。只有一个赢家，失败一方必须重新审批；清理失败对所有 Host 克隆生效。多进程须在设备处另设仲裁，进程内互斥不能替代。

### 3. 把「排队」当作「对端完成」（`src/transfer.rs:276`、`src/video.rs:24,62`）

**规则**：DDIA 第 9、13 章，确认点在实际副作用之后，消息去重不是端到端提交。**失败时序**：FileEnd 尚未出队 → 对端提前回成功 → 调用方误删源文件。另一方向，目标已提交但回执丢失，盲重试会重复写。**修复**：先验证关联请求已交给传输，按方向及 id 验证状态；视频只退休已出队的序号。

```rust
if prerequisite.is_some_and(|tag| tx.queued(tag)) {
    return Err(Error::Protocol("response precedes request"));
}
```

回归：`tests/sessions.rs:436,702,1070,1100`。提前成功不能进入业务回调。SDK 无法证明远端真实落盘；若接收端不是可信存储代理，禁止仅凭远端回执删除唯一源文件。

## Should fix（已修复）

### 4. 固定 12 帧上限与双重延迟归因（`src/validation.rs:46,68`、`src/adaptive.rs:182,237`）

**规则**：DDIA 第 2 章，先定义负载和尾延迟。**失败时序**：240 fps / 84 ms 周期在需要第 13 帧时窗口已满，理论上限约 143 fps；把慢解码当成网络堵塞又会误降码率。**修复**：窗口按流协商到 64，码率按连接共享；分别跟踪 RTT、呈现和收帧，连续异常才降档。

```rust
let elapsed = age.saturating_sub(render);
let slow = render > self.render_limit();
```

回归：`tests/sessions.rs:330,381,499,550`。80 ms 模拟往返、1 ms 时钟、2 秒、极小合成帧，验证 60/90/120/144/165/240/360/480 Hz 调度与单调顺序；这不是硬编或广域网实测。

### 5. 阻塞和短写时不能继续发送已撤销内容（`src/wire.rs:180`、`src/transport.rs:66`）

**规则**：DDIA 第 2、9 章，有界排队和不确定结果；Rust API Guidelines `C-GOOD-ERR`。**失败时序**：先写半个头部 → `WouldBlock` → 撤权 → 续写旧数据会泄露，直接拼 Bye 会破坏分帧。**修复**：保留单片及偏移，正常短写续传；撤权且有非终态未完成写时废弃连接，等待写或 flush 有截止。

```rust
self.done = true;
self.pending = Zeroizing::default();
self.offset = 0;
```

回归：`tests/transport.rs:61,91,106,125`。乱分片、短写、flush 卡住、半包撤销和截断均有终态，旧内容不续写。

## Consider（部署条件）

### 6. 高吞吐后端与平台授权（`src/platform.rs:122,156,204`、`src/desktop/mod.rs:47`）

**规则**：DDIA 第 2、14 章，按目标负载验证且尊重用户授权。同步 JPEG 回调若只把图像推给下一线程就返回，会过早 ACK。GPU 后端应返回 `Deferred`，仅在渲染完成后回报：

```rust
client.presented(stream_id, displayed_seq, queue_decode_render_time)?;
```

回归：`tests/sessions.rs:401`。部署前还要在实际设备测输入到显示 p95/p99、键盘布局、DPI、多显示器、系统拒绝与撤权；若目标场景持续受可靠流队头阻塞影响，再评估带独立拥塞控制和恢复规则的新 profile。

## What's already good

- `src/endpoint.rs:12` 由应用注入字节和单调时间，UI 不必绑定 Tokio；可以确定性模拟暂停和网络延迟。
- `src/validation.rs:114` 两端分别校验方向和权限；`src/packet.rs:5` 默认 Debug 不输出消息体，库禁止自身 `unsafe`。
- `buf.yaml:1` 与 `scripts/proto.sh:1` 管理描述符；`tests/wire.rs:24` 固定跨语言样本，防止只做同一实现的自我往返验证。

## 放行、停止与恢复

- **SDK 包**：格式、Buf lint/描述符一致性、Clippy、默认/完整特性与 MSRV 测试、示例、隔离 Xvfb、文档和打包通过。首版尚无旧发布版供 `buf breaking` 做历史比较。
- **接入方上线**：另验端到端身份校验、拒绝早期数据、密码限流、权限即时撤销、实际平台输入释放、物理设备负载和弱网。文件能力必须另验路径隔离、落盘、崩溃恢复和结果未知后的对账。缺少证据时关闭相关能力，不依赖协议声明代替实现。
- **停止条件**：旧批准误生效、同时两个控制者、未授权媒体、丢抬键、提前成功或存储对账失败。先撤销连接和禁止新写，再在实际设备或文件系统核实恢复；不自动重放输入，不用回滚程序代替恢复副作用。

## 0.1.1 增量审查：平台与媒体

**结论**：复用 v1 的编码值、授权和关键帧恢复语义，Buf `FILE` 对照 `v0.1.0`，没有线级变化。编译开关是可叠加的依赖选择，不是授权或实机能力声明。下面三项影响用户隐私、控制权和呈现正确性，均在适配器放行前修复或设防。

### 7. Must fix：系统提示和缓存不得延长授权（`src/host.rs:686`，`src/desktop/portal.rs:117,160,234`）

**依据**：DDIA 第 9、14 章。**失败时序**：已允许应用申请 → OS 仍在提示时本地撤销 → 旧实现只检查 Ready；或 OS 撤销后合成器不再产帧，重同步却把缓存当作新授权。**修正**：在等待和活跃阶段检查授权；会话关闭信号抢占工作，设备通道、管线错误或 EOS 失效后，连缓存关键帧也不能再取。发送前仍检查授权；已交给外部网络的数据不可追回。

```rust
if matches!(self.phase, Phase::Opening { .. } | Phase::Ready(_)) && !self.platform.authorized() {
    return Err(Error::Denied);
}
```

**回归**：`local_revocation_cancels_platform_prompt_before_resume`、`real_media_portal_cache_is_inaccessible_after_revocation`、`private_portal_roundtrip`。后者在隔离总线先只读再控制，真实 PipeWire 合成 640×480，指针按 320×240 映射至 (319,239)，源仍运行时发 `Closed`，断言再采集被拒绝。

### 8. Must fix：输入回执丢失不等于没有按键（`src/desktop/portal.rs:93,152`，`src/host.rs:744`）

**依据**：DDIA 第 9、10 章。**失败时序**：合成器已按下 → D-Bus 回执超时 → 重发可能重复触发快捷键，放行下一控制者又可能遗留修饰键。**修正**：单在途、有限等待、失败后不重试；结果未知时 `close` 报错，控制槽保持隔离。先由本机核验键鼠和桌面状态，不能靠重连当作恢复。

```rust
if done.recv_timeout(INPUT_TIMEOUT).is_err() {
    self.uncertain = true;
    return Err(io::ErrorKind::TimedOut.into());
}
```

**回归**：`unknown_input_fences_without_replay`、`failed_release_fences_all_clones`。没有收到回复时不能产生第二次写入。

### 9. Must fix：插件存在不是已硬解，解码也不是已显示（`src/desktop/media/mod.rs`）

**依据**：DDIA 第 5、13 章；Rust API Guidelines `C-FEATURE`、`C-CUSTOM-TYPE`。**失败时序**：注册了插件但设备不支持 → 静默软件解码违反强制策略；或预测帧失去参考链后交给另一解码器，仍回 ACK 导致坏画面无法恢复。**修正**：明确 `DecodePolicy`，取编译、白名单与运行时插件交集；仅在独立帧尝试相同编码的候选，硬解失败的候选在本会话内不再选。显示错误不换解码器重画。成功点放到回调之后：

```rust
(self.display)(image)?;
self.shown = Some(backend);
Ok(Presentation::Presented(now.elapsed()))
```

**回归**：`strict_hardware_policy_never_offers_software`、`real_media_failed_gpu_waits_for_keyframe_and_display_errors_are_final`、`rgb_rejects_wrong_dimensions_and_corrupt_buffers`、`native_codec_switch_preserves_negotiated_scope`。模拟设备故障只验恢复语义；真实驱动运行 `hardware_only_h264_on_device`，另测吞吐和尾延迟。未验收的环境保持 `Software` 或关闭该适配器。

**编码端（0.4 候选版）**：`src/desktop/media/encoder.rs` 在产出有效帧后才设置 `active_encoder()`。与解码端不同，编码端握有完整的 RGB 输入，可在同一调用中重试同格式的其他插件并强制独立帧。`hardware_only_encoder_excludes_software_and_unsupported_formats` 验证严格模式；`real_media_encoder_retries_original_pixels_after_hardware_loss` 验证故障隔离和新解码器可解。`real_media_encoder_restarts_only_after_a_failed_live_change` 注入误标为预测帧的参数集，验证热调与普通设备失败走不同的回退路径。这些用例使用软件管线；硬编实际输出还需要在目标机运行 [`codec_probe` 的 `strict-encode` 模式](features.md#在目标机验证自动选择与回退)。

### 10. Must fix：双角色桌面不能同时向外展示和向内采集（`src/context.rs`，`src/host.rs`，`src/client.rs`）

**证据与影响**：DDIA 第 8、9、14 章。原来的控制槽只限制入站。两个模拟桌面分别建立独立 Client，应用模拟三轮双向按键，两个输入端各收到三次。SDK 本身不会递归发送，但应用若把注入事件再当真人输入，两端就会不断回送；只读也可能相互捕获画面。仅比较 IP、账号或转发一份自报的路径既不能覆盖并发互拨、别名和旧客户端，又泄露设备关系。

**修复**：以本地共享的 `DesktopContext` 为唯一准入点，检查方向和登记会话在一次临界区完成。等待人答复时不占用，批准或 `retry` 必须重新竞争；平台回调和媒体处理不持锁。清理开始即从控制者列表移除，但保留排他资格直至清理确认。`Busy` 不阻止本地用户改换方向，活跃心跳也不能无限延长未完成的 Open。`snapshot` 不作授权依据。选择牺牲同桌面跳板能力，不依赖网络上的全局拓扑一致性，不改变 v1 描述符。

**回归**：`cargo test --locked --test sessions desktop_context`。同时互拨先都收到 Busy，显式重试后仅一个方向能进入；跨线程竞争、反向只读、同机回连、第三跳、旧客户端、延迟审批、OS 降权、token 身份、心跳拖延、清理回调重入与失败隔离分别验证。检查是否真的调用了平台、是否收到输入和是否释放，而非只检查 UI 文案。部署时还需核对所有出站入口均已绑定，并在 OS 侧过滤注入事件。出现双向有效会话时立即停转发、撤权、核实按键和渲染队列；不要新建 Host 绕过隔离。见[边界和恢复](protocol.md#双角色桌面与回环)。
