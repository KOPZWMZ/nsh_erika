//! 调度器与输出帧率。
//!
//! 三件事放在一个文件里，因为都在回答"什么时候做事"：
//!
//! - [`Schedule`]：两个节拍（帧 / 进度），引擎循环取最早的 deadline 决定睡多久；
//! - [`Tick`]：一个节拍的机制（周期 + 相位）；
//! - [`FrameRate`]：输出帧率设置，决定帧节拍的周期。
//!
//! **引擎自己按这些 deadline 醒**（没有谁从外面叫它），醒了才顺带看一眼命令队列。
//!
//! ## 输出帧率
//!
//! 引擎按这个节奏决定"多久渲一帧"。它和**源帧率**是两件事：
//! 24fps 的片子也可以按 30/60 输出（重复合成），60fps 的源也可以降到 30。
//!
//! 三个值覆盖常见用法：
//!
//! - [`FrameRate::Auto`]：跟源 —— 用**容器声明的帧率**（`TrackInfo::frame_rate`），24fps 就 24；
//! - [`FrameRate::Fps30`] / [`FrameRate::Fps60`]：固定目标节奏。
//!
//! ⚠️ **合成模式下弹幕帧率 = 输出帧率**：要 60 弹幕就选 `Fps60`；`Auto` 会让弹幕
//! 跟视频源（24fps 的片子就是 24）。这是刻意的取舍，不是 bug —— 真正"视频 24 + 弹幕 60"
//! 需要独立弹幕层（M2），不是这个设置能表达的。

use std::fmt;
use std::str::FromStr;
use std::time::{Duration, Instant};

const EARLY: Duration = Duration::from_millis(10); // 可以接受的提前量

// ──────────────────────────── 出帧节流：策略 ────────────────────────────
//
// 周期取多少由 [`FrameRate`] 决定（机制：相位累加、到点判断、改周期，都在下面的 `Tick`）：
//
// - `Auto`：按源节奏。为什么不干脆每个节拍都渲（宿主 60Hz、内容可能只有 24fps）：
//   - 同样的画面被重新渲染 + 重新拷贝 60 次/秒，GPU 白烧 2.5 倍（实测 80~90% vs 48%）；
//   - 60 次发布里只有 24 次真内容，采样相位一直漂，3:2 节奏被打乱成 2/3/2/4，
//     眼睛看到的就是"一跳一跳"（2026-12-02 的定位过程见 dev_doc/frame-pacing.md）。
//   源间隔来自**容器的声明**（`engine::video_info_of`），所以开播第一帧就有正确节奏，
//   不存在"先按 60 跑、等估算出来再收"的空窗；
//   周期 = 源间隔 × 0.95（略微超前，保证新帧到的时候已经问过它），夹在 FASTEST..SLOWEST；
// - `Fps30` / `Fps60`：调用方显式选择固定节奏，覆盖上面的默认。合成模式下弹幕跟这个
//   节奏走，所以"要 60 弹幕"就是选 `Fps60`。

/// 出帧周期的下限（= 60Hz）。再快没有意义：宿主最密也就一个刷新周期一次。
const FASTEST: Duration = Duration::from_nanos(16_666_667);
/// 出帧周期的上限。慢于 20fps 就没道理了（没有任何内容源比这更慢还值得播）。
pub const SLOWEST: Duration = Duration::from_millis(50);

/// 由源的出帧间隔算出"引擎该多久渲一帧"（`FrameRate::Auto`）。
fn interval_for_source(source_interval: Option<Duration>) -> Duration {
    match source_interval {
        Some(interval) => interval.clamp(FASTEST, SLOWEST),
        // 容器没声明帧率（实时流、少数容器）：按最快跑 —— 宁可多问一次，也别让画面饿着。
        None => FASTEST,
    }
}

/// 固定 30fps 的周期（60Hz 宿主上正好两拍）。
const THIRTY_FPS: Duration = Duration::from_nanos(33_333_333);
/// **不可见时**的节拍：只喂音频 / 推进解码，不导出、不发布。
/// 音频环通常在 100ms 以上，60ms 一拍足够。
pub(super) const AUDIO_MARGIN: Duration = Duration::from_millis(60);
/// 按**设置**算"引擎多久渲一帧"。
///
/// - `Auto`：跟源的出帧节奏（`interval_for_source`）；
/// - `Fps30` / `Fps60`：固定目标，不再看源。
///
/// 固定值是**目标/上限**：源没有新帧时 `export_frame_dmabuf` 仍可能返回 `None`，
/// 宿主刷新率低于目标时也会被 host tick 限制。
pub(super) fn frame_interval(rate: FrameRate, source_interval: Option<Duration>) -> Duration {
    match rate {
        FrameRate::Auto => interval_for_source(source_interval),
        FrameRate::Fps30 => THIRTY_FPS,
        FrameRate::Fps60 => FASTEST,
    }
}
pub(super) struct Schedule {
    pub(super) frame: Tick,
    pub(super) progress: Tick, // 100ms
    /// 唤醒源是不是外部 vsync（Android 的 `Choreographer`，见 [`Self::set_vsync_driven`]）。
    vsync_driven: bool,
}

impl Schedule {
    pub(super) fn new() -> Self {
        /// 进度通道的节拍：**由引擎循环自己按墙钟数**，不依赖上游事件。
        ///
        /// 调度器取三条 deadline 里最早的一个，所以这个 100ms 只是其中一条，
        /// 不额外唤醒任何东西。和上游的 `PositionChanged` 解耦的好处是：
        /// 进度通道的可用性不再取决于"erika 会不会发某个事件、多久发一条"。
        const PROGRESS_EVERY: Duration = Duration::from_millis(100);
        Self {
            frame: Tick::new(FASTEST),
            progress: Tick::new(PROGRESS_EVERY),
            vsync_driven: false,
        }
    }

    /// 唤醒源换成外部 vsync（Android 默认，只有那边有真网格）。
    ///
    /// **一旦打开就是唯一来源**：没有"多久没收到就退回定时器"的降级路径（试过，代价是
    /// 一次整机停顿就把后面整场播放降级成相位漂）。
    ///
    /// 打开之后循环**不再自己睡到 frame deadline**：每格 vsync 都会把它叫醒一次
    /// （[`crate::core::cmd::CanvasCmd::Vsync`]），到点才渲、没到点就回去睡。
    ///
    /// 为什么要这样（而不是继续用 `next_wait`）：`Tick` 的 deadline 是**累加**出来的，
    /// 它和显示器的网格是两个独立时钟，拍频必然产生相位漂——实测 25fps（40ms = 2.4 格）
    /// 时相位每 200ms 扫完一圈，落在合成器截点后面的那些帧就晚一格上屏。
    /// 换成 vsync 叫醒之后，"什么时候可以上屏"这个问题的答案由显示器给，
    /// 内容 deadline 仍然精确（`mark()` 还是 `+= every`，媒体时间不受量化影响）。
    ///
    /// 只有 Android 会调它（`vsync_driven` 只有那边有真网格），别的平台编出来是死代码。
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(super) fn set_vsync_driven(&mut self, driven: bool) {
        self.vsync_driven = driven;
    }
    pub(super) fn is_vsync_driven(&self) -> bool {
        self.vsync_driven
    }

    /// `driven` = 是否由 vsync 叫醒（构造时定，运行期不变）。
    ///
    /// vsync 模式下循环**不再自己按 frame deadline 睡**：只按进度节拍（≤100ms）或来命令醒，
    /// 帧节拍交给每格 vsync（`CanvasCmd::Vsync`）去触发 `frame_due()`。
    /// 否则定时器会自己在 deadline 上醒来出帧，vsync 就白接了。
    pub(super) fn next_wait(&self, driven: bool) -> Duration {
        if driven {
            return self
                .progress
                .next
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(100))
                .max(Duration::from_millis(1));
        }
        self.frame
            .next
            .min(self.progress.next)
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1))
    }
    pub(super) fn frame_due(&self) -> bool {
        self.frame.due()
    }

    ///正常帧周期
    pub(super) fn frame_advance(&mut self) {
        self.frame.mark()
    }
    /// 命令改变了内容起点时用：deadline 不允许比"现在 + 一个周期"更远。
    /// 注意是**夹住上界**，不是重设成 now + every —— 后者会把拍子吸附到网格（25fps 掉成 20fps）。
    pub(super) fn frame_clamp(&mut self) {
        let upper = Instant::now() + self.frame.every;
        if self.frame.next > upper {
            self.frame.next = upper;
        }
    }
    ///等待取帧的周期，对齐之后变回正常周期
    pub(super) fn frame_backoff(&mut self) {
        self.frame.next = Instant::now() + Duration::from_millis(3)
    }
    pub(super) fn frame_hold_audio(&mut self) {
        self.frame.next = Instant::now() + AUDIO_MARGIN
    }

    pub(super) fn set_frame(&mut self, every: Duration) {
        self.frame.set_every(every);
        self.frame.mark();
    }
    /// 当前帧节拍周期（诊断 / "周期变了"判定用）。
    ///
    /// 现在循环里不再每轮比对周期（那句已被删掉），暂时没有调用方 —— 留着给诊断/调试用。
    #[allow(dead_code)]
    pub(super) fn frame_every(&self) -> Duration {
        self.frame.every
    }
    pub(super) fn progress_due(&self) -> bool {
        self.progress.due_at(Instant::now() + EARLY)
    }
    pub(super) fn progress_advance(&mut self) {
        self.progress.mark()
    }
}
/// 一个**节拍**：按固定周期回答"到点没有"，周期可以中途改。
///
/// 它**不调度、不唤醒** —— 驱动者是引擎循环(`run`)：循环睡到所有 `Tick` 里最早的
/// 那个 deadline（或者被事件叫醒），醒来后逐个问"到点没有"。所以：
///
/// - 三个节拍（`frame` / `audio` / `progress`）共享同一次唤醒，互不影响；
/// - 到点判断只是一次比较，不产生额外唤醒。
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
/// `due` + `mark` 仍然是两步：出帧那一拍必须在**真干完活之后**才 mark ——
/// 渲一帧可能失败、也可能本机压根没有出帧路径，那一次机会不该被提前吃掉。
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

/// 输出帧率目标。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FrameRate {
    /// 跟视频源：用**容器声明的帧率**（`TrackInfo::frame_rate`，24fps 的片子就 24）。
    ///
    /// 容器没声明时退到 60Hz（`FASTEST`）；纯音频文件由引擎侧退到 50ms（`SLOWEST`）
    /// （没有视频帧要渲，那个节拍只剩"泵音频"的作用）。
    #[default]
    Auto,
    /// 固定 30Hz。60Hz 宿主上正好每两拍一帧。
    Fps30,
    /// 固定 60Hz（一拍一帧）。
    ///
    /// 和 `Auto` / `Fps30` 不同，这一档的周期等于宿主刷新周期，两个等周期时钟会拍频，
    /// 所以它**不能只靠定时器**：`pump_frame` 用宿主的取帧计数（`FrameSlot::painted`）
    /// 做背压 + 相位伺服，撞到"上一帧还没被取走"就把下一拍推后一点，
    /// 几拍后自然对齐到"紧跟宿主取帧之后"。
    ///
    /// 实测：稳态 `paint ≈ 60/s`、`stalls ≈ 0`、`presented ≈ 60/s`；
    /// 6.4M 物理像素的窗口下受填充预算限制会掉到 ~50/s（见 dev_doc/frame-pacing.md）。
    Fps60,
}

impl FrameRate {
    /// 固定帧率对应的赫兹数；`Auto` 返回 `None`。
    pub fn as_hz(self) -> Option<u32> {
        match self {
            Self::Auto => None,
            Self::Fps30 => Some(30),
            Self::Fps60 => Some(60),
        }
    }
}

impl fmt::Display for FrameRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Fps30 => f.write_str("30"),
            Self::Fps60 => f.write_str("60"),
        }
    }
}

impl FromStr for FrameRate {
    type Err = String;

    /// 接受 `auto` / `source` / `video`、`30` / `30fps`、`60` / `60fps`（大小写不敏感）。
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim().to_ascii_lowercase();
        match value.as_str() {
            "auto" | "source" | "video" => Ok(Self::Auto),
            "30" | "30fps" => Ok(Self::Fps30),
            "60" | "60fps" => Ok(Self::Fps60),
            other => Err(format!(
                "无效的输出帧率 `{other}`（可选 auto / 30 / 45 / 60）"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing_and_display_round_trip() {
        for (text, rate) in [
            ("auto", FrameRate::Auto),
            ("AUTO", FrameRate::Auto),
            ("source", FrameRate::Auto),
            ("30", FrameRate::Fps30),
            ("30fps", FrameRate::Fps30),
            ("60", FrameRate::Fps60),
            ("60fps", FrameRate::Fps60),
        ] {
            assert_eq!(text.parse::<FrameRate>().unwrap(), rate);
        }
        assert_eq!(
            FrameRate::Fps30.to_string().parse::<FrameRate>().unwrap(),
            FrameRate::Fps30
        );
    }

    #[test]
    fn invalid_values_are_errors() {
        assert!("90".parse::<FrameRate>().is_err());
        assert!("".parse::<FrameRate>().is_err());
    }

    #[test]
    fn default_is_auto_and_hz_matches() {
        assert_eq!(FrameRate::default(), FrameRate::Auto);
        assert_eq!(FrameRate::Auto.as_hz(), None);
        assert_eq!(FrameRate::Fps30.as_hz(), Some(30));
        assert_eq!(FrameRate::Fps60.as_hz(), Some(60));
    }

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
    fn fixed_rates_ignore_the_source_interval() {
        let source = Some(Duration::from_nanos(41_666_667));
        assert_eq!(frame_interval(FrameRate::Fps30, source), THIRTY_FPS);
        assert_eq!(frame_interval(FrameRate::Fps60, source), FASTEST);
        // 没有源估计时也按设置走，不会被默认节拍顶掉。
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
}
