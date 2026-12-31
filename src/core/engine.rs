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
//! | `render.rs` | 出帧（门禁 / 三平台的导出分支）|
//!
//! 同一个 `impl ErikaEngine` 拆在多个文件里(Rust 允许,只要模块路径一致):
//! **字段只有这一处声明**,子模块是 `engine` 的后代,按模块可见性可以直接读写。

use std::sync::Arc;
use std::time::Duration;

use crate::core::capabilities::Capabilities;
use crate::core::cmd::ErikaCmd;
use crate::core::listener::ErikaEvent;
use crate::core::player::{
    DanmakuDensity, DanmakuFilter, DanmakuPaint, DanmakuPlacement, DanmakuText, SubtitleSnapshot,
};
use crate::core::schedule::Schedule;
use crate::core::source::{Canvas, DanmakuSlot, FrameSlot};
use crate::danmaku::DanmakuSnapshot;
use crate::state::{ErikaProgress, ErikaStatus};

use actor_lite::{ActorContext, ActorCore, CmdWait, ThreadActor};
use crossbeam_channel::Receiver;

use erika::presenter::{PresenterConfig, PresenterRuntime};
use erika::{Player, PlayerEvent};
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
    /// 弹幕邮箱（和句柄共享）：**独立弹幕层**开启时，每个显示帧写一次布局。
    /// 合成模式（默认）下没人读它，所以那时候一次都不写 —— 不白分配。
    danmaku: Arc<DanmakuSlot>,
    /// 宿主自己画弹幕（`danmaku().set_composited(false)` 之后为 `true`）。
    pub(super) danmaku_overlay: bool,
    /// 宿主正在烘位图（要渲染计划）。
    /// 上一次交给宿主的窗口快照（指针比较用）。
    pub(super) danmaku_last_prepared: Option<crate::core::source::DanmakuWindow>,
    ///  画布尺寸 / DPI
    canvas: Canvas,
    /// 最近一次错误：**只有 [`fail`](Self::fail) 写**
    error: Option<String>,
    /// erika 的事件流。播放中 `PositionChanged` 每 2ms 一条,所以每轮排空：
    /// 白名单里的离散事实（状态 / 缓冲 / 轨道 / 选轨 / 错误）翻译成事件转发，
    /// 其余（含 `PositionChanged`）直接丢。
    player_events: Receiver<PlayerEvent>,

    /// 本机**没有可用的出帧路径**（导出失败或控件侧导入失败）。
    ///
    /// 一次置上、不再清除（换片也不清：这是机器能力，不是媒体状态，见 `playback.rs::open`）。
    /// 它同时**就是门卫**：置上之后 `pump_frame` 不再调导出，所以不会重复失败、
    /// 也就不需要额外的"已报告"标记。原因只进日志和 `error`，不留在字段里。
    video_unavailable: bool,

    schedule: Schedule,
    /// Windows：presenter 上当前挂着的出图面尺寸 `(宽, 高, DPI 缩放)`。
    ///
    /// Windows 没有"导出一帧"的接口，必须**先 attach 一个 `FlutterTexture` surface**，
    /// erika 才会渲染并发共享纹理快照。尺寸/DPI 变了走 `resize_surface`（只重建 targets），
    /// 不要重新 attach。
    #[cfg(any(target_os = "windows", target_os = "android"))]
    surface_metrics: Option<(u32, u32, f64)>,

    /// Android：已经交给引擎的那块窗口地址（**不拥有**，只用来判断"是不是同一个窗口"）。
    ///
    /// `Some(x)` 且新来的地址也是 `x`、尺寸没变 → `resize_surface`（只重建 targets）；
    /// 否则 → 重新 `attach_surface`。地址一定来自一块我们仍持有引用的窗口，
    /// 所以不会因为对象释放被复用（见 `android/frames.rs`）。
    #[cfg(target_os = "android")]
    attached_window: Option<usize>,

    /// 源出帧速率的统计窗口：`(窗口起点, 窗口起点时的解码帧数)`。
    source_interval: Option<Duration>,

    /// Android：上一拍已经交付过的**内容帧序号**（`媒体时间 / 帧间隔` 的整数商）。
    ///
    /// 为什么记"序号"而不是"下一次的时刻"：时刻是个**可以带相位的量**。
    /// 试过两种带相位的写法，都会被 seek 掷一次骰子——
    ///
    /// - `next = now + every`（墙钟）：seek 之后相位随机，落在"帧还没就绪"那一侧时
    ///   erika 判 `Wait` → 出重复帧，而且**相位会一直保持**（再 seek 一次才有概率恢复）；
    /// - `next = media_at_first_render + every`（媒体时间累加）：一样，只是把骰子从墙钟
    ///   挪到媒体时间上。跳转落在节拍中间 → 后面每一拍都差那半格。
    ///
    /// 记序号则**没有相位的存身之处**：序号完全由 `媒体时间 / 帧间隔` 决定，
    /// 每一格只可能"交过"或"没交过"，seek 到哪里都不会把节拍推歪。
    pub(super) content_index: Option<u128>,

    /// 上一帧真正渲染时用的导出尺寸（物理像素）。控件每帧都会把新的 `CanvasSize`
    /// 写进 `canvas`，和这里不同就说明**导出几何变了**（窗口 resize / 改了画布比例），
    /// 即使暂停、内容序号没变也要重出一帧。见 [`export_changed`](Self::export_changed)。
    #[cfg(not(target_os = "android"))]
    pub(super) last_export: Option<(u32, u32)>,
}
impl ErikaEngine {
    pub(crate) fn new(
        frames: Arc<FrameSlot>,
        danmaku: Arc<DanmakuSlot>,
        canvas: Canvas,
        capabilities: Capabilities,
    ) -> Self {
        let presenter = new_presenter().unwrap_or_else(|e| panic!("{e}"));
        // 能力（渲染器 / GPU 支持什么）**建好引擎就不再变** —— 在这里探一次写进共享的
        // `OnceLock`，句柄那边直读（不出命令、不等回执）。要加别的能力探测就加在这。
        capabilities.publish_upscalers(presenter.supported_upscalers());
        let player_events = presenter.player().subscribe();

        let schedule = Schedule::new();
        Self {
            presenter,
            frames,
            danmaku,
            danmaku_overlay: false,
            danmaku_last_prepared: None,
            canvas,
            error: None,
            player_events,
            video_unavailable: false,
            source_interval: None,
            content_index: None,
            #[cfg(not(target_os = "android"))]
            last_export: None,
            schedule,
            #[cfg(any(target_os = "windows", target_os = "android"))]
            surface_metrics: None,
            #[cfg(target_os = "android")]
            attached_window: None,
        }
    }
    pub(crate) fn player_clone(&self) -> Player {
        self.presenter.player().clone()
    }

    /// 控制面:执行一条命令。
    ///
    /// 最后的返回值是**历史遗留**（拉取模型用它表示"这一轮该出帧"），现在没有任何调用方
    /// 使用它；出帧由 `run` 里的 `schedule.frame_due()` 决定。留着只是为了少改一处签名。
    fn on_cmd(&mut self, cmd: ErikaCmd, ctx: &ActorContext<Self>) -> bool {
        match cmd {
            #[cfg(target_os = "android")]
            ErikaCmd::Canvas(c) => return self.on_render(c, ctx),
            ErikaCmd::Playback(c) => self.on_playback(c, ctx),
            ErikaCmd::Settings(c) => self.on_settings(c, ctx),
            ErikaCmd::Danmaku(c) => self.on_danmaku(c, ctx),
            ErikaCmd::Subtitle(c) => self.on_subtitle(c, ctx),
            #[cfg(feature = "escape-hatch")]
            ErikaCmd::Call(job) => job(&mut self.presenter), // 逃生舱:不代捕错误
            // 控件侧判断本机出不了帧：记下来（由 [`fail`](Self::fail) 同时写状态和事件），
            // 之后不再尝试出帧。
            ErikaCmd::VideoUnavailable(reason) => {
                if let Some(message) = self.latch_video_unavailable(reason) {
                    self.fail(ctx, message);
                }
            }
            ErikaCmd::DisplayTick => return true,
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
        #[cfg(target_os = "android")]
        log::error!("{message}");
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
                self.presenter.subtitle_layout(),
            ),
            volume: self.presenter.volume() as f32,
            muted: self.presenter.muted(),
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
        ctx.update_progress(progress);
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
            self.frames
                .set_video_size(video_info_of(&self.presenter).size);
        }
        ctx.update_state(self.current_status());
        // 进度必须在这里补一次:pause / seek / rate / open 都会换时钟基准,
        // 而这些变化之后 `PositionChanged` 不一定还会来(暂停就彻底不来了),
        // 少了这一句,进度条会一直停在旧位置。
        self.publish_progress(ctx);
    }

    /// 现在该不该渲这一帧。
    ///
    /// 两件事都要成立：
    /// 1. 本机有出帧路径（`video_unavailable` 是 latch，坏了就永远不再试）；
    /// 2. 有地方画（平台事实：Windows 控件接货 / Android 窗口挂着）—— **Linux 没有这一条**。
    ///
    /// 刻意**没有**"可见性"这一条：最小化就不渲的收益（省带宽）抵不过要接 toplevel
    /// 可见性信号的成本，而且视频播放器最小化通常正是要听声音。藏起来之后引擎仍然
    /// 按 `AUDIO_MARGIN` 泵音频（见 `pump_frame` 的 else 分支）。
    ///
    /// **节奏不在这里**：多久渲一次由 `schedule.frame_due()` + 消费背压共同决定
    /// （见 `pump_frame` 的文档）。
    fn can_show(&self) -> bool {
        if self.video_unavailable {
            return false;
        }
        #[cfg(target_os = "windows")]
        if !self.frames.has_waker() {
            return false;
        }
        #[cfg(target_os = "android")]
        if self.surface_metrics.is_none() {
            return false;
        }
        true
    }

    /// 该渲一帧了没有。两道判据：
    ///
    /// 1. **出帧上限**（所有平台，`schedule::FRAME_CAP` = 16ms ≈ 62.5Hz）：显示端按 vsync
    ///    敲门 —— 120Hz 的显示器就是每秒 120 次 `DisplayTick`；`schedule` 的 `frame` 节拍拦住它们。
    /// 2. **内容帧序号**，只有 Android 用（那边的弹幕是独立层，宿主按显示帧自己画，
    ///    视频按内容的节奏走就够）。Linux / Windows 是**引擎合成弹幕**，过了第 1 条就出。
    ///
    /// 内容判据的做法：把媒体时间切成 `frame_period()` 一格一格的"内容帧区间"，
    /// `index = media / every`；**每个 index 只交一帧**，而且要等媒体时间越过
    /// `index × every + 余量` 才交（保证那一帧已被解码器交出来，避免 erika `Wait` 出重复帧）。
    ///
    /// 好处（对比"记住下一次的时刻"）：
    /// - **没有相位**：seek 跳到哪里、preroll 多长、音频时钟怎么校正，都不会把节拍推歪半格；
    /// - **不需要重锚**：往回跳/往前跳/暂停恢复全是"序号变了"，天然重新开始；
    /// - 容器若把首帧 pts 放在 1 个帧长之后，代价只是**一个恒定的延迟**（每帧仍只交一次），
    ///   不会变成抖动。
    ///
    /// 代价：这是一种"按平均帧率切格子"的判据，**VFR（可变帧率）片源**会有轻微偏差
    /// （偶尔多等一格）。真遇到 VFR 再叠"用 `decoded_video_frames` 增量自校正"。
    fn content_due(&mut self) -> bool {
        if !self.schedule.frame_due() {
            return false; // 到 16ms 上限了，这一拍不出
        }
        if !cfg!(target_os = "android") {
            return true;
        }
        let every = self
            .source_interval
            .unwrap_or_else(|| Duration::from_nanos(33_333_333));
        let media = self.presenter.media_time();
        let slot = every.as_nanos().max(1);
        let index = media.as_nanos() / slot;
        if self.content_index == Some(index) {
            return false; // 这一格已经交过了
        }
        // 越过"这一格的 pts + 余量"才交：余量把"解码器晚几毫秒"吸收掉，
        // 保证 erika 拿到的是 `Present` 而不是"拿保留帧重复提交"。
        let due_at = Duration::from_nanos((index * slot) as u64);
        if media < due_at {
            return false;
        }
        self.content_index = Some(index);
        true
    }

    /// 导出几何变了吗（画布尺寸 / 画布比例）—— 变了就**暂停也要重出一帧**。
    ///
    /// 控件每帧把 `CanvasSize` 写进来，只有和上一帧真正渲染过的尺寸不同才算变。
    /// 没有这条，暂停时改画布比例（4:3 ↔ 16:9）或窗口 resize 都不会有新帧。
    #[cfg(not(target_os = "android"))]
    fn export_changed(&self) -> bool {
        if !self.can_show() {
            return false;
        }
        let canvas = self.canvas.size();
        canvas.export.0 > 0 && canvas.export.1 > 0 && self.last_export != Some(canvas.export)
    }
    /// Android 没有导出几何（erika 直接画进 `ANativeWindow`），恒为 `false`。
    #[cfg(target_os = "android")]
    fn export_changed(&self) -> bool {
        false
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
                Ok(PlayerEvent::Ended) => {
                    ctx.send_event(ErikaEvent::Ended);
                    self.publish_progress(&ctx)
                }
                Ok(PlayerEvent::BufferingChanged(buffering)) => {
                    ctx.send_event(ErikaEvent::Buffering(buffering))
                }
                Ok(PlayerEvent::TracksChanged(_)) => {
                    ctx.send_event(ErikaEvent::TracksChanged);
                    // 轨道可能是晚到的（或换轨）：补一次容器信息
                    let info = video_info_of(&self.presenter);
                    if self.frames.video_size().is_none() {
                        self.frames.set_video_size(info.size)
                    }
                    if self.source_interval.is_none() {
                        self.source_interval = info.interval;
                    }
                } // 不带 Vec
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
            // 睡到"下一个 deadline"或者"来命令"为止；醒来把命令处理掉，并**顺手排空已经积压的**。
            let render = match ctx.recv_cmd_timeout(next_wait) {
                Ok(cmd) => self.on_cmd(cmd, &mut ctx),
                Err(CmdWait::Timeout) => false,
                Err(CmdWait::Closed) => break, // stop() 或所有句柄都没了
                _ => break,                    // CmdWait 是 non_exhaustive，留个兜底
            };
            let playing = self.presenter.is_playing() && self.presenter.player().has_open_media();

            // 0) 独立弹幕层：**每个显示帧**发布一次布局（`render` 就是"这一轮是 DisplayTick"）
            if render {
                self.publish_danmaku_state();
            }
            // 1) 出帧
            if render && (self.content_due() || self.export_changed()) {
                if let Some(reason) = self.pump_frame() {
                    self.fail(&ctx, reason);
                }
                self.schedule.audio_reset();
                // 真出完这一帧之后才记上限那一拍（和 `audio_reset` 同一个位置）——
                // 渲失败 / 本机没有出帧路径时不该提前把它吃掉。
                self.schedule.frame_mark();
            }
            // 2) 音频
            if self.schedule.audio_due() {
                if playing {
                    self.audio_tick();
                }
                self.schedule.audio_reset();
            }
            // 3) 进度
            if self.schedule.progress_due() {
                if playing {
                    self.publish_progress(&ctx);
                }
                self.schedule.progress_advance();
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
    let mut config = PresenterConfig::default();
    // 输出模式**写死 `Auto`**（HDR 自动协商）：HDR 源 + 显示器 / 宿主 caps 都够才升 HDR
    // （Android 是 HDR10 PQ），其余一律 SDR —— 由 erika 自己回落并记 fallback reason
    // （`renderer/output.rs::negotiate_output_mode`、`renderer/wgpu/android_output.rs`）。
    // `auto(1.0)` = headroom 不设上限（跟显示器）；写大于 1 的值就是上限。
    //
    // 为什么不暴露成构造期选项：这是 `PresenterConfig` 的字段（上游没有运行时 setter），
    // Linux 的常驻引擎又改不了；而 `Auto` 本来就已经是"该开就开、不能就退 SDR"的自动路径，
    // 不需要调用方决定。以后真要"用户手动关 HDR"的开关再加选项。
    config.renderer.output_mode = erika::renderer::output::OutputMode::auto(1.0);
    PresenterRuntime::new(config).map_err(|error| format!("PresenterRuntime 创建失败: {error}"))
}

fn video_info_of(presenter: &PresenterRuntime) -> VideoInfo {
    const MIN_FPS: f64 = 1.0;
    const MAX_FPS: f64 = 240.0;

    let tracks = presenter.player().tracks();
    let has_video = tracks.iter().any(|t| t.kind == erika::TrackKind::Video);
    let video = tracks
        .iter()
        .find(|t| t.kind == erika::TrackKind::Video && t.width > 0);

    let interval = video
        .and_then(|t| t.frame_rate.as_ref())
        .map(|rate| rate.frames_per_second()) // erika::FrameRate
        .filter(|fps| fps.is_finite() && (MIN_FPS..=MAX_FPS).contains(fps))
        .map(|fps| Duration::from_secs_f64(1.0 / fps));

    VideoInfo {
        size: video.map(|t| (t.width, t.height)),
        interval,
        has_video,
    }
}
/// 容器声明的视频信息。`open()` 和 `TracksChanged` 各探一次，别每轮调（`tracks()` 会 clone 一个 Vec）。
struct VideoInfo {
    size: Option<(u32, u32)>,
    /// 容器声明的帧间隔。越界/缺失 = `None`（不猜）。
    interval: Option<Duration>,
    /// 有没有视频轨 —— 决定"纯音频"要不要退到慢节拍。
    has_video: bool,
}
