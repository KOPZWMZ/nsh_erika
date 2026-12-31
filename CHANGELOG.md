# 更新日志

版本号用 semver（`publish = false`，所以版本号主要服务于 git tag）。这个文件只记**对外**的
变更；内部的设计记录 / 踩坑过程在 `dev_doc/`（不入库）。

格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)：每版分「新增 / 变更
（破坏性）/ 修复 / 文档」几节，破坏性的写在最显眼的位置。

## [0.4.0] - 2026-12-31

**跟随 liberika 0.4.0 / NSH 0.12；新增画布比例、字幕坐标空间与超分；出帧与独立弹幕层接口有破坏性调整。**

### 新增

- **画布比例**：`ErikaPlayer::set_canvas_aspect(CanvasAspect)` / `canvas_aspect()`，
  枚举 `CanvasAspect::{Source, Ratio4x3, Ratio16x9, Ratio21x9}`（`Source` = 跟片源，默认，
  导出帧无黑边；`ratio()` 给出 `Option<f32>`）。设了固定比例后导出画布固定成该比例、视频在
  内部内接留黑，字幕也自动切到整块输出画布（`SubtitleLayout::Output`）；回到 `Source` 则恢复
  `Picture`。Linux（dma-buf）与 Windows（共享纹理）生效；Android 没有导出几何（画布就是
  元素盒子），这个开关只剩字幕坐标空间那一步。
- `ErikaPlayer::canvas_size()`：当前画布（导出）尺寸（物理像素），和 `video_size()`（片源原始宽高）
  分开报；`None` = 还没算出来 / Android 没有导出几何。
- **超分（luma upscaler）**：`ErikaPlayer::set_upscaler(LumaUpscalerMode)`（立即返回，无失败路径）
  + `ErikaPlayer::supported_upscalers() -> Option<UpscalerCapabilities>`（建引擎时探一次写进
  共享 `OnceLock`，之后直读；`modes` 排除了 `Off` / `Custom`，带 `id` / `name` / `group_name` /
  `family`）。
  新模块 `nsh_erika::upscaler` re-export 上游的 `LumaUpscalerMode` / `UpscalerCapabilities` /
  `UpscalerDescriptor` / `UpscalerFamily`；props 路线加 `VideoCommand::SetUpscaler`。
- **字幕坐标空间**：`ErikaSubtitle::set_layout(SubtitleLayout)` —— `Picture`（默认，相对
  视频矩形）或 `Output`（整块输出画布，含黑边）；`SubtitleSnapshot` 多 `layout` 字段。
  平时由 `set_canvas_aspect` 自动带；这个方法用于单独指定或手动覆盖。
  props 路线新增 `VideoCommand::SetCanvasAspect` / `VideoCommand::SetSubtitleLayout`。
- **props 路线事件补充**：`VideoEvent::Frames(VideoFrames)`（每秒随进度带一份帧计数器快照）和
  `VideoEvent::DanmakuTrackAdded(VideoDanmakuTrack)`；句柄侧新增
  `ErikaEvent::DanmakuTrackAdded`、`ErikaDanmaku::add_track_text`、
  `ErikaDanmaku::set_composited`、`ErikaPlayer::danmaku_layout`。
- 依赖升到 liberika `v0.4.0`、nsh `0.12`。

### 变更（破坏性）

- **移除输出帧率设置**：`FrameRate` 枚举、`ErikaPlayer::set_frame_rate` / `frame_rate()`、
  `ErikaStatus::frame_rate` 和 props `frame_rate` 全部删除。出帧节奏不再可调，只由
  `content_due()` 按平台决定（Linux / Windows 16ms 上限，Android 内容帧序号）；原来需要固定
  30 / 60 帧的场景改用独立弹幕层 `danmaku_overlay`。
- **独立弹幕层换了 API**：`ErikaDanmakuSession` + `danmaku_layer(player, session)` 删除，
  改为 `danmaku_overlay(player)`：挂载自动 `set_composited(false)`、卸载还原，布局 / 开关 /
  样式仍走 `player.danmaku()`。需要自己画层时用 `set_composited(false)` +
  `danmaku_layout()`。
- **`FrameCounters` 移到 `state`**：从 `escape-hatch` 的 `video` 模块移到常驻的 `state`
  （`nsh_erika::state::FrameCounters`）：`ErikaPlayer::frame_counters()` 现在不开逃生舱也能
  写出返回类型；`video` 不再导出它。
- **移除 `NSH_ERIKA_TRACE`**：出帧链路的临时诊断 / 探针整块删掉；看帧计数用
  `frame_counters()`，平台诊断走逃生舱的 `runtime_snapshot()`。
- **出帧尺寸不再封顶**：移除 0.3.3 的 1920×1080 导出上限，4K 画布按 4K 出帧（导出 / 合成成本
  随像素数走）。

### 变更

- **出帧节奏**：宿主按自己的显示节拍敲门（`DisplayTick`；Linux GTK frame clock / Windows 16ms
  ticker / Android Choreographer），出不出由引擎 `content_due()` 判：
  **Linux / Windows** 过 16ms 上限（≈62.5Hz；`schedule::FRAME_CAP` 相位累加，留 0.67ms 余量防
  vsync 抖动）就出（引擎合成弹幕）；**Android** 只按内容帧序号（那边弹幕是独立层，视频按
  内容帧率走就够）。Windows 之前误按内容帧率走（弹幕只有 24fps），一并修了；Windows 宿主由
  16ms ticker 敲门（见修复）。
- **去掉出帧的相位伺服 / 背压**：`pump_frame` 不再按宿主上屏计数推后下一拍，帧节拍只由
  `content_due()` 决定（`frame_mark()` 的时机见修复）。
- 出帧路径失败不再 latch（原 `video_unavailable`）：只写 `ErikaStatus::error` 并发
  `ErikaEvent::Error`，下一拍继续重试；避免一次瞬时失败（窗口/驱动抖动）把整个引擎
  永久锁成只剩音频。
- **输出模式固定为 `Auto`**（HDR 自动协商）：`PresenterConfig.renderer.output_mode =
  OutputMode::auto(1.0)`。HDR 源 + 显示器能播才升（Android 是 HDR10 PQ），否则 SDR，由 erika
  自己回落。没做构造期选项（Linux 常驻引擎改不了，`Auto` 已经是自动路径）。
- **Android HDR：宿主申报接上了**。建视图时用 JNI 探显示器（`Display.isHdr()` +
  `getHdrCapabilities().supportedHdrTypes` 含 `HDR_TYPE_HDR10`；`TextureView` 模式报
  `hybrid_composition_required`），组成 `SurfaceOutputCapabilities` 随 `attach_surface` 交给
  erika（`WgpuSurfaceHandle::with_output_capabilities`）。HDR 源 + HDR10 屏 + `SurfaceView`
  才升 HDR10 PQ，其余回落 SDR 并记 `fallback_reason`。还没有 DisplayListener（系统里改 HDR
  开关要重挂页面才生效）。**老版本 Android（12/13/14）目前还不兼容 HDR，会自动回退 SDR；
  修复已完成，需等上游更新后才能发版。**
- **示例清理**：demo 去掉测试用的「全屏」按钮，`TEST_VIDEO` / `TEST_DANMAKU` 的兜底地址从
  局域网 IP 改为 `127.0.0.1`。

### 修复

- **出帧上限的相位**：`frame_mark()` 从渲染完成后移到 `content_due()` 判定通过时（Linux /
  Windows 的 16ms 上限）—— 渲染耗时不再把 deadline 推到下一个 vsync 之后，否则 60Hz 上限会
  稳定退化成隔一拍出一次（约 30~35fps）。
- **Windows 帧时钟**：试过 `DwmFlush()` 对齐 DWM 合成帧 / 16.667ms 定时器，实测在 Windows 上
  反而更不稳定，最终保持固定 16ms（≈62.5Hz）的 ticker。引擎发布不再通过 waker 叫醒宿主
  （去掉 `FrameSlot` 的 `set_host_waker` / `wake_host`），改由 ticker 每拍检查帧槽
  generation、有新帧才 `redraw()`（和 Linux 的 `display_tick` + `frame_snapshot` 同模型）。

### 文档

- README / `docs/api.md` / `docs/linux.md` / `docs/windows.md` / `examples/README.md` 同步 0.4 的
  出帧模型（`DisplayTick` + `content_due()`）、独立弹幕层 `danmaku_overlay`、HDR / 超分 /
  比例导出、`state::FrameCounters`，删掉已移除的 `FrameRate` / `NSH_ERIKA_TRACE` 等描述；
  依赖示例升到 nsh `0.12`。

## [0.3.3] - 2026-12-09

**引擎改成自驱动出帧（推模型），输出帧率可选，新增 Android 桥接。**

> 0.3.2 是这轮重构中途打的 tag（推模型 + Android 桥接落地的节点），没有单独记文档 ——
> 内容都并进本版。

### 变更（破坏性）

- **出帧从"宿主拉"变成"引擎推"**：删掉整条请求链（`FrameRequest`、`ViewSource::request_frame`、
  `RenderCmd::Wake` 的握手）。节拍和触发都搬进引擎：新文件 `core/schedule.rs` 里
  `Schedule`（帧 / 进度两个 `Tick`）+ `FrameRate`，到点渲一帧、`FrameSlot::publish` 进**帧邮箱**
  （1 格、最后写入者胜），宿主只 `frame_snapshot` **取最新一帧**。自写控件 / 无头脚本的接法随之
  变了：`set_canvas_size(CanvasSize)`（几何输入，不是"要帧"）+ `frame_snapshot()`（取货）。
- **删掉整个音频泵**：`export_frame_dmabuf` / `render_tick` 本身就是音频消费泵，所以"帧节拍"就是
  "音频节拍"，不再有独立的保活路径。代价要记住：帧节拍被门禁挡住的平台（Windows 没有控件接货 /
  Android 窗口摘下）**画面和声音会一起停**。
- `RenderCmd` 这一族整个消失；只有 Android 留了 `CanvasCmd::{AttachSurface, DetachSurface}`
  （挂窗口 / 摘窗口，attach 之后立刻出一帧，不等下一个节拍）。
- `ErikaStatus` 多一个 `frame_rate`；`ErikaPlayer` 多 `set_frame_rate` / `frame_rate()` /
  `frame_counters()` / `video_size()`。

### 新增

- **输出帧率可选**：`FrameRate::{Auto, Fps30, Fps60}`，默认 `Auto`（跟容器声明的源帧率，容器没声明
  才退到 60Hz；纯音频退到 50ms）。句柄走 `ErikaPlayer::set_frame_rate`，props 路线走 `frame_rate`
  （跨到 TSX 时接受 `"auto" | 30 | 60`）。合成模式下**弹幕帧率 = 输出帧率** —— 要 60 的弹幕就选
  `Fps60`；"视频 24 + 弹幕 60"那是独立弹幕层的事。
- **帧计数器**：`ErikaPlayer::frame_counters() -> Option<FrameCounters>`，三平台都有。口径别弄混：
  `rendered` = 引擎出帧次数（≈ 节拍数，含被帧槽合并掉的）、`decoded` = 真的解出新内容的次数
  （≈ 源帧率）、`presented` = 真的上屏次数，`wasted()` = 白渲的量。**单调递增、不清零**，
  速率自己差分。
- **独立弹幕层**：`ErikaDanmakuSession::create()` + `danmaku_layer(player, session)`。复用 erika 的
  布局引擎、用 NSH Canvas 画，和视频的弹幕合成解耦（所以可以视频 24、弹幕 60，也省掉"为了弹幕
  把视频重复合成到 60"）。两条路**别同时开**：用独立层就 `danmaku().set_enabled(false)`。
- **Android 平台**（`src/android/`）：`SurfaceView` + `SurfaceHolder.Callback` → `ANativeWindow` →
  `ViewSource::attach_surface`；erika 自己建 Vulkan swapchain 直接画进窗口。`NativeWindow` 是显式
  引用计数（命令是异步的，发命令时要再 acquire 一份，否则 `surfaceDestroyed` 先到就是悬空指针）。
  `PlatformComponents` 在 Android 上来自 `nsh`（`nsh-platform-android`，crate 名就叫 `nsh`）。
- Android 上 `register()` 顺手把 panic 接到 logcat（tag `nsh`）：app 的 stderr 是 `/dev/null`，
  不接就只剩一句 "native component panicked"，既没有原因也没有位置。
- **打包依赖脚本** `scripts/prepare-android-deps.sh`：`libnsh.so` 有一条 `DT_NEEDED libc++_shared.so`，
  而它不是系统库、nsh 只把 `lib/<abi>/libnsh.so` 写进 APK —— 结果 `System.loadLibrary("nsh")` 在动态
  链接阶段就失败、App 无日志秒退。脚本从 NDK 取这颗 .so 包成一个 AAR（`nsh.json` 的
  `android.libraries` 声明它），`verify` 子命令用 `llvm-readelf` + APK 内容检查 `DT_NEEDED` 有没有人兑付。
  另外：demo 打包进 `libc++_shared.so` 后 `examples/nsh_erika_demo/.gitignore` 排掉 `vendor/`。
- **上游跟随 `main`**：liberika 从 tag `v0.3.8` 换成 `branch = "main"`（Android 的
  `PlatformSurface::Wgpu` / `resize_surface` / `PresenterStats` 的帧数还没发 tag），
  `[patch.crates-io]` 的 `wgpu-hal` 同步改 `main`。`Cargo.lock` 记的是真实 commit，所以跟上不漂；
  上游发包后换回 tag。

### 修复

- **变帧率时的错拍**：`Tick` 存的是"下一次该到点的**计划时刻**"（相位累加），不是"距上次干活多久"。
  所以 24fps 落在 60Hz 宿主上是 3:2 交替，而不是被循环网格向上取整成 20fps（曾经踩过：每帧固定
  停 3 个 vsync）；`set_every` 保留相位，切换档位时也不会"立刻挤出一帧"把相位锚到随机时刻
  （实测那种锚法会把 paint 从 60 打到 35 并持续好几秒）。
- **60Hz 输出 vs 60Hz 宿主的拍频**：`pump_frame` 用宿主上屏计数（`FrameSlot::painted`，`mark_taken`
  只在真的换了新帧时 +1，电平语义）做背压 + **相位伺服** —— 撞到"上一帧还在飞"就把下一拍推后
  3ms，但**照常发帧**。是修正而不是等待：纯等待会跟着宿主一起卡在"合成器慢一拍"的坏稳定点上，
  而且曾经真的死锁过（边沿上报 + 引擎停发 = 再也收不到回报）。
- 出帧尺寸加了**上限**（按比例整体收进 1920×1080，保住宽高比）：大窗口 / 4K 下把渲染结果铺进
  **线性** dma-buf 是整条链路里最贵的一段。

### 文档

- README 重写：三条要点改成"引擎自驱 / 输出帧率 / 三平台出帧路径"，补 Android 一节（打包前置、
  元素比例、无帧载荷）和 `frame_rate`；依赖示例跟上 nsh 0.8。
- `docs/api.md` / `docs/linux.md` / `docs/windows.md` 跟进推模型（删掉"宿主置要画面旗标 / 保活泵 /
  16ms 泵"那套说法）、补 `frame_rate` / `frame_counters` / 出帧尺寸上限 / Android 一列；
  `docs/linux.md` 的 `[patch.crates-io]` 示例从 `tag = "v0.3.7"` 改成 `branch = "main"`。
- 清掉 `Fps45` 的残留注释（枚举里只有 `Auto` / `Fps30` / `Fps60`，`45` 早就不在解析表里了）。
- demo 的控制条加了**输出帧率**按钮（`Auto → 30 → 60` 循环，`NSH_ERIKA_FRAME_RATE` 可指定初始档）
  和每秒一次的 `frame_counters()` 读数；独立弹幕层也接进了示例。

## [0.3.1] - 2026-12-01

**Linux 的引擎改成进程常驻，修掉反复进出播放页的资源泄漏。**

### 修复

- **反复进出播放页时每轮泄漏 3 个 `/dev/dri` fd + 4 个 radeonsi 驱动线程**（另有 ~7 MiB 匿名内存，
  这部分是 glibc arena 保留，有上限）。根因在 FFmpeg 的 VA-API → Vulkan 桥：
  `av_hwdevice_ctx_create(VAAPI)` 每次新建一个 VADisplay、`av_hwframe_ctx_create_derived`
  每次拉起一套 Mesa 着色器编译队列，销毁时都不回收。FFmpeg 9.1 与本仓库验证时的 master 均复现；
  纯 libva 直接调用（设备 / 上下文 / surface / dma-buf 导出）不泄漏，说明是 hwcontext 一侧的问题。
  修法是不跟上游捆绑：让"桥"只建一次，泄漏被压到"每次启动一次"。

### 新增

- `ErikaPlayer::new_static()`：**进程常驻**引擎的句柄（**无票**：组件只显示、不认领）。
  第二次起创建耗时 0 ms（只克隆句柄），每页模式建一次引擎约 40 ms（release）。

### 变更（行为）

- `ErikaPlayer::new()` 在 **Linux 上等同于 `new_static()`**：不再每页新建/销毁引擎，
  离开播放页只 `stop()` 播放。其它平台行为不变（每页一台、卸载即销毁）。
  这是刻意的保险，避免 Linux 调用方踩上面的泄漏；需要每页模式的场景请提 issue。
- `ERIKA_SESSION: LazyLock<ErikaSession>` → `RESIDENT_SESSION: LazyLock<Mutex<Option<ErikaSession>>>`：
  失败不再 panic，`new_static()` 返回 `Err` 且不缓存失败（下次调用会重试）。

### 文档

- `new()` / `new_static()` 说明两种生命周期与 Linux 的原因；README 增加「引擎生命周期」一节，
  并在「重点注意」里补上"常驻引擎不随句柄销毁"。

## [0.3.0] - 2026-11-20

**两条路线定稿 + 生命周期收成一条。** 画面从"只能拿句柄调方法"变成"一块带 props 的元素"，
同时把所有权的归属收成一条路：组件创建/认领引擎、组件销毁，页面拿到的句柄只有**使用权**。

对外的接口从此只有三样东西：**状态**（props）、**事件**（`on_*`）、**命令**（`command`）。

- **简化模式**（不要句柄）：`erika_video().src(uri).playing(true)` —— 引擎由组件建、由组件销毁；
  读靠 `on_progress` / `on_ended` / …，动作靠 `command`。
- **句柄模式**（要全能力）：`ErikaPlayer::new()` + `erika_video_for(player)` —— 句柄负责控制，
  组件负责认领和显示。

### 变更（破坏性）

- **所有权只剩一条路：守卫（`ErikaSession`）**。不可克隆、`Drop` 即"摘表 + 停引擎"。
  `ErikaPlayer::new()` 把守卫装进句柄里的一张**所有权票据**，组件挂载时认领；
  `ErikaPlayer::session()` 与 `ErikaPlayer::shutdown()` 删除（关机不再有第二个入口）。
  `ErikaVideoSource` → `ErikaSession`，并从**根**导出（`escape-hatch` 下）。
- **props 换代**（`ErikaVideo`）：
  - `paused: bool` → `playing: Option<bool>`：**不写 = 不干预**（不会自动播）；
  - `muted` / `volume` / `rate` 都变成 `Option`：不写 = 不干预，不再被默认值覆盖；
  - `src: Option<String>` → **`MediaSource`**（`MediaRequest` 的薄包装）：`.src(..)` 仍然接受
    `&str` / `String`，但这下能带上 HTTP 头（鉴权 / Cookie）和起始位置（续播）；
    空 uri = 没有媒体。包装是必须的 —— `JsValue` 是 nsh-core 的 trait、`MediaRequest` 是上游类型，
    孤儿规则不允许直接给它补 impl；
  - `player` → `bind_player`：它表达"把一台引擎交给画面"，不是控制项。
- **导出面重排**：两个构造器都在**根**上 —— `erika_video()`（简化）/ `erika_video_for(player)`
  （句柄，等价于 `.bind_player(..)`）；`ErikaVideo` / `ErikaVideoProps` / `ErikaVideoElement`
  也在根上。简化模式**独有的数据结构**收进 `nsh_erika::simple`（`MediaSource`、命令、组件事件），
  和句柄侧的类型分开；`events` 模块从此只有**句柄侧**事件（`ErikaEvent`）。
- **没有媒体时 `play` / `pause` / `seek` / `stop` 统一是安全的 no-op**（不报错）：
  没有片源只是"还没有东西可做"，不是失败。`status.error` 只留给真正的失败
  （`open` 失败、解码 / 音频错误、出帧路径不可用）。其中 `seek` 之前漏了这条 guard，
  会往 `status.error` 写一句 `no media is open`，还会覆盖掉真正的失败。
- **`ErikaPlayer::new()` 同步建引擎**（500ms 上限的握手），失败返回 `Err(String)`。

### 新增

- **组件事件 `VideoEvent`**（`nsh_erika::simple`）：`StateChange` / `Progress` / `Ended` /
  `Buffering` / `TracksChange` / `SelectionChange` / `Error`。每个变体一个监听方法
  （`.on_progress(...)` 等），全部可选。props 路线没有句柄，事件是它唯一的读出口；
  挂载时补发一次快照（两个 watch 通道都只报"订阅之后"的变化）。
- **纯命令口 `command` prop**（`nsh_erika::simple::{CommandRequest, VideoCommand}`）：
  `Stop` / `Seek` / `SelectAudio` / `SelectSubtitle` / 弹幕开关与增删轨。带自增 token，
  所以同样的动作也能重复触发。判据是"**有等价 prop 的不进命令**"：播放/暂停、音量、静音、
  倍速都仍由状态 prop 表达。
- **`MediaSource`**：`src` prop 的载荷，`From<&str>` / `From<String>` / `From<MediaRequest>`。
- **未绑定视图的检查**：组件自建引擎时，若注册表里还有从没被任何控件绑定过的会话，
  打一条 info —— 多半是 `ErikaPlayer::new()` 之后忘了 `.bind_player(handle)`。
- **`ErikaPlayer::open_if_changed`**：同一份请求（uri / 头 / 起始位置）打开过就跳过。

### 修复

- **`volume` 默认值把外部句柄页静音**：随 `Option` 化消失（不写 `volume` 就不发命令）。
- **挂载时重复 `open`**：以前 body 和 effect 各开一次 —— 解码器重建、
  换片路径还会清掉弹幕轨。现在只有 effect 的第一次运行负责打开。
- **设置类意图排在 `open` 之前**：避免首帧是满音量（声明式音量上一帧才生效）。
- 平台层 `source` 收到 `null` 时不再解绑+告警 —— 它现在表示"号还没到"。

### 待办（下一版）

- **意图重放**：`src` 晚到 / 换片之后要不要接着播（`playing` 是电平的，值没变就不会重发）。
- **`Play` / `Reload` 之类的"再来一次"动作**：`Ended` 之后引擎在 `Stopped`，当前命令表里没有
  能重新起播的项；`open` 失败后也没有重试入口。
- **创建期配置**（builder）：渲染后端、音频环、队列容量 —— 运行期改不了的那几项。
- **选轨搬成状态 prop**（`selected`）：它现在在命令里，因为还没有等价 prop。
- **章节事件 / 外挂字幕命令 / 弹幕样式**：还没做。

## [0.2.0] - 2026-11-18

首个**对外**发布。仓库内曾有一个内部 tag `v0.1.0`（未发布）；导出面在 0.2.0 大改，
所以对外从 0.2.0 起步 —— 下面「变更」一节对 0.1.0 是破坏性的。

### 新增

- **`escape-hatch` feature（默认关闭）**：打开才导出"绕开封装"的那批 API ——
  `video::*`（自写控件 / 出帧自检）、`ErikaPlayer::{video_source, call, call_with, raw}`、
  弹幕整包样式（`update_config` + `danmaku::DanmakuLayoutConfig`）。
  默认不导出不是"删了"，是"不推荐、不承诺"。
- **`ErikaEvent::Ended`**：转发上游 `PlayerEvent::Ended`（媒体自己放完了，不是 `stop()`），
  紧跟在 `StateChanged(Stopped)` 之后。连播 / 结算用它，别拿 `position ≈ duration` 去猜。
- **`ErikaEvent::Resync { missed }`**：`broadcast` 落后时明确说"你漏了几条"，
  不再静默折成一条笼统的事件（也修掉了把它当"引擎没了"的 bug，见下）。
- `tests/events.rs`：钉住两条契约 —— 上游离散事件会被转发（白名单不是死代码）、
  以及**事件不会写状态通道**。
- CI：加 feature 矩阵 —— `cargo check --all-targets` / `cargo test --lib` / `cargo doc`
  各跑「默认」与「`--features escape-hatch`」两遍，并把 `rustdoc::broken_intra_doc_links`
  提成 error（`cargo test --doc` 只跑 doctest，断链只出 warning，不会红）。

### 变更（破坏性）

- **导出面收窄**：根上 45 个名字 → 7 个（`ErikaPlayer` / `ErikaVideo` / `register` /
  `COMPONENT_NAME` / `PlatformComponents` / `MediaRequest` / `PlayerState`），其余按
  "屏幕上的关注点"进 `danmaku` / `subtitle` / `tracks` / `state` / `events` / `video` 模块。
  上游类型一律走 `nsh_erika::erika::…` 兜底（**别再自己依赖 liberika**，git rev 对不齐
  就是两个 crate、两套类型）。
- **删掉 `DanmakuSnapshot.config`**（上游 24 字段整包）：读整包改用
  `player.call_with(|p| p.danmaku_config().cloned())`，写入仍走 `update_config`（逃生舱）。
  顺带 `publish()` 在每条命令上少克隆一份整包。
- **事件通道改成"上游离散事件的转发"**：删掉笼统的 `ErikaEvent::Changed`。白名单是
  `StateChanged` / `Ended` / `Buffering` / `TracksChanged` / `TrackSelectionChanged` / `Error`
  （外加通道自己的 `Resync`）；`PositionChanged` 永不进入（500 条/秒，是采样量不是事实）。
- **状态通道退成"命令侧快照"**：只在命令路径上发布，上游自己改变状态（自然播完、上游报错）
  时不刷新 —— `is_playing` / `duration` / `selection` 要准请直读 `player.*()`。
- **失败只有一个出口**：`status.error` 与 `Error` 事件始终同时写、文案同一份。
- **音量统一到 `f32`**：`set_volume(f32)` / `volume() -> f32` / `ErikaStatus.volume: f32`。
  上游 presenter 对外是 `f64`（同时也是 Flutter 桥的边界类型），但**内部存的是 f32**
  （`set_volume` 落地时 `normalize_volume(volume as f32)`），真实精度就是 f32 —— 之前
  `set_volume(f64)` + `volume() -> f64` 两头都掩盖了这点（写侧静默截断、读侧伪造精度）。

### 修复

- **`Lagged` 不再被当成"引擎没了"**：以前 `recv()` 把 `Lagged` 和 `Closed` 一起映射成
  `None`，一次落后就会让订阅任务永久收摊、静默失去后续事件。现在 `Lagged` →
  `Resync { missed }`（跳过并告知），只有 `Closed` → `None`。

### 文档

- `docs/api.md`：新增「路径：从哪儿 import」和「逃生舱（`escape-hatch` feature）」两节；
  重写「读状态」（三条订阅通道 + 三条规矩）；修掉早已不存在的 API 名
  （`toggle` / `media_time` / `intent_state` / `playback`）。
- `README.md`：依赖 / 路径 / 逃生舱 / 校验命令对齐。
- `ErikaTracks::add_external_subtitle` 补顺序警告（见「已知限制」）。
- 示例应用改成**订阅驱动**（也是新 API 的参考写法）：进度走 `subscribe_progress`（10Hz），
  播放/暂停由事件 `StateChanged` 的 payload 驱动（**不持句柄**，否则它自己就成了"最后一个
  句柄"，页面退出时引擎不会退），音量 / 静音 / 错误走 `subscribe_status`。

### 已知限制

- **只上报，不降级**：出帧路径挂掉（导不出 dma-buf / 拿不到共享纹理）就 latch 一次写进
  `status.error`，之后不再重试。换实现 / 提示用户 / 整页替换都是调用方的事。
- **外挂字幕的直连写与 `open()` 有顺序竞态**：`open()` 之后**同一帧**调
  `tracks().add_external_subtitle()` 会撞上 open 的同步重建窗口（轻则字幕被丢，重则可阻塞到
  报 `playback worker stopped …`）。要么等 `StateChanged(Ready)`，要么
  `player.call(|p| { p.player().add_external_subtitle(uri); })` 排进队列。
- macOS / Android 未适配（`compile_error!` 挡住）；Windows 分支不在本仓 CI 上编译
  （self-hosted runner 是 Linux），只有 Linux 侧有回归。

## [0.1.0] - 2026-11-15（内部 tag，未对外发布）

首个可用版本：`erika.video` 控件、`ErikaPlayer` 句柄与状态/订阅的雏形、Linux（线性 dma-buf）
与 Windows（D3D11 共享纹理）两条出帧路径。导出面在 0.2.0 重排，故未单独发布。
