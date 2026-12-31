//! 命令词汇表:UI 线程 → 引擎线程的**唯一**通道内容。
//!
//! 顶层只分五族([`ErikaCmd`])+ 一个逃生舱,一族一条"为什么"注释;每个家族的 handler
//! 收窄成 `fn on_xxx(&mut self, cmd: XxxCmd, …)`,各自的引擎实现在 `engine/<家族>.rs`。
//! 新增一族命令**不用动**顶层的 `on_cmd`。
//!
//! # 为什么要分族
//!
//! 以前是扁平的 19 个变体 + 一个巨型 `match`,而且还在长(字幕样式 / 超分 / HDR /
//! 截图都要往里塞)。分族之后:
//!
//! - 顶层 `match` 只剩 6 个 arm(五族 + [`ErikaCmd::Call`]);
//! - handler 的参数被收窄(`fn on_settings(&mut self, cmd: SettingsCmd)`),编译器照样查漏;
//! - 每族可以单独写文档 / 默认值 / 参数校验。
//!
//! # 分族**不是**分通道
//!
//! [`ErikaCmd`] 只被**一条**队列承载:`open→play`、`stop→play` 的用户顺序靠那条队列
//! 保证,不靠这里的类型结构。别顺手拆成多条通道 —— 拆了就丢顺序。
//!
//! # 分族的界线
//!
//! 判据是"这条命令要动谁":
//!
//! | 家族 | 动什么 | 谁必须参与 |
//! |---|---|---|
//! | [`PlaybackCmd`] | 在不在播 / 播哪一段 | presenter(音频 cork/flush、清视觉、bump 代号) |
//! | [`SettingsCmd`] | 在播**但换个参数** | presenter(音量在 `audio_output` 上;变速要 time-stretch) |
//! | [`DanmakuCmd`] | 弹幕轨与样式 | presenter(弹幕整块只在 presenter 上) |
//! | [`CanvasCmd`] | 挂上 / 摘下画布（**只有 Android**） | 引擎自己(`presenter` + 帧槽) |
//! | [`ErikaCmd::Call`] | 以上都不是 | 见下面的警告 |

use std::time::Duration;

use erika::MediaRequest;
use erika::core::SubtitleLayout;

use crate::core::player::{SubtitlePlacement, SubtitleTextStyle};
use crate::core::source::CanvasAspect;
use erika::danmaku::DanmakuLayoutConfig;
#[cfg(feature = "escape-hatch")]
use erika::presenter::PresenterRuntime;
use erika::renderer::pipeline::LumaUpscalerMode;

/// 逃生舱:交给引擎线程执行的任意 presenter 操作。
///
/// 只给**还没有真方法**的能力留口子(有了真方法就优先用,那些才会做读改写 / 参数校验)。
///
/// ```ignore
/// player.call(|p| p.set_luma_upscaler(LumaUpscalerMode::Bilinear)); // 超分
/// player.call(|p| { let _ = p.capture_frame_rgba(1920, 1080); });    // 截一张
/// ```
#[cfg(feature = "escape-hatch")]
pub(crate) type Job = Box<dyn FnOnce(&mut PresenterRuntime) + Send>;

/// 发给引擎线程的命令。
///
/// **顺序保证来自"同一条队列"**,不来自这里的类型结构。
pub(crate) enum ErikaCmd {
    /// 生命周期 + 传输:每条都要 presenter 协调。
    Playback(PlaybackCmd),
    /// 参数类:都不改变"在播/不在播",但都动 presenter 的内部状态。
    Settings(SettingsCmd),
    /// 弹幕:整块只在 presenter 上,而且都是 `&mut self`。
    Danmaku(DanmakuCmd),
    /// 字幕样式(外观 / 版面)与延迟:同样是整包只在 presenter 上。
    Subtitle(SubtitleCmd),
    DisplayTick,
    /// 渲染握手:动的是引擎自己的出帧路径和帧槽,和媒体无关。
    #[cfg(target_os = "android")]
    Canvas(CanvasCmd),
    /// 控件侧上报出帧路径故障：导入 dma-buf 失败（Linux）、拿不到共享纹理（Windows）……
    ///
    /// 从适配层发回来的信号 —— 引擎不知道也不区分"导出坏了"还是"导入坏了"：
    /// 对它来说都是"这台机器没有可用的出帧路径"，于是写进 `status.error` 并发 Error 事件；
    /// **不锁死出帧路径**，下一拍照样会重试。**怎么处理是调用者的事**（这个库不假设宿主
    /// 有别的播放实现）。
    VideoUnavailable(String),
    /// presenter 独有、还没封的能力(超分、HDR headroom、HUD、截图、轨道章节…)。
    ///
    /// **故意留在顶层**:它能跑任意代码,塞进任何家族都会破坏"该家族语义闭合"。
    ///
    /// ⚠️ 它和别的命令一样会走到 `on_cmd` 末尾的 `publish`(发一次状态 + 一个事件)。
    /// 以后如果有调用方用 `call_with` 在 tick 里高频轮询,这里就会变成每秒几十次无效唤醒 ——
    /// 那时把它改成 `return false`(逃生舱不发布),或者把 `publish` 的判等加回来。
    #[cfg(feature = "escape-hatch")]
    Call(Job),
}

/// 生命周期 + 传输。
///
/// 每一条都要 **presenter** 参与才正确:`play`/`pause` 要 cork 音频设备、
/// `seek`/`stop` 要 flush 音频环、`open` 要重建解码器并清视觉 ——
/// 这些协调方法在 presenter 上是 private,直连 `erika::Player` 会音画不同步
/// (实测:直连 `set_playback_rate(2.0)` 画面变快、声音不变)。
pub(crate) enum PlaybackCmd {
    /// 打开媒体(换片)。
    Open(MediaRequest),
    /// 停播:位置归 0、画面清空,**媒体仍然开着**。
    Stop,
    /// 起播。
    Play,
    /// 暂停(要 cork 音频设备)。
    Pause,
    /// 跳转(要 flush 音频环)。
    Seek(Duration),
}

/// 设置类:都不改变"在播/不在播",但会动 presenter 或引擎的出帧状态。
pub(crate) enum SettingsCmd {
    /// 倍速:要让音频环做 time-stretch(变速不变调)。
    Rate(f64),
    /// 音量:住在 presenter 的 `audio_output` 上,`erika::Player` 根本没有。
    Volume(f64),
    /// 静音:只把**输出**压到 0,**不改变**记住的音量值(取消静音即恢复)。
    Muted(bool),
    /// 选音轨(`None` = 关掉音频):presenter 会先 quiesce 再 flush 音频环。
    AudioTrack(Option<i64>),
    /// 选字幕轨(`None` = 关字幕):同上,会 flush 音频环。
    SubtitleTrack(Option<i64>),
    /// 画布（导出/出帧）的目标宽高比（默认 `Source` = 跟片源）。动的是控件几何 + 帧槽发布，
    /// 顺带把字幕坐标空间切到对应的默认值（固定比例 → `Output`，`Source` → `Picture`）。
    /// Android 没有导出几何，只剩字幕那一步。
    CanvasAspect(CanvasAspect),
    /// 超分（luma upscaler）模式。上游 `set_luma_upscaler` 无失败路径：不支持的模式由
    /// 渲染器自己回退并计数（读状态用 [`ErikaPlayer::supported_upscalers`]
    /// + 后面的诊断接口）。
    Upscaler(LumaUpscalerMode),
}

/// 弹幕:开关 / 加轨 / 样式 / 清空。
///
/// `erika::Player` 完全不知道弹幕的存在,所以这一族
/// **没有"直连"这个选项**,只能走队列。
pub(crate) enum DanmakuCmd {
    /// 总开关(引擎里做读改写,不会冲掉别的样式字段)。
    Enabled(bool),
    /// 弹幕要不要**合成进视频帧**。`false` = 宿主自己画（独立弹幕层），引擎只出布局；
    /// 它和 [`Enabled`](Self::Enabled) 是两件事：关掉合成**不会**停掉排版与规划。
    Composited(bool),
    /// 追加一条弹幕轨(本地路径或 URL,解析在引擎线程上做)。
    AddTrack {
        uri: String,
        name: String,
    },
    AddTrackText {
        text: String,
        name: String,
    },
    /// 读改写:引擎拿当前 config、改、写回;UI 不用持有整包(否则会互相冲掉)。
    UpdateConfig(Box<dyn FnOnce(&mut DanmakuLayoutConfig) + Send>),
    /// 移除一条轨道。上游返回 `bool`(找不到就是 false),失败会写进 `status().error`。
    RemoveTrack(u64),
    /// 单轨开关(不影响总开关 `Enabled`)。
    TrackEnabled {
        track_id: u64,
        enabled: bool,
    },
    /// 单轨偏移(微秒,正 = 这条弹幕整体晚出)。
    TrackOffset {
        track_id: u64,
        offset_micros: i64,
    },
    /// 全局偏移(微秒):所有轨一起挪,等价于"字幕延迟"的弹幕版。
    GlobalOffset(i64),
    /// 清空所有轨道。
    Clear,
}

/// 字幕:外观 / 版面 / 延迟。
///
/// 上游的字幕样式是**一个整包**(`SubtitleStyleConfig`)+ 一个整包 setter,
/// 没有"只改一个字段"的 API —— 所以两个样式变体都交给引擎做读改写
/// (读真值 → 本组 `apply` → 写回),组间字段不重叠。
///
/// **延迟不在整包里**(上游是独立的 `set_subtitle_delay`),所以单独一个变体。
pub(crate) enum SubtitleCmd {
    /// 外观组:字体 / 颜色 / 字形 / 描边 / 阴影 / 缩放 + 覆盖掩码。
    TextStyle(SubtitleTextStyle),
    /// 版面组:对齐 + 左/右/竖直边距。
    Placement(SubtitlePlacement),
    /// 字幕延迟(微秒,正 = 晚出)。
    Delay(i64),
    /// 字幕坐标空间：`Picture` = 相对内接后的视频矩形，`Output` = 整块输出画布
    /// （含黑边）。上游 `set_subtitle_layout` 会重排当前字幕并刷新 overlay。
    Layout(SubtitleLayout),
}

/// 画布挂载（**只有 Android 有**）。
///
/// 其它两个平台的宿主给的是"一块能画的地方"（GTK widget / D2D 上下文），出帧完全由
/// 引擎自己的节拍驱动，没有任何握手命令 —— 所以这一族只存在于 Android。
///
/// 那边宿主给的**不是"要帧"而是"一块画布"**：erika 自己建 swapchain 直接往
/// `ANativeWindow` 上画（见 `android/frames.rs`）。所以命令面变成"挂上 / 摘下这块窗口"。
#[cfg(target_os = "android")]
pub(crate) enum CanvasCmd {
    /// Android：把一块窗口交给引擎（erika 从此直接往上画）。
    ///
    /// `window` 是**随命令移交**的一份 `ANativeWindow` 引用：引擎处理完就放掉
    /// （`NativeWindow::drop` → `ANativeWindow_release`），而 erika 在
    /// `attach_surface` 内部会自己 acquire 它要的那几份，所以不会出现"悬空窗口"。
    ///
    /// 同一个窗口 + 同一个尺寸再来一次 = `resize_surface`（只重建 targets）；
    /// 换了窗口 = 重新 attach。
    AttachSurface {
        /// 一块 `Surface` 背后的窗口，随命令移交一份引用。
        window: crate::android::frames::NativeWindow,
        /// 窗口的像素尺寸（`surfaceChanged` 给的）。
        size: (u32, u32),
        /// points → px 的倍率（Android 的 `density`）。
        scale: f64,
        /// 宿主对**这块屏 / 这块面**的申报（HDR 资格、是否直通层……）—— erika 拿它
        /// 协商输出模式：`Auto` 只有它说"能"才升 HDR10，否则回落 SDR 并记原因。
        /// 见 `erika::SurfaceOutputCapabilities`。
        caps: erika::SurfaceOutputCapabilities,
    },
    /// Android：窗口没了（`surfaceDestroyed` / 控件卸载）——`detach_surface`，
    /// 之后不再出帧，但音频照常泵（`render_tick` 没有 surface 时是安全的：它只跳过绘制）。
    ///
    /// 带 `done` 时是同步屏障：引擎线程在 `detach_surface()` 完成后立刻唤醒调用方
    /// （`surfaceDestroyed` 要用它在返回 Android 之前确认旧 `ANativeWindow` 已解绑）。
    DetachSurface {
        done: Option<std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>>,
    },
}
