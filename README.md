# rainremote

[Rust API](https://docs.rs/rainremote) · [crate](https://crates.io/crates/rainremote) · [RRP v1 规范](proto/rainremote/v1/rainremote.proto) · [接入契约](docs/protocol.md) · [平台与硬件编解码](https://github.com/lib-x/rainremote/blob/main/docs/features.md) · [设计审查](docs/review.md) · [迁移说明](PORTING.md)

可嵌入 Rust 程序的远程桌面 Host / Client SDK。应用提供安全连接、身份来源、UI 和平台实现；SDK 负责握手、授权状态机、控制互斥、输入校验、分帧、背压和视频自适应。不启动监听服务、不接管运行时，不与 RustDesk 线级互通。

```sh
# 稳定版选一组。默认不链接桌面或 GStreamer。
cargo add rainremote@0.3.2                               # 协议、会话和认证
cargo add rainremote@0.3.2 --features desktop            # X11 / Windows / macOS + JPEG
cargo add rainremote@0.3.2 --features wayland,h264       # Linux Portal + H.264 / JPEG
cargo add rainremote@0.3.2 --features h264,hwdecode      # 可硬解的查看端，无需采集后端
cargo add rainremote@0.3.2 --features desktop,wayland,video,hwdecode # 稳定版桌面全选

# 仅试用候选版：提供端可选 H.264 硬编，仍需显式设置 EncodePolicy
cargo add rainremote@=0.4.0-rc.1 --features desktop,h264,hwencode
```

在源码仓库执行 `cargo run --locked --features jpeg --example consent`。它用同一份 Host 策略，分别走一次本地确认和一次预授权直连，完成 JPEG 编解码与呈现回执。只使用进程内画布，不接触实际桌面。见 [examples/consent.rs](examples/consent.rs)。

想知道本机是否真的用上硬解？在本仓库运行 `cargo run --locked --features h264,hwdecode --example codec_probe -- h264 prefer-decode`。看每帧 `decoder` 后的 `hardware`，对应应用中成功显示后的 `client.platform().active_decoder()`。默认不启用硬解，和提供端是否硬编无关。见[硬件验收命令](docs/features.md#在目标机验证自动选择与回退)。

## 1. 创建两端

同一桌面只创建一个 `Host`，连接间共享其克隆。**每条连接新建** `HostSession` 和 `Client`。在能同时充当两种角色的应用中，一律用**本机**的 `host.context()` 创建出站 Client。`verified_id` 是已认证的操作者，`verified_target` 是安全通道已验证的目标，不是用户填的名字。预授权只针对指定身份和范围。

```rust
use rainremote::{Access, Client, ClientPlatform, ConsentMode, ConsentRequest,
    Error, Host, HostPlatform, HostSession, Peer, proto::{Capability, Codec, OpenSession}};
use std::time::Duration;

fn authority() -> Host {
    Host::new().with_consent(|r: &ConsentRequest| {
        match r.identity.as_str() {
            "managed-display" if r.access() == Access::View
                && r.capabilities() & !Capability::Adaptive.mask() == 0 => ConsentMode::Unattended,
            "support" => ConsentMode::Ask(Duration::from_secs(30)),
            _ => ConsentMode::Deny,
        }
    })
}

fn accept<P: HostPlatform>(host: &Host, verified_id: &str, os: P) -> Result<HostSession<P>, Error> {
    let access = match verified_id {
        "support" => Access::Control,
        "managed-display" => Access::View,
        _ => return Err(Error::Denied),
    };
    let peer = Peer::new(verified_id, access)?.valid_for(Duration::from_secs(900));
    Ok(host.accept(peer, os))
}

fn connect<V: ClientPlatform>(local: &Host, verified_target: &str, viewer: V, read_only: bool)
    -> Result<Client<V>, Error> {
    local.context().client(verified_target, viewer, OpenSession {
        read_only,
        decoders: vec![Codec::Jpeg.into()],
        capabilities: Some(Capability::Adaptive.mask()),
        ..Default::default()
    })
}
```

`Host::new()` 不指定策略时，**所有会话（包括只读）默认逐次确认 30 秒**。无人值守控制的做法是给一台已注册设备签发短期 `Access::Control`，在 `ConsentPolicy` 中核验其身份、目标和能力后返回 `Unattended`。这只跳过本地应用弹窗，不跳过认证、正在使用的控制权或操作系统授权。需要追踪具体操作者时不要共用同一密码或设备标识。

### 我在控制谁，谁在控制我？

```rust
# use rainremote::Host;
# fn refresh(local: &Host) {
let now = local.context().snapshot();
let controlling: Vec<&str> = now.controlling().collect(); // 所有已取得控制权的目标
let controlled_by: Option<&str> = now.controlled_by();    // 已获准操作本机的主体
// now.sessions 还有只读、待审批、连接中、Busy 和释放中的关系；用 session_id() 关联本地端点。
# }
```

- A 可同时连接 B 和 C；B 可同时接受一个控制者和多个观看者。**B 被控或被观看时不能再连接 A 或 C**，反向只读也会形成画面回环。本地发起冲突返回 `Error::DesktopBusy`，来访者只收到 `ClientStatus::Busy`，不透露其他身份。先结束当前方向，确认清理后再显式重试。清理失败必须人工核实。
- 刷新快照只为展示，不要先查后自行放行。防环在 SDK 准入时原子执行，无需 feature。纯查看程序可继续用 `Client::new` / `Client::with_login`，**未绑定的 Client、不共享 Host 的进程或其他远程软件不在保护范围**。详见[双角色桌面契约](docs/protocol.md#双角色桌面与回环)。

## 2. Token、固定密码或自定义认证

不能直接使用外部身份时，改用 `require_login` / `client_with_login`。必须先建立**验证过服务端身份的加密连接**，禁用 0-RTT、明文回退和消息日志。中继若能解密流量就能得到凭据。`Login` 传递应用凭据，不是操作系统密码。每条连接只允许一次尝试。

```rust
use rainremote::{Access, BearerToken, Client, ClientPlatform, Credentials, Error,
    FixedPassword, Host, HostPlatform, HostSession, Peer, proto::OpenSession};

fn token_host<P: HostPlatform>(host: &Host, os: P, token: Vec<u8>) -> Result<HostSession<P>, Error> {
    let auth = BearerToken::new(token, Peer::new("support", Access::Control)?)?;
    Ok(host.require_login(auth, os))
}
fn token_client<V: ClientPlatform>(local: &Host, target: &str, viewer: V, req: OpenSession, token: Vec<u8>) -> Result<Client<V>, Error> {
    local.context().client_with_login(target, viewer, req, Credentials::token(token)?)
}
fn password_host<P: HostPlatform>(host: &Host, os: P, phc: String) -> Result<HostSession<P>, Error> {
    let auth = FixedPassword::from_phc(phc, Peer::new("support", Access::Control)?)?;
    Ok(host.require_login(auth, os))
}
fn password_client<V: ClientPlatform>(local: &Host, target: &str, viewer: V, req: OpenSession, secret: Vec<u8>) -> Result<Client<V>, Error> {
    local.context().client_with_login(target, viewer, req, Credentials::password("", secret)?)
}
```

- `BearerToken` 用本地预置高熵随机值（至少 128 bit 熵，16–4096 字节）。`FixedPassword` 只接受本地 Argon2id v19 PHC 记录、独立随机盐至少 16 字节、用户名为空。客户端从安全存储或本地输入获取凭据，SDK 不会自己弹窗。
- 多账号、逐设备 token、过期和实时吊销：实现 `Authenticator::{supports, authenticate, still_valid}`。认证失败或服务不可用时拒绝，`still_valid` 只查本地实时状态。异步身份提供方可在外层验证后用 `accept`。
- **在握手之前**执行连接配额、跨连接限速与失败退避。密码验证同步且有内存成本，在有并发上限的 worker 驱动，不要在 UI 或共享事件循环验证密码。密钥存储、轮换、审计和 TLS 均由宿主负责。

## 3. 接 UI 或无 UI 事件循环

| 事件 | 应用动作 |
|---|---|
| `session.pending_consent()` 有新 `id` | 克隆快照给 UI，显示验证过的 `identity`、目标、控制/查看以及每项敏感能力。倒计时取 `consent_remaining()`。没有申请时撤掉旧弹窗。 |
| 用户选择 | 用原 `id` 调 `respond`。`Allow` 按此次范围；`ViewOnly` 只给画面与自适应反馈；`Restrict` 勾选子集；`Deny` 拒绝。迟到点击 `StaleConsent` 直接丢弃。 |
| `session.platform_pending()` | 这是系统授权或后端初始化，系统答复后调用 `session.resume()`，不得用远端消息替用户通过。 |
| `client.status()` | `Connecting → Opening → AwaitingApproval / Platform → Ready`，中间步骤可省略。`Busy` 可让用户选择 `retry` 只看或取消；`Closed(code)` 需要新连接。不要自动抢占或循环弹窗。 |
| `Ready` | 只按 `read_only`、`capabilities`、`desktop_epoch` 启用控件。Host 驱动 `capture(0)` 或 `capture_next(n)`；Client 通过 `send` 发操作。焦点丢失发送 `ReleaseAll`。 |
| 文件邀约 `pending_file()` | 任一端用 `respond_file(&offer.id, FileDecision::Accept / Decline)`，无人值守也要有存储配额与本地策略。接受 ≠ 已写盘。 |
| 取消、锁屏、撤权 | 主动结束用 `Endpoint::close()`；被控端 `session.revoke()` 先清理后移交。`host.fenced()` 为真时停止接收控制，核实输入和显示状态后人工恢复。 |

```rust
use rainremote::{ConsentDecision, ConsentId, Error, HostPlatform, HostSession};

// 点击事件交给持有该会话的线程。先更新时间，处理已到达的取消或撤权。
fn click<P: HostPlatform>(s: &mut HostSession<P>, id: ConsentId, choice: ConsentDecision)
    -> Result<(), Error> {
    match s.respond(&id, choice) {
        Err(Error::StaleConsent) => Ok(()), // 不要拿现在的新 id 代替旧 id
        other => other,
    }
}
```

## 4. 驱动网络与平台

- **非阻塞 `Read + Write`**：`Connection::new(endpoint, secure_stream)`。可读、可写和定时器触发时 `step(elapsed)`，传距上次驱动的单调时间差，返回 `true` 即丢弃连接。通过 `endpoint()` 接 UI 和采集。批次有上限，有工作时继续驱动；不要把阻塞流传进去。
- **Tokio / QUIC 双向流 / WebSocket / 自定义隧道**：直接驱动 `Endpoint::{advance, receive, next_chunk, eof}`，字节有序、可靠、双工。每片写完再取下一片，读写和定时器均需持续推进；审批、静止画面和背压期间也要推进。取消一段写到一半的消息时关流，不能拼入 `Bye`。详见[时序和故障处理](docs/protocol.md)。
- **平台**：`HostPlatform + Capture` 决定打开、采集、编码和清理；控制端需提供 `Input`。`ClientPlatform::present` 同步呈现或返回 `Deferred`，异步完成后调用 `Client::presented`。可选服务通过两端 `event` 和 `send` 接入。仅在已实现且允许时声明能力。
- **高刷**：默认上限 8 Mbps、30 fps、每流 4 帧。示例：`Host::with_limits(Limits::new(40_000_000, 240, 32))?`，客户端设置 `max_fps: 240, max_in_flight: 32, max_bitrate_bps: 40_000_000`。80 ms RTT + 4 ms 呈现时至少需 21 帧在途；大窗口不是目标积压量。协议上限 480 fps，**不代表实际采集、编解码或显示帧率**。

### 调度与交互选项

```rust
use rainremote::{CaptureOutcome, DetailPolicy, Error, Host, HostPlatform, HostSession, Limits, WindowPolicy};

// 允许最多 16 帧在途，不强制填满。客户端也不能把上限设得过低。
let host = Host::with_limits(Limits::new(8_000_000, 30, 16))?
    .with_window_policy(WindowPolicy::Adaptive)
    .with_detail_policy(DetailPolicy::Preserve); // 可选：优先保持文字清晰

fn poll<P: HostPlatform>(s: &mut HostSession<P>) -> Result<(), Error> {
    let outcome = s.capture_status(0)?;
    if outcome == CaptureOutcome::WindowFull {
        let stats = s.stream_stats(0)?;
        eprintln!("waiting for ACKs: {} outstanding", stats.in_flight);
    }
    Ok(())
}
# Ok::<(), Error>(())
```

- `DetailPolicy::Preserve` 按协商的码率上限和策略保持缩放比例与 JPEG 质量目标，网络拥塞时减少帧率（最低 1 fps）和发送预算，适用于 IDE、终端和文档。客户端改用省流策略或限制尺寸仍然生效；不保证原生分辨率或无损。默认 `Adaptive` 继续随预算缩放。
- 只关心是否有新帧时继续用 `capture(0)`。`capture_status` 区分已排队、源无新帧、帧率节拍、码率限制、窗口已满和发送积压；二者都会尝试采集，不要为查状态再调一次。`stream_stats` 只读计数，不含画面。
- 桌面静止较多时，在 `NativeDesktop` 上选 `.with_idle_policy(IdlePolicy::SkipUnchanged)`；JPEG 需要停下后再清晰一次时选 `IdlePolicy::RefreshJpeg`。代价是逐像素比较和额外一张 RGB 原图。见[配置说明](docs/features.md)。
- 查看端可选 `client.with_pointer_coalescing(true)`，只保留同流、同 epoch、控制队尾尚未发送的连续绝对移动中的最后一点。需要完整轨迹（绘图、手写）时保留默认行为。

| 组合 | 随库提供 | 仍需宿主实现或验证 |
|---|---|---|
| 默认 | 纯会话核心、Protobuf 类型、调度、校验、非阻塞适配器 | 加密、信令/中继、权限、事件循环 |
| `jpeg` | `JpegEncoder`、`JpegViewer::new(display_rgb8)`、`RgbEncoder` trait | 同步显示后才返回成功；裸 Wasm 提供外部时钟 |
| `x11`（含于 `desktop`）| Linux X11 根窗口、XTEST 物理键鼠、滚轮 | 只用于 X11，拒绝 Wayland；不提供 Text 注入 |
| `native`（含于 `desktop`）| Windows / macOS 主显示器、键鼠，使用 xcap 和 enigo | 实机检查屏幕录制、辅助功能、DPI、布局、锁屏 |
| `wayland` | Linux `NativeDesktop::portal`（显示器）或 `portal_window`（本机选择单窗口，仅只读），XDG ScreenCast / RemoteDesktop + PipeWire | 只读只请求共享；控制要求额外键鼠授权。需要可用的系统 Portal，不能保证无人值守 |
| `h264` / `h265` / `vp9` / `av1` | 可单选；`video` 开启四种。`GstEncoder` 默认软件编码，`GstViewer` 同步解码与显示 | GStreamer ≥ 1.20 SDK 和相应插件；显式选择 `new_with_encoder` 或 `portal_with_encoder` |
| `hwencode`（0.4 候选版）| `EncodePolicy` 选择 H.264 / H.265 硬编优先或仅硬编，`active_encoder()` 报告实际输出插件 | 需另选 `h264` 或 `h265`；实机验收前使用默认软件路径 |
| `hwdecode` | `DecodePolicy::PreferHardware` 自动试解并允许同格式软解回退；`HardwareOnly` 禁止软解 | 需另选视频编码、安装插件和驱动；默认仍为 `Software` |
| 移动 / Web | 核心和平台接口，可选 JPEG 查看端 | 系统投屏、输入许可、平台渲染与生命周期适配 |
| 其他可选能力 | 协议和方向/状态/额度检查 | 音频、文件落盘、剪贴板、显示器管理等实际 OS 服务 |

`NativeDesktop::new` 仍默认 JPEG，`desktop` 不会自动请求 Wayland 权限。每次打开都需传入实时本地授权检查；锁屏、换用户、撤销时主动 `revoke()`。详见[可编译的两端接入示例、插件和验收清单](docs/features.md)。

## 开发

MSRV 1.94，MIT。`--all-features` 需要[系统开发包](docs/features.md)。使用者不需要安装 `buf` 或 `protoc`。修改协议需 Buf 1.76.0，同步提交 `.proto` 和 `.binpb`：

```sh
scripts/proto.sh update
scripts/proto.sh check                   # 有历史版本可再传旧 .binpb 路径
cargo fmt --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo bench --locked --bench session     # 纯会话模拟，不访问桌面或网络
```

不要整体运行 `--ignored`：X11 测试只在**全新隔离的 Xvfb** 运行，Portal 测试用专用脚本。上线前按[审查中的放行条件](docs/review.md)验证实际部署环境。

### 0.1.x → 0.2.0

RRP v1 消息和分帧不变。`Capability` 新增 `HeartbeatEcho`，穷举 `match` 需要处理新项。希望及时识别单向阻塞时，查看端在首次 `OpenSession.capabilities` 的**原有掩码**加上 `Capability::HeartbeatEcho.mask()`，提供端在 `Peer::with_capabilities` 的**原有授权**加同一位；不要为此放宽其他权限。双方 Hello 协商成功后，最老探针满 5 秒未确认即超时并清理。`Endpoint::heartbeat_health()` 返回协商状态和最近的有效 RTT，不代表已获控制权。任一方不支持或不选择时保留兼容行为；详见[心跳扩展](docs/protocol.md)。

### 0.2.0 → 0.2.1

无需迁移 API 或 RRP v1。重复发送相同的 `VideoPreference` 或只调整窗口不再强制关键帧；需要刷新时请发 `KeyframeRequest`，解码失步时用 `Client::resync`。网络压力和渲染积压分别判断是否持续。Wayland Portal 在只读和控制会话中均声明 `cursor_embedded = true`，查看端不要重复绘制光标。

### 0.2.1 → 0.3.0

RRP v1、MSRV、默认 feature 和 `capture()` 返回类型不变。空采集也按流限频；静止源仍需响应关键帧请求。`Capture::refresh_jpeg` 默认不补帧。自适应窗口、原生静止去重和移动合并都需显式开启。x264 在插件支持时原地调码率、请求独立帧，失败回退到重建。应用仍要持续推进时钟、收发 ACK 和处理撤权。

### 0.3.0 → 0.3.1

现有 `RgbEncoder` 不用改代码。采集端不再需要原图时可以调用 `encode_owned` 移交像素；默认实现借用原图调用 `encode`。内置 GStreamer 视频编码器在 RGB8 行已对齐时省去一次整帧复制；Portal 复用同尺寸的最新画面缓冲。默认策略、协议和权限不变。

### 0.3.1 → 0.4.0-rc.1（预发布）

只试软件编码无需迁移。`GstEncoder::new` 即使在 `--all-features` 也不会尝试 GPU。要试硬编，使用 `GstEncoder::with_policy` 并明确接受或禁止软件回退。硬编尚未通过物理 GPU 验收；先用[目标机合成帧测试](docs/features.md#插件限制和验收)确认驱动和插件兼容性。RRP v1、默认 feature、Rust 1.94 和授权要求不变。

### 0.3.2（稳定分支）

基于 0.3.1 增加只读单窗口共享和 `DetailPolicy::Preserve`，不含硬件编码。两项功能已同步至 main，不在此前发布的 0.4.0-rc.1 中。
