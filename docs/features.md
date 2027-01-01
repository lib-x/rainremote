# 桌面、视频和硬件编解码接入

**Cargo feature 决定能编入什么，应用的白名单决定愿意协商什么，系统授权和实际输出决定能用什么。** RRP v1 已有这五种格式；无需改协议或升级只使用 JPEG 的对端。新旧版本要互通，就把 JPEG 放进双方允许列表。强制硬编或硬解时不能这样降级。

## 按二进制选 feature

| 用途 | Cargo features | API / 依赖 |
|---|---|---|
| 自带设备、网络和媒体 | 默认 `[]` | `HostPlatform + Capture`、`Input`、`ClientPlatform`、`Endpoint`，无桌面 SDK |
| 自带采集或只看 JPEG | `jpeg` | `RgbImage`、`RgbEncoder`、`JpegEncoder`、`JpegViewer`，无 GStreamer |
| 0.1.0 桌面行为 | `desktop` = `x11,native` | Linux X11 根窗口 + XTEST；Windows / macOS 主屏 + xcap/enigo；含 JPEG |
| Linux 只要 Wayland | `wayland` | XDG Desktop Portal、PipeWire、`gst`；不引入 x11rb |
| Linux 同时支持两种桌面、H.264 | `x11,wayland,h264` | 由本地应用显式选一种采集路径，不根据远端指令切换 |
| 精简视频查看端 | `h264,hwdecode` | H.264 软解、硬解策略、JPEG；不依赖平台采集或输入 |
| 四种视频格式 | `video` = `h264,h265,vp9,av1` | 每个开关都可以单独使用，均含 `gst`；默认软件解码 |
| 可选硬件编码（0.4 候选版） | `hwencode` + `h264` 或 `h265` | 增加硬件候选和策略，不改变 `GstEncoder::new` 的软件默认值 |
| 可选硬件解码 | `hwdecode` + 至少一个视频格式 | 只增加策略和候选后端，不暗中启用任何格式或更改默认策略 |

`gst` 引入 JPEG 和 GStreamer app/video 绑定，适用于 Linux、Windows、macOS。`wayland` 在 Linux 才导出 Portal API，但也会启用 `gst`，跨平台应用可放进 Cargo 的 Linux target dependencies。Android/iOS/Web 不导出这些桌面适配器。Cargo 会合并同一依赖的 feature；**不能**用“我没开某个 feature”作为权限检查。没有设备的转发程序只需默认核心。

## Host：一条连接一个编码器

`host` 是同一桌面共享的控制权威；`peer` 必须来自已验证的安全连接，或改用 `host.require_login(auth, desktop)`。在未授权、锁屏、换用户时 `live` 返回 `false`，不要用恒真回调代替系统检查。构造不会采集或弹出系统 UI。X11 / Windows / macOS 可这样接入：

```rust
# #[cfg(all(feature="desktop",feature="h264",any(target_os="linux",target_os="windows",target_os="macos")))]
# mod local {
use rainremote::{Error, Host, HostSession, Peer, proto::Codec,
    desktop::{GstEncoder, IdlePolicy, NativeDesktop}};

fn attach<F: Fn() -> bool>(host: &Host, peer: Peer, live: F)
    -> Result<HostSession<NativeDesktop<F, GstEncoder>>, Error> {
    let encoder = GstEncoder::new(&[Codec::H264, Codec::Jpeg])?;
    let desktop = NativeDesktop::new_with_encoder(live, encoder)
        .with_idle_policy(IdlePolicy::SkipUnchanged);
    Ok(host.accept(peer, desktop))
}
# }
```

`IdlePolicy::EverySample` 是默认值。`SkipUnchanged` 在缩放和编码之前比较原始 RGB，静止时仍有采集与比较成本。`RefreshJpeg` 在此基础上允许 JPEG 静止至少 350 ms 且该流无在途帧后，以质量值 +12（上限 95）补一帧，仍受共享码率限制。两种策略都不抑制首帧、格式变化或显式关键帧；都会多保留至多一张原图（3840×2160 RGB8 约 24 MiB），会话关闭时释放。不想保留额外图像时使用默认值。

自带采集时，原图后续还要用就调 `RgbEncoder::encode`，不再使用则可调 `encode_owned`。默认实现只借用传入的图，已有编码器无需修改。`NativeDesktop` 默认移交本地采集的图和缩放产生的临时图；需保留的去重原图和 Portal 最新画面只借用。Portal 收到同尺寸有效样本时复用最新画面的 RGB 存储。

`GstEncoder` 对可移交且每行字节数为 4 的倍数的 RGB8 视频输入直接复用像素分配，3840×2160 时少复制 24,883,200 字节/帧。借用图或需填充行尾时仍复制；颜色转换、设备上传等不在此优化之内。

Linux Wayland 用 `NativeDesktop::portal(live)`（JPEG）或以下组合。先按 [README](../README.md) 处理本地 `pending_consent()`。然后在每次网络/定时器驱动之后检查 `portal_ready()`，只在有结果时 `resume()`；**有结果不代表用户同意**。

```rust
# #[cfg(all(target_os="linux",feature="wayland",feature="h264"))]
# mod portal {
use rainremote::{Error, Host, HostSession, Peer, proto::Codec,
    desktop::{GstEncoder, NativeDesktop}};

type Session<F> = HostSession<NativeDesktop<F, GstEncoder>>;
fn attach<F: Fn() -> bool>(host: &Host, peer: Peer, live: F) -> Result<Session<F>, Error> {
    let enc = GstEncoder::new(&[Codec::H264, Codec::Jpeg])?;
    Ok(host.accept(peer, NativeDesktop::portal_with_encoder(live, enc)))
}
fn after_tick<F: Fn() -> bool>(s: &mut Session<F>) -> Result<(), Error> {
    if s.platform_pending() && s.platform().portal_ready() {
        s.resume()?;
    }
    Ok(())
}
# }
```

- **只共享一个窗口**：被控端把 `NativeDesktop::portal(live)` 换成 `NativeDesktop::portal_window(live)`，或使用 `NativeDesktop::portal_window_with_encoder(live, encoder)`。查看端设置 `OpenSession { read_only: true, .. }`。窗口由本地用户在系统选择器中选定，远端不能按 ID 指定或切换。只请求单个 `WINDOW` 源，不裁剪桌面、不申请键鼠。控制请求在访问 Portal 前拒绝；若后端不支持窗口、返回显示器、未标来源或返回多路流，则拒绝打开，不回退。窗口内容及附属弹窗的范围由合成器决定。
- **共享显示器（默认 Portal 入口）**：只看时使用 `ScreenCast`，共享用户选出的一个显示器，指针嵌入画面。**控制**：另要求 `RemoteDesktop` 的键盘和指针两个授权，物理键用 evdev；输入绝对坐标按合成器逻辑尺寸计算，不按编码像素或 DPI 猜测。不支持 `Text` 注入。GNOME/KDE 取决于实际安装的 Portal 后端和策略；部分 wlroots 后端只有 ScreenCast。缺少输入权限时拒绝，需新请求只看，不切 XWayland。
- **等待**：应用审批与 OS 提示独立。继续驱动 `advance` 和双向网络，系统等待上限 120 秒，获取 PipeWire fd 后等首帧最多 10 秒。`HostPlatform::authorized` 在 `Opening` 期间也会被调用；等待系统答复本身不算撤权。超时、取消或断开时清理专用连接。`Unattended` 只免去应用审批，Portal 不保存授权令牌或绕过系统 UI。
- **撤销**：本地锁屏或会话切换立即 `revoke()`，清除应用自己的待写数据并关流，不能只等下帧。系统 `Closed`、管线错误、EOS 或尺寸变化停止原会话。输入同时只允许一个在途，500 ms 内没确认不自动重放；`host.fenced()` 为真时禁止接管，线下核实按键状态后再恢复。

### 试用硬件编码（0.4.0-rc.1）

```rust
# #[cfg(all(feature="desktop", feature="h264", feature="hwencode", any(target_os="linux",target_os="windows",target_os="macos")))]
# mod encode {
use rainremote::{HostSession, proto::Codec,
    desktop::{EncodePolicy, EncoderInfo, GstEncoder, NativeDesktop}};

fn desktop<F: Fn() -> bool>(live: F) -> std::io::Result<NativeDesktop<F, GstEncoder>> {
    let encoder = GstEncoder::with_policy(
        &[Codec::H264, Codec::Jpeg], EncodePolicy::PreferHardware,
    )?;
    Ok(NativeDesktop::new_with_encoder(live, encoder))
}

fn active<F: Fn() -> bool>(session: &HostSession<NativeDesktop<F, GstEncoder>>)
    -> Option<EncoderInfo> {
    session.platform().encoder().active_encoder()
}
# }
```

- `Software` 是默认值。`PreferHardware` 不改应用给出的编码顺序。选定 H.264 或 H.265 后，硬件插件不可用、超时或未输出要求的独立帧时，从**同一张 RGB 图**尝试下个同格式候选，最后才是同格式软编。新管线必须从独立帧开始；不把失败的帧送给对端，不自动切成 JPEG。
- `HardwareOnly` 排除 JPEG、VP9、AV1 和所有软编。没有有效候选时构造返回 `Unsupported`；驱动或输出不符合要求且没有其他候选时编码失败。每个失败的硬件插件跳过到 `reset()`，切换成 JPEG 不重置失败记录。不要跨会话共享编码器。
- `active_encoder()` 首帧前、错误或重置后为 `None`。成功时报告实际输出的插件及是否属于硬件候选；不代表已发送、已显示或已测 GPU 利用率。仅硬编限定编码器，RGB 到 NV12 转换及内存上传仍可能占用 CPU。

## Client：按实际可用的插件报价

```rust
# #[cfg(all(feature="h264",feature="hwdecode",any(target_os="linux",target_os="windows",target_os="macos")))]
# mod viewer {
use rainremote::{Client, Error, Host, desktop::{DecodePolicy, GstViewer, RgbImage},
    proto::{Codec, OpenSession}};
use std::io;

fn connect<F: FnMut(RgbImage) -> io::Result<()>>(local: &Host, verified_target: &str, display: F)
    -> Result<Client<GstViewer<F>>, Error> {
    let order = [Codec::H264, Codec::Jpeg];
    let viewer = GstViewer::new(&order, DecodePolicy::PreferHardware, display)?;
    let request = OpenSession {
        read_only: true,
        decoders: viewer.decoders(),
        max_fps: 120,
        max_in_flight: 16,
        max_bitrate_bps: 20_000_000,
        ..Default::default()
    };
    local.context().client(verified_target, viewer, request)
}
# }
```

- **硬解会自动探测，但不是默认开启。** `hwdecode` 只编入策略选项，还要启用具体格式（如 `h264`）。`DecodePolicy::default()` 是 `Software`，即使编入所有 feature 也只用软解。查看端的硬解和提供端的硬编互不依赖。
- `PreferHardware` 无需指定显卡。构造时按本地候选顺序筛选 GStreamer 插件与输入格式；收到独立帧后才实际试解。硬解失败时继续尝试同格式候选，最后才用软解。预测帧失败时不显示、不 ACK，`Client` 收到 `NeedKeyframe` 后自动请求独立帧再切换。`HardwareOnly` 排除 JPEG 和所有软解；无候选或所有候选都失败时返回错误。
- `client.platform().active_decoder()` 只在解码且 `display` 成功后返回 `DecoderInfo { name, hardware, .. }`。这是实际产出当前画面的插件，不是 GPU 利用率证明。解码器不能由对端指定。不会把损坏的 H.264 当作 JPEG；变更格式只能走双方已协商范围内的 `VideoPreference` 和新 `VideoConfig`。
- 内置路径单流 `stream_id=0`、RGB8、同步采集/编解码/呈现。把会话放在专用线程，别阻塞 UI 或异步反应器。回调必须在真正显示后才成功；异步渲染应实现 `ClientPlatform`，用 `Deferred` + `Client::presented`。有 GPU 纹理或硬编管线时可直接实现 `Capture`，避免 RGB 往返。只有自定义 CPU 编码器时实现 `RgbEncoder`，在 `reset` 清理参考帧。

## 插件、限制和验收

安装与目标架构匹配的 GStreamer ≥ 1.20 SDK、runtime、pkg-config；Linux 开发包例如 `libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev`，插件通常分布在 base/good/bad/ugly/libav，Wayland 另需 `gstreamer1.0-pipewire`、活跃用户会话及对应的 `xdg-desktop-portal` 后端。macOS 可用 `brew install gstreamer`；Windows 选择匹配的 MSVC runtime 和 devel，配置 `PATH` 和 `PKG_CONFIG_PATH`。生产中固定可信插件路径，更新解码器，审查插件再分发许可和编解码专利；**MIT 仅指本库**。处理不受信任媒体时另设进程隔离、资源和并发上限，Rust 侧的尺寸校验不能约束所有底层插件分配。

| 格式 | 软件编码 | 解析与软件解码候选 |
|---|---|---|
| H.264 / Annex B | `x264enc` | `h264parse` + `avdec_h264` / `openh264dec` |
| H.265 / Annex B | `x265enc` | `h265parse` + `avdec_h265` / `libde265dec` |
| VP9 / 无 IVF | `vp9enc` | `vp9parse` + `vp9dec` / `avdec_vp9` |
| AV1 / OBU | `av1enc`（realtime） | `av1parse` + `av1dec` / `dav1ddec` / `avdec_av1` |
| JPEG | 内置 `image` | 内置 `image`，独立于插件 |

需要 `appsrc`、`appsink` 和 `videoconvert`。硬解候选包括 D3D11/12、VA、V4L2 stateless、NVDEC、QSV、VideoToolbox `vtdec_hw`。用 `gst-inspect-1.0` 检查具体插件。注册、caps 匹配只是候选；驱动、格式、设备访问、可下载为系统内存的 RGB 输出和低延迟模式都需实测。库不安装驱动或提升权限。

硬编按顺序尝试 NVENC（`nvh264enc` / `nvh265enc`）、QSV（`qsvh264enc` / `qsvh265enc`）、VA（`vah264enc` / `vah265enc`）、VideoToolbox（仅 `vtenc_h264_hw` / `vtenc_h265_hw`）。需要支持系统内存 NV12 输入的插件、相应解析器、驱动及设备访问权限；具体插件及低延迟属性可能要求更新的 GStreamer。插件注册或 caps 匹配不证明能出帧；**本候选版尚未在物理 GPU 验收**。

- 编码格式、尺寸和 fps 不变时，硬编和 `x264enc` 优先复用管线。仅在插件声明播放时可写、码率在范围内且写后回读一致时热调；需要独立帧时发 `ForceKeyUnit` 请求并要求带参数集。热调不支持、请求失败或输出异常时先冷启动一次，再按策略换候选。格式、尺寸、fps 变化及其他软编的调码率或关键帧请求仍重建。
- 硬编的 H.264/H.265 输出检查 Annex B 起始码、首个切片和关键帧标记是否相符。独立帧需在 IDR 前携带 H.264 SPS/PPS 或 H.265 VPS/SPS/PPS。仅有参数集、空切片头或标记不符时重试原图。这是结构检查，不代替实际解码。

内置视频编码以 4:2:0 输出，缩放后每边至少 16 像素，奇数向下缩至偶数，实际最小/最大尺寸和帧率还受插件限制。解码要求每个访问单元立即产生一张对应画面，无 B 帧重排；每次拉取样本最多等 750 ms（不含驱动初始化、回调或候选切换）。这是一条兼容性路径，不是零拷贝或高帧率保证。实机同时测输入到显示 p95/p99、帧间隔、内存、GPU 占用和丢帧，在弱网和冷启动下分别测。Host 和 Client 都要提高默认上限才能协商 120/240 fps。

```sh
# Linux 合成帧软件往返、失去解码器与撤权，非物理 GPU 测试
cargo test --locked --all-features --lib real_media -- --ignored --nocapture
# 独立 D-Bus、模拟 Portal + 真实 PipeWire 合成源；需 python 的 dbus-next、pipewire-bin、dbus-daemon、gst-launch-1.0
python3 scripts/portal-fixture.py
```

### 在目标机验证自动选择与回退

在本仓库运行 `codec_probe`，不读取桌面、不建立网络连接。每次只测一端，另一端使用软件编解码器。需安装对应格式的解析器、插件和驱动；H.265 同时替换命令中的两处 `h264`。

```sh
# 查看端：优先硬解，观察每帧实际使用的 decoder；然后禁止软解
cargo run --locked --features h264,hwdecode --example codec_probe -- h264 prefer-decode
cargo run --locked --features h264,hwdecode --example codec_probe -- h264 strict-decode
# 提供端：优先硬编，观察每帧实际使用的 encoder；然后禁止软编
cargo run --locked --features h264,hwencode --example codec_probe -- h264 prefer-encode
cargo run --locked --features h264,hwencode --example codec_probe -- h264 strict-encode
# 纯软件对照
cargo run --locked --features h264 --example codec_probe -- h264 software
```

`prefer-*` 成功不等于用了 GPU，检查对应一端的 `hardware=true`。`strict-*` 没有可用硬件时以非零状态退出。探针在进程内用 12 张不同颜色的 1280×720 合成图走一次只读会话，第 4 帧降低码率，第 7 帧释放旧解码器并请求独立帧，逐帧检查尺寸、颜色顺序和 ACK。使用模拟时钟，不测实时帧率。CI 的软件对照和模拟设备故障测试不计入硬件验收。

以上测试不代替真实 GNOME、KDE、wlroots 的选择/拒绝/撤权操作，或 Windows / macOS 的系统权限、键位、缩放、锁屏测试。不要整体运行所有忽略用例，尤其不要在真实桌面执行 X11 测试。
