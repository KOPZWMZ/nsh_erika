//! 进度节拍（`Schedule` / `Tick`）。
//!
//! ⚠️ **出帧不归这里管**。什么时候渲一帧由引擎的 `content_due()` 决定：
//! 「媒体时间 ÷ 内容帧间隔」的整数商变没变 —— 没有设置、没有墙钟 deadline、
//! 没有相位（见 `engine.rs` 的 `content_due` 与 `content_index`）。
//!
//! 这里只剩一件事：**进度采样**（10Hz），纯给 UI 读位置用的，和画面节奏无关。
//!
//! 为什么进度还用墙钟 `Tick`：它是"每 100ms 采一次位置"的**时间采样**，
//! 天然属于墙钟；而画面时机已经交给显示端（每格敲一次门）+ 内容序号。
//!
//! ⚠️ 合成模式下弹幕速率 = 内容帧速率（弹幕和视频在同一块 surface 里）。
//! 想要"视频按内容 + 弹幕 60"，需要独立弹幕层，而不是任何帧率设置。

use std::time::{Duration, Instant};

const EARLY: Duration = Duration::from_millis(10); // 可以接受的提前量

/// 纯音频（没有视频轨）时用的"内容帧间隔"占位值。
///
/// 出帧判据需要一个大致的格子：没有画面时它只影响"多久泵一次音频"，
/// 50ms（20Hz）足够，也不需要和任何设置挂钩。
pub const AUDIO: Duration = Duration::from_millis(50);

pub(super) struct Schedule {
    pub(super) audio: Tick,
    pub(super) progress: Tick, // 100ms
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
}
/// 一个**节拍**：按固定周期回答"到点没有"，周期可以中途改。
///
/// 它**不调度、不唤醒** —— 驱动者是引擎循环(`run`)：循环睡到它的 deadline
/// （或者被命令叫醒），醒来后问一句"到点没有"。所以：
///
/// - 现在只有**一个** `Tick`（进度 10Hz）；出帧不走 `Tick`，走内容序号；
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
}
