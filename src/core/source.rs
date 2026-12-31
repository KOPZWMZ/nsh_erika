//! 帧源（[`ViewSource`]）：**显示侧句柄**。
//!
//! 一个会话同时被两拨人看见：app 的 [`ErikaPlayer`](crate::ErikaPlayer) 拿**控制面**
//! （命令通道 + 直读），平台控件只拿 [`ViewSource`]（帧邮箱 + 出帧请求 + 命令通道）。
//! 后者**拿不到任何播放控制**，和 media_kit 的 `VideoController` 一个角色。
//!
//! ## 号与查找表
//!
//! 平台层只能收 JSON（`native(...).prop("source", …)`），所以它拿的是一个**号**。
//! 号空间（发号 + `号 → ViewSource` 的表）在 [`registry`](crate::core::registry)；
//! 会话创建时登记、销毁时摘表。本文件只负责"帧这一侧长什么样"。
//!
//! **每个平台一条出帧路径**：Linux 是 erika 导出的线性 dma-buf，没有 CPU 回读兜底 ——
//! 宿主（GTK/GSK）导不进来就没画面 —— 这个库不提供任何 CPU 回读兜底。
//!
//! ## 帧载荷：`FrameImage`
//!
//! 帧槽装的是 [`FrameImage`]，不是某个平台的原生句柄类型 —— 这样帧槽的读写口
//! （`publish` / `current` / `frame_snapshot` / `has_frame`）在所有平台是同一套代码。
//! 各平台的"这一帧长什么样"由各自的变体表示：
//!
//! - Linux：`Dmabuf(erika::DmabufFrame)`，即 `export_frame_dmabuf` 的产物（一个 fd +
//!   stride/offset/尺寸）；
//! - Windows：`SharedTexture`，erika 发布的 D3D11 共享纹理（`*mut c_void` 的 `IUnknown`）——
//!   d3d11 渲染器没有 `export_frame_texture`，只能借它给 Flutter 准备的那条出口。
//!
//! 控件侧按平台各取各的（Linux 在 `linux/frames.rs` 里 `as_dmabuf()` → `GdkDmabufTexture`）。
//!
//! 两边的变体各自只在对应平台编译，帧槽本身没有平台分支。

use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use actor_lite::ActorHandle;

use crate::core::cmd::ErikaCmd;
use crate::core::engine::ErikaEngine;
/// 一帧的画面载荷：各平台一份变体。
///
/// 帧槽的读写口（`publish` / `current` / `frame_snapshot` / `has_frame`）在任何平台都是
/// 同一件事，分平台的只有"怎么得到一帧"和"怎么把它画出来" —— 所以是一个枚举，而不是把
/// 整条帧槽按平台 cfg 掉。
///
/// 两边的产物都是**GPU 纹理**，只是交给宿主的方式不同：
///
/// - Linux：erika `export_frame_dmabuf` 导出的线性 dma-buf（一个 fd）；
/// - Windows：erika 的 D3D11 共享纹理（`IUnknown`，`GetSharedengine` 后可被宿主 device 打开）。
///
/// Windows 走共享纹理，是因为上游 d3d11 渲染器没有 `export_frame_texture`
/// （见 `windows/native_view.rs`）。
pub enum FrameImage {
    /// erika 导出的线性 dma-buf（`export_frame_dmabuf` 的产物，四平面打包成一块，
    /// 按 `stride` 分行、`offset` 起头）。
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    Dmabuf(erika::DmabufFrame),
    /// erika 发布的 D3D11 共享纹理（`windows_flutter_texture_iunknown` 的产物）。
    #[cfg(target_os = "windows")]
    SharedTexture(crate::windows::frame::SharedTexture),
}

impl FrameImage {
    /// dma-buf 载荷；不是 dma-buf（别的平台的帧）时 `None`。
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    pub fn as_dmabuf(&self) -> Option<&erika::DmabufFrame> {
        match self {
            Self::Dmabuf(frame) => Some(frame),
        }
    }

    /// 共享纹理载荷；不是共享纹理时 `None`。
    #[cfg(target_os = "windows")]
    pub fn as_shared_texture(&self) -> Option<&crate::windows::frame::SharedTexture> {
        match self {
            Self::SharedTexture(frame) => Some(frame),
        }
    }
}

/// 把 `aspect` 的矩形**内接**到 `width × height` 的框里，返回内接尺寸（不居中）。
///
/// 全库唯一的"按比例内接"公式：引擎用它算导出尺寸，Windows 控件用它算 D2D 摆放矩形
/// （`fit_rect` 只在这之上多了"居中"一步）。**别再就地写第三份** —— 两份就够漂了。
///
/// `aspect` 未知/非法、或任一边 ≤ 0 时整框返回（不做除法）。
pub(crate) fn fit_size(aspect: Option<f32>, width: f32, height: f32) -> (f32, f32) {
    let Some(aspect) = aspect.filter(|aspect| aspect.is_finite() && *aspect > 0.0) else {
        return (width, height);
    };
    if width <= 0.0 || height <= 0.0 {
        return (width, height);
    }
    // 框比视频宽 → 高度顶满、左右留边；否则宽度顶满、上下留边。
    if width / height > aspect {
        (height * aspect, height)
    } else {
        (width, width / aspect)
    }
}

/// 引擎出帧尺寸（物理像素，取整）。
///
/// 就是画布内接**目标比例**后的尺寸，**不再按像素数封顶** —— 4K 窗口就按 4K 出帧。
///
/// 目标比例默认是视频自己的比例（导出帧不含黑边）；设置了
/// [`ErikaPlayer::set_canvas_aspect`](crate::ErikaPlayer::set_canvas_aspect) 之后
/// 就是 [`CanvasAspect`] 里那个固定比例，视频在导出帧内部内接、多出来的留黑 ——
/// 配合 `SubtitleLayout::Output` 字幕就能落进黑边里。
pub(crate) fn export_size(aspect: Option<f32>, width: u32, height: u32) -> (u32, u32) {
    let (width, height) = fit_size(aspect, width as f32, height as f32);
    (
        width.round().max(1.0) as u32,
        height.round().max(1.0) as u32,
    )
}

/// 画布比例：引擎出帧画布（导出帧）的目标宽高比。
///
/// - [`Source`](Self::Source)（默认）= 跟片源：导出帧就是视频自己的比例，没有黑边；
/// - 固定比例：导出画布固定成该比例，视频在内部内接留黑，**字幕也会自动**切到整块
///   输出画布（`SubtitleLayout::Output`）。
///
/// 只有 **Linux（dma-buf）与 Windows（共享纹理）** 有导出几何（控件按比例算
/// `export_size`）；**Android 没有**（画布就是元素盒子），那边这个设置只剩字幕
/// 坐标空间那一步。
///
/// ```ignore
/// use nsh_erika::CanvasAspect;
/// player.set_canvas_aspect(CanvasAspect::Ratio4x3);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CanvasAspect {
    /// 跟片源（默认）：导出帧就是视频自己的比例，没有黑边。
    #[default]
    Source,
    /// 4:3。
    Ratio4x3,
    /// 16:9。
    Ratio16x9,
    /// 21:9（超宽）。
    Ratio21x9,
}

impl CanvasAspect {
    /// 固定比例的宽高比数值；[`Source`](Self::Source) 返回 `None`（= 跟片源）。
    pub fn ratio(self) -> Option<f32> {
        match self {
            Self::Source => None,
            Self::Ratio4x3 => Some(4.0 / 3.0),
            Self::Ratio16x9 => Some(16.0 / 9.0),
            Self::Ratio21x9 => Some(21.0 / 9.0),
        }
    }
}

/// 帧邮箱：1 格、最后写入者胜。
///
/// 不走 actor 的 State/Progress：那两条是 `watch`（通知所有观察者"变了"），而帧是
/// **取货** —— 消费者每帧来拉，不需要"状态广播"。
///
/// 但"有货了"这**一件事**要通知：[`FrameSlot::waker`]。Linux 上没人注册（GTK frame clock
/// 每帧自己来取）;Windows 上控件注册 `ComponentContext::redraw()`,于是发布一帧就重绘一帧
/// —— 没有它,`draw` 是按需调用的,画面就只能等下一次交互才更新。
pub(crate) struct FrameSlot {
    // 载荷是平台无关的 `FrameImage`：Linux 装 dma-buf，其它平台的变体等各自接上。
    texture: Mutex<Option<Arc<FrameImage>>>,
    /// 每写一次 +1。渲染层靠它跳过"同一帧的重复建纹理"。
    generation: AtomicU64,
    painted: AtomicU64,
    /// 有新帧时叫醒宿主（Windows 的控件在这里注册 `ComponentContext::redraw`）。
    ///
    /// Linux 不需要：GTK frame clock 每帧自己敲门，控件按 tick 拉就行。
    /// Windows 的 `draw` 是**按需重绘**的，没有 frame clock —— 控件自己续帧只能二选一：
    /// 空转（实测把整窗重绘推到 4400/s）或者断链。所以"发布了新帧"必须由**发布方**推给宿主。
    #[cfg(target_os = "windows")]
    waker: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// 视频原始尺寸 `(w << 32) | h`；0 = 还不知道。引擎写、控件每帧读。
    ///
    /// 放这里而不是 `ErikaStatus`：它是**帧的元信息**，控件每帧都要，而状态通道的语义是
    /// "变了才发"。一次写 + 每帧原子读，比每帧填结构体再判等便宜得多。
    video_size: AtomicU64,
    /// 上游累计的解码帧数（镜像 `PresenterStats::decoded_video_frames`）。
    decoded: AtomicU64,
    /// 上游累计的**交付**帧数（镜像 `PresenterStats::rendered_video_frames`）。
    rendered: AtomicU64,
}

/// 引擎侧的帧计数器快照（**单调递增，不清零**）。
///
/// 两个数都是**镜像上游的累计值**，但口径不同 —— 这是最容易看错的地方：
///
/// | 字段 | 上游数的是什么 | 正常态（按内容出帧） |
/// |---|---|---|
/// | `rendered` | 每一拍**真的画了一张图**（重复渲同一帧也算） | ≈ 内容帧率（25fps → 25/s） |
/// | `decoded` | **真的解出了几帧新内容** | ≈ 内容帧率 |
///
/// 正常态两者应该**相等**（每个内容帧恰好画一次）。`rendered > decoded` 说明有重复渲染
/// （不该再有）；`decoded > rendered` 才是"解出来了没画出去"（背压 / 跟不上）。
///
/// 三平台都有值，包括 Android —— 那边 erika 直画窗口、我们拿不到帧载荷，但上游照样会数。
///
/// 用法：**调用方自己存上一次的值做差分**，没有"每秒清零"这种入口 ——
/// 读者去写生产者的计数器必然丢计数。
///
/// ```ignore
/// let mut last: Option<(FrameCounters, Instant)> = None;
/// // 每秒一次：
/// let now = Instant::now();
/// let cur = source.frame_counters();
/// if let Some((prev, at)) = last {
///     let dt = now.duration_since(at).as_secs_f64();
///     let out = cur.rendered.saturating_sub(prev.rendered) as f64 / dt;
///     let dec = cur.decoded.saturating_sub(prev.decoded) as f64 / dt;
///     eprintln!("render {out:.1}/s  decode {dec:.1}/s");
/// }
/// last = Some((cur, now));
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameCounters {
    /// **解出**的帧数（上游 `decoded_video_frames`）：只有真的解出新内容才 +1。
    ///
    /// 它才是"视频真正的帧率"—— 24fps 的源就是 ≈24/s。
    pub decoded: u64,
    /// **引擎出帧次数**（上游 `rendered_video_frames`）：每调一次
    /// `export_frame_dmabuf` / `render_tick` 就 +1，**包含宿主没接住、被帧槽合并掉的帧**。
    ///
    /// 所以它是"节拍"，不是"上屏率" —— 想看真正画到屏幕上多少帧用 [`Self::presented`]。
    pub rendered: u64,
    /// **真正上屏**的次数：宿主把新帧换上去的那一刻 +1（Android 上由引擎在
    /// erika 真的提交到窗口时镜像过来）。
    ///
    /// 和 [`Self::decoded`] 的比值 = 同一帧被重复呈现了几遍；
    /// 和 [`Self::rendered`] 的差 = 白渲的量（见 [`Self::wasted`]）。
    pub presented: u64,
}

impl FrameCounters {
    /// 渲了但没上屏的帧数（被帧槽合并 / 宿主没接住）。
    ///
    /// 持续 > 0 说明引擎发的比宿主接的快：要么伺服在推后相位，要么合成预算不够。
    pub fn wasted(&self) -> u64 {
        self.rendered.saturating_sub(self.presented)
    }
}

impl FrameSlot {
    pub(crate) fn new() -> Self {
        Self {
            texture: Mutex::new(None),
            generation: AtomicU64::new(0),
            painted: AtomicU64::new(0),
            #[cfg(target_os = "windows")]
            waker: Mutex::new(None),
            video_size: AtomicU64::new(0),
            decoded: AtomicU64::new(0),
            rendered: AtomicU64::new(0),
        }
    }
    /// 宿主：我取走了这个代号。
    /// 宿主：真的把新帧换上屏幕了（Linux 换纹理 / Windows 重建位图那一刻）。
    pub(crate) fn mark_taken(&self) {
        self.painted.fetch_add(1, Relaxed);
    }

    /// Android：没有"宿主取帧"这一步（erika 直接提交到 `ANativeWindow`），
    /// 所以把上游的 `rendered_video_frames` 直接镜像过来 —— 那边每提交一帧就 +1，
    /// 语义正好等于"上屏次数"。
    #[cfg(target_os = "android")]
    pub(crate) fn mirror_presented(&self, rendered: u64) {
        self.painted.store(rendered, Relaxed);
    }
    pub(crate) fn get_counters(&self) -> FrameCounters {
        FrameCounters {
            decoded: self.decoded.load(Ordering::Relaxed), // ← 拷的是 u64
            rendered: self.rendered.load(Ordering::Relaxed),
            presented: self.painted.load(Ordering::Relaxed),
        }
    }
    pub(crate) fn set_counters(&self, decoded: u64, rendered: u64) {
        self.decoded.store(decoded, Ordering::Relaxed); // ← 幂等镜像
        self.rendered.store(rendered, Ordering::Relaxed);
    }

    pub(crate) fn set_video_size(&self, size: Option<(u32, u32)>) {
        let packed = size.map_or(0, |(w, h)| (u64::from(w) << 32) | u64::from(h));
        self.video_size.store(packed, Ordering::Release);
    }

    /// 控件侧：视频原始尺寸，`None` = 还不知道。
    pub(crate) fn video_size(&self) -> Option<(u32, u32)> {
        let packed = self.video_size.load(Ordering::Acquire);
        (packed != 0).then(|| ((packed >> 32) as u32, packed as u32))
    }

    /// 引擎侧：写入新帧（替换旧的 → 旧的那个随引用计数归零回收，fd 随之关闭）
    pub(crate) fn publish(&self, frame: Arc<FrameImage>) {
        {
            let mut g = self.lock();
            *g = Some(frame);
            self.generation.fetch_add(1, Ordering::Release);
        }
        #[cfg(target_os = "windows")]
        self.wake_host();
    }

    /// 两侧都能调：open / stop 时作废当前帧
    pub(crate) fn clear(&self) {
        {
            let mut g = self.lock();
            *g = None;
            self.generation.fetch_add(1, Ordering::Release);
        }
        // 画面被作废了（open / stop）：也认宿主重绘一次，把上一张撤掉。
        #[cfg(target_os = "windows")]
        self.wake_host();
    }

    /// 注册"有新帧时叫醒宿主"的回调（只有 Windows 的控件注册；Linux 走 GTK frame clock）。
    #[cfg(target_os = "windows")]
    pub(crate) fn set_waker(&self, waker: Arc<dyn Fn() + Send + Sync>) {
        *self.waker.lock().unwrap_or_else(|p| p.into_inner()) = Some(waker);
    }
    #[cfg(target_os = "windows")]
    pub(crate) fn has_waker(&self) -> bool {
        self.waker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    /// 摘掉叫醒回调（控件卸载时）。不摘的话回调会一直攥着宿主的 `ComponentContext`，
    /// 而播放句柄可能比视图活得久。
    #[cfg(target_os = "windows")]
    pub(crate) fn clear_waker(&self) {
        *self.waker.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// 叫醒宿主。**不在持锁时调**：回调会进宿主的 UI 线程，别和数据锁绞在一起。
    ///
    /// 这个方法**两平台都编译**：`publish` / `clear` 都会调它，没插头时是个空操作
    /// （Linux 永远没插头 —— `set_waker` 那对方法是 Windows 专属的）。
    #[cfg(target_os = "windows")]
    fn wake_host(&self) {
        let waker = self.waker.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    /// 现在槽里有没有帧（零成本，不 clone）。
    pub(crate) fn has_frame(&self) -> bool {
        self.lock().is_some()
    }

    /// 渲染层：一次拿到「代号 + 帧」
    pub(crate) fn current(&self) -> (u64, Option<Arc<FrameImage>>) {
        let g = self.lock();
        (self.generation.load(Ordering::Acquire), g.clone())
    }

    fn lock(&self) -> MutexGuard<'_, Option<Arc<FrameImage>>> {
        self.texture.lock().unwrap_or_else(|p| p.into_inner()) // 毒化了继续用
    }
}

/// 弹幕邮箱：装的是 presenter 的**规划窗口快照**（和可选的逐字形计划）。
///
/// 为什么不是"每帧一发布的结果"：宿主每帧要的是"**这一刻**的布局"，而发布是跨线程的
/// （引擎线程算完 → UI 线程读），那一跳有排队延迟 —— 宿主偶尔会连续两次读到同一个
/// `media_time`，重录出来的绘制和上一帧一模一样，**没有变化就没有新帧**，上屏掉一格。
///
/// 所以发布的是**窗口本身**（`erika` 的 `DfmPreparedLayout` + 它的代号，窗口变了才换）：
/// 宿主拿它 + **自己读到的** `media_time` 查布局 —— 和旧独立层
/// "`player.position()` + `frame_layout(position)`"同构。
/// presenter 交出来的窗口 + 代号（`erika` 那边就是一个二元组）。
pub(crate) type DanmakuWindow = (Arc<erika::danmaku::DfmPreparedLayout>, u64);

pub(crate) struct DanmakuSlot {
    /// 普通 `RwLock`：写只发生在换窗口时（约一秒一次），读是每显示帧一次。
    /// 两个方向都极短，锁竞争可以忽略；比原子指针少一个依赖。
    prepared: std::sync::RwLock<Option<Arc<DanmakuWindow>>>,
}

impl DanmakuSlot {
    pub(crate) fn new() -> Self {
        Self {
            prepared: std::sync::RwLock::new(None),
        }
    }

    /// 引擎侧：换窗口（`None` = 清空，换了弹幕源 / 退回合成模式）。
    pub(crate) fn publish_prepared(&self, prepared: Option<Arc<DanmakuWindow>>) {
        *self
            .prepared
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = prepared;
    }

    pub(crate) fn prepared(&self) -> Option<Arc<DanmakuWindow>> {
        self.prepared
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 清空（退回合成模式 / 换源）。
    pub(crate) fn clear(&self) {
        *self
            .prepared
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

/// 一帧的请求参数（渲染层 → 引擎）。
///
/// `export` 是引擎真正出帧的尺寸 —— 视频宽高比在画布里的**内接矩形**（见
/// `component.rs::export_size`）。有 letterbox 时两者不同：竖版控件里放 16:9 的片子，
/// 导出尺寸比画布小一半以上。`ContentFit::Contain` 负责把这张图摆回画布中间。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CanvasSize {
    /// 引擎出帧尺寸（画布内接视频比例后的尺寸）。
    pub export: (u32, u32),
    /// DPI 缩放：物理像素 / 逻辑像素。
    pub scale: f64,
}

impl Default for CanvasSize {
    fn default() -> Self {
        Self {
            export: (0, 0),
            scale: 1.0,
        }
    }
}

/// 渲染层 → 引擎 的请求。**不含 uri**——那是句柄自己的去重缓存。
#[derive(Clone)]
pub(crate) struct Canvas {
    /// 画布 + 导出尺寸 + DPI。低频，用锁。
    pub(crate) size: Arc<Mutex<CanvasSize>>,
    /// 目标画布比例（默认 [`CanvasAspect::Source`] = 跟片源）。引擎写、平台控件读：
    /// 控件按它算 [`export_size`]，导出帧里因此带黑边。
    ///
    /// Android 不写它（画布就是元素盒子，没有导出几何）。
    aspect: Arc<Mutex<CanvasAspect>>,
}

impl Canvas {
    pub(crate) fn new() -> Self {
        Self {
            size: Arc::new(Mutex::new(CanvasSize::default())),
            aspect: Arc::new(Mutex::new(CanvasAspect::Source)),
        }
    }

    pub(crate) fn size(&self) -> MutexGuard<'_, CanvasSize> {
        self.size.lock().unwrap_or_else(|p| p.into_inner())
    }
    pub(crate) fn has_size(&self) -> bool {
        let canvas_size = self.size();
        canvas_size.export.0 > 0 && canvas_size.export.1 > 0
    }
    pub(crate) fn aspect(&self) -> CanvasAspect {
        *self.aspect.lock().unwrap_or_else(|p| p.into_inner())
    }
    #[cfg(not(target_os = "android"))]
    pub(crate) fn set_aspect(&self, aspect: CanvasAspect) {
        *self.aspect.lock().unwrap_or_else(|p| p.into_inner()) = aspect;
    }
}

/// 一个会话的**视图侧**：帧槽 + 画布几何 + 命令通道。
///
/// 平台控件（Linux `FrameBinder` / Windows `draw`）只认它，每帧做两件事：
/// [`set_canvas_size`](Self::set_canvas_size)（把画布尺寸告诉引擎）+ [`frame_snapshot`](Self::frame_snapshot)
/// （取货）。**控件不再"要帧"** —— 出帧由引擎自己的节拍驱动，控件的 tick / `draw`
/// 只是呈现时机。Windows 另用 `is_alive()` 判断引擎还在不在。
///
/// 它**不拥有**引擎（没有守卫）：命令通道只是个取消令牌的接收方，`stop()` 之后会
/// 静默失败。控件侧导入失败之类的信号同样走它。
///
/// 它由号空间（`core::registry`）按号保管 —— 会话创建时登记、销毁时摘表。
#[derive(Clone)]
pub struct ViewSource {
    id: u64,
    frames: Arc<FrameSlot>,
    canvas: Canvas,
    engine: ActorHandle<ErikaEngine>,
    bound: Arc<AtomicBool>,
}

impl ViewSource {
    pub(crate) fn new(
        id: u64,
        frames: Arc<FrameSlot>,
        canvas: Canvas,
        engine: ActorHandle<ErikaEngine>,
    ) -> Self {
        Self {
            id,
            frames,
            canvas,
            engine,
            bound: Arc::new(AtomicBool::new(false)),
        }
    }
    /// 引擎还在不在跑。`ErikaSession::drop` 之后变 `false` —— 帧回调据此收工。
    ///
    /// 只有 Windows 控件用：Linux 的 tick 回调靠 `FrameBinder` 自己的 `ticking` 停，
    /// Android 根本不在宿主侧取帧。
    #[cfg(target_os = "windows")]
    pub(crate) fn is_alive(&self) -> bool {
        self.engine.is_alive() // 引擎还在跑（stop() 之后会变 false）
    }

    /// 按 `source` 号找回视图侧。控件专用：号无效（从没注册 / 会话已销毁）时返回 `None`。
    pub(crate) fn resolve(id: u64) -> Option<Self> {
        let source = crate::core::registry::resolve(id)?;
        source.bound.store(true, Ordering::Relaxed); // 克隆共享同一个 Arc，注册表里那份也变了
        Some(source)
    }
    /// 帧计数器快照（`decoded` / `rendered`，单调递增）。
    ///
    /// **不做差分、不清零**：调用方自己记住上一次的值，用 `Δ/Δt` 算速率即可。
    /// 见 [`FrameCounters`] 的文档。
    pub fn frame_counters(&self) -> FrameCounters {
        self.frames.get_counters()
    }
    pub(crate) fn is_bound(&self) -> bool {
        self.bound.load(Ordering::Relaxed)
    }

    /// 视频原始宽高比（没打开 / 没有视频轨时为 `None`）。控件用它算内接矩形。
    pub(crate) fn video_aspect(&self) -> Option<f32> {
        let (width, height) = self.frames.video_size()?;
        (width > 0 && height > 0).then(|| width as f32 / height as f32)
    }

    /// 目标画布比例（[`CanvasAspect::Source`] = 跟片源）。控件算 [`export_size`] 时优先用它。
    pub(crate) fn aspect(&self) -> CanvasAspect {
        self.canvas.aspect()
    }

    /// 控件侧导入 dma-buf 失败时调：告诉引擎本机出不了帧（写进状态、发 Error 事件；
    /// 引擎不锁死，仍会继续尝试）。
    ///
    /// 只在**第一次**调用有意义（引擎那边一次性置上），但重复调用无害。
    pub(crate) fn report_video_unavailable(&self, reason: String) {
        let _ = self.engine.send_cmd(ErikaCmd::VideoUnavailable(reason));
    }

    /// 注册"有新帧时叫醒宿主"的回调。
    ///
    /// Windows 的控件在拿到 `source` 时注册（`ComponentContext` 是 `Send + Sync`，可以从
    /// 引擎线程调 `redraw()`）；Linux 的控件不注册 —— 它有 GTK frame clock。
    #[cfg(target_os = "windows")]
    pub(crate) fn set_host_waker(&self, waker: std::sync::Arc<dyn Fn() + Send + Sync>) {
        self.frames.set_waker(waker);
    }

    /// 告诉引擎"画布多大"：出帧尺寸（视频比例内接之后的**物理像素**）+ DPI 缩放。
    ///
    /// 这是**几何输入，不是要帧的请求** —— 出不出帧、多久出一帧由引擎自己的节拍决定
    /// （见 `engine/render.rs::pump_frame`）。控件的 `draw` / GTK tick 里每帧调一次即可：
    /// 幂等，代价是一把无竞争的锁。
    ///
    /// 为什么非要宿主告诉它：引擎只知道"视频原始尺寸"，不知道该往多大的画布里出帧；
    /// `export` 是视频比例在画布里的内接矩形，引擎据此决定真实出帧分辨率，也拿它当
    /// libass 的 `PlayRes` —— 所以这个值变，字幕/弹幕的排版视口也跟着变。
    pub fn set_canvas_size(&self, canvas_size: CanvasSize) {
        *self.canvas.size() = canvas_size;
    }
    /// 当前画布（导出）尺寸（物理像素）。`(0, 0)` = 控件还没报过（Android 恒为它）。
    pub(crate) fn canvas_export_size(&self) -> (u32, u32) {
        self.canvas.size().export
    }
    /// 摘掉叫醒回调（控件卸载 / 换绑时）。
    #[cfg(target_os = "windows")]
    pub(crate) fn clear_host_waker(&self) {
        self.frames.clear_waker();
    }

    /// Android：把一块窗口交给引擎（erika 之后自己往上面画）。
    ///
    /// 命令面在 [`CanvasCmd::AttachSurface`]。这里**不需要**任何"要帧"信号：出帧的节奏
    /// 由引擎自己的节拍（`schedule.frame_due()`）决定，窗口只是个"往哪儿画"。
    ///
    /// `caps` 是宿主对这块屏 / 这块面的申报（HDR 资格、是否直通层…）：erika 的输出模式
    /// 固定 `Auto`，它靠这份申报决定升 HDR 还是回落 SDR。**只在 attach 时带** ——
    /// `resize_surface` 不重新协商（保留上次的）。
    #[cfg(target_os = "android")]
    pub(crate) fn attach_surface(
        &self,
        window: crate::android::frames::NativeWindow,
        size: (u32, u32),
        scale: f64,
        caps: erika::SurfaceOutputCapabilities,
    ) {
        use crate::core::cmd::CanvasCmd;
        let _ = self
            .engine
            .send_cmd(ErikaCmd::Canvas(CanvasCmd::AttachSurface {
                window,
                size,
                scale,
                caps,
            }));
    }

    /// 叫引擎醒一次 —— **每显示帧一次**（Android: Choreographer / Linux: GTK frame clock /
    /// Windows: draw 回调或兜底节拍）。
    ///
    /// 它不是"要一帧"：引擎醒了之后按 `content_due()`（媒体时间 ÷ 内容格子）自己判该不该渲。
    ///
    /// **宿主每显示帧必须敲一次**，否则引擎根本不出帧（tick 转得再快也是全黑）。
    /// 生产路径是 `linux::frames::FrameBinder` 的 tick 回调；`escape-hatch` 下的探针
    /// （`examples/single_widget_probe.rs`）也用它，所以这里对 `escape-hatch` 可见。
    #[cfg(feature = "escape-hatch")]
    pub fn display_tick(&self) {
        self.wake();
    }
    #[cfg(not(feature = "escape-hatch"))]
    pub(crate) fn display_tick(&self) {
        self.wake();
    }

    /// 生命周期：进后台时暂停（Android 的 `onActivityStopped` 调进来，见 `android/lifecycle.rs`）。
    ///
    /// 和 [`display_tick`](Self::display_tick) 一样是"发一条命令就回"：走同一条引擎命令通道，
    /// 不阻塞 UI 线程；引擎已经退出时静默失败（和 `ErikaPlayer::pause` 同语义）。
    #[cfg(target_os = "android")]
    pub(crate) fn pause(&self) {
        let _ = self
            .engine
            .send_cmd(ErikaCmd::Playback(crate::core::cmd::PlaybackCmd::Pause));
    }
    fn wake(&self) {
        let _ = self.engine.send_cmd(ErikaCmd::DisplayTick);
    }
    /// Android：窗口没了（换源等非阻塞场景）。
    #[cfg(target_os = "android")]
    pub(crate) fn detach_surface(&self) {
        use crate::core::cmd::CanvasCmd;
        let _ = self
            .engine
            .send_cmd(ErikaCmd::Canvas(CanvasCmd::DetachSurface { done: None }));
    }

    /// Android：`surfaceDestroyed` / 控件销毁用的**同步**解绑。
    ///
    /// Android 要求 `surfaceDestroyed` 返回前停止对这块 `ANativeWindow` 的一切 GPU 访问，
    /// 否则系统会立刻销毁底层 BufferQueue，引擎线程在旧窗口上就会撞
    /// `Surface::configure: Invalid surface` / `ERROR_NATIVE_WINDOW_IN_USE_KHR`。
    ///
    /// 命令队列是保序的：屏障返回 = 之前排队的 `AttachSurface` 和在途 `render_tick`
    /// 都已退出、`detach_surface()` 也已跑完。
    #[cfg(target_os = "android")]
    pub(crate) fn detach_surface_sync(&self, timeout: std::time::Duration) {
        use crate::core::cmd::CanvasCmd;
        use std::sync::{Arc, Condvar, Mutex};
        let barrier = Arc::new((Mutex::new(false), Condvar::new()));
        if self
            .engine
            .send_cmd(ErikaCmd::Canvas(CanvasCmd::DetachSurface {
                done: Some(Arc::clone(&barrier)),
            }))
            .is_err()
        {
            return;
        }
        let (lock, cvar) = &*barrier;
        let guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
        let _ = cvar.wait_timeout_while(guard, timeout, |finished| !*finished);
    }

    /// 现在有没有画面可画（**零成本、非阻塞**）。
    ///
    /// 只在 `escape-hatch` 的 `video` 模块里导出；默认构建没有调用者。
    #[allow(dead_code)]
    pub fn has_frame(&self) -> bool {
        self.frames.has_frame()
    }
    pub(crate) fn mark_taken(&self) {
        self.frames.mark_taken();
    }

    #[cfg(target_os = "android")]
    pub(crate) fn mirror_presented(&self, rendered: u64) {
        self.frames.mirror_presented(rendered);
    }
    /// 一次拿到「代号 + 帧」。代号没变 = 没有新帧。
    ///
    /// 渲染层每帧调它（`erika.video` 控件的 `FrameBinder`），出帧测试也用它 ——
    /// 这是 `FrameSlot` 唯一的读口，控件以外没人能验证"像素真的出来了"。
    pub fn frame_snapshot(&self) -> (u64, Option<Arc<FrameImage>>) {
        self.frames.current()
    }
}

impl PartialEq for ViewSource {
    fn eq(&self, o: &Self) -> bool {
        self.id == o.id
    }
}
impl Eq for ViewSource {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_size_uses_the_target_aspect() {
        // 16:9 画布里放 4:3 目标 → 导出画布 1440×1080（左右留黑）
        assert_eq!(export_size(Some(4.0 / 3.0), 1920, 1080), (1440, 1080));
        // 不设比例 / 设成源比例 → 视频自己铺满
        assert_eq!(export_size(Some(16.0 / 9.0), 1920, 1080), (1920, 1080));
        // 非法比例 → fit_size 的兜底：整框
        assert_eq!(export_size(Some(f32::NAN), 1920, 1080), (1920, 1080));
    }

    #[test]
    fn canvas_aspect_round_trips() {
        let canvas = Canvas::new();
        assert_eq!(canvas.aspect(), CanvasAspect::Source);
        canvas.set_aspect(CanvasAspect::Ratio4x3);
        assert_eq!(canvas.aspect(), CanvasAspect::Ratio4x3);
        canvas.set_aspect(CanvasAspect::Source);
        assert_eq!(canvas.aspect(), CanvasAspect::Source);
    }

    #[test]
    fn canvas_aspect_maps_to_ratios() {
        assert_eq!(CanvasAspect::Source.ratio(), None);
        assert_eq!(CanvasAspect::Ratio4x3.ratio(), Some(4.0 / 3.0));
        assert_eq!(CanvasAspect::Ratio16x9.ratio(), Some(16.0 / 9.0));
        assert_eq!(CanvasAspect::Ratio21x9.ratio(), Some(21.0 / 9.0));
    }
}
