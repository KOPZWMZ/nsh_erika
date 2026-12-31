# nsh-erika

> Native video for [Native Shell](https://nsh.dev): the *erika* playback core bridged into the
> `erika.video` native component — zero-copy GPU handoff, hardware decode, libass subtitles, danmaku.

[NSH](https://nsh.dev) 的原生视频控件 `erika.video`：把 [liberika](https://github.com/AimesSoft/liberika)
（erika 播放内核）的画面接进 NSH 的界面树。

## 简介

- **这是播放内核的桥，不是播放器**：没有播放列表、没有进度条、没有 UI，控制条由调用者用自己的
  NSH 元素画。解码 / 同步 / 字幕（libass）/ 弹幕 / 音频全在 erika。
- **宿主敲 vsync，引擎定节奏**：宿主每个显示帧发一次 `DisplayTick`，引擎的 `content_due()`
  决定这一拍出不出帧 —— Linux / Windows 走 16ms 上限（≈62.5Hz，合成弹幕需要），Android
  只按内容帧序号（视频跟片源帧率，弹幕由独立层按显示帧画）。出的帧进**帧邮箱**（1 格，
  最后写入者胜）；宿主只负责展示最新一帧。
- **画面零 CPU 回读**：Linux 走线性 dma-buf → `GdkDmabufTexture`；Windows 走 D3D11 共享纹理 →
  `OpenSharedResource` → D2D `DrawBitmap`；Android 由 erika 自建 Vulkan swapchain 直接画进
  `SurfaceView` 的 `ANativeWindow`。
- **独立弹幕层**：`danmaku_overlay()` —— 引擎算布局、宿主 Canvas 按显示帧画，可以"视频按
  内容帧率 + 弹幕按显示帧"；引擎合成弹幕也保留（Linux / Windows 默认）。
- **HDR / 超分 / 画布比例**：Android HDR10 自动协商（Linux / Windows 固定 SDR；老版本 Android
  仍会自动回退 SDR，修复待上游更新）；超分
  `set_upscaler` + 能力查询；`CanvasAspect` 固定比例导出与 `SubtitleLayout` 字幕坐标空间。
- **两条路线**：
  - `erika_video()` —— 引擎由组件建、也由组件销毁；控制走 props / 事件 / 命令。
  - `erika_video_for(player)` —— 页面建引擎，组件认领所有权并显示；句柄拥有全能力。

## 快速开始

### 1. 依赖

```toml
[dependencies]
nsh-core = "0.11.1"
nsh-base = "0.11.1"
nsh-erika = { git = "https://github.com/KOPZWMZ/nsh_erika", tag = "v0.4.0" }

[target.'cfg(target_os = "linux")'.dependencies]
nsh-platform-linux = { version = "0.11.1", default-features = false }

[target.'cfg(target_os = "windows")'.dependencies]
nsh-platform-windows = { version = "0.11.1", default-features = false }

[target.'cfg(target_os = "android")'.dependencies]
# 注意 crate 名：Android 后端自称 `nsh`，所以用 `package` 改键名。
nsh = { package = "nsh-platform-android", version = "0.11.1", default-features = false }

# Linux 必需：erika 的 Vulkan 直接导入要补丁版 wgpu-hal，而 Cargo 不会把依赖仓库里的
# [patch] 传下来 —— 每个外部 workspace 都得自己写一份。和 erika 同 tag。
[patch.crates-io]
wgpu-hal = { git = "https://github.com/AimesSoft/liberika", tag = "v0.4.0" }
```

⚠️ **先别急着 `cargo build`** —— erika 还要本地原生依赖，三个平台的备法完全不同：
Linux `bash scripts/prepare-linux-deps.sh`（见 [docs/linux.md](docs/linux.md)）、
Windows 见 [docs/windows.md](docs/windows.md)、Android `bash scripts/prepare-android-deps.sh`（见下）。

### 2. 注册控件（**应用 crate 的根**）

```rust
use nsh_erika::PlatformComponents;

// `#[native_components(<平台>)]` 自己会加 cfg，所以三个函数平铺写就行。
#[native_components(linux)]
fn components_linux(components: &PlatformComponents) { nsh_erika::register(components); }

#[native_components(windows)]
fn components_windows(components: &PlatformComponents) { nsh_erika::register(components); }

#[native_components(android)]
fn components_android(components: &PlatformComponents) { nsh_erika::register(components); }
```

### 3. 用

```rust
use nsh_core::prelude::*;

// 句柄路线：页面建引擎，组件认领所有权并显示
let player = nsh_erika::ErikaPlayer::new().expect("引擎起不来");
player.open(nsh_erika::MediaRequest::new("/path/to/video.mkv"));
player.play();

view()
    .flex_col()
    .flex_1()
    .child(nsh_erika::erika_video_for(player.clone()).flex_1())
    .child(button().on_press({
        let player = player.clone();
        move || player.pause()
    }).child(text("暂停")))
```

```rust
// 简化路线：引擎由组件建、也由组件销毁；控制走 props / 事件 / 命令
nsh_erika::erika_video().src(uri).playing(true).volume(0.8)
```

`playing` / `muted` / `volume` / `rate` **不写 = 不干预**（`playing` 不写不会自动播）。

### Android

- **打包前置**：`libnsh.so` 带一条 `DT_NEEDED libc++_shared.so`，而它不是 Android 系统库 —— 不自己
  带上，`System.loadLibrary("nsh")` 在动态链接阶段就失败、App 无日志秒退。两个命令：
  `bash scripts/prepare-android-deps.sh`（从 NDK 取这颗 .so 包成 AAR）、
  `bash scripts/prepare-android-deps.sh verify`（检查 `DT_NEEDED` 有没有人兑付）。
  脚本生成一份共享的 `.vendor/libcxx-shared.aar`，四个 `nsh.json` 都写 `"android": { "libraries": ["../../.vendor/libcxx-shared.aar"] }`。
- **元素要做成视频比例**：erika 会把画面铺满 `SurfaceView` 的整个窗口 —— 比例不对就拉伸、
  弹幕字幕溢到黑边。用 `player.video_size()` 或 `aspect_ratio` 定盒。
- **没有帧载荷**：帧槽在 Android 上永远是空的（宿主拿不到像素），`frame_counters()` 照样有值；
  panic 会进 logcat（tag `nsh`）。
- **切后台自动暂停 + 播放页常亮**：组件自己挂 `ActivityLifecycleCallbacks` —— 按 Home / 切 App /
  锁屏 → `onActivityStopped` → 暂停（同时停掉 vsync 唤醒源）；回前台**不自动续播**，等用户手动点。
  弹系统对话框 / 下拉通知栏只 pause 不 stop，不会暂停。播放页挂载期间 `setKeepScreenOn(true)`，
  卸载清掉。转屏 / 分屏重建的 stop 由 `isChangingConfigurations()` 过滤，不当作后台。

## 引擎生命周期

`ErikaPlayer::new()` 在 **Linux 上是进程常驻**的：VA-API → Vulkan 桥每建一次会漏 3 个
`/dev/dri` fd + 4 个驱动线程（FFmpeg 侧，见 CHANGELOG 0.3.1），所以引擎只建一次 —— 离开播放页
记得 `stop()`（常驻引擎不随句柄销毁）。其它平台仍是"每页一台、卸载即销毁"。
想**显式**要常驻就用 `ErikaPlayer::new_static()`（任何平台可用，返回**无票**句柄：组件只显示、
不认领）。完整 API 见 [docs/api.md](docs/api.md)，可跑的示例见 [`examples/`](examples/README.md)（四个小 demo：props / 句柄 / 生命周期内存 / 弹幕层）。

## 重点注意

- **不要把画面放进会重跑的区域**（`when` / `dynamic` / 列表）：区域重跑 = 组件重建 = **新引擎**
  （`new_static()` 的常驻句柄除外，重建只是重新绑定画面）。
- **独立弹幕层 vs 引擎合成**：Android 默认用独立弹幕层 `danmaku_overlay(player)`（视频按内容
  帧率 + 弹幕按显示帧）；Linux / Windows 默认引擎合成（弹幕跟出帧节奏）。两者别同时开，
  `danmaku_overlay` 挂载时自己 `set_composited(false)`、卸载还原。
- **`nsh run` / `nsh build` 的 `[patch]` 写在 app 的 `Cargo.toml` 里**（四个 demo 各带一份）：
  nsh 生成的 manifest 才是 workspace 根，它只带 app manifest（`nsh.json` 旁边那份）的
  `[patch]`，不看仓库根的。少一份就会拿到 crates.io 的 wgpu-hal。
- **上游类型只从 `nsh_erika::erika` 拿**：别在 `Cargo.toml` 里再依赖 liberika，git rev 对不齐
  就是两个 crate、两套类型。
- **出帧不可用只上报、不降级、不锁死**：原因写进 `player.status().error` / `simple::VideoEvent::Error`，
  下一拍还会继续尝试；要不要换实现或停止由调用者决定。

## 适配平台

| 平台 | 出帧路径 | 状态 |
| --- | --- | --- |
| **Linux** | erika 导出线性 dma-buf → GDK 直接导入 → GSK 当纹理采样 | ✅ 跑通（VA-API 硬解 + 弹幕 + 字幕） |
| **Windows** | erika 发布 `MISC_SHARED` 快照 → `OpenSharedResource` → D2D `DrawBitmap` | ✅ 跑通（D3D11VA 硬解 + 弹幕 + 字幕） |
| **Android** | erika 自建 Vulkan swapchain，直接画进 `SurfaceView` 的 `ANativeWindow` | ✅ 画面跑通（无帧载荷） |
| macOS | — | 未做（编译期 `compile_error!` 挡住） |

已知限制见 [docs/api.md](docs/api.md#已知限制)。

## 开发

```sh
cargo test --lib                     # 单元测试（毫秒级）
cargo test --doc                     # 文档示例
bash scripts/test-integration.sh     # 集成测试（需要 GPU + /dev/dri）
```

## 许可证

**MIT OR Apache-2.0** 双许可，任选其一：[LICENSE-MIT](LICENSE-MIT) / [LICENSE-APACHE](LICENSE-APACHE)。

播放内核 [liberika](https://github.com/AimesSoft/liberika) 有自己的许可；**分发带 erika 的二进制**
时要同时满足它和 LGPL FFmpeg 的要求。各版本的对外变更见 [CHANGELOG.md](CHANGELOG.md)。
