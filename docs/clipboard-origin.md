# 剪贴板来源标记（clipboard origin）

2026-12-16。代码在 `macrdp/src/origin.rs`、`macrdp/src/clip.rs`，随 1.6.7 发布。

**验收情况（2026-12-16，Mac mini）：** 自动测试和手动的 `clipboard_text_and_echo` 通过；两台电脑同时连着时，电脑上复制的图片在 Mac 上粘贴两次，都有内容（3.3 MB 用 0.8 秒，3.7 MB 用 0.6 秒），用户说好用。下面清单里的其余各项（A 截图后粘回 A、A 和 B 之间、文字、断开重连）没有逐项记录结果。

## 需求

- 必须允许两台电脑同时连同一台 Mac，两边都能复制粘贴（用户 2026-12-16）。
- 出过的问题：电脑 A 同时连着 Mac 和电脑 B，B 也连着同一台 Mac。在 A 上截图，图片经 B 和 Mac 绕回 A，顶掉 A 自己的截图；粘贴时几台机器互相要数据，约 5 秒后得到空图片。`FROM_CLIENT` 只挡同一个地址，挡不住这种绕圈。

## 做法

格式列表里多一个注册格式名，没有数据：

    kRDPclient.Origin.<16 位十六进制：复制的地点>.<序号 0-63>

- 客户端的内容带着标记来，转给别的客户端时原样带上；没带标记的，以及 Mac 自己复制的，标成这台 Mac 的。
- 收到标成自己的：丢弃。收到剪贴板上已有的同一份：丢弃。例外：已有的只是图片承诺，而给它的连接已经断了或就是本连接，则照收。
- 前缀必须和 kRDPclient 一致（它的 IronRDP 补丁里 `windows/origin.rs`）。
- 旧版 hyperMAC 会丢掉标记，所以每台 Mac 都要更新。

## 验收清单

1. `cargo test --release origin`，以及手动的 `cargo test --release -- --ignored clipboard_text_and_echo`（会改写 Mac 的剪贴板）。
2. A、B 两台 Windows 用带标记的 kRDPclient 测试版，都连这台 Mac，A 再连 B。
3. 在 A、B、Mac 上各复制一次图片和文字，到另外两边粘贴，都要有内容。
4. A 断开 Mac 再连上，重复一次。

## 还没做

- 复制文件不带标记（`SendInitiateFileCopy` 只有文件列表）。
- Mac 和 iPhone 版 kRDPclient 不给自己复制的内容加标记。
- 源头电脑用 mstsc 时，它不会丢弃绕回来的内容。
