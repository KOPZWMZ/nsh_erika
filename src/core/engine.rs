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
use std::time::{Duration, Instant};

use crate::core::cmd::ErikaCmd;
use crate::core::frame_rate::FrameRate;
use crate::core::listener::ErikaEvent;
use crate::core::player::{
    DanmakuDensity, DanmakuFilter, DanmakuPaint, DanmakuPlacement, DanmakuText, SubtitleSnapshot,
};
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

/// 没有命令时,引擎线程多久醒一次(排空 erika 事件 / 保活泵 / 进度节拍)。
///
/// **这不是帧率参数。** 有命令进来会立刻唤醒(`send_cmd` 直接 `waker.wake()`):
/// Linux 上宿主帧时钟每帧调一次 `request_frame` → `Wake`,引擎当帧就醒;Windows 上出帧由
/// [`pump_every`] 自己驱动。这个超时只负责"什么都不发生"时的那点轮询。
///
/// 取 16ms(≈62.5Hz)的两个理由:
///
/// - **和 Windows 的泵同频** → 不会出现"16ms 才该泵、10ms 就醒"的抖动(Windows 没有宿主
///   tick 来要帧,全靠这条);
/// - **宁可过量采样**:场景没变时上游 `render_tick` 几乎零成本,而少采样会饿死显示
///   (16ms = 62.5Hz 略高于 60,17ms = 58.8Hz 就掉到 60 以下了)。
///
/// 空转一轮的代价是几个原子读 + 两次 `elapsed()`,微秒级 —— 别为它再调这个数。
const IDLE: Duration = Duration::from_millis(16);

/// 没人要帧时,引擎自己多久泵一次(音频 / 时钟 / 解码),**不发帧**。
///
/// `export_frame_dmabuf` / `render_tick` 同时就是音频泵 —— 完全没人泵,音频环就会饿。
/// 上游 `DEFAULT_AUDIO_LEAD_TIME` 是 120ms(音频领先时钟 120ms 就够),50ms 一次留了两倍余量。
const KEEPALIVE_EVERY: Duration = Duration::from_millis(50);

/// **Windows 的画面节奏**：引擎自泵、控件要帧闸（`windows/native_view.rs::REQUEST_EVERY`）、
/// 空闲心跳（[`IDLE`]）三处都取它，改一处等于同时改三处 —— 它们的值必须相等。
///
/// Linux 上**没有**这个自泵：出帧由宿主帧时钟敲门（GTK 每帧调 `request_frame` → `Wake`），
/// 渲不渲由 `frame_tick` 按 [`FrameRate`] 决定，[`IDLE`] 只负责"什么都不发生时看一眼"。
///
/// 这个数取 16ms（≈62.5Hz）而不是 10ms 或 17ms：Windows 没有宿主 tick，全靠这条泵；
/// 略高于 60 好过略低于（17ms = 58.8Hz 会掉到 60 以下），而场景没变时上游
/// `render_tick` 几乎零成本（`flutter_scene.matches` 直接返回），过量采样不亏。
#[cfg(target_os = "windows")]
pub(crate) const FRAME_EVERY: Duration = Duration::from_millis(16);

/// 泵周期必须是心跳的**整数倍**，否则 [`IDLE`] 会把泵量化 ——
/// "心跳 10ms、该泵却在 16ms"的抖动就是这么来的。
///
/// 想改画面节奏只动了 [`FRAME_EVERY`] 时，这里会**编译期报错**，
/// 而不是等到 Windows 上实测发现"怎么只有 62.5Hz"。
#[cfg(target_os = "windows")]
const _: () = assert!(
    FRAME_EVERY.as_nanos() % IDLE.as_nanos() == 0,
    "Windows 画面节奏和 IDLE 不同步:改泵必须一起改心跳,否则泵会被量化"
);

/// 本平台"多久泵一次"：Windows 是**画面节奏**（[`FRAME_EVERY`]），其它平台只是音频保活
/// （[`KEEPALIVE_EVERY`]，不发帧）。
fn pump_every() -> Duration {
    #[cfg(target_os = "windows")]
    {
        FRAME_EVERY
    }
    #[cfg(not(target_os = "windows"))]
    {
        KEEPALIVE_EVERY
    }
}

/// 进度通道的节拍：**由引擎循环自己按墙钟数**，不依赖上游事件。
///
/// 循环本来就每隔 [`IDLE`]（16ms）醒一次，所以这个 100ms 只是
/// 一次 `elapsed()` 判断，不额外唤醒任何东西。和上游的 `PositionChanged` 解耦的好处是：
/// 进度通道的可用性不再取决于"erika 会不会发某个事件、多久发一条"。
const PROGRESS_EVERY: Duration = Duration::from_millis(100);
// ──────────────────────────── 出帧节流：策略 ────────────────────────────
//
// 周期取多少由 [`FrameRate`] 决定（机制：相位累加、到点判断、改周期，都在下面的 `Tick`）：
//
// - `Auto`：按源节奏 —— 宿主是 60Hz，内容是 24fps 的。若每个 tick 都渲：
//   - 同样的画面被重新渲染 + 重新拷贝 60 次/秒，GPU 白烧 2.5 倍（实测 80~90% vs 48%）；
//   - 60 次发布里只有 24 次真内容，采样相位一直漂，3:2 节奏被打乱成 2/3/2/4，
//     眼睛看到的就是"一跳一跳"（2026-12-02 的定位过程见 dev_doc/frame-pacing.md）。
//   所以周期 = 源间隔 × 0.95（略微超前，保证新帧到的时候已经问过它），夹在 FASTEST..SLOWEST；
// - `Fps30` / `Fps60`：调用方显式选择固定节奏，覆盖上面的默认。合成模式下弹幕跟这个
//   节奏走，所以"要 60 弹幕"就是选 `Fps60`。

/// 出帧周期的下限（= 60Hz）。再快没有意义：宿主最密也就一个刷新周期一次。
const FASTEST: Duration = Duration::from_nanos(16_666_667);
/// 出帧周期的上限。慢于 20fps 就没道理了（没有任何内容源比这更慢还值得播）。
const SLOWEST: Duration = Duration::from_millis(50);
/// 相对源节奏的提前量：略微超前，保证新帧到的时候我们已经问过它。
const LEAD: f64 = 0.95;

/// 由源的出帧间隔算出"引擎该多久渲一帧"（`FrameRate::Auto`）。
fn interval_for_source(source_interval: Option<Duration>) -> Duration {
    match source_interval {
        Some(interval) => interval.mul_f64(LEAD).clamp(FASTEST, SLOWEST),
        // 还没测出来（刚开播）：按最快来，等估计出来再收。
        None => FASTEST,
    }
}

/// 固定 30fps 的周期（60Hz 宿主上正好两拍）。
const THIRTY_FPS: Duration = Duration::from_nanos(33_333_333);

/// 按**设置**算"引擎多久渲一帧"。
///
/// - `Auto`：跟源的出帧节奏（`interval_for_source`）；
/// - `Fps30` / `Fps45` / `Fps60`：固定目标，不再看源。
///
/// 固定值是**目标/上限**：源没有新帧时 `export_frame_dmabuf` 仍可能返回 `None`，
/// 宿主刷新率低于目标时也会被 host tick 限制。
fn frame_interval(rate: FrameRate, source_interval: Option<Duration>) -> Duration {
    match rate {
        FrameRate::Auto => interval_for_source(source_interval),
        FrameRate::Fps30 => THIRTY_FPS,
        FrameRate::Fps60 => FASTEST,
    }
}

/// 一个**节拍**：按固定周期回答"到点没有"，周期可以中途改。
///
/// 它**不调度、不唤醒** —— 驱动者是引擎循环(`run`)，循环本来就每隔
/// [`IDLE`] 醒一次（16ms），到点判断只是一次比较。所以：
///
/// - 最小粒度 = [`IDLE`]（16ms）；
/// - 每个不同频率各持**一个** `Tick`（`keepalive` / `progress` / `frame`），
///   共享同一次循环唤醒，互不影响。
///
/// ## 为什么是"计划时间累加"而不是"距上次干活多久"
///
/// 早先的实现存的是 `last`，`due()` 判 `last.elapsed() >= every`、`mark()` 把 `last`
/// 重置到现实时刻。那样每隔一次就被循环网格**向上取整**：要 39.6ms 的周期，落在
/// 16.7ms 的网格上永远变成 50ms —— 24fps 被压成 20fps，画面上是"每帧固定停 3 个 vsync"
/// 的规律跳变（2026-12-02 实测踩过一次）。
///
/// 现在存的是**下一次该到点的时刻**（相位），`mark()` 在计划时间上累加一个周期。
/// 这样 24fps ⇒ 50/33/50/33 交替，正好是 60Hz 上的 3:2。
///
/// 落后超过一个周期（机器卡了一下、窗口被遮挡）只补一次并重新对齐，不会爆发式补跑。
///
/// `due` + `mark` 仍然是两步：有的节拍必须在**真干完活之后**才 mark ——
/// `keepalive_pump` 在没媒体 / 没在播时会提前返回，那一次机会不能被吃掉。
#[derive(Clone, Copy)]
pub(super) struct Tick {
    every: Duration,
    /// 下一次该到点的时刻（相位）。累加，不从现实时刻重算。
    next: Instant,
}

impl Tick {
    pub(super) fn new(every: Duration) -> Self {
        Self {
            every,
            next: Instant::now(),
        }
    }

    pub(super) fn every(&self) -> Duration {
        self.every
    }

    /// 到点没有。纯算术，**不重置**。
    pub(super) fn due(&self) -> bool {
        self.due_at(Instant::now())
    }

    /// 记一拍：在**计划时间上**推一个周期。
    pub(super) fn mark(&mut self) {
        self.mark_at(Instant::now());
    }

    /// 改周期。**保留相位**：已经排好的那一次不动，只是之后每次推的间隔变了。
    ///
    /// 如果相位已经落在过去（比如刚从 16.7ms 收到 39.6ms，而下一次本来就在 5ms 后），
    /// 就顺延到"现在 + 新周期"，避免改周期瞬间挤出一串到点。
    pub(super) fn set_every(&mut self, every: Duration) {
        self.set_every_at(every, Instant::now());
    }

    fn due_at(&self, now: Instant) -> bool {
        now >= self.next
    }

    fn mark_at(&mut self, now: Instant) {
        let mut next = self.next + self.every;
        if next <= now {
            // 落后太多：只补一次，然后重新对齐。
            next = now + self.every;
        }
        self.next = next;
    }

    fn set_every_at(&mut self, every: Duration, now: Instant) {
        self.every = every;
        if self.next <= now {
            self.next = now + every;
        }
    }
}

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
    /// 音频泵的节拍(出帧也算泵),`pump_every()`
    keepalive: Tick,
    /// 进度通道的节拍,`PROGRESS_EVERY`
    progress: Tick,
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
    /// **出帧节流**：周期由 [`FrameRate`] 决定（`Auto` 跟源，30/60 固定），主循环里更新。
    ///
    /// 宿主每个 tick 都可以来要帧；渲不渲由这个节拍说了算（`pump_frame` 开头的闸门）。
    ///
    /// 初值取 [`IDLE`]（16ms）= "每轮都渲"：刚开播时还没有源帧率估计，
    /// 这时候迟到一帧比早到一帧糟，所以先按最密来，之后按设置收紧。
    frame_tick: Tick,
    /// 输出帧率目标。`SettingsCmd::FrameRate` 改它，`frame_interval` 读它。
    frame_rate: FrameRate,
    /// 保活泵失败过。`render_tick` 会继续重试（可能只是一次瞬时错误），
    /// 所以这是**边沿**标记：失败记一次、成功就复位，日志不刷屏。
    keepalive_failed: bool,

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
            keepalive_failed: false,
            timings_probe: crate::core::trace::TimingsProbe::from_env(),
            source_window: None,
            last_rendered: false,
            frame_tick: Tick::new(IDLE),
            frame_rate: FrameRate::Auto,
            keepalive: Tick::new(pump_every()),
            progress: Tick::new(PROGRESS_EVERY),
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
            // 命令 = 要不要出帧由它说;空闲超时也走一遍(没人要帧就什么都不做)
            let pump = match ctx.recv_cmd_timeout(IDLE) {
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
            if interval != self.frame_tick.every() {
                self.frame_tick.set_every(interval);
            }

            if pump && let Some(reason) = self.pump_frame() {
                self.fail(&ctx, reason);
            }
            // 保活：不管这一轮是被谁唤醒的，按自己的节流跑
            self.keepalive_pump();
            // 进度：同样按自己的节拍数墙钟，不依赖 erika 发什么事件。
            // 暂停 / 卡住时算出来的值不变，`publish_progress` 的判等会静默掉。
            if self.progress.due() {
                self.progress.mark();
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
#[cfg(test)]
mod tick_tests {
    //! 锁住"计划时间累加"：24fps 的节拍必须是 50/33 交替，不能是全 50。
    //!
    //! 这条测试的存在理由：`Tick` 一旦退回"距上次干活多久"的实现，
    //! 24fps 会被网格压成 20fps，而**所有帧率数字看起来都还是对的**（60 次 tick、
    //! 没有 dropped），只有画面在规律地跳。

    use super::*;

    const VSYNC: Duration = Duration::from_nanos(16_666_667);

    /// 在 60Hz 循环网格上跑 `ticks` 个唤醒，返回哪些是"到点"。
    fn simulate(tick: &mut Tick, ticks: u32) -> Vec<u32> {
        let start = Instant::now();
        let mut due_at_tick = Vec::new();
        for index in 0..ticks {
            let now = start + VSYNC * index;
            if tick.due_at(now) {
                tick.mark_at(now);
                due_at_tick.push(index);
            }
        }
        due_at_tick
    }

    #[test]
    fn a_24fps_tick_alternates_three_and_two_vsyncs() {
        // 24fps 的间隔（策略层的 0.95 提前量由 `interval_for_source` 施加，
        // 这里直接给 39.58ms，和实际用的一致）。
        let mut tick = Tick::new(Duration::from_nanos(41_666_667).mul_f64(0.95));
        let hits = simulate(&mut tick, 240); // 4 秒
        let gaps: Vec<u32> = hits.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert!(
            gaps.iter().all(|gap| *gap == 2 || *gap == 3),
            "出现了非 3:2 的间隔：{gaps:?}"
        );
        assert!(
            gaps.contains(&2) && gaps.contains(&3),
            "不是 3:2 交替：{gaps:?}"
        );
        let per_second = hits.len() as f64 / 4.0;
        assert!(
            (22.0..=26.0).contains(&per_second),
            "每秒钟拍数 {per_second:.1} 偏离 24"
        );
    }

    #[test]
    fn the_interval_is_clamped_to_sane_bounds() {
        // 120fps 的源也不要密于一个刷新周期
        assert_eq!(interval_for_source(Some(Duration::from_millis(8))), FASTEST);
        // 太慢的源（5fps 的幻灯片）也不慢于 20fps
        assert_eq!(
            interval_for_source(Some(Duration::from_millis(200))),
            SLOWEST
        );
        // 还不知道源节奏时按最快
        assert_eq!(interval_for_source(None), FASTEST);
    }

    #[test]
    fn a_24fps_source_gets_its_interval_with_a_lead() {
        // 41.67ms × 0.95 ≈ 39.6ms
        let interval = interval_for_source(Some(Duration::from_nanos(41_666_667)));
        assert!(
            (39..=40).contains(&interval.as_millis()),
            "24fps 的节流周期是 {}ms",
            interval.as_millis()
        );
    }

    #[test]
    fn a_long_stall_catches_up_once() {
        let mut tick = Tick::new(Duration::from_millis(41));
        let start = Instant::now();
        assert!(tick.due_at(start));
        tick.mark_at(start);
        // 卡了 500ms 之后：只补一次，随后重新对齐
        let late = start + Duration::from_millis(500);
        assert!(tick.due_at(late));
        tick.mark_at(late);
        assert!(!tick.due_at(late + Duration::from_millis(16)));
    }

    #[test]
    fn changing_the_period_keeps_the_phase_and_does_not_burst() {
        let mut tick = Tick::new(VSYNC);
        let start = Instant::now();
        assert!(tick.due_at(start));
        tick.mark_at(start);
        // 收紧到 24fps 的间隔：已经排好的下一次不该立刻到点挤出来
        tick.set_every_at(Duration::from_millis(39), start);
        assert!(!tick.due_at(start + Duration::from_millis(16)));
        assert!(tick.due_at(start + Duration::from_millis(40)));
    }

    #[test]
    fn fixed_rates_ignore_the_source_interval() {
        let source = Some(Duration::from_nanos(41_666_667));
        assert_eq!(frame_interval(FrameRate::Fps30, source), THIRTY_FPS);
        assert_eq!(frame_interval(FrameRate::Fps60, source), FASTEST);
        // 没有源估计时也是固定值，不会退回 IDLE。
        assert_eq!(frame_interval(FrameRate::Fps30, None), THIRTY_FPS);
        assert_eq!(frame_interval(FrameRate::Fps60, None), FASTEST);
    }

    #[test]
    fn auto_follows_the_source_and_falls_back_to_fastest() {
        let source = Some(Duration::from_nanos(41_666_667));
        assert_eq!(
            frame_interval(FrameRate::Auto, source),
            interval_for_source(source)
        );
        assert_eq!(frame_interval(FrameRate::Auto, None), FASTEST);
    }

    #[test]
    fn fixed_rates_land_on_the_expected_vsync_cadence() {
        // 30fps 在 60Hz 上每两拍一帧
        let mut tick = Tick::new(THIRTY_FPS);
        let hits = simulate(&mut tick, 120);
        let gaps: Vec<u32> = hits.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert!(
            gaps.iter().all(|gap| *gap == 2),
            "30fps 的间隔不是 2 拍：{gaps:?}"
        );

        // 60fps 每拍一帧
        let mut tick = Tick::new(FASTEST);
        let hits = simulate(&mut tick, 120);
        let gaps: Vec<u32> = hits.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert!(
            gaps.iter().all(|gap| *gap == 1),
            "60fps 的间隔不是 1 拍：{gaps:?}"
        );
    }
}
