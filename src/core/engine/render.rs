//! `RenderCmd` + 出帧:出帧握手与"按需出帧"。
//!
//! `Wake` 是**唯一**的命令 —— 它也就是 `on_cmd` 的返回值那一半(`true` = 出帧)。
//!
//! 没人要画面时**不出帧,但仍然要泵**:`export_frame_dmabuf` / `render_tick` 本身就是
//! 音频泵,控件停止要帧(= 窗口最小化 / 被盖住 / GSK 把 tick 限频到 1–2Hz)之后如果完全
//! 不泵,音频环就会饿 —— 听感是"隔一会儿卡一下"。所以这条路径分两档:
//!
//! | 控件要帧 | 做什么 |
//! |---|---|
//! | 是 | [`export_frame_dmabuf`](erika::presenter::PresenterRuntime::export_frame_dmabuf)= 泵 + 出帧 |
//! | 否 | 每 [`KEEPALIVE_EVERY`](super::KEEPALIVE_EVERY) 调一次 `render_tick` = 只泵,不发帧 |
//!
//! ⚠️ 保活泵**不能**换成上游的 `PresenterRuntime::audio_only_tick()`:它会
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
//! 音频改由保活泵喂。**要不要换别的播放实现由调用者决定** —— 这个库只负责上报。
//!
//! 「要不要出帧 / 保活泵」这套策略是跨平台的，分平台的只有两件事：「怎么导出这一帧」，
//! 以及 Windows 上「没有宿主 tick 时谁来泵」（`FRAME_EVERY`，那条泵同时就是画面节奏）。

use std::sync::atomic::Ordering;

use actor_lite::ActorContext;

use super::ErikaEngine;
use crate::core::cmd::RenderCmd;

impl ErikaEngine {
    /// 出帧握手命令。返回值 = 本轮要不要出帧（`Wake` 恒为 `true`）。
    pub(super) fn on_render(&mut self, cmd: RenderCmd, _ctx: &ActorContext<Self>) -> bool {
        match cmd {
            RenderCmd::Wake => true,
        }
    }

    /// 出帧面：控件要帧就导出,不要就立刻返回。
    ///
    /// `want_frame` 是"这一轮之前有人要过帧"的旗标(`swap(false)` = 读并复位),所以一次
    /// 请求只会兑现一次出帧。`IDLE` 超时也会走到这里,那时旗标是 `false`,直接返回 ——
    /// **保活泵不在这里**,它由 `run` 循环每轮独立调用(`keepalive_pump`)。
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
        self.last_rendered = false;
        // **出帧节流**：没到点就先不渲，而且**不消费这次请求** ——
        // 顺序必须是 `due → swap → 渲 → mark`；反过来会"吃掉请求却没渲"，等价于丢一帧。
        //
        // 周期由主循环按**源的出帧节奏**维护（24fps 的片子 ≈39.6ms 一次），
        // 所以宿主可以每个 tick 都来要，渲不渲由这里说了算。
        if !self.frame_tick.due() {
            return None;
        }
        // 取一次请求快照：swap(false) = 读并复位，否则引擎会一直以为"被需要"
        if !self.request.want_frame.swap(false, Ordering::AcqRel) {
            return None;
        }
        // 已知本机出不了帧：别再调导出（它只会再失败一次）。音频由 `keepalive_pump` 管。
        if self.video_unavailable {
            return None;
        }
        let (width, height, scale) = {
            let request = *self.request.frame();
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
        // 这一拍到此为止：不管渲出没有（暂停 / 还没新帧），都按周期推进，
        // 否则调用方每个 tick 都来要时，这里会每轮试一次。
        self.frame_tick.mark();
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
                //重置音频泵的计时
                self.keepalive.mark();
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
                    self.keepalive_failed = false;
                    self.keepalive.mark();
                    self.publish_win_frame();
                    None
                }
                // 单帧失败不算"本机没有出帧路径"（可能是瞬时错误），记一次边沿日志。
                Err(e) => {
                    if !self.keepalive_failed {
                        self.keepalive_failed = true;
                        log::warn!("erika.video: render_tick 失败: {e}");
                    }
                    None
                }
            }
        }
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
        self.last_rendered = true;
    }

    /// 保活泵：**只**喂音频 / 推进时钟 / 推进解码,不取帧、不建纹理。
    ///
    /// 只在播放中做 —— 暂停时 `render_tick` 泵不出任何音频,白花合成的时间。
    pub(super) fn keepalive_pump(&mut self) {
        if !self.keepalive.due() {
            return;
        } // 纯算术
        if !self.presenter.player().has_open_media() {
            return;
        } // 到期才加锁
        if !self.presenter.is_playing() {
            return;
        }
        self.keepalive.mark();
        let time = self.presenter.media_time().as_secs_f64();
        match self.presenter.render_tick(time) {
            // 边沿标记：失败记一次，成功后复位，下次再坏才会再报。
            Ok(_) => {
                self.keepalive_failed = false;
                // Windows：这条泵也会产出新画面（没有人 tick 要帧的时代替了控件那条），
                // 所以发布 + 叫醒宿主要在这里做，否则画面又只能等下一次交互才动。
                #[cfg(target_os = "windows")]
                self.publish_win_frame();
            }
            Err(e) => {
                if !self.keepalive_failed {
                    self.keepalive_failed = true;
                    log::warn!("nsh-erika: keepalive pump: {e}");
                }
            }
        }
    }
}
