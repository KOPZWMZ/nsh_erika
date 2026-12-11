//! **所有诊断集中在这里**（开关：`NSH_ERIKA_TRACE=1`，任何非空、非 `0` 的值）。
//!
//! ⚠️ **这个模块不参与任何逻辑**。关掉时每个调用点只剩一次 `Option::is_some/as_mut`
//! 判断：没有分配、没有时间查询、没有日志格式化。往里加东西时守住这条 ——
//! 需要"每帧都算"的观测量不算诊断，不该放这里。
//!
//! # 这里只放「耗时」和「分布」
//!
//! **帧率 / 背压这类计数器不在这里**：它们已经是公共 API
//! （[`ViewSource::frame_counters`](crate::video::ViewSource::frame_counters) /
//! `ErikaPlayer::frame_counters`），随时可读、跨平台、调用方自己做差分。
//! 在探针里再打一遍只是重复，而且会让人误以为那是唯一来源。
//!
//! 探针只留下这两类 API 给不了的东西：
//!
//! - **耗时**：`busy`（宿主 tick 回调自己的活）、`export` / `gdk`（Linux 的 dma-buf
//!   平铺与 GSK 导入，全链路唯一没被 erika 统计覆盖的两段）；
//! - **分布**：`gaps[]` 把相邻 tick 的间隔按"丢了几个刷新周期"分桶 —— 这是判断
//!   「每帧都慢一点」还是「平时准、偶尔停三帧」的唯一手段，平均值看不出来。
//!
//! # [`TickProbe`]：宿主侧每秒一行
//!
//! ```text
//! NSH_ERIKA_TRACE=1 nsh run
//! [nsh-erika] tick ≈60/s paint ≈60/s maxgap=18ms stalls=0 gaps[准=60 +1=0 +2=0 +3↑=0] export=1.2ms gdk=0.4ms busy=0.8/2.1ms
//! ```
//!
//! - `tick`：宿主的**呈现时机**来了几次（Linux：GTK frame clock 回调；Windows：NSH 调 `draw`）；
//! - `paint`：真的把新画面换上去了几次（每 tick 至多一次）；
//! - `maxgap` / `stalls` / `gaps[...]`：这一秒的间隔分布；
//! - `busy`：tick 回调**自己**的耗时（不含等 vsync）。`busy ≈ 19ms` = 我们的活干不完；
//!   `busy ≈ 1ms` 但 `tick` 只有 52/s = 宿主/合成器没给到 60Hz；
//! - `export` / `gdk`：**只有 Linux 有值**（别的平台恒 0）。
//!
//! ⚠️ `tick` 彻底停了（最小化 / 控件卸载）时**每秒不会有任何输出** —— "这一行消失"本身就是结论。
//! ⚠️ 不要拿 `GdkFrameClock::fps()` 当基准：实测窗口被挡住、tick 掉到 1/s 时它照样报
//! 57.8 —— 那是 GTK 按 refresh interval 估的**显示器**刷新率，不是实际出帧率。
//!
//! macOS 的 tick 会来自 `CVDisplayLink`/`CAMetalLayer`，那时可以复用这套计数。

// ⚠️ TEMP-PROBE 2026-12-02 卡顿调查：本文件是临时诊断（`NSH_ERIKA_TRACE=1` 才跑），
// 收尾时连同 `core/timings.rs` 和调用点（`linux/frames.rs` / `windows/native_view.rs`）一起删。
use std::time::{Duration, Instant};

/// 统一的开关判断：`NSH_ERIKA_TRACE=1`（任何非空、非 `0` 的值）。
///
/// Android 上没有探针用它（那边的宿主侧统计不存在），编出来是死代码。
#[cfg_attr(target_os = "android", allow(dead_code))]
pub(crate) fn enabled() -> bool {
    std::env::var_os("NSH_ERIKA_TRACE")
        .map(|value| !value.is_empty() && value != "0")
        .unwrap_or(false)
}

/// 间隔分布的桶数：0 / 1 / 2 / 3+ 个丢失的刷新周期。
const GAP_BUCKETS: usize = 4;
/// 60Hz 的刷新周期（毫秒）。显示器不是 60Hz 时桶边界会整体偏移，
/// 但"整数倍"这个形状仍然是判据（见上一轮实测：50/66/83ms = 3/4/5 个周期）。
const REFRESH_MS: f64 = 1000.0 / 60.0;

/// 宿主侧的 tick 统计：每秒一行，回答"宿主到底掉没掉帧、慢在我们还是它"。
///
/// 两个平台共用（tick 的来源不同：Linux 是 GTK frame clock 的回调，Windows 是 NSH
/// 按需调的 `draw`），统计口径只保留两边都成立的部分：`tick` / `paint` / 间隔分布 / busy。
pub(crate) struct TickProbe {
    started: Instant,
    ticks: u32,
    paints: u32,
    last: Option<Instant>,
    max_gap: Duration,
    /// 这一秒的间隔分布：按"丢了几个刷新周期"分桶。
    ///
    /// 只看 `maxgap` 分不清两种卡顿 —— 「每帧都慢一点」和「平时准、偶尔停三帧」
    /// 的修法完全相反，而它们的最大值可能一样。按桶计数才看得出形状。
    gap_buckets: [u32; GAP_BUCKETS],
    /// 这一秒里 tick 回调**自身**的耗时（我们自己的活，不含等 vsync）。
    ///
    /// 这是最后一道分界：
    /// - `busy ≈ 19ms` ⇒ 我们自己每帧就干不完（看 export / gdk / 合成）
    /// - `busy ≈ 1~2ms` 但 tick 只有 52/s ⇒ 不是我们的活，是 GTK/合成器没给到 60Hz
    busy_sum: Duration,
    busy_max: Duration,
}

impl TickProbe {
    /// 开关打开时返回 `Some`，否则 `None`。
    pub(crate) fn from_env() -> Option<Self> {
        enabled().then(|| Self {
            started: Instant::now(),
            ticks: 0,
            paints: 0,
            last: None,
            max_gap: Duration::ZERO,
            gap_buckets: [0; GAP_BUCKETS],
            busy_sum: Duration::ZERO,
            busy_max: Duration::ZERO,
        })
    }

    /// 这一秒一共打了多少次 tick（算平均用）。
    fn gap_sum(&self) -> u32 {
        self.gap_buckets.iter().sum()
    }

    /// 记一次 tick 回调的自身耗时。
    pub(crate) fn note_busy(&mut self, busy: Duration) {
        self.busy_sum += busy;
        self.busy_max = self.busy_max.max(busy);
    }

    /// 记一次 tick；返回 `true` 表示该打印了（由调用方补上状态再调 [`Self::print`]）。
    pub(crate) fn tick(&mut self, now: Instant, painted: bool) -> bool {
        self.ticks += 1;
        self.paints += u32::from(painted);
        if let Some(last) = self.last {
            let gap = now.saturating_duration_since(last);
            self.max_gap = self.max_gap.max(gap);
            // 落到"丢了几个刷新周期"的桶：66ms 是 4 个周期 ⇒ 丢了 3 个
            let missed = (gap.as_secs_f64() * 1000.0 / REFRESH_MS).round() as i64 - 1;
            let bucket = missed.clamp(0, GAP_BUCKETS as i64 - 1) as usize;
            self.gap_buckets[bucket] += 1;
        }
        self.last = Some(now);
        now.saturating_duration_since(self.started) >= Duration::from_secs(1)
    }

    /// 打印这一秒的统计并清零。
    pub(crate) fn print(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.started);
        let per_second = |count: u32| f64::from(count) / elapsed.as_secs_f64();
        let (export_us, gdk_us) = crate::core::timings::last();
        // stalls = 这一秒里"没踩点"的间隔数（丢 1 个刷新周期以上）
        let stalls: u32 = self.gap_buckets[1..].iter().sum();
        eprintln!(
            "[nsh-erika] tick ≈{:.0}/s paint ≈{:.0}/s maxgap={:.0}ms stalls={} gaps[准={} +1={} +2={} +3↑={}] export={:.1}ms gdk={:.1}ms busy={:.1}/{:.1}ms",
            per_second(self.ticks),
            per_second(self.paints),
            self.max_gap.as_secs_f64() * 1000.0,
            stalls,
            self.gap_buckets[0],
            self.gap_buckets[1],
            self.gap_buckets[2],
            self.gap_buckets[3],
            export_us as f64 / 1000.0,
            gdk_us as f64 / 1000.0,
            // 平均 / 最大：平均告诉我们"稳态每帧多少活"，最大告诉我们"最坏那一帧"
            self.busy_sum.as_secs_f64() * 1000.0 / (self.gap_sum() as f64).max(1.0),
            self.busy_max.as_secs_f64() * 1000.0,
        );
        self.started = now;
        self.ticks = 0;
        self.paints = 0;
        self.max_gap = Duration::ZERO;
        self.gap_buckets = [0; GAP_BUCKETS];
        self.busy_sum = Duration::ZERO;
        self.busy_max = Duration::ZERO;
    }
}
