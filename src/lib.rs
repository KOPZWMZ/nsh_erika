//! # nsh-erika
//!
//! 把 [erika](https://github.com/AimesSoft/liberika) 的视频 / 字幕 / 弹幕画面接进
//! NSH（Rust UI）的 **native component** `erika.video`。
//!
//! **引擎归组件、句柄归页面**：组件创建/销毁引擎，页面拿一个句柄控制它。
//! 句柄里有且只有"使用权"——关机权在组件手里（卸载即销毁）。
//!
//! ## 用法
//!
//! ```ignore
//! // 应用 crate 的根：一个平台一个函数。`#[native_components(…)]` 自己会加 `#[cfg]`，
//! // 所以这里不用写 cfg，也不用提平台 crate 的名字（类型走 `PlatformComponents`）。
//! #[native_components(linux)]
//! fn register_components_linux(components: &nsh_erika::PlatformComponents) {
//!     nsh_erika::register(components);
//! }
//! #[native_components(windows)]
//! fn register_components_windows(components: &nsh_erika::PlatformComponents) {
//!     nsh_erika::register(components);
//! }
//!
//! // 页面：句柄此刻就把引擎建好了，交给组件后由组件管生死
//! let player = nsh_erika::ErikaPlayer::new()?;
//! view().child(nsh_erika::erika_video().src(uri).bind_player(player.clone()));
//! button().on_press(move || player.pause());
//! ```
//!
//! ## 读直连,写走队列
//!
//! [`ErikaPlayer`] 同时握着 `erika::Player`(presenter 内部那个的克隆)和一条命令通道:
//!
//! - **读**直连 `Player`:`state()` / `position()` / `duration()` / `is_playing()` /
//!   `tracks()` / `chapters()` ……(进度那一组用 `progress()`)
//! - **写**几乎全走队列,因为 `Player` 只管解码侧:暂停要 cork 音频设备、seek 要
//!   flush 音频环、变速要让音频做 time-stretch —— 只有持有 `audio_output` 的
//!   presenter 做得出来。
//!
//! ## 分层
//!
//! ```text
//! ┌ 元素层 component/ —— 画面元素;引擎的创建 / 认领 / 关机都在这里 ────────┐
//! │ component.rs  `ErikaVideo`（组件）+ `erika_video()` / `erika_video_for()` │
//! │ props.rs      `ErikaVideoProps`：意图 → 命令（`apply`）+ 挂载时的初值     │
//! └──────────────────────────────────────────────────────────────────────┘
//! ┌ 内核层 core/ —— 不认识任何 UI 框架，也不认识 gtk / D2D ──────────────┐
//! │ engine/     ErikaEngine(actor):PresenterRuntime 的唯一 owner          │
//! │   engine.rs   结构体 + run 循环 + on_cmd 分派 + 状态发布               │
//! │   render.rs   出帧：门禁 + 三平台的导出分支(Android 才有 on_render)    │
//! │ cmd.rs      命令词汇表:ErikaCmd 五族                                  │
//! │ player.rs   ErikaPlayer + ErikaStatus                                │
//! │ listener.rs 三条订阅通道的出口:ErikaStatusListener / …Listener + ErikaEvent │
//! │ source.rs   ViewSource  + FrameSlot + FrameImage（帧载荷）       │
//! └──────────────────────────────────────────────────────────────────────┘
//! ┌ 平台适配层 —— 唯一允许出现 gtk / D2D 的地方 ─────────────────────────┐
//! │ linux/native_view.rs   ErikaSurface（自定义 GtkWidget）+ tick 回调     │
//! │ linux/frames.rs        FrameBinder：FrameImage → `GdkDmabufTexture`   │
//! │ windows/native_view.rs ErikaView：`draw(&ID2D1DeviceContext, size)`   │
//! └──────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! ## 画面怎么到屏幕上
//!
//! **Linux**：erika 的渲染器把合成结果导出成**线性 dma-buf**（`export_frame_dmabuf`），控件用
//! `GdkDmabufTexture` 直接导入交给自定义的 `GtkWidget`（`ErikaSurface`）画。我们这边不建 Vulkan 设备，也不需要
//! 导入外部纹理。
//!
//! **Windows**：erika 没有 dma-buf 那种导出接口，走它现成的 Flutter texture 出口 ——
//! 引擎线程 `attach_surface(FlutterTexture{尺寸})` 一次，之后每轮 `render_tick` 让 erika
//! 渲染进离屏面并发布一张 `MISC_SHARED` 快照；控件在 `draw(&ID2D1DeviceContext, size)` 里
//! `OpenSharedResource` 打开同一块显存 → `CreateBitmapFromDxgiSurface` → `DrawBitmap`。
//! 整条链不过 CPU（代价是上游为了交出一张"不可变 + GPU 完成态"的图，每帧多做一次
//! `CopyResource` + 一次 `wait_for_gpu`）。
//!
//! **每个平台只有一条路**：没有 CPU 回读兜底（`capture_frame_rgba` 是截图 API，按设计不启动
//! 音频、也不计入渲染帧）。宿主导不进来就没有画面。
//!
//! 导出 / 导入 / 拿不到共享纹理时，原因会写进 [`ErikaStatus::error`](crate::state::ErikaStatus)（`player.status().error` /
//! [`ErikaPlayer::last_error`]）并发 [`ErikaEvent::Error`](crate::events::ErikaEvent::Error)。
//! 引擎**不会锁死出帧路径**：下一拍照样会继续尝试（瞬时问题可能自行恢复）；要不要停、换实现、
//! 怎么提示用户，都由调用者决定（它不知道宿主还有没有别的播放器可用）。
//! `ErikaPlayer::new()` 本身就失败时是同步 `Err`，那时压根别建控件。
//!
//! ## 两种用法
//!
//! **① 纯声明式**（不要句柄，控制全走 props）：
//!
//! ```no_run
//! # use nsh_core::prelude::*;
//! # fn page() -> impl IntoElement {
//! use nsh_erika::erika_video;
//! let volume = signal(0.8_f32);
//! view().flex_1().child(
//!     erika_video()
//!         .src("/path/to/video.mkv")
//!         .playing(true)                  // 固定值 = 初始配置（不写 = 不干预）
//!         .volume(move || volume.get())   // 闭包 = 控制端；引擎由组件建，也由它销毁
//!         .flex_1(),
//! )
//! # }
//! ```
//!
//! **② 拿句柄**（要 seek / 弹幕 / 轨道 / 订阅时）：
//!
//! ```no_run
//! # use nsh_core::prelude::*;
//! # fn page() -> impl IntoElement {
//! // 这一行就把引擎建好了；句柄里带一张所有权票据
//! let player = nsh_erika::ErikaPlayer::new().expect("引擎起不来");
//! let mut progress = player.subscribe_progress();      // 立刻可订阅，不用等挂载
//! let position = signal(std::time::Duration::ZERO);
//! spawn(async move {
//!     while let Some(p) = progress.next().await { position.set(p.position) }
//! });
//!
//! view()
//!     .flex_col()
//!     .flex_1()
//!     .child(
//!         nsh_erika::erika_video()
//!             .src("/path/to/video.mkv")
//!             .playing(true)                 // 不写 playing = 不干预（不会自动播）
//!             .bind_player(player.clone())   // 组件挂载时认领票据 → 卸载即销毁
//!             .flex_1(),
//!     )
//!     .child(text(move || format!("{:?}", position.get())))
//! # }
//! ```
//!
//! **平台层只拿到一个号**（`source`，组件用 `player.session_id()` 写上去）——
//! 因为 NSH 的组件边界只能过 JSON，句柄过不去。号空间在 `core::registry`。
//!
//! ## 平台
//!
//! | 平台 | 出帧 | 控件 | 状态 |
//! |---|---|---|---|
//! | Linux | erika 导出线性 dma-buf → `GdkDmabufTexture` → `ErikaSurface`（GtkWidget） | `linux/native_view.rs` | 跑通（含 VA-API 直通） |
//! | Windows | D3D11 共享纹理 → `OpenSharedResource` → D2D `DrawBitmap` | `windows/native_view.rs` | 跑通（硬解 + 弹幕） |
//! | Android | erika 自建 Vulkan swapchain，直接画进 `SurfaceView` 的 `ANativeWindow` | `android/native_view.rs` | 接线中（无帧载荷） |
//! | macOS | 未做 | — | `compile_error!` 在编译期挡住 |
//!
//! 帧载荷抽象成 `FrameImage`（各平台一份变体：Linux 的 `Dmabuf`、Windows 的 `SharedTexture`）；
//! 帧槽与 `pump_frame` 里"什么时候渲、渲出来怎么发布"的策略是平台无关的，分平台的只有两处：
//! **怎么导出这一帧**、**怎么把它画到宿主上**。
//!
//! 分平台的点就这几处（`TODO(platform)` 已经清干净了）：
//!
//! - `core/source.rs`：`as_dmabuf()` / `as_shared_texture()` 各自只在对应平台编译；
//! - `core/engine/render.rs`：Windows 那一支必须先挂出图面才出帧（`ensure_win_surface`）；

#![warn(missing_docs)]

// Linux 和 Windows 各有一条跑通的出帧路径；其它平台还没有适配,
// 与其让用户对着一堆上游报错猜,不如在编译期直接说清楚。
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "android")))]
compile_error!(
    "nsh-erika 目前有 Linux（dma-buf）、Windows（D3D11 共享纹理）、\
     Android（ANativeWindow 直画）三条出帧路径；macOS（Metal 纹理）还没做。"
);
mod component;
mod core;
mod danmaku_overlay;
#[cfg(target_os = "linux")]
pub(crate) use linux as backend;
#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
pub(crate) use android as backend;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub(crate) use windows as backend;

// ──────────────────────────── 公开面（改之前先读）────────────────────────────
//
// 规则五条:
//
//   1. **根上只留"每个 app 都要手写"的**:建播放器 / 挂画面 / 注册控件 / 打开媒体 /
//      判断状态。就这几个,别再加。
//   2. **我们自己的类型按"屏幕上的关注点"分模块**:`component`(画面元素 + props) /
//      `danmaku` / `subtitle` / `tracks` / `state` / `events` / `video`。内部 `core::`
//      永远私有,这些只是出口(纯 `pub use`,不改内部结构)。
//   3. **上游类型一律走 `nsh_erika::erika::…`**;只有"出现在我们公开字段 / 参数里"的
//      才在对应模块就地再放一份 —— 让写面板的人不用在两个命名空间之间来回跳。
//   4. **简化模式（props 路线）的东西只从 `simple` 出**,不在根上散落:画面元素、props、
//      `MediaSource`、命令、组件事件。根上是"句柄 / 注册"的地盘,两边不混。
//   5. **逃生舱挂到 `escape-hatch` feature 下,默认不导出**(见 `video` 模块与
//      `ErikaSession` / `ErikaPlayer::{view, call, call_with, raw}`)。
//      判据:它出现在首页就是"错误的邀请"。
//
// 想加一个导出之前先问"它属于上面哪一条"。一条都不属于 → 它大概是内部实现,不该导。

/// erika 上游的**全量** API —— 兜底路径。
///
/// 这里没有的、以及将来上游新增的，都去 `nsh_erika::erika::…` 找。
///
/// ⚠️ **不要**在自己的 `Cargo.toml` 里再直接依赖 liberika：只要 git rev / tag 和我们对不齐，
/// 就是**两个 crate、两套类型**，报错会变成
/// `expected erika::MediaRequest, found erika::MediaRequest`，几乎看不出原因。
pub use ::erika;

/// 弹幕：控制句柄 + 状态快照 + 五组样式。
pub mod danmaku {
    pub use crate::core::player::{
        BlockedModes, DanmakuDensity, DanmakuFilter, DanmakuPaint, DanmakuPlacement,
        DanmakuSnapshot, DanmakuText, ErikaDanmaku, FilterRule,
    };
    /// 整包样式（24 字段）。**需要 `escape-hatch`**：它和 `ErikaDanmaku::update_config`、
    /// `DanmakuSnapshot::config` 是一组，日常请用五组类型化视图。
    #[cfg(feature = "escape-hatch")]
    pub use ::erika::danmaku::DanmakuLayoutConfig;
    pub use ::erika::danmaku::{DanmakuShadowStyle, DanmakuTrackInfo};
}
/// 字幕：控制句柄 + 状态快照 + 外观 / 版面 / 延迟 / 坐标空间。
pub mod subtitle {
    pub use crate::core::player::{
        ErikaSubtitle, SubtitleOverrides, SubtitlePlacement, SubtitleSnapshot, SubtitleTextStyle,
    };
    /// 字幕坐标空间：`Picture`（相对视频矩形，默认）或 `Output`（整块输出画布，含黑边）。
    pub use ::erika::core::SubtitleLayout;
    pub use ::erika::subtitle::SubtitleTrackConfig;
}

/// 轨道：列表、选择、外挂字幕。
pub mod tracks {
    pub use crate::core::player::ErikaTracks;
    pub use ::erika::subtitle::SubtitleTrackConfig;
    pub use ::erika::{ChapterInfo, TrackInfo, TrackKind, TrackSelection};
}

/// 状态快照：`ErikaStatus`（命令侧）、`ErikaProgress`（10Hz 进度）和
/// `FrameCounters`（解码 / 出帧 / 上屏计数，单调递增）。
pub mod state {
    pub use crate::core::player::{ErikaProgress, ErikaStatus};
    pub use crate::core::source::FrameCounters;
    pub use ::erika::TrackSelection;
}

/// 超分（luma upscaler）：模式枚举 + 能力查询。
///
/// 入口是 [`ErikaPlayer::set_upscaler`](crate::ErikaPlayer::set_upscaler) 与
/// [`ErikaPlayer::supported_upscalers`](crate::ErikaPlayer::supported_upscalers)；
/// 这里收它俩的参数 / 返回类型。
pub mod upscaler {
    pub use ::erika::renderer::pipeline::{
        LumaUpscalerMode, UpscalerCapabilities, UpscalerDescriptor, UpscalerFamily,
    };
}

/// **简化模式独有的数据类型**：`MediaSource`（`src` 的载荷）、命令、组件事件。
///
/// 入口本身在根上：[`erika_video()`] / [`ErikaVideo`]。
/// 这里只收"用简化模式时需要 import 的数据结构"，和句柄侧的类型分开，免得混在一张列表里。
///
/// ```ignore
/// use nsh_erika::erika_video;
/// use nsh_erika::simple::{CommandRequest, VideoCommand, VideoProgress};
///
/// let command = signal(None::<CommandRequest>);
/// view().child(
///     erika_video()
///         .src(uri)
///         .playing(true)
///         .command(move || command.get())
///         .on_progress(move |_progress: &VideoProgress| {}),
/// )
/// ```
pub mod simple {
    pub use crate::component::command::{CommandRequest, VideoCommand};
    pub use crate::component::events::{
        SelectedTracks, VideoDanmakuTrack, VideoEvent, VideoFrames, VideoProgress, VideoState,
        VideoTrack, VideoTrackKind,
    };
    pub use crate::component::media::MediaSource;
    /// 画布比例（[`VideoCommand::SetCanvasAspect`] 的参数）。
    pub use crate::core::source::CanvasAspect;
    /// 字幕坐标空间（[`VideoCommand::SetSubtitleLayout`] 的参数）。
    pub use ::erika::core::SubtitleLayout;
    /// 超分模式（[`VideoCommand::SetUpscaler`] 的参数）。
    pub use ::erika::renderer::pipeline::LumaUpscalerMode;
}

/// 句柄侧的事件流：上游离散事件的转发 + 三条订阅出口。
///
/// 组件侧（props 路线）的事件在 [`simple::VideoEvent`]。
pub mod events {
    pub use crate::core::listener::{
        ErikaEvent, ErikaEventsListener, ErikaListener, ErikaProgressListener, ErikaStatusListener,
    };
    pub use ::erika::{PlayerState, TrackSelection};
}

/// 帧源与帧载荷：**自写控件 / 出帧自检**才用，普通应用用
/// [`ErikaVideo`]。
#[cfg(feature = "escape-hatch")]
pub mod video {
    pub use crate::core::source::{CanvasSize, FrameImage, ViewSource};
    #[cfg(target_os = "windows")]
    pub use crate::windows::frame::SharedTexture;
    #[cfg(target_os = "linux")]
    pub use ::erika::DmabufFrame;
}
#[cfg(target_os = "android")]
pub use nsh::Components as PlatformComponents;
#[cfg(target_os = "linux")]
pub use nsh_platform_linux::Components as PlatformComponents;
#[cfg(target_os = "windows")]
pub use nsh_platform_windows::Components as PlatformComponents;
// ─── 根：只有这几个 ───────────────────────────────────────────────────────────

/// 打开媒体的请求（路径 / URL / HTTP 头 / 起始位置）。上游类型，根上留一份高频的。
pub use ::erika::MediaRequest;
/// 播放状态机的 8 个态。上游类型，根上留一份高频的（`match` 事件时天天写）。
pub use ::erika::PlayerState;
/// 画面元素与两个构造器：**`erika_video()` = 简化模式**（组件自己建/管引擎），
/// **`erika_video_for(player)` = 句柄模式**（你给它一台引擎）。
pub use component::{ErikaVideo, ErikaVideoElement, ErikaVideoProps, erika_video, erika_video_for};
pub use core::player::ErikaPlayer;
/// 画布比例：引擎出帧画布的目标宽高比（默认 `Source` = 跟片源）。
pub use core::source::CanvasAspect;

/// 会话守卫：**引擎的唯一所有者**，`Drop` 即关机。**只在 `escape-hatch` 下导出。**
///
/// 正常用法**拿不到它** —— 有组件时，守卫由 [`ErikaPlayer::new`] 装进句柄的票据、
/// 再由组件在挂载时 [`adopt`](crate::ErikaVideo) 认领。它出现在这里，是给"没有 UI 的场景"用的：
/// 集成测试、无头脚本、出帧自检。
///
/// ```ignore
/// let engine = ErikaSession::create()?;   // 守卫：活到它 drop
/// let player = engine.player();           // 借用句柄：发命令、直读
/// ```
///
/// ⚠️ 它**不可克隆**：整个进程里，一个引擎只可能有一个所有者。
#[cfg(feature = "escape-hatch")]
pub use core::session::ErikaSession;
/// 独立弹幕层：布局由引擎算，像素由宿主画。
///
/// 盖在 `erika_video` 上（`absolute + inset_0`，不挡交互），进来先
/// `set_danmaku_composited(false)`、卸载时还原。弹幕的轨道/开关/样式仍然走
/// `player.danmaku()` —— 引擎里只有一份状态，这一层只负责画。
pub use danmaku_overlay::danmaku_overlay;

/// 原生控件名。
///
/// 一般不用直接写：用 [`ErikaVideo`]（`nsh_erika::erika_video().src(uri)`）就够了 ——
/// `source` 号（`player.session_id()`）由组件自己写上去。
pub const COMPONENT_NAME: &str = "erika.video";

/// 把 `erika.video` 注册进 `components`。
///
/// 调用点是**应用 crate 的根**（`nsh.json` `"rust"` 那个 crate）：nsh 生成的宿主按平台
/// 去那里找固定名字的入口，不能写在这个库里面。
pub fn register(component: &PlatformComponents) {
    // Android 上 Rust 的 panic 默认写 stderr，而 app 的 stderr 是 /dev/null：
    // nsh 只会在 `catch_unwind` 之后说一句 "native component panicked in `…`"，
    // 既没有原因也没有位置。这里把它接到 logcat（tag `nsh`）上，别让错误隐身。
    #[cfg(target_os = "android")]
    install_android_panic_hook();
    component.register(COMPONENT_NAME, backend::native_view::factory());
}

/// 把 panic 送进 Android 的 logcat，同时保留默认 hook（桌面调试 / backtrace 还要它）。
///
/// 只在 `register` 里装一次；`register` 是 NSH 启动时**最早**会调到我们代码的地方，
/// 所以连引擎创建、控件构造阶段的 panic 也能被记下来。
#[cfg(target_os = "android")]
fn install_android_panic_hook() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let at = info
                .location()
                .map(|location| format!("{}:{}", location.file(), location.line()))
                .unwrap_or_else(|| "unknown".to_owned());
            let message = info
                .payload()
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic（payload 不是字符串）".to_owned());
            log::error!("nsh-erika panic @ {at}: {message}");
            previous(info);
        }));
    });
}
