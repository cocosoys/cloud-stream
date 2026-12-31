# bench-capture

抓屏与软件编码微基准，用于复现 cloud-stream 性能报告里的采集 / 编码拆分数据。不参与安装包。

## 构建

```powershell
cargo build --release -p bench-capture
# 产物：target\release\bench-capture.exe
```

## 运行模式

```powershell
# 1. 基线（串行：抓屏 + convert + CBR/VP8 编码，带重复帧补偿）
bench-capture.exe 20 30 --codec vp8 --tune tuned

# 2. 抓屏微基准 --poll：timeout=0 轮询，只统计成功拿到新帧的调用耗时
#    输出 new_frames / present_fps / would_block / capture(new) 的 avg/min/max
bench-capture.exe 10 --poll

# 3. GDI 回落对比 --gdi：强制 set_gdi，再按 --poll 或基线跑
bench-capture.exe 10 --poll --gdi
bench-capture.exe 20 30 --gdi --codec vp8

# 4. 生产同构双线程 --pipe：抓屏线程连续抓并拷入自有缓冲，单槽邮箱交给编码线程
#    输出 captured / encoded / fps(encoded) / kbps 及 capture/convert/encode 分项耗时
bench-capture.exe 10 60 --pipe --codec vp9 --tune tuned
```

参数顺序自由；前两个位置参数依次是采样秒数（默认 20）和目标帧率（默认 30）。
编码器/warm-up 后的稳态对比建议固定 `--tune` 与 `--codec`，一次只改一个变量（例如线程数或
VP8/VP9、`--pipe` 开关），每次至少 10 秒。

## 输出字段

- 基线 / `--pipe` 结尾打印 `=== bench-capture summary ===` 或 `=== bench-capture pipe summary ===`，均带 `Timing::row` 的 `avg/min/max (n=)`。
- `capture(new)`：拿到新帧的抓屏调用耗时（`--poll` 专门去掉等待时间，只看 Map/拷贝成本）。
- `convert(new)`：BGRA → YUV 转换耗时。
- `encode(new)` / `encode(repeat)`：新帧与重复帧编码耗时；`kbps` 为实际输出码率。
- `--poll` 输出 `new_frames`、`present_fps`、`would_block`，用于判断显示器刷新与抓屏频率上限。

## 复现注意

- 需要交互式桌面会话；Windows 服务/锁屏会话下 DXGI Desktop Duplication 可能拿不到帧。
- `--gdi` 与 `--poll` 可组合；`--pipe` 会忽略 `--poll`/`--gdi`（它自己建线程）。
- 性能数据随 GPU/虚拟机、分辨率、后台负载变化，记录数据时同时保存完整 stdout。
