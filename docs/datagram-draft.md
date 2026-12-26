# 数据报实验记录（非 v1）

保留原草案的设计线索，**禁止**在 RRP1 中协商或按此发送。后续版本必须先定义 MTU、分片和 FEC 内存预算、跨 32 位回绕、配置先后、重传截止、拥塞控制、路径迁移和降级同步；不能只开一个位。

```text
只用于和可靠流同属一个加密连接的数据报 (如 QUIC datagram)。双方声明
CAPABILITY_DATAGRAM 后，视频和音频改走数据报，VideoFrame / AudioPacket /
MicPacket 不再使用。其余消息仍走可靠流。所有整数为小端。
//
视频分片 (20 字节头 + 数据)
  u8 kind=1 | u8 flags | u16 frag_idx | u16 frag_count | u16 checksum
  | u32 frame_id | u64 pts_us
  flags: bit0 关键帧，bit2 静止重编码，高 4 位 stream_id
  checksum: 整帧的 Fletcher-16 (mod 255)；frame_id: seq 的低 32 位
  编码格式取该 stream 上 first_seq <= seq 的最新 VideoConfig。
//
校验包：分片头同上 (kind=11, frag_idx=组号)，后接
  u16 groups | u16 last_fragment_len | 组内数据的异或 (短片补零)
  groups = ceil(frag_count / 16)；分片 i 属于组 i % groups。
  启用校验时，视频分片的最大长度要比数据报上限少 4 字节。
//
NACK (kind=10)
  u8 kind | u8 stream_id | u16 count | u32 frame_id | count * u16 分片序号
  客户端发 count=0：整帧未收到。服务端回 count=0：该帧已丢弃，不再等。
//
音频 (kind=7 系统声音, kind=6 麦克风)
  u8 kind | u8 channels | u16 保留 | u32 seq | u64 pts_us | 一个 Opus 包
  丢失不重传。
//
帧无法恢复时，客户端丢弃依赖它的后续帧并发 KeyframeRequest。
客户端按 frame_window 同样发 FrameAck (走可靠流)。

```
