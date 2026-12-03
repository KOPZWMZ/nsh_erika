//! ⚠️ TEMP-PROBE 2026-12-02 卡顿调查：**整个文件都是临时诊断**，收尾时连同
//! `trace.rs`、`record_export`/`record_gdk_import` 的调用点一起删。
//!
//! 出帧链路上**没被 erika 统计覆盖**的两段耗时，供 `NSH_ERIKA_TRACE=1` 读。
//!
//! 为什么单独放一个模块：这两段一边在引擎线程（导出 dma-buf）、一边在 GTK 线程
//! （导入成 `GdkDmabufTexture`），持有时刻不同，只靠"最后一个值"就够诊断，
//! 所以用最轻的原子量，不引入锁、不参与任何业务逻辑。
//!
//! 读法：
//! - `export` 大 ⇒ 卡在**线性 dma-buf 的搬运**（erika 把渲染结果铺成线性内存）
//! - `gdk` 大 ⇒ 卡在**宿主侧导入**（GSK 把 dma-buf 变成纹理）
//! - 两个都小 ⇒ 卡在别处（合成/合成器）

use std::sync::atomic::{AtomicU64, Ordering};

/// 最近一次导出的耗时（微秒）。
static LAST_EXPORT_MICROS: AtomicU64 = AtomicU64::new(0);
/// 最近一次 GDK 导入的耗时（微秒）。
static LAST_GDK_IMPORT_MICROS: AtomicU64 = AtomicU64::new(0);
pub(crate) fn record_export(micros: u64) {
    LAST_EXPORT_MICROS.store(micros, Ordering::Relaxed);
}

pub(crate) fn record_gdk_import(micros: u64) {
    LAST_GDK_IMPORT_MICROS.store(micros, Ordering::Relaxed);
}

/// `(export_us, gdk_import_us)`，都可能是上一次的残留 —— 只用于"看量级"。
pub(crate) fn last() -> (u64, u64) {
    (
        LAST_EXPORT_MICROS.load(Ordering::Relaxed),
        LAST_GDK_IMPORT_MICROS.load(Ordering::Relaxed),
    )
}
