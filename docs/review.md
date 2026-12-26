# Rust review：RRP v1 与可嵌入会话 SDK

**结论**：原草案的有序传输、能力协商、桌面代次和按流反馈值得保留。最关键的修正是把身份、用户许可、设备控制权拆成三个不同的决定。下列缺陷已在首版代码中处理，测试与 Clippy 检查见 [CI](../.github/workflows/ci.yml) 和 [回归映射](../PORTING.md)。这是单进程单桌面权威的 SDK，不是带中继、系统权限管理和硬编驱动的完整产品。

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

**规则**：DDIA 第 8–10 章，检查后再写不具备互斥性，超时不能证明旧写者停止。**失败时序**：A、B 都看见空闲 → 先后点允许 → 若只看弹窗前状态，两边都能注入；若直接交接，A 的延迟抬键又会干扰 B。**修复**：批准后再 CAS 竞争，忙则丢弃批准；恢复成功才放行，不能确认就隔离。

```rust
self.host.gate.control.compare_exchange(FREE, TAKEN, Ordering::AcqRel, Ordering::Acquire);
let next = if released && restored { FREE } else { FENCED };
```

回归：`tests/sessions.rs:223,239,954`。只有一个赢家，失败一方必须重新审批；清理失败对所有 Host 克隆生效。多进程须在设备处另设仲裁，进程内 CAS 不能替代。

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
