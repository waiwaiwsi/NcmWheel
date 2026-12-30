# NcmWheel 2.0 · 网易云音乐原生电台

在 GTA VI 离线单机的原生电台轮盘中新增「网易云音乐」。选台后，Windows 网易云客户端负责播放和管理队列，游戏通过自己的 WavePlayer 混音输出。轮盘显示曲名、歌手和专辑封面。

[下载 2.0](https://github.com/waiwaiwsi/NcmWheel/releases/tag/v2.0) · [本次更新与实测](CHANGELOG.md) · [下载 1.0（原 v12）](https://github.com/waiwaiwsi/NcmWheel/releases/tag/v1.0)

## 从 1.0（原 v12）升级

| 功能 | 1.0 | 2.0 |
| --- | --- | --- |
| 听到的声音 | 网易云客户端直接输出 | 网易云进程回环 → 游戏 WavePlayer → 原生混音 |
| 独立收音机 | 插件模拟 30%、55%、80% 三档 | 游戏处理场景音效，移除模拟三档 |
| 十字键上下 | 修改客户端会话音量或模拟档位 | 所有场景只调网易云台的混音增益 |
| 启用文件 | ncm_wheel.asi | ncm_native.asi |

**仍需运行网易云客户端。** 插件从 Windows 提供的网易云音频会话实时读取声音，不下载歌曲，不写入音频文件。无需本地 WAV、曲名匹配或额外音源配置。仅使用有权在游戏中播放的内容。若音频保护或独占模式阻止回环，插件不会绕过限制。

## 使用前检查

实测环境为 Windows x64、Darner v2026.12.27.01、游戏映像 1.0.2.1、ViceHook 0.33.0（822d85ec）和网易云音乐 3.1.46.205697。其他版本未验证。

- 本版按完整路径 `D:\CloudMusic\cloudmusic.exe` 和媒体会话 `cloudmusic.exe` 识别客户端。安装在其他目录时，请修改 [matches_process](src/control.rs) 及对应测试后编译。
- 同一进程在同一输出设备上的多个网易云会话可以同时识别。请只使用一组进程和设备。先在客户端选好歌单，播放数秒再暂停。保持 Windows 音量混合器中的网易云未静音。
- 启动游戏，打开轮盘，选择「网易云音乐」。首次选台需等待音频设备就绪。切到其他台或关闭电台后，插件会请求暂停网易云。

## Xbox 手柄

仅在游戏处于前台、原版选台轮盘打开且高亮网易云时接管以下按键。轮盘仍可见时可松开十字键左。

| 按键 | 功能 |
| --- | --- |
| B / X | 下一首 / 上一首 |
| 十字键 ↑ / ↓ | 增加 / 降低本台增益 |

A、Y、LB、RB 留给游戏。初始增益 50%，默认每次调整 20 个百分点，范围 0–100%。如需修改步长，在插件旁的 `ncm_wheel_step.txt` 填入 1–100 的整数，重启生效。v12 的 `ncm_wheel_volume.txt` 不再生效。增益为零时歌曲仍可继续播放。

## 安装与回滚

下载并解压 NcmWheel-2.0-win64.zip，或按下方命令构建。发行包不包含游戏、加载器或音乐。**更换插件前完全退出游戏和 Darner，勿使用 Insert 热重载。** 为保护异步回调，插件会留在进程内直至游戏退出。

1. 备份并移出旧版电台 ASI。将解压或编译得到的 `ncm_native.asi` 放到当前 Darner 的 `mods` 目录，与 `ViceHook.dll` 同级。不要同时启用多个版本或其他注册相同电台的插件。
2. 卸载时移出 `ncm_native.asi`。回滚时恢复原来的 `ncm_wheel.asi`。无需替换任何游戏原始文件。
3. [可选切换脚本](Switch-Ncm.ps1) 只适用于脚本内哈希匹配的 v12 构建。将脚本与新 ASI 放在游戏目录外的同一文件夹，运行 `.\Switch-Ncm.ps1 Install -Mods '实际插件目录'`。恢复时改用 `Restore`，并保留安装时使用的 ASI 供哈希核对。自行编译的 v12 若哈希不同，请手动备份和切换。

## 音量和排障

为防止桌面和游戏同时出声，插件会将网易云独立会话暂时降低到约 −80 dB，并在游戏混音前补偿信号。正常离台或关闭窗口时尝试恢复原值，不改变系统、游戏或其他应用总音量。进程内的提示音也可能进入电台。

- **没有声音**：检查客户端安装路径、播放队列、静音及输出设备。客户端重启或音频设备切换后，先离台再重选。
- **强制退出后网易云很轻**：下次启动会根据 `ncm_session.restore`、同一进程和当前音量尝试恢复。若客户端也已重启，请检查 Windows 音量混合器。
- **查看日志**：`ncm_native.log` 中的 `WASAPI pid` 表示采集已启动，`signal_packets` 表示非静音输入，`hits` 和 `blocks` 表示游戏侧调用和填充。分享日志前请移除本机信息。

## 原理与构建


capture.rs 以唯一匹配的网易云音频会话 PID 及其子进程为目标，使用异步激活和事件驱动 WASAPI。默认独立采集会话、48 kHz 浮点 7.1，拒绝时尝试其他布局。提取前置声道，必要时使用中置。source.rs 通过原子环形缓冲和 60 ms 预缓冲送入 inject.rs，256 帧一块，最终由游戏处理车内外、方向、遮挡与原版档位。媒体控制、封面和临时会话电平管理见 media.rs。未实现上游所有多设备恢复和响度分析功能。

Windows x64，Rust 1.100.1 GNU，使用与 v12 相同的 windows 0.58 和已锁定的 windows-core，启用 implement 接口。默认特性构建，在解压后的源码根目录运行以下 PowerShell 命令。

```powershell
$tc='1.100.1-x86_64-pc-windows-gnu'
rustup toolchain install $tc --profile minimal
$root=rustc "+$tc" --print sysroot
$bin=Join-Path $root 'lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained'
$env:Path="$bin;$env:Path"
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=Join-Path $bin 'x86_64-w64-mingw32-gcc.exe'
cargo "+$tc" test --locked --release
cargo "+$tc" build --locked --release
Copy-Item target\release\ncm_wheel.dll ncm_native.asi
```

## 来源与许可

基于 [c4k3ss/GTA-VI-Spotify-Radio](https://github.com/c4k3ss/GTA-VI-Spotify-Radio/tree/b8f305e91812d1c9c01a3595f20053b04843d745) 的 MIT 许可源码，保留 [LICENSE](LICENSE)。感谢 [ViceHook](https://github.com/0x000NULL/vicehook) 提供接口。设备查询与 HUD 兼容性参考了 [Custom Radio](https://github.com/kunaiss/GTA-6-Custom-Radio-Station) 的公开实现，该项目适用其自身 GPL 许可。第三方依赖见 [清单](licenses/dependencies.csv)。
