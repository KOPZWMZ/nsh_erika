//! 节拍（`Schedule` / `Tick`）。三个各管一件事：
//!
//! | 节拍 | 周期 | 干什么 |
//! |---|---|---|
//! | `progress` | 100ms | 进度采样（纯给 UI 读位置） |
//! | `audio` | 50ms | 音频泵的兜底（没有画面时也在泵） |
//! | `frame` | 16ms | **出帧上限**（≈62.5Hz；只有 Linux / Windows 用） |
//!
//! 什么时候该渲一帧的判据不在这里（`engine.rs::content_due`）：Linux / Windows 是引擎合成
//! 弹幕，只要过了 16ms 上限就出；Android 只按内容帧序号（那边弹幕是独立层，视频按内容节奏
//! 走就够）—— 显示端按 vsync 敲门（120Hz 显示器就是每秒 120 次 `DisplayTick`），
//! Linux / Windows 的上限（16ms）把它们拦住。
//!
//! ⚠️ 合成模式下弹幕速率 = 出帧速率。想要"视频按内容 + 弹幕 60"，用独立弹幕层。

use std::time::{Duration, Instant};

const EARLY: Duration = Duration::from_millis(10); // 可以接受的提前量

/// 纯音频（没有视频轨）时用的"内容帧间隔"占位值。
///
/// 出帧判据需要一个大致的格子：没有画面时它只影响"多久泵一次音频"，
/// 50ms（20Hz）足够，也不需要和任何设置挂钩。
pub const AUDIO: Duration = Duration::from_millis(50);

/// 出帧上限（Linux / Windows；Android 不用）：**16ms ≈ 62.5 帧/秒**（不是精确的 16.667ms/60 帧）。
///
/// 显示端按 vsync 敲门 —— 120Hz 的显示器就是每秒 120 次 `DisplayTick`；这里把出帧夹住。
///
/// 为什么留 ~0.67ms 的余量而不是写 16.667：vsync 回调带抖动、面板的实际帧周期也不准
/// （60Hz 面板实测 16.60~16.66ms，60.24Hz 的 16.6），严格 16.667 会把这些"差一点点"的
/// tick 全判掉 —— 抖 ±0.2ms 就把 60 打到 ~45。用 16ms 则 60Hz / 60.24Hz 都每拍命中。
/// 代价：120Hz 上不是严格 2:1，平均 62.5 帧、偶尔夹一个 8.33ms 的间隔。
///
/// **必须是相位累加的 [`Tick`]**，不能用"距上一帧多久"：后者在 120Hz 的 tick 网格上
/// 量到 16.6ms 就跳到第 3 格（≈41Hz），而且一直歪下去。
pub const FRAME_CAP: Duration = Duration::from_millis(16);

pub(super) struct Schedule {
    pub(super) audio: Tick,
    pub(super) progress: Tick, // 100ms
    frame: Tick,               // 16ms：出帧上限（≈62.5Hz）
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
            audio: Tick::new(AUDIO),
            progress: Tick::new(PROGRESS_EVERY),
            frame: Tick::new(FRAME_CAP),
        }
    }

    /// 循环最多睡多久。
    ///
    /// 只有一条 deadline（进度），所以这里就是"到下一次进度采样还有多久"，上限 100ms。
    /// **画面不靠它醒**：每一格由显示端敲一次门（`ErikaCmd::DisplayTick`）。
    pub(super) fn next_wait(&self) -> Duration {
        let now = Instant::now();
        self.progress
            .next
            .saturating_duration_since(now)
            .min(self.audio.next.saturating_duration_since(now))
            .max(Duration::from_millis(1))
    }
    pub(super) fn audio_due(&self) -> bool {
        self.audio.due_at(Instant::now() + EARLY)
    }
    pub(super) fn audio_reset(&mut self) {
        self.audio.reset();
    }
    pub(super) fn progress_due(&self) -> bool {
        self.progress.due_at(Instant::now() + EARLY)
    }
    pub(super) fn progress_advance(&mut self) {
        self.progress.mark()
    }
    /// 到 16ms（≈62.5Hz）上限了没有（Linux / Windows 用）。**不带自带的 [`EARLY`]** —— 那 10ms 是给 10Hz
    /// 采样用的，用在这儿 `8.33 + 10 > 16`，120Hz 的 tick 会全部通过；`FRAME_CAP` 自己
    /// 已经留了 0.67ms 的余量。
    pub(super) fn frame_due(&self) -> bool {
        self.frame.due_at(Instant::now())
    }
    /// 真出完这一帧之后才调（在 `run` 里 `pump_frame()` 之后，和 `audio_reset` 同处）。
    pub(super) fn frame_mark(&mut self) {
        self.frame.mark()
    }
}
/// 一个**节拍**：按固定周期回答"到点没有"，周期可以中途改。
///
/// 它**不调度、不唤醒** —— 驱动者是引擎循环(`run`)：循环睡到它的 deadline
/// （或者被命令叫醒），醒来后问一句"到点没有"。所以：
///
/// - 三个 `Tick`：进度 10Hz / 音频 20Hz / 出帧上限 16ms（还有内容序号判据在 `engine.rs`）；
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
    pub(super) fn reset(&mut self) {
        self.reset_at(Instant::now());
    }
    fn reset_at(&mut self, now: Instant) {
        self.next = now + self.every
    }
    /// 记一拍：在**计划时间上**推一个周期。
    pub(super) fn mark(&mut self) {
        self.mark_at(Instant::now());
    }

    fn due_at(&self, now: Instant) -> bool {
        now >= self.next
    }

    fn mark_at(&mut self, now: Instant) {
        let next = self.next + self.every;
        if next <= now {
            // 落后太多：只补一次，然后重新对齐。
            self.reset_at(now);
            return;
        }
        self.next = next;
    }
}

#[cfg(test)]
mod tests {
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
    fn the_frame_cap_keeps_a_120hz_tick_grid_at_about_60() {
        // 显示端 120Hz：每 8.33ms 一次 `DisplayTick`。16ms 的上限 → 平均 62.5 帧/秒
        // （间隔 1~2 格，偶尔一个 8.33ms）。
        // 用"距上一帧多久"来夹会在这里掉到 41Hz（量到 16.6ms 差 0.1ms 就跳到第 3 格，
        // 而且一直歪下去），所以必须是相位累加。
        let mut tick = Tick::new(FRAME_CAP);
        let grid = Duration::from_nanos(8_333_333);
        let start = Instant::now();
        let mut hits = Vec::new();
        for index in 0..240u32 {
            let now = start + grid * index;
            if tick.due_at(now) {
                tick.mark_at(now);
                hits.push(index);
            }
        }
        let gaps: Vec<u32> = hits.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert!(
            gaps.iter().all(|gap| *gap == 1 || *gap == 2),
            "120Hz 的 tick 网格上间隔只能是 1 或 2 格：{gaps:?}"
        );
        // 16ms 的上限 = 62.5 帧/秒（留了抖动余量，不是精确 60）：2 秒约 125 帧。
        let fps = hits.len() as f64 / 2.0;
        assert!(
            (60.0..=62.5).contains(&fps),
            "120Hz 上应夹在 60~62.5fps，实际 {fps}"
        );
    }

    #[test]
    fn the_frame_cap_survives_vsync_jitter() {
        // 60Hz 面板的 vsync 回调带抖动（实测 ±0.2ms）：若上限写死 16.667ms，这些"差一点点"
        // 的 tick 全被判掉，60 直接掉到 ~45（一半是 2 格间隔）；16ms 的余量就足够一拍不丢。
        let mut tick = Tick::new(FRAME_CAP);
        let start = Instant::now();
        let mut now = start;
        let mut hits = 0;
        for index in 0..600u32 {
            if tick.due_at(now) {
                tick.mark_at(now);
                hits += 1;
            }
            // ±0.3ms 交替抖动
            let wobble = if index % 2 == 0 { -300_000i64 } else { 300_000 };
            now += Duration::from_nanos((16_666_667i64 + wobble) as u64);
        }
        assert_eq!(hits, 600, "60Hz 带抖动时不该丢拍");
    }
}
