//! 出帧:节拍在引擎里,门禁看"有没有人接"。
//!
//! 三个平台**同一条路**:`schedule.frame_due()` 到点 → 过门禁 → 渲一帧 → 发布进帧槽。
//! 分平台的只有两件事:
//!
//! | | 怎么导出这一帧 | 门禁 |
//! |---|---|---|
//! | Linux | `export_frame_dmabuf`(线性 dma-buf) | 无 —— 总是渲 |
//! | Windows | `ensure_win_surface` + `render_tick`(`MISC_SHARED` 快照) | 有控件接货(`has_waker`) |
//! | Android | `render_tick` 直画 `ANativeWindow` | 窗口挂着(`surface_metrics`) |
//!
//! **没有人"要帧"**:宿主(GTK tick / NSH 的 `draw`)只是**呈现时机** —— 它们从帧槽里取
//! 最新的一帧,不参与决定"要不要渲"。节拍永远由 `schedule` 按 `FrameRate` 决定
//! (跟源时用容器声明的帧率,或固定 30/60)。
//!
//! 顺带:`export_frame_dmabuf` / `render_tick` 同时也是**音频消费泵**,所以"帧节拍"
//! 就是"音频节拍" —— 没有独立的音频节拍了。
//!
//! ⚠️ 但**别**换成上游的 `PresenterRuntime::audio_only_tick()`:它会
//! `set_video_decode_suspended(true)`,而恢复时 `set_video_decode_suspended(false)` 是
//! **一次真 seek**(退关键帧 + preroll + flush 音频环,实测 200–300ms、丢几十帧)。
//! 窗口可见性抖动时它和"要不要出帧"互相触发,就是连续爆音。
//!
//! 失败时把文案写进状态（`ErikaStatus::error`）并**之后不再尝试**（`video_unavailable`），
//! 上一张继续显示。**要不要换别的播放实现由调用者决定** —— 这个库只负责上报。

use actor_lite::ActorContext;

use super::ErikaEngine;
#[cfg(target_os = "android")]
use crate::core::cmd::CanvasCmd;

impl ErikaEngine {
    /// 画布挂载命令（**只有 Android 有**）。
    ///
    /// 那边宿主给的不是"要帧"而是一块窗口，所以命令面是"挂上 / 摘下"，
    /// 其中 attach 之后**立刻渲一帧**（不等下一个节拍）。
    #[cfg(target_os = "android")]
    pub(super) fn on_render(&mut self, cmd: CanvasCmd, ctx: &ActorContext<Self>) -> bool {
        match cmd {
            CanvasCmd::AttachSurface {
                window,
                size,
                scale,
            } => {
                match self.attach_android_surface(window, size, scale) {
                    // 第一次挂上就出一帧：不要等 `schedule.frame_due()`（最坏 42ms 黑屏）。
                    Ok(()) => {
                        if let Some(reason) = self.pump_frame() {
                            self.fail(ctx, reason);
                        }
                    }
                    // 挂不上 = 本机没有出帧路径（和 Windows 的 `ensure_win_surface` 同级）。
                    Err(reason) => {
                        if let Some(message) = self.latch_video_unavailable(reason) {
                            self.fail(ctx, message);
                        }
                    }
                }
                true
            }
            CanvasCmd::DetachSurface => {
                self.detach_android_surface();
                false
            }
            // 一格 vsync：**什么都不做**就是全部语义。它只是把 `run` 从 sleep 里叫醒，
            // 醒来之后那套 `frame_due() → pump_frame()` 照旧。真正的活一点没搬。
            CanvasCmd::Vsync => true,
        }
    }

    /// 出帧一次（由 `run` 的帧节拍调用）。
    ///
    /// # 这是一台「相位伺服」，不是「等待」
    ///
    /// `FrameSlots::painted` 只在**宿主真的把新帧换到屏幕上**时才 +1（控件 tick / `draw` 里
    /// 调 `mark_taken`）。所以 `painted == painted_at_publish` 的含义是
    /// **上一帧还在飞、宿主还没接住**。
    ///
    /// 撞到这个状态时这里**不等待、也不跳过**，而是：
    ///
    /// 1. `frame_backoff()` 把下一拍往后推一点点（`NUDGE`）；
    /// 2. **照常** `frame_advance()` + `render_now()`，也就是照常发一帧。
    ///
    /// 每命中一次就把相位往后挪 `NUDGE`，几拍之后发布时刻自然滑到「紧跟宿主取帧之后」，
    /// 于是呈现和 vsync 对齐，不再拍频。这是把一个"跟两个等周期时钟较劲"的问题
    /// 变成一个闭环控制问题 —— 有偏差就修，而不是靠算得准。
    ///
    /// ⚠️ 千万别把它"优化"成 `return None` 等取走：
    ///
    /// - 会**失去修正能力**：纯等待只是跟随宿主的节奏，一旦宿主落进"合成器慢一拍"的
    ///   坏稳定点，引擎会跟着一起卡住（实测切帧率后永久不回，只有 seek 偶尔能碰回来）；
    /// - 曾经真的**死锁**过：那时 `mark_taken` 的上报是边沿触发的（只有代数变化才报），
    ///   引擎一停发就再也收不到回报。现在改成按"真的换了新帧"计数（电平上报已废弃），
    ///   但"照常发布"依然是不死锁的最后一道保险。
    ///
    /// 实测数据与判据见 `dev_doc/frame-pacing.md`。
    pub(super) fn pump_frame(&mut self) -> Option<String> {
        if !self.can_show() {
            // 没人能接这一帧（藏起来 / 控件没了 / Android 窗口摘了）：
            // 帧节拍同时也是**音频泵**，所以这里不能直接 return，要泵一次音频再退。
            let time = self.presenter.media_time().as_secs_f64();
            if let Err(e) = self.presenter.render_tick(time) {
                log::warn!("erika.video: 后台 render_tick 失败: {e}"); // 或做成边沿日志
            }
            self.schedule.frame_hold_audio();
            return None;
        }
        let now_painted = self.frames.painted();
        if now_painted == self.painted_at_publish {
            self.schedule.frame_backoff();
        }
        self.schedule.frame_advance();
        let out = self.render_now();
        self.painted_at_publish = now_painted;
        out
    }
    pub(super) fn refresh_frame(&mut self, ctx: &ActorContext<Self>) {
        if let Some(reason) = self.render_now() {
            self.fail(ctx, reason);
        }
    }
    pub(crate) fn render_now(&mut self) -> Option<String> {
        // Android 不用这两个值（窗口尺寸在 attach 时已经交给 erika），cfg 掉免得 unused。
        #[cfg(not(target_os = "android"))]
        let (width, height, scale) = {
            if !self.canvas.has_size() {
                return None;
            }
            let canvas_size = *self.canvas.size();
            (
                canvas_size.export.0,
                canvas_size.export.1,
                canvas_size.scale,
            )
        };

        // Linux：导出这一帧（线性 dma-buf → `FrameImage::Dmabuf`）。Windows 的分支在下面。
        //
        // ⏱ 这一步是整个链路里**唯一没被计时**的一段：把渲染结果铺进一块**线性**
        // dma-buf（GPU 要去平铺/搬运），代价随像素数走。怀疑卡顿就在这里，所以记下来。
        #[cfg(target_os = "linux")]
        let export_started = std::time::Instant::now();
        #[cfg(target_os = "linux")]
        let result = self.presenter.export_frame_dmabuf(width, height, scale);
        #[cfg(target_os = "linux")]
        {
            let micros = export_started.elapsed().as_micros() as u64;
            // ⚠️ TEMP-PROBE 2026-12-02 卡顿调查：临时诊断，收尾时删除（见 dev_doc/frame-pacing.md）
            crate::core::timings::record_export(micros);
        }
        #[cfg(target_os = "linux")]
        match result {
            Ok(Some(frame)) => {
                use crate::core::source::FrameImage;
                use std::sync::Arc;
                self.frames.publish(Arc::new(FrameImage::Dmabuf(frame)));
                let stats = self.presenter.stats();
                self.frames
                    .set_counters(stats.decoded_video_frames, stats.rendered_video_frames);
                None
            }
            Ok(None) => None, // 暂停/无新帧：保留上一张
            // 没有兜底路径：记下来，之后不再尝试导出，
            // 由调用者决定怎么办（这个库只上报）。
            Err(e) => self.latch_video_unavailable(format!("dma-buf 导出失败: {e}")),
        }
        // Windows：没有 `export_frame_dmabuf` 那种"交出一帧"的接口（d3d11 不实现
        // `export_frame_texture`），走 erika 给 Flutter 准备的那条出口：attach 一次
        // surface → 每轮 `render_tick` 让 erika 渲染并发布一张 `MISC_SHARED` 快照 →
        // 把快照的引用包成 `FrameImage::SharedTexture`（上游 d3d11 没有通用导出接口）。
        #[cfg(target_os = "windows")]
        {
            if let Some(reason) = self.ensure_win_surface(width, height, scale) {
                return self.latch_video_unavailable(reason);
            }
            let time = self.presenter.media_time().as_secs_f64();
            match self.presenter.render_tick(time) {
                Ok(stats) => {
                    self.publish_win_frame();
                    self.frames
                        .set_counters(stats.decoded_video_frames, stats.rendered_video_frames);
                    None
                }
                // 单帧失败不算"本机没有出帧路径"（可能是瞬时错误），记一次边沿日志。
                Err(e) => {
                    log::warn!("erika.video: render_tick 失败: {e}");

                    None
                }
            }
        }
        // Android：erika 自己建 swapchain、直接提交到 `ANativeWindow` ——
        // 既不跟我们"交出一帧"，也不经过帧槽。所以这里**只有一个调用**：
        // 让它把该画的东西画进窗口（顺带泵音频、推进解码）。
        #[cfg(target_os = "android")]
        {
            let time = self.presenter.media_time().as_secs_f64();
            match self.presenter.render_tick(time) {
                Ok(stats) => {
                    self.frames
                        .set_counters(stats.decoded_video_frames, stats.rendered_video_frames);
                    // 没有宿主取帧这一步：上游每提交一帧就等于上屏一次
                    self.frames.mirror_presented(stats.rendered_video_frames);
                    None
                }
                // 单帧失败**不算**"本机没有出帧路径"：窗口刚换、swapchain 正在重建、
                // 甚至 `surfaceDestroyed` 比 detach 命令先到，都会让某一帧失败。
                // 和 Windows 一样按瞬时错误处理，只记一次边沿日志。
                Err(e) => {
                    log::warn!("erika.video: Android render_tick 失败: {e}");

                    None
                }
            }
        }
    }
    /// Android：把窗口挂到 presenter 上。
    ///
    /// 三件事要一起做对：
    ///
    /// 1. **同一个窗口 + 同一个尺寸** → `resize_surface`（只重建 targets，不换 surface）；
    /// 2. **换了窗口** → 重新 `attach_surface`（erika 会接管新的窗口，旧的它自己还）；
    /// 3. **移交进来的那份引用** → 处理完就放掉（`NativeWindow` 的 `Drop`）。
    ///    erika 在 `attach_surface` 内部自己 acquire 了它需要的那几份，
    ///    所以这里释放不会让它拿到悬空窗口。
    #[cfg(target_os = "android")]
    fn attach_android_surface(
        &mut self,
        window: crate::android::frames::NativeWindow,
        size: (u32, u32),
        scale: f64,
    ) -> Result<(), String> {
        let width = size.0.max(1);
        let height = size.1.max(1);
        let addr = window.addr();
        let same = self.attached_window == Some(addr);
        let result = if same && self.surface_metrics.is_some() {
            self.presenter.resize_surface(width, height, scale)
        } else {
            // `raw_display` 传 0：Android 用内置的 `AndroidDisplayHandle`（见上游
            // `renderer/wgpu.rs` 的 `WgpuSurfaceKind::AndroidNativeWindow` 分支）。
            let handle = erika::WgpuSurfaceHandle::new(
                erika::WgpuSurfaceKind::AndroidNativeWindow,
                window.raw() as u64,
                0,
                width,
                height,
                scale,
            );
            self.presenter
                .attach_surface(erika::PlatformSurface::Wgpu(handle))
        };
        // 移交的那份引用到此为止（成功失败都要还）。
        drop(window);
        match result {
            Ok(()) => {
                self.attached_window = Some(addr);
                self.surface_metrics = Some((width, height, scale));
                log::info!(
                    "erika.video: Android 出图面 {width}x{height} scale={scale}（{}）",
                    if same { "resize" } else { "attach" }
                );
                Ok(())
            }
            Err(e) => {
                self.attached_window = None;
                self.surface_metrics = None;
                Err(format!("Android 出图面挂不上: {e}"))
            }
        }
    }

    /// Android：把窗口摘下来（`surfaceDestroyed` / 控件卸载）。
    ///
    /// 之后 `pump_frame` 直接返回（`surface_metrics` 是 `None`），于是**帧节拍也停了** ——
    /// 连同它顺带泵的音频一起停。要"切后台继续放声音"就得给 else 分支补一句
    /// `render_tick`（上游在没有 surface 时只跳过绘制，音频和时钟照走）。
    #[cfg(target_os = "android")]
    fn detach_android_surface(&mut self) {
        if self.attached_window.is_none() {
            return;
        }
        match self.presenter.detach_surface() {
            Ok(()) => log::info!("erika.video: Android 出图面已摘"),
            Err(e) => log::warn!("erika.video: Android detach_surface 失败: {e}"),
        }
        self.attached_window = None;
        self.surface_metrics = None;
    }

    /// Windows：保证 presenter 上挂着一个和当前画布一致的 `FlutterTexture` surface。
    ///
    /// 首次 attach；之后尺寸/DPI 变了只 `resize_surface`（重建 targets，不换 surface）。
    /// 返回 `Some(文案)` = 这台机器挂不上出图面（写进 `status.error`，由调用者决定怎么办）。
    #[cfg(target_os = "windows")]
    fn ensure_win_surface(&mut self, width: u32, height: u32, scale: f64) -> Option<String> {
        let want = (width.max(1), height.max(1), scale);
        if self.surface_metrics == Some(want) {
            return None;
        }
        let attached = self.surface_metrics.is_some();
        let result = if attached {
            self.presenter.resize_surface(want.0, want.1, want.2)
        } else {
            // `texture_id` 只是标识：erika 不建真 Flutter 纹理，快照由渲染器自己建
            // （d3d11.rs::create_flutter_texture_target，`D3D11_RESOURCE_MISC_SHARED`）。
            self.presenter
                .attach_surface(erika::PlatformSurface::FlutterTexture(
                    erika::FlutterTextureHandle::new(
                        erika::FlutterTextureKind::WindowsTextureRegistrar,
                        0,
                        want.0,
                        want.1,
                        want.2,
                    ),
                ))
        };
        match result {
            Ok(()) => {
                log::info!(
                    "erika.video: {} 出图面 {}x{} scale={scale}",
                    if attached { "resize" } else { "attach" },
                    want.0,
                    want.1
                );
                self.surface_metrics = Some(want);
                None
            }
            Err(e) => Some(format!("Windows 出图面挂不上: {e}")),
        }
    }

    /// Windows：把 erika 最新快照的引用交给帧槽。
    ///
    /// 指针没变 = 这一轮没有新画面（暂停 / 场景没变化时 erika 会跳过 publish），
    /// 那就只把这一轮多拿的那次引用丢掉，不重复发布。
    #[cfg(target_os = "windows")]
    fn publish_win_frame(&mut self) {
        use crate::core::source::FrameImage;
        use crate::windows::frame::SharedTexture;
        use std::sync::Arc;

        // SAFETY 之外的一层约定：上游 `into_raw()` 已经 AddRef，拿到的引用归我们。
        let Some(raw) = self.presenter.windows_flutter_texture_iunknown() else {
            return;
        };
        let frame = unsafe { SharedTexture::from_owned_raw(raw) };
        let same = self
            .frames
            .current()
            .1
            .as_deref()
            .and_then(FrameImage::as_shared_texture)
            .is_some_and(|head| head.raw() == raw);
        if same {
            return;
        }
        self.frames
            .publish(Arc::new(FrameImage::SharedTexture(frame)));
    }
}
