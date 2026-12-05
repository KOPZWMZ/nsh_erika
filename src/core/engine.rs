//! 内核:引擎线程 + `PresenterRuntime` 的**唯一 owner**。
//!
//! 按命令家族分文件(为什么要分族见 `src/cmd.rs`):
//!
//! | 文件 | 负责 |
//! |---|---|
//! | `engine.rs` | `ErikaEngine` 的字段 / `run` 循环 / `on_cmd` 分派 / 状态发布 |
//! | `playback.rs` | `open` / `stop` / `play` / `pause` / `seek` |
//! | `settings.rs` | 音量 / 倍速 / 音轨 / 字幕轨 |
//! | `danmaku.rs` | 弹幕开关 / 加轨 / 样式读改写 / 清空 |
//! | `render.rs` | 出帧握手(`Wake`)+ 出帧 / 没人要帧时的保活泵 |
//!
//! 同一个 `impl ErikaEngine` 拆在多个文件里(Rust 允许,只要模块路径一致):
//! **字段只有这一处声明**,子模块是 `engine` 的后代,按模块可见性可以直接读写。

use std::sync::Arc;
use std::time::Duration;

use crate::core::cmd::ErikaCmd;
use crate::core::listener::ErikaEvent;
use crate::core::player::{
    DanmakuDensity, DanmakuFilter, DanmakuPaint, DanmakuPlacement, DanmakuText, SubtitleSnapshot,
};
use crate::core::schedule::{FrameRate, Schedule, frame_interval};
use crate::core::source::{FrameSlot, Request};
use crate::danmaku::DanmakuSnapshot;
use crate::state::{ErikaProgress, ErikaStatus};

use actor_lite::{ActorContext, ActorCore, CmdWait, ThreadActor};
use crossbeam_channel::Receiver;

use erika::presenter::{PresenterConfig, PresenterRuntime};
use erika::{Player, PlayerConfig, PlayerEvent, RendererBackendPreference};
mod danmaku;
mod playback;
mod render;
mod settings;
mod subtitle;

pub(crate) struct ErikaEngine {
    /// 唯一 owner。!Send，所以整个 struct 只能活在 actor 线程里。
    presenter: PresenterRuntime,

    /// 帧邮箱（和句柄共享）：导出成功后写进去，渲染层每帧来拉
    frames: Arc<FrameSlot>,
    /// 渲染握手（和句柄共享）：要不要帧 / 画布尺寸 / DPI
    request: Arc<Request>,
    /// 最近一次错误：**只有 [`fail`](Self::fail) 写**
    error: Option<String>,
    /// erika 的事件流。播放中 `PositionChanged` 每 2ms 一条,所以每轮排空：
    /// 白名单里的离散事实（状态 / 缓冲 / 轨道 / 选轨 / 错误）翻译成事件转发，
    /// 其余（含 `PositionChanged`）直接丢。
    player_events: Receiver<PlayerEvent>,
    /// 上一轮是否真的出了帧(只给 `NSH_ERIKA_TRACE` 探针看,不参与逻辑)
    last_rendered: bool,
    /// 上一次真正发出去的进度快照。`update_progress` 和 `update_state` 一样是
    /// `send_replace`(**无条件通知**),所以这里得自己判等,否则每条命令都白唤醒一次。
    last_progress: ErikaProgress,
    /// `NSH_ERIKA_TRACE=1` 时每秒打一行"引擎醒了多少次"(诊断用)
    // ⚠️ TEMP-PROBE 2026-12-02 卡顿调查：临时诊断，收尾时删除（见 dev_doc/frame-pacing.md）
    tick_probe: Option<crate::core::trace::RateProbe>,
    /// 本机**没有可用的出帧路径**（导出失败或控件侧导入失败）。
    ///
    /// 一次置上、不再清除（换片也不清：这是机器能力，不是媒体状态，见 `playback.rs::open`）。
    /// 它同时**就是门卫**：置上之后 `pump_frame` 不再调导出，所以不会重复失败、
    /// 也就不需要额外的"已报告"标记。原因只进日志和 `error`，不留在字段里。
    video_unavailable: bool,

    /// 输出帧率目标。`SettingsCmd::FrameRate` 改它，`frame_interval` 读它。
    frame_rate: FrameRate,
    /// 保活泵失败过。`render_tick` 会继续重试（可能只是一次瞬时错误），
    /// 所以这是**边沿**标记：失败记一次、成功就复位，日志不刷屏。
    pump_failed: bool,
    schedule: Schedule,
    /// Windows：presenter 上当前挂着的出图面尺寸 `(宽, 高, DPI 缩放)`。
    ///
    /// Windows 没有"导出一帧"的接口，必须**先 attach 一个 `FlutterTexture` surface**，
    /// erika 才会渲染并发共享纹理快照。尺寸/DPI 变了走 `resize_surface`（只重建 targets），
    /// 不要重新 attach。
    #[cfg(target_os = "windows")]
    surface_metrics: Option<(u32, u32, f64)>,
    /// 诊断（`NSH_ERIKA_TRACE=1`）：每 60 次出帧一行各阶段耗时，实现在 `trace.rs`。
    // ⚠️ TEMP-PROBE 2026-12-02 卡顿调查：临时诊断，收尾时删除（见 dev_doc/frame-pacing.md）
    timings_probe: Option<crate::core::trace::TimingsProbe>,

    /// 源出帧速率的统计窗口：`(窗口起点, 窗口起点时的解码帧数)`。
    ///
    /// ⚠️ 必须是**固定时间窗口**，不能拿"两次观测之间的增量"：
    /// 观测时刻由宿主拉取节奏决定，拉得慢时一次跨过 1 帧却已经过了 50ms，
    /// 会算成"每帧 50ms"，然后越推越慢（2026-12-02 实测：自锁在 20fps / 全部 3v）。
    /// 用 Δ帧数/Δt 在 500ms 窗口上统计，采样时刻就不影响结果。
    source_window: Option<(std::time::Instant, u64)>,
}
impl ErikaEngine {
    pub(crate) fn new(frames: Arc<FrameSlot>, request: Arc<Request>) -> Self {
        let presenter = new_presenter().unwrap_or_else(|e| panic!("{e}"));
        let player_events = presenter.player().subscribe();
        // 初值 = 打开前的空进度(位置 0、时长未知)。它和 `init_state_and_progress` 给
        // watch 的那个一致,所以第一次 `publish` 不会白发一条。
        let last_progress = ErikaProgress::default();
        Self {
            presenter,
            frames,
            request,
            error: None,
            player_events,
            video_unavailable: false,
            pump_failed: false,
            timings_probe: crate::core::trace::TimingsProbe::from_env(),
            source_window: None,
            last_rendered: false,
            frame_rate: FrameRate::Auto,
            schedule: Schedule::new(),
            last_progress,
            tick_probe: crate::core::trace::RateProbe::from_env("engine tick"),
            #[cfg(target_os = "windows")]
            surface_metrics: None,
        }
    }
    pub(crate) fn player_clone(&self) -> Player {
        self.presenter.player().clone()
    }

    /// 控制面:执行一条命令,返回"本轮要不要出帧"。
    ///
    /// 只有 [`RenderCmd::Wake`](crate::cmd::RenderCmd::Wake) 是 `true`。渲染家族**不在这里**
    /// 顺手发布状态 —— `Wake` 每帧都来,发布是白烧;其余各族处理完立刻发布一次。
    fn on_cmd(&mut self, cmd: ErikaCmd, ctx: &ActorContext<Self>) -> bool {
        match cmd {
            ErikaCmd::Render(c) => return self.on_render(c, ctx), // Wake → true
            ErikaCmd::Playback(c) => self.on_playback(c, ctx),
            ErikaCmd::Settings(c) => self.on_settings(c, ctx),
            ErikaCmd::Danmaku(c) => self.on_danmaku(c, ctx),
            ErikaCmd::Subtitle(c) => self.on_subtitle(c),
            #[cfg(feature = "escape-hatch")]
            ErikaCmd::Call(job) => job(&mut self.presenter), // 逃生舱:不代捕错误
            // 控件侧判断本机出不了帧：记下来（由 [`fail`](Self::fail) 同时写状态和事件），
            // 之后不再尝试出帧。
            ErikaCmd::VideoUnavailable(reason) => {
                if let Some(message) = self.latch_video_unavailable(reason) {
                    self.fail(ctx, message);
                }
            }
        }
        self.publish(ctx);

        false
    }
    /// 发一条控制命令；失败走 [`fail`](Self::fail)（没媒体时 erika 会自己报错，不用我们挡）。
    ///
    /// 要 `ctx` 不是为了出帧判定，而是因为失败要**同时**写状态和发事件 —— 见 [`fail`](Self::fail)。
    fn control(
        &mut self,
        ctx: &ActorContext<Self>,
        what: &'static str,
        f: impl FnOnce(&mut PresenterRuntime) -> erika::Result<()>,
    ) {
        if let Err(e) = f(&mut self.presenter) {
            self.fail(ctx, format!("{what}: {e}"));
        }
    }

    /// 记下"本机出不了帧"。**第一次**返回要报出去的文案，之后返回 `None`（不重复报）。
    fn latch_video_unavailable(&mut self, reason: String) -> Option<String> {
        if self.video_unavailable {
            return None;
        }
        self.video_unavailable = true;
        let message = format!("出帧路径不可用，本机不再尝试: {reason}");
        log::warn!("nsh-erika: {message}");
        Some(message)
    }

    /// 失败的唯一出口：记忆 → 状态 → 事件，顺序固定、文案同一份。
    ///
    /// 三步的顺序不能换：`status.error` 必须早于事件，否则"事件说错了、状态还是旧的"。
    fn fail(&mut self, ctx: &ActorContext<Self>, message: String) {
        self.error = Some(message.clone());
        self.publish(ctx);
        ctx.send_event(ErikaEvent::Error(message));
    }
    /// 组一份状态（只读 presenter + 自己的字段）
    fn current_status(&self) -> ErikaStatus {
        ErikaStatus {
            is_playing: self.presenter.is_playing(),
            duration: self.presenter.duration(),
            selection: self.presenter.track_selection(),
            // 字幕:样式整包 + 延迟(上游就这两块;font_scale / supersampling 没 getter,读不到)
            subtitle: SubtitleSnapshot::from_parts(
                self.presenter.subtitle_style(),
                self.presenter.subtitle_delay_micros(),
            ),
            volume: self.presenter.volume() as f32,
            muted: self.presenter.muted(),
            frame_rate: self.frame_rate,
            danmaku: {
                let config = self.presenter.danmaku_config().cloned().unwrap_or_default();
                // 样式分组:读侧与写侧共用同一批类型(`player/danmaku.rs` 的分组表)。
                DanmakuSnapshot {
                    enabled: config.enabled,
                    tracks: self.presenter.danmaku_tracks(),
                    paint: DanmakuPaint::from(&config),
                    text: DanmakuText::from(&config),
                    placement: DanmakuPlacement::from(&config),
                    density: DanmakuDensity::from(&config),
                    filter: DanmakuFilter::from(&config),
                }
            },
            error: self.error.clone(),
        }
    }
    fn progress_snapshot(&self) -> ErikaProgress {
        ErikaProgress {
            position: self.presenter.media_time(),
            duration: self.presenter.duration(),
        }
    }

    /// 进度面:把**算好的**位置写进 actor 的 `watch`。
    ///
    /// 判等再写:`update_progress` 只是 `send_replace`,值没变也照样通知,
    /// 而这条路径会在**每条命令之后**跑一遍(音量、静音、弹幕样式都不动进度)。
    fn publish_progress(&mut self, ctx: &ActorContext<Self>) {
        let progress = self.progress_snapshot();
        if progress != self.last_progress {
            self.last_progress = progress.clone();
            ctx.update_progress(progress);
        }
    }
    /// 状态面:把状态发布到 actor 的 `watch`(不判等 —— `current_status()` 只是几个小 clone,
    /// 比较一遍反而更贵;代价是订阅者可能被"值没变"叫醒)。
    ///
    /// **只在命令处理路径上调用**(`on_cmd` 末尾、`open` 中途)，外加一个例外
    /// [`fail`](Self::fail) —— 上游报错时要把文案先写进状态，见那里的注释。
    /// erika 自己发来的其它离散事件**不经过这里** —— 那些事实走
    /// [`forward_player_events`] 的事件通道，要读值就直读 `player.*()`。
    fn publish(&mut self, ctx: &ActorContext<Self>) {
        // 尺寸自愈：只在"还不知道"时才查一次 `tracks()`（一次 Vec 分配）。
        // `open` 时通常已经写上了；万一那时轨道还没 probe 完，这里补上。
        if self.frames.video_size().is_none() {
            self.frames.set_video_size(video_size_of(&self.presenter));
        }
        ctx.update_state(self.current_status());
        // 进度必须在这里补一次:pause / seek / rate / open 都会换时钟基准,
        // 而这些变化之后 `PositionChanged` 不一定还会来(暂停就彻底不来了),
        // 少了这一句,进度条会一直停在旧位置。
        self.publish_progress(ctx);
    }

    /// 排空 erika 的事件流，把**白名单里的离散事实**翻译成 [`ErikaEvent`] 转发出去。
    ///
    /// 纯转发：这里不判断"该不该通知"，也不更新状态 —— 上游说什么就转什么，
    /// 只有 [`PlayerEvent::Error`] 是例外（错误文本是我们自己的字段，没有直读口，
    /// 所以要先写进 `status.error` 再发事件，走 [`fail`](Self::fail)）。
    ///
    /// **白名单外一律丢**，其中最重要的是 `PositionChanged`：播放中它每 2ms 一条
    /// （500 条/秒），是个**采样量**不是事实 —— 位置由进度通道
    /// （[`PROGRESS_EVERY`] 的节拍）去采。往这个分支里加任何逻辑都会把它带出去。
    fn forward_player_events(&mut self, ctx: &ActorContext<Self>) {
        loop {
            match self.player_events.try_recv() {
                Ok(PlayerEvent::StateChanged(state)) => {
                    ctx.send_event(ErikaEvent::StateChanged(state))
                }
                // 自然播完（不是 stop）：上游在 `StateChanged(Stopped)` 之后紧跟一条，
                // 原样转发 —— 这是事件通道里唯一"必须被看见一次"的生命周期事实。
                Ok(PlayerEvent::Ended) => ctx.send_event(ErikaEvent::Ended),
                Ok(PlayerEvent::BufferingChanged(buffering)) => {
                    ctx.send_event(ErikaEvent::Buffering(buffering))
                }
                Ok(PlayerEvent::TracksChanged(_)) => ctx.send_event(ErikaEvent::TracksChanged), // 不带 Vec
                Ok(PlayerEvent::TrackSelectionChanged(selection)) => {
                    ctx.send_event(ErikaEvent::TrackSelectionChanged(selection))
                }
                // 唯一的例外：error 是我们自己的字段，没有直读口
                Ok(PlayerEvent::Error(error)) => self.fail(ctx, format!("erika: {error}")),

                Ok(_) => {}
                Err(_) => break,
            }
        }
    }
}

impl ActorCore for ErikaEngine {
    type Cmd = ErikaCmd;
    type Event = ErikaEvent;
    type State = ErikaStatus;
    /// 进度走自己的 watch 通道:由 `PROGRESS_EVERY` 的节拍驱动(10Hz),
    /// 位置在引擎侧**算好**再发,读者拿到的是 `ErikaProgress { position, duration }`。
    type Progress = ErikaProgress;

    fn init_state_and_progress(&self) -> (ErikaStatus, ErikaProgress) {
        (self.current_status(), self.progress_snapshot())
    }
}

impl ThreadActor for ErikaEngine {
    fn run(mut self, mut ctx: ActorContext<Self>) {
        loop {
            let next_wait = self.schedule.next_wait();
            // 命令 = 要不要出帧由它说;空闲超时也走一遍(没人要帧就什么都不做)
            match ctx.recv_cmd_timeout(next_wait) {
                Ok(cmd) => self.on_cmd(cmd, &ctx),
                Err(CmdWait::Timeout) => true,
                Err(CmdWait::Closed) => break, // stop() 或所有句柄都没了
                _ => break,                    // CmdWait 是 non_exhaustive，留个兜底
            };

            // 出帧节流的周期按**设置**算（`Auto` 跟源，30/60 固定）。源帧率估计每 500ms
            // 更新一次，这里每轮比一次；变了才改（`set_every` 保留相位，不会挤出一串到点）。
            let source_interval = {
                let micros = self.frames.source_frame_micros();
                (micros > 0).then(|| Duration::from_micros(micros))
            };
            let interval = frame_interval(self.frame_rate, source_interval);
            if interval != self.schedule.frame.every() {
                self.schedule.frame.set_every(interval);
            }

            let playing = self.presenter.is_playing() && self.presenter.player().has_open_media();
            if playing {
                let queued = self
                    .presenter
                    .runtime_snapshot()
                    .audio_output_queued_duration
                    .unwrap_or_default();
                self.schedule.audio_refilled(queued);
            } else {
                self.schedule.audio_idle(); // now + MAX_WAIT，别让音频参与 1ms 的决策
            }
            // 1) 音频（硬 deadline）
            if self.schedule.audio_due() {
                self.pump_audio(); // 现有 keepalive 的实体，去掉它自己的闸
                if playing {
                    let queued = self
                        .presenter
                        .runtime_snapshot()
                        .audio_output_queued_duration
                        .unwrap_or_default();
                    self.schedule.audio_refilled(queued);
                } else {
                    self.schedule.audio_idle(); // now + MAX_WAIT，别让音频参与 1ms 的决策
                }
            }
            // 2) 出帧（软 deadline，且必须有人要）
            if self.schedule.frame_due() {
                if let Some(reason) = self.pump_frame() {
                    self.fail(&ctx, reason);
                }
                self.schedule.frame_advance(); // 渲没渲都推进，否则永远“过期”
            }
            // 3) 进度（可合并）
            if self.schedule.progress_due() {
                self.schedule.progress_advance();
                self.publish_progress(&ctx);
            }
            // 诊断（`NSH_ERIKA_TRACE=1`，实现在 `trace.rs`）
            if let Some(probe) = self.tick_probe.as_mut() {
                // "这一轮到底出帧了没有 / 有没有媒体" —— 卡顿时先看这两个。
                let (render, media) =
                    (self.last_rendered, self.presenter.player().has_open_media());
                probe.tick(|| format!("render={render} has_media={media}"));
            }
            self.forward_player_events(&ctx)
        }
    }
}

/// 建一个 `PresenterRuntime`(引擎线程上调用)。
///
/// 它自带一个 wgpu 29 的 device(帧由它导出成 dma-buf,宿主一个 GPU 设备都不用建),
/// 建一次要几十毫秒 —— 不能在 UI 线程上做。
fn new_presenter() -> Result<PresenterRuntime, String> {
    #[cfg(target_os = "linux")]
    let renderer = RendererBackendPreference::WgpuFallback;
    #[cfg(target_os = "windows")]
    let renderer = RendererBackendPreference::PlatformNative;
    PresenterRuntime::new(PresenterConfig {
        player: PlayerConfig {
            renderer,
            ..PlayerConfig::default()
        },
        ..PresenterConfig::default()
    })
    .map_err(|error| format!("PresenterRuntime 创建失败: {error}"))
}

/// 视频轨的原始尺寸。没有视频轨 / 还没 probe 完就是 `None`。
fn video_size_of(presenter: &PresenterRuntime) -> Option<(u32, u32)> {
    presenter
        .player()
        .tracks()
        .into_iter()
        .find(|track| track.kind == erika::TrackKind::Video && track.width > 0)
        .map(|track| (track.width, track.height))
}
