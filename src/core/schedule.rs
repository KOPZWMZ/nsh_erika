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

/// 出帧周期的上限。慢于 20fps 就没道理了（没有任何内容源比这更慢还值得播）。
pub const SLOWEST: Duration = Duration::from_millis(50);

/// 固定 30fps 的周期（60Hz 宿主上正好两拍）。
const THIRTY_FPS: Duration = Duration::from_nanos(33_333_333);

pub(super) struct Schedule {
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
            progress: Tick::new(PROGRESS_EVERY),
        }
    }

    /// `driven` = 是否由 vsync 叫醒（构造时定，运行期不变）。
    ///
    /// vsync 模式下循环**不再自己按 frame deadline 睡**：只按进度节拍（≤100ms）或来命令醒，
    /// 帧节拍交给每格 vsync（`CanvasCmd::Vsync`）去触发 `frame_due()`。
    /// 否则定时器会自己在 deadline 上醒来出帧，vsync 就白接了。
    pub(super) fn next_wait(&self) -> Duration {
        return self
            .progress
            .next
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(100))
            .max(Duration::from_millis(1));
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
