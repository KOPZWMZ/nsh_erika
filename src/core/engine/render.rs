//! `RenderCmd` + 出帧:出帧握手与"按需出帧"。
//!
//! `Wake` 是**唯一**的命令 —— 它也就是 `on_cmd` 的返回值那一半(`true` = 出帧)。
//!
//! 没人要画面时**不出帧,但音频仍要泵**:`export_frame_dmabuf` / `render_tick` 本身就是
//! 音频泵,控件停止要帧(= 窗口最小化 / 被盖住 / GSK 把 tick 限频到 1–2Hz)之后如果完全
//! 不泵,音频环就会饿 —— 听感是"隔一会儿卡一下"。所以音频有两个触发点:
//!
//! - **渲染成功**:音频节拍从这一刻重排(`Schedule::audio_refilled`);
//! - **连续 60ms 没有渲染**:音频节拍到点,调一次 `render_tick` 只泵不发帧。
//!
//! ⚠️ 音频泵**不能**换成上游的 `PresenterRuntime::audio_only_tick()`:它会
//! `set_video_decode_suspended(true)`,而恢复时 `set_video_decode_suspended(false)` 是
//! **一次真 seek**(退关键帧 + preroll + flush 音频环,实测 200–300ms、丢几十帧)。
//! 窗口可见性抖动时它和"要不要出帧"互相触发,就是连续爆音(见 dev_doc §7)。
//!
//! **每个平台一条路**，都不经过 CPU 回读（见 dev_doc §8）：
//!
//! - Linux：`export_frame_dmabuf` 导出线性 dma-buf → 控件用 `GdkDmabufTexture` 导入，
//!   我们这边一个 Vulkan 设备都不用建；
//! - Windows：`ensure_win_surface` 先挂一块出图面 → `render_tick` 渲染并发布 `MISC_SHARED`
//!   快照 → `publish_win_frame` 把快照引用交给帧槽（见 dev_doc §5.7.1）。
//!
//! 失败时把文案写进状态（`ErikaStatus::error`）并**之后不再尝试**；上一张继续显示，
//! 音频改由音频泵喂。**要不要换别的播放实现由调用者决定** —— 这个库只负责上报。
//!
//! 「要不要出帧 / 音频泵」这套策略是跨平台的，分平台的只有两件事：「怎么导出这一帧」，
//! 以及「**谁让这一次渲发生**」（Linux：宿主 tick 要帧；Windows / Android：引擎自己的节拍）。

// `want_frame` 只剩 Linux 用（Windows / Android 的门禁是别的信号，见 `pump_frame`）。
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;

use actor_lite::ActorContext;

use super::ErikaEngine;
use crate::core::cmd::RenderCmd;

impl ErikaEngine {
    /// 出帧握手命令。
    ///
    /// `Wake`（Linux / Windows）：宿主想要一帧，返回 `true`。
    /// Android 的两条是"挂上 / 摘下窗口"，其中 attach 之后**立刻渲一帧**（不等下一个节拍）。
    // Linux / Windows 用不到 `ctx`（那边没有"挂窗口"这种会失败的命令），Android 用得到。
    #[cfg_attr(not(target_os = "android"), allow(unused_variables))]
    pub(super) fn on_render(&mut self, cmd: RenderCmd, ctx: &ActorContext<Self>) -> bool {
        match cmd {
            RenderCmd::Wake => true,
            #[cfg(target_os = "android")]
            RenderCmd::AttachSurface {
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
            #[cfg(target_os = "android")]
            RenderCmd::DetachSurface => {
                self.detach_android_surface();
                false
            }
        }
    }

    /// 出帧面：控件要帧就导出,不要就立刻返回。
    ///
    /// `want_frame` 是"这一轮之前有人要过帧"的旗标(`swap(false)` = 读并复位),所以一次
    /// 请求只会兑现一次出帧。超时醒来时旗标是 `false`,直接返回 ——
    /// **音频泵不在这里**,它由 `run` 循环按音频节拍独立调用(`pump_audio`)。
    ///
    /// 返回 `Some(文案)` = 这一帧发现**本机出不了帧**，由 `run` 写进状态让应用看到。
    /// 估计**源的出帧间隔**，写进帧槽给控件用（控件按它拉帧）。
    ///
    /// 做法：固定 500ms 窗口上算 `Δ解码帧数 / Δt`。使用**解码器**的计数
    /// （`decoded_video_frames`），它按源的节奏增长，与宿主拉多快无关。
    ///
    /// 为什么不能用"两次观测之间的增量除以帧数"：观测时刻由拉取节奏决定，
    /// 拉慢时一次观测跨过 1 帧但已过去 50ms ⇒ 算出"每帧 50ms" ⇒ 越推越慢，
    /// 最终自锁在 20fps（实测）。窗口法把采样时刻的影响压到 ±1 帧/500ms ≈ 8%。
    fn update_source_frame_interval(&mut self) {
        const WINDOW: std::time::Duration = std::time::Duration::from_millis(500);
        let decoded = self.presenter.stats().decoded_video_frames;
        let now = std::time::Instant::now();
        let Some((started, frames_at_start)) = self.source_window else {
            self.source_window = Some((now, decoded));
            return;
        };
        let elapsed = now.saturating_duration_since(started);
        if elapsed < WINDOW {
            return;
        }
        let frames = decoded.saturating_sub(frames_at_start);
        self.source_window = Some((now, decoded));
        if frames == 0 {
            return;
        }
        let per_frame = elapsed.as_micros() as u64 / frames;
        if !(5_000..=100_000).contains(&per_frame) {
            return;
        }
        let previous = self.frames.source_frame_micros();
        let blended = if previous == 0 {
            per_frame
        } else {
            (previous * 3 + per_frame) / 4
        };
        self.frames.set_source_frame_micros(blended);
        // 诊断：`NSH_ERIKA_TRACE=1` 时把估出来的速率打出来，方便和 `frames` 对照。
        if crate::core::trace::enabled() {
            log::info!(
                "erika.video: 源出帧 ≈{:.1}fps（{per_frame}µs/帧，窗口 {} 帧/{:.0}ms）",
                1_000_000.0 / blended as f64,
                frames,
                elapsed.as_secs_f64() * 1000.0,
            );
        }
    }

    pub(super) fn pump_frame(&mut self) -> Option<String> {
        // 门禁 = 「现在有没有人能接这一帧」。三个平台三个事实，语义是同一个：
        //
        // - Linux：宿主 tick（GTK frame clock）刚敲过门 —— `swap(false)` 顺便复位，所以
        //   一次请求只兑现一次出帧。**这是唯一还在"拉取"的平台**。
        // - Windows：有控件挂着并注册了 waker（推模型：引擎自己决定何时渲，宿主只负责
        //   接货 + 呈现）。它是**电平**信号，不会因为某一帧没画而掉成 false。
        // - Android：画布（窗口）挂着 —— erika 直接往 `ANativeWindow` 上画。
        //
        // 注意「节奏」不在这里：三个平台一样，都由 `schedule.frame_due()` 决定（见 `run`）。
        #[cfg(target_os = "linux")]
        if !self.request.want_frame.swap(false, Ordering::AcqRel) {
            return None;
        }
        #[cfg(target_os = "windows")]
        if !self.frames.has_waker() {
            return None;
        }
        #[cfg(target_os = "android")]
        if self.surface_metrics.is_none() {
            return None;
        }
        self.render_now()
    }
    pub(super) fn refresh_frame(&mut self, ctx: &ActorContext<Self>) {
        if let Some(reason) = self.render_now() {
            self.fail(ctx, reason);
        }
    }
    pub(crate) fn render_now(&mut self) -> Option<String> {
        self.last_rendered = false;
        // 已知本机出不了帧：别再调导出（它只会再失败一次）。音频由 60ms 音频节拍管。
        if self.video_unavailable {
            return None;
        }
        // Android 不用这两个值（窗口尺寸在 attach 时已经交给 erika），cfg 掉免得 unused。
        #[cfg(not(target_os = "android"))]
        let (width, height, scale) = {
            let request = *self.request.frame();
            if request.export.0 == 0 || request.export.1 == 0 {
                return None;
            }
            (request.export.0, request.export.1, request.scale)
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
        // 诊断：各阶段耗时，实现在 `trace.rs`（`NSH_ERIKA_TRACE=1` 才动）。
        // ⚠️ TEMP-PROBE 2026-12-02 卡顿调查：临时诊断，收尾时删除（见 dev_doc/frame-pacing.md）
        if let Some(probe) = self.timings_probe.as_mut() {
            probe.tick(&self.presenter);
        };
        #[cfg(target_os = "linux")]
        match result {
            Ok(Some(frame)) => {
                use crate::core::source::FrameImage;
                use std::sync::Arc;
                // 顺手更新"源出帧间隔"：解码器出了多少帧 / 用了多久，与拉取频率无关。
                // 引擎据此决定出帧周期（见 `core/engine.rs::interval_for_source`）。
                self.update_source_frame_interval();
                self.frames.publish(Arc::new(FrameImage::Dmabuf(frame)));
                self.last_rendered = true;
                self.schedule.audio_refilled();
                None
            }
            Ok(None) => None, // 暂停/无新帧：保留上一张
            // 没有兜底路径（见 dev_doc §8）：记下来，之后不再尝试导出，
            // 由调用者决定怎么办（这个库只上报）。
            Err(e) => self.latch_video_unavailable(format!("dma-buf 导出失败: {e}")),
        }
        // Windows：没有 `export_frame_dmabuf` 那种"交出一帧"的接口（d3d11 不实现
        // `export_frame_texture`），走 erika 给 Flutter 准备的那条出口：attach 一次
        // surface → 每轮 `render_tick` 让 erika 渲染并发布一张 `MISC_SHARED` 快照 →
        // 把快照的引用包成 `FrameImage::SharedTexture`。见 dev_doc §5.7.1。
        #[cfg(target_os = "windows")]
        {
            if let Some(reason) = self.ensure_win_surface(width, height, scale) {
                return self.latch_video_unavailable(reason);
            }
            let time = self.presenter.media_time().as_secs_f64();
            match self.presenter.render_tick(time) {
                Ok(_) => {
                    self.pump_failed = false;
                    self.publish_win_frame();
                    self.schedule.audio_refilled();
                    None
                }
                // 单帧失败不算"本机没有出帧路径"（可能是瞬时错误），记一次边沿日志。
                Err(e) => {
                    if !self.pump_failed {
                        self.pump_failed = true;
                        log::warn!("erika.video: render_tick 失败: {e}");
                    }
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
                Ok(_) => {
                    self.pump_failed = false;
                    // `Auto` 帧率靠它估源的出帧间隔（和 Linux 的出帧分支同一件事）。
                    self.update_source_frame_interval();
                    self.last_rendered = true;
                    self.schedule.audio_refilled();
                    None
                }
                // 单帧失败**不算**"本机没有出帧路径"：窗口刚换、swapchain 正在重建、
                // 甚至 `surfaceDestroyed` 比 detach 命令先到，都会让某一帧失败。
                // 和 Windows 一样按瞬时错误处理，只记一次边沿日志。
                Err(e) => {
                    if !self.pump_failed {
                        self.pump_failed = true;
                        log::warn!("erika.video: Android render_tick 失败: {e}");
                    }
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
    /// 之后 `pump_frame` 直接返回（`surface_metrics` 是 `None`），而 `pump_audio` 照旧
    /// 每 60ms 调一次 `render_tick` —— 上游在没有 surface 时只跳过绘制（`warp`/present
    /// 那一步返回 `Ok(false)`），音频和时钟继续走，所以副作用就是"后台继续放声音"。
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
        use crate::windows::frames::SharedTexture;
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
        self.last_rendered = true;
    }

    /// 音频泵：**只**喂音频 / 推进时钟 / 推进解码,不取帧、不建纹理。
    ///
    /// 只在播放中做 —— 暂停时 `render_tick` 泵不出任何音频,白花合成的时间。
    /// 正常出帧时这一步由渲染顺带完成;这条只在**连续 60ms 没有渲染**时兜底
    /// （窗口隐藏 / 被限频 / 没有视频轨）。
    pub(super) fn pump_audio(&mut self) {
        let time = self.presenter.media_time().as_secs_f64();
        match self.presenter.render_tick(time) {
            // 边沿标记：失败记一次，成功后复位，下次再坏才会再报。
            Ok(_) => {
                self.pump_failed = false;
                // Windows：这条泵也会产出新画面（没有人 tick 要帧的时代替了控件那条），
                // 所以发布 + 叫醒宿主要在这里做，否则画面又只能等下一次交互才动。
                #[cfg(target_os = "windows")]
                self.publish_win_frame();
            }
            Err(e) => {
                if !self.pump_failed {
                    self.pump_failed = true;
                    log::warn!("nsh-erika: audio pump: {e}");
                }
            }
        }
    }
}
