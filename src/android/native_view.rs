//! `erika.video`：Android 适配层（**默认 `SurfaceView`**，可切 `TextureView`）。
//!
//! 三个平台的"接缝"不一样，这里先把它摆平（改之前先读这张表）：
//!
//! | | Linux（`linux/native_view.rs`） | Windows（`windows/native_view.rs`） | Android（本文件） |
//! |---|---|---|---|
//! | 交给 NSH 什么 | 一个 `gtk::Widget` | 一个 `draw(&ID2D1DeviceContext, size)` 回调 | 一块真实的 `android.view.View` |
//! | 谁来驱动画 | GTK frame clock 的 tick | 控件自己的 `draw` 续帧 | **没人驱动**：erika 自己往窗口画 |
//! | 我们的活儿 | 每 tick 要一帧、导入 dma-buf | 每帧打开共享纹理、`DrawBitmap` | 把窗口挂上 / 摘下（其余交给引擎） |
//! | 帧载荷 | `DmabufFrame` | `SharedTexture` | **没有**（见 `android/frames.rs`） |
//!
//! # `SurfaceView`（默认）还是 `TextureView`
//!
//! 两者都能给出一个 `ANativeWindow`，但**上屏由谁负责**完全不同：
//!
//! | | `SurfaceView`（BLAST 层，**默认**） | `TextureView` |
//! |---|---|---|
//! | 合成方 | **我们自己**：不交新 buffer，就没有东西可 latch | 系统（视图树 / hwui） |
//! | 我们渲得慢时 | **上屏速率跟着掉**（实测弱机 40/s，间隔 16.6/33.3 交替 → 内容时长被挤成 33/50/66ms） | 只是"内容刷新变慢"，上屏照常 |
//! | 代价 | 无 | 多一次 GPU 合成、约多一帧延迟 |
//! | HDR / 受保护内容 | 支持 | **不支持** |
//!
//! 早先默认是 `TextureView`（NSH 自己的 `<video>` 用 `TextureView`（`VideoBox.java`）、
//! shader 帧也把 `TextureView` 的 `Surface` 交给 libnsh（`Box.java`）；上游 `erika_flutter`
//! 也是 SDR 走 `TextureView`、HDR 才切 `SurfaceView`）—— 那会儿怕的是"每格都渲"让
//! SurfaceView 自锁在 2/3 速率；出帧判据换成内容帧序号（后来再加 60Hz 上限）之后那个
//! 顾虑没有了，默认于是改成 `SurfaceView`（视频独占一层、和 Yamby 同构，**HDR 也要求它**）。
//! 编译期开关是 [`SURFACE_VIEW_MODE`]：默认 `true`（`SurfaceView`）；改成 `false` 就退回
//! `TextureView`（视频进 app 窗口层、由系统合成 —— HDR 随之不可用）。
//!
//! # 一次挂载的时序（Android 的全部复杂度都在这里）
//!
//! ```text
//! 组件挂载 → 我们建 SurfaceView（默认）/ TextureView → NSH 把它塞进自己的视图树并布局
//!   ├ set_prop("source", n)      → ViewSource::resolve(n)      （谁在播）
//!   ├ surfaceCreated / onSurfaceTextureAvailable → ANativeWindow
//!   ├ surfaceChanged / onSurfaceTextureSizeChanged → 像素尺寸    （画多大）
//!   └ 两个都齐了 → ViewSource::attach_surface(window, size, scale)
//!                      ↓（crossbeam 通道，唯一顺序保证）
//!                 引擎线程：presenter.attach_surface(PlatformSurface::Wgpu(..))
//! ```
//!
//! 回调与 `set_prop` 的**先后顺序不保证**，尺寸也不在 available 那一刻就终局 ——
//! 所以三个输入都只写进 [`Shared`]，由 [`sync`] 统一判断"现在能不能挂"。
//!
//! # 线程
//!
//! - View / holder / 回调 / `ANativeWindow_fromSurface`：**全在 UI 线程**（NSH 与 Android 都要求）；
//! - 引擎线程**不碰 JNI**：只拿到一个裸指针，`attach_surface` 之后由它自己持有引用；
//! - 回调由 `nsh::proxy`（`java.lang.reflect.Proxy`）落到 Rust，**不写 Java**，
//!   所以 handler 必须是 `Send + Sync` → 共享状态用 `Arc<Mutex<Shared>>`。
//!
//! # 失败也不要带走整页
//!
//! 建视图 / 装回调失败时**不 panic**：记日志、退回一块普通 `View`
//! （[`ErikaView::wired`] 是 `None`），页面照常显示，错误留在日志里。回调里也包了
//! `catch_unwind`：panic 穿过 JNI 边界会直接 abort 整个进程，那是"闪退且没有报错"的
//! 典型来源。

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};

use nsh::jni::{
    JNIEnv,
    objects::{GlobalRef, JIntArray, JObject, JObjectArray, JValue},
};
use nsh::{ComponentContext, ComponentFactory, NativeComponent, proxy};
use nsh_core::JsonValue;

use crate::android::frames::NativeWindow;
use crate::android::lifecycle;
use crate::core::source::ViewSource;

/// 注册用的工厂（`lib.rs::register` 拿它注册 `erika.video`）。
pub(crate) fn factory() -> ComponentFactory {
    Rc::new(|cx: ComponentContext| -> Box<dyn NativeComponent> { Box::new(ErikaView::new(cx)) })
}

/// 用 `SurfaceView`（`true`，默认）还是 `TextureView`（`false`）。
///
/// | | `SurfaceView`（默认） | `TextureView` |
/// |---|---|---|
/// | 视频在哪 | **独占一层**（BLAST），和 UI 分开 | 进 app 窗口层，和 UI 同一层 |
/// | 上屏由谁驱动 | **我们每次提交**（提交一次上屏一次） | 系统合成，我们慢一点只是内容刷新慢 |
/// | 额外成本 | 无 | 多一次 GPU 合成、约多一帧延迟 |
/// | HDR / 受保护内容 | 支持 | 不支持 |
/// | 测量的干净程度 | 视频层可单独量 | 视频和 UI 混在一层，UI 重绘会混进统计 |
///
/// **历史（重要）**：`SurfaceView` 一度被判定为"电视上只有 40/s"的元凶 —— 但真正的
/// 原因是当时**每格都渲**（60 次提交/秒），而单次 `render_tick` 在 Fifo 下要阻塞一格，
/// 于是自锁在 2/3 速率。出帧判据改成**内容帧序号**之后，提交变成 25 次/秒、预算从
/// 16.65ms 变成 40ms，这个矛盾不存在了；而且视频独占一层后，UI 的 1Hz 重绘也不会
/// 再混进视频层的上屏统计 —— 这正是 Yamby 那种"视频层 25/s + UI 层自己的节奏"的结构。
const SURFACE_VIEW_MODE: bool = true;

/// 交给引擎画的那块 View 是哪一种。两条路的回调名字与注册方式都不同。
#[derive(Clone, Copy, PartialEq, Eq)]
enum SurfaceKind {
    /// `TextureView` + `SurfaceTextureListener`（默认）。
    Texture,
    /// `SurfaceView` + `SurfaceHolder.Callback`（HDR）。
    Surface,
}

/// `erika.video` 的 Android 侧。
pub(crate) struct ErikaView {
    /// 交给 NSH 的那块 View（成功时是 `TextureView`/`SurfaceView`，失败时退化成普通 `View`）。
    view: GlobalRef,
    /// 接线用到的两个句柄。`None` = 初始化失败，只剩一块空 View（不 panic）。
    wired: Option<Wired>,
    /// 和回调共享的那份状态。
    shared: Arc<Mutex<Shared>>,
    /// 视图的"活性"：Activity 前后台 + vsync 唤醒源（见 `android/lifecycle.rs`）。
    ///
    /// 必须活到组件销毁：`Proxy` 一 drop，Java 侧的回调就变空操作。
    /// 挂载时起 vsync；进后台停 vsync 并暂停；回前台重启 vsync（不自动续播）。
    lifecycle: Option<lifecycle::Lifecycle>,
    #[allow(dead_code)]
    context: ComponentContext,
}

/// 接线成功的证据：拿着它们才能卸回调。
struct Wired {
    /// 注册回调的那个对象：`TextureView` 自己，或 `SurfaceView` 的 `SurfaceHolder`。
    target: GlobalRef,
    /// 回调实现（`Proxy`）。**活着才收得到回调** —— 先卸注册再释放。
    callback: proxy::Proxy,
    kind: SurfaceKind,
}

/// 三个输入（源 / 窗口 / 尺寸）只写这里，由 [`sync`] 判断"现在能不能挂"。
#[derive(Default)]
struct Shared {
    /// `source` prop 的号（0/None = 还没有）。
    source_id: Option<u64>,
    /// 号解析出来的视图侧（命令通道）。
    source: Option<ViewSource>,
    /// 当前窗口。`None` = 没有画布，不能出帧。
    window: Option<NativeWindow>,
    /// Texture 路径下我们自己 `new` 出来的 Java `Surface`。
    ///
    /// 必须留着：`ANativeWindow_fromSurface` 给的是**另一份**引用，但 producer 连接
    /// 归这个 `Surface` 所有，丢了它等于把连接悬空。销毁/换尺寸时显式 `release()`。
    surface: Option<GlobalRef>,
    /// 窗口的像素尺寸（`surfaceChanged` 给的；`surfaceCreated` 时还是 (0, 0)）。
    size: (u32, u32),
    /// points → px 的倍率（Android 的 `density`）。
    scale: f64,
    /// 已经交给引擎的 `(窗口地址, 尺寸)`。**不拥有窗口**，只用来判断"要不要再发一次"。
    attached: Option<(usize, (u32, u32))>,
    /// 宿主对这块屏 / 这块面的申报（HDR 资格、是否直通层…），随 attach 交给 erika。
    ///
    /// **建视图时探一次**、视图生命周期内不变（系统里改 HDR 开关要等下次 attach ——
    /// 页面重挂 / 窗口变化才生效；DisplayListener 那条以后再说）。
    caps: erika::SurfaceOutputCapabilities,
}

impl ErikaView {
    fn new(context: ComponentContext) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let android_context = context.android_context().clone();
        let sink = shared.clone();
        let kind = if SURFACE_VIEW_MODE {
            SurfaceKind::Surface
        } else {
            SurfaceKind::Texture
        };
        let built = context.with_env(|env| {
            let (class, signature) = match kind {
                SurfaceKind::Texture => {
                    ("android/view/TextureView", "(Landroid/content/Context;)V")
                }
                SurfaceKind::Surface => {
                    ("android/view/SurfaceView", "(Landroid/content/Context;)V")
                }
            };
            let view = env.new_object(
                class,
                signature,
                &[JValue::Object(android_context.as_obj())],
            )?;
            // 播放页在，屏幕就别熄：setKeepScreenOn 是 View 的属性（窗口不可见时 flag
            // 自动失效），跟挂载/卸载走，不用碰 Activity。
            if let Err(error) =
                env.call_method(&view, "setKeepScreenOn", "(Z)V", &[JValue::Bool(1)])
            {
                log::warn!("erika.video(android): setKeepScreenOn(true) 失败: {error}");
            }
            let density = density_of(env, &android_context)?;
            // 这块屏 / 这块面能不能吃 HDR10：探一次，随 attach 交给 erika（它的输出模式
            // 固定 `Auto`，靠这份申报决定升 HDR10 还是回落 SDR）。
            lock(&shared).caps = output_capabilities_of(env, &android_context, kind);
            // 回调由 `java.lang.reflect.Proxy` 接住，落到 Rust（[`on_view`]），
            // 这样我们不用往 APK 里塞 Java 类。
            let interface: &[&str] = match kind {
                SurfaceKind::Texture => &["android.view.TextureView$SurfaceTextureListener"],
                SurfaceKind::Surface => &["android.view.SurfaceHolder$Callback"],
            };
            let callback = proxy::implement(env, interface, move |env, method, args| {
                // panic 不能穿过 JNI：那会 abort 整个进程（"闪退但没报错"）。
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    on_view(&sink, env, kind, method, args);
                }));
                if outcome.is_err() {
                    log::error!("erika.video(android): 回调 {method} panic 了（已兜住）");
                }
                // `onSurfaceTextureDestroyed` 返回 `boolean`，而 proxy 的约定是
                // "primitive 返回值必须装箱"，返回 null 会在 Java 侧 NPE。我们在这个回调里
                // 已经释放了自己持有的 `Surface`，所以答 `true`：SurfaceTexture 交给系统回收。
                if kind == SurfaceKind::Texture && method == "onSurfaceTextureDestroyed" {
                    let value = env.call_static_method(
                        "java/lang/Boolean",
                        "valueOf",
                        "(Z)Ljava/lang/Boolean;",
                        &[JValue::Bool(1)],
                    )?;
                    return Ok(Some(env.new_global_ref(&value.l()?)?));
                }
                Ok(None)
            })?;
            // 注册：两条路的入口不同（TextureView 直接装 listener，SurfaceView 装在 holder 上）。
            let target = match kind {
                SurfaceKind::Texture => {
                    env.call_method(
                        &view,
                        "setSurfaceTextureListener",
                        "(Landroid/view/TextureView$SurfaceTextureListener;)V",
                        &[JValue::Object(callback.as_obj())],
                    )?;
                    env.new_global_ref(&view)?
                }
                SurfaceKind::Surface => {
                    let holder = env
                        .call_method(&view, "getHolder", "()Landroid/view/SurfaceHolder;", &[])?
                        .l()?;
                    env.call_method(
                        &holder,
                        "addCallback",
                        "(Landroid/view/SurfaceHolder$Callback;)V",
                        &[JValue::Object(callback.as_obj())],
                    )?;
                    env.new_global_ref(&holder)?
                }
            };
            let view_global = env.new_global_ref(&view)?;
            Ok((
                view_global,
                Wired {
                    target,
                    callback,
                    kind,
                },
                density,
            ))
        });

        // 显示器自己报的刷新率（**不是**我们假设的 16.667ms）：电视 / 盒子的 HDMI 输出
        // 常见 59.94 或 50Hz，出帧节拍的"分母"到底是多少，日志里要有个权威值。
        match context.with_env(|env| display_info_of(env, &android_context)) {
            Ok((hz, mode_hz)) => {
                log::info!(
                    "erika.video(android): 显示器 refresh={hz:.3}Hz 当前模式={mode_hz:.3}Hz"
                );
            }
            Err(error) => log::warn!("erika.video(android): 读显示器刷新率失败: {error}"),
        }

        // 生命周期 + vsync 唤醒源（见 `android/lifecycle.rs`）：必须在 UI 线程起
        // （组件构造正好在 UI 线程）。失败只记一行 —— 拍子 / 暂停不该影响播放。
        //
        // 每格只发一条命令（微秒级），渲染照旧在引擎线程。进后台时 lifecycle 会停
        // ticker 并调 `on_background`（暂停）；回前台只重启 ticker，**不自动续播**。
        let lifecycle = {
            let wake_shared = shared.clone();
            let wake = move || {
                let state = lock(&wake_shared);
                let Some(source) = state.source.as_ref() else {
                    return; // 还没绑播放器 / 已解绑：没有引擎可叫
                };
                // ⚠️ **窗口没了也要叫**：tick 是引擎唯一的唤醒源，而它同时也是
                // **音频泵**（`pump_frame` 在没有 surface 时只泵音频、不绘制）。
                // 这里早退过一次，后果是：surface 一摘（页面重建、窗口短暂消失），
                // 引擎就再也不被叫醒 → 音频环塞满 192/192 → 10 秒后
                // `audio frame consumer remained full` → playback error，整条播放死掉。
                // （进后台时 ticker 是**停掉**的，这条只适用于前台无 surface 的情形。）
                source.display_tick();
            };
            let background_shared = shared.clone();
            let on_background = move || {
                let source = {
                    let state = lock(&background_shared);
                    state.source.clone()
                };
                if let Some(source) = source {
                    source.pause();
                }
            };
            match context
                .with_env(|env| lifecycle::start(env, &android_context, wake, on_background))
            {
                Ok(lifecycle) => Some(lifecycle),
                Err(error) => {
                    log::warn!("erika.video(android): 生命周期监听启动失败: {error}");
                    None
                }
            }
        };

        match built {
            Ok((view, wired, density)) => {
                lock(&shared).scale = density;
                log::info!(
                    "erika.video(android): {} 就绪 density={density}",
                    match wired.kind {
                        SurfaceKind::Texture => "TextureView",
                        SurfaceKind::Surface => "SurfaceView",
                    }
                );
                surface_watchdog(shared.clone());
                Self {
                    view,
                    wired: Some(wired),
                    shared,
                    lifecycle,
                    context,
                }
            }
            Err(error) => {
                // 兜底：一块普通 View，页面活着，错误在日志里。
                log::error!("erika.video(android): 建视频视图 / 装回调失败: {error}");
                let view = context
                    .with_env(|env| {
                        let view = env.new_object(
                            "android/view/View",
                            "(Landroid/content/Context;)V",
                            &[JValue::Object(android_context.as_obj())],
                        )?;
                        env.new_global_ref(&view)
                    })
                    .expect("erika.video(android): JNI 环境坏了，连兜底 View 都建不出来");
                Self {
                    view,
                    wired: None,
                    shared,
                    lifecycle,
                    context,
                }
            }
        }
    }
}

impl NativeComponent for ErikaView {
    fn view(&self) -> &GlobalRef {
        &self.view
    }

    /// 唯一的 prop 是 `source`（帧源号）。控制语义（playing / muted / volume / rate）
    /// 在组件层就被翻成引擎命令，根本到不了这里 —— 控件不碰播放语义。
    fn set_prop(&mut self, _env: &mut JNIEnv<'_>, name: &str, value: Option<&JsonValue>) {
        if name != "source" {
            return;
        }
        if self.wired.is_none() {
            log::warn!("erika.video(android): 控件初始化失败过，忽略 source（看上面的错误日志）");
            return;
        }
        let id = value.and_then(JsonValue::as_u64);
        {
            let mut shared = lock(&self.shared);
            if shared.source_id == id {
                return;
            }
            // 换绑：先把旧引擎上的窗口摘掉，否则它会继续往同一块 surface 上画（闪烁）。
            if let Some(previous) = shared.source.take() {
                previous.detach_surface();
            }
            shared.source_id = id;
            shared.source = id.and_then(ViewSource::resolve);
            shared.attached = None; // 新引擎 = 重新 attach
        }
        log::info!("erika.video(android): source = {id:?}");
        sync(&self.shared);
    }

    fn destroy(&mut self, env: &mut JNIEnv<'_>) {
        // 生命周期监听 + vsync ticker 一起收（`Lifecycle::stop` 注销 Activity 回调并停
        // ticker；`Drop` 只兜底置标志，真正不再排队发生在下一帧）。
        if let Some(mut lifecycle) = self.lifecycle.take() {
            lifecycle.stop(env);
            log::info!("erika.video(android): 生命周期监听 / vsync 已停止");
        }
        // 组件没了就不要再占着"屏幕常亮"（窗口 flag 本来也会随 View 不可见失效，显式清干净）。
        if let Err(error) =
            env.call_method(&self.view, "setKeepScreenOn", "(Z)V", &[JValue::Bool(0)])
        {
            log::warn!("erika.video(android): setKeepScreenOn(false) 失败: {error}");
        }
        detach_sync(&self.shared);
        if let Some(wired) = &self.wired {
            match wired.kind {
                // 卸载 listener：传 null 就是"不再收听"。
                SurfaceKind::Texture => {
                    let _ = env.call_method(
                        wired.target.as_obj(),
                        "setSurfaceTextureListener",
                        "(Landroid/view/TextureView$SurfaceTextureListener;)V",
                        &[JValue::Object(&JObject::null())],
                    );
                }
                SurfaceKind::Surface => {
                    let _ = env.call_method(
                        wired.target.as_obj(),
                        "removeCallback",
                        "(Landroid/view/SurfaceHolder$Callback;)V",
                        &[JValue::Object(wired.callback.as_obj())],
                    );
                }
            }
        }
        let mut shared = lock(&self.shared);
        shared.window = None; // Drop → ANativeWindow_release
        shared.size = (0, 0);
        release_surface(&mut shared, env);
        shared.source = None;
        shared.source_id = None;
        log::info!("erika.video(android): 控件销毁");
    }
}

/// 3 秒后还没拿到 surface 就报一次（只报，不改行为）。
///
/// 为什么用线程而不是 `View.postDelayed`：**没挂上窗口的 View 会把 Runnable 排到
/// "attach 之后"再执行**，正好是最需要报警的那种情况它不跑。线程不受这个影响。
///
/// 典型命中：把 `erika_video()` 直接塞进 `stack()`（NSH 的 `stack` 是**原生导航栈**，
/// 普通元素不会被当成一页挂上窗口），Android 上于是永远没有 surface。
fn surface_watchdog(shared: Arc<Mutex<Shared>>) {
    let spawned = std::thread::Builder::new()
        .name("erika-video-watchdog".to_owned())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let state = lock(&shared);
            if state.window.is_none() {
                log::warn!(
                    "erika.video(android): 3 秒内没收到 Surface —— 这块画面不会有图。\
                     常见原因：erika_video() 被直接放进了 stack()（它是原生导航栈，\
                     要用 nav_page/screen 包一层）"
                );
            }
        });
    if spawned.is_err() {
        log::debug!("erika.video(android): watchdog 线程起不来（不影响播放）");
    }
}

/// Java 侧回调的总入口。**在 UI 线程被调用**，一次回调一个线程。
///
/// 两条路的回调名不同，但落到这里做的是同一件事：**拿到/更新/失去那块 `ANativeWindow`**。
///
/// 参数注意：int 是**装箱的 `Integer`**（走 [`int_arg`]）；`surfaceCreated` 给的是
/// **holder** 不是 surface，要问 `getSurface()`。
fn on_view(
    shared: &Arc<Mutex<Shared>>,
    env: &mut JNIEnv<'_>,
    kind: SurfaceKind,
    method: &str,
    args: &JObjectArray<'_>,
) {
    match (kind, method) {
        // ── TextureView ──────────────────────────────────────────────
        (SurfaceKind::Texture, "onSurfaceTextureAvailable") => {
            let Ok(texture) = env.get_object_array_element(args, 0) else {
                return;
            };
            let size = (int_arg(env, args, 1), int_arg(env, args, 2));
            log::info!(
                "erika.video(android): onSurfaceTextureAvailable {}x{}",
                size.0,
                size.1
            );
            // **先定 buffer 尺寸再建 Surface**：反了的话第一帧会按默认尺寸分配，
            // 然后立刻要一次 resize（那就是启动时那一下 0x0 → 1x1 → 真实尺寸）。
            if let Err(error) = env.call_method(
                &texture,
                "setDefaultBufferSize",
                "(II)V",
                &[JValue::Int(size.0 as i32), JValue::Int(size.1 as i32)],
            ) {
                log::warn!("erika.video(android): setDefaultBufferSize 失败: {error}");
            }
            attach_texture(shared, env, &texture, size);
        }
        (SurfaceKind::Texture, "onSurfaceTextureSizeChanged") => {
            let size = (int_arg(env, args, 1), int_arg(env, args, 2));
            log::info!(
                "erika.video(android): onSurfaceTextureSizeChanged {}x{}",
                size.0,
                size.1
            );
            if let Ok(texture) = env.get_object_array_element(args, 0) {
                let _ = env.call_method(
                    &texture,
                    "setDefaultBufferSize",
                    "(II)V",
                    &[JValue::Int(size.0 as i32), JValue::Int(size.1 as i32)],
                );
            }
            let need_surface = {
                let mut state = lock(shared);
                state.size = size;
                state.surface.is_none()
            };
            if need_surface {
                // available 没赶上（或已被回收）：按新尺寸重来一遍。
                if let Ok(texture) = env.get_object_array_element(args, 0) {
                    attach_texture(shared, env, &texture, size);
                }
                return;
            }
            // 同一个 Surface 换尺寸：`attached` 里的尺寸变了，[`sync`] 会重新 attach。
            sync(shared);
        }
        (SurfaceKind::Texture, "onSurfaceTextureDestroyed") => {
            log::info!("erika.video(android): onSurfaceTextureDestroyed");
            detach_sync(shared);
            let mut state = lock(shared);
            state.window = None; // Drop → ANativeWindow_release
            state.size = (0, 0);
            release_surface(&mut state, env);
        }
        (SurfaceKind::Texture, "onSurfaceTextureUpdated") => {
            // 每个新帧都会来一次，**不打日志**、也不需要做什么：
            // 内容是 erika 画的，我们只负责把窗口给它。
        }
        // ── SurfaceView（HDR）────────────────────────────────────────
        (SurfaceKind::Surface, "surfaceCreated") => {
            let Ok(holder) = env.get_object_array_element(args, 0) else {
                return;
            };
            let surface = env
                .call_method(&holder, "getSurface", "()Landroid/view/Surface;", &[])
                .ok()
                .and_then(|value| value.l().ok());
            let window = surface.and_then(|surface| NativeWindow::from_surface(env, &surface));
            let Some(window) = window else {
                log::warn!("erika.video(android): surfaceCreated 但拿不到 ANativeWindow");
                return;
            };
            log::info!("erika.video(android): surfaceCreated {window:?}");
            {
                let mut shared = lock(shared);
                shared.window = Some(window);
                shared.size = (0, 0); // 尺寸在随后的 surfaceChanged 里
                shared.attached = None; // 新窗口 = 上一次的记录作废
            }
            sync(shared);
        }
        (SurfaceKind::Surface, "surfaceChanged") => {
            // args: (SurfaceHolder holder, int format, int width, int height)
            let width = int_arg(env, args, 2);
            let height = int_arg(env, args, 3);
            log::info!("erika.video(android): surfaceChanged {width}x{height}");
            lock(shared).size = (width, height);
            sync(shared);
        }
        (SurfaceKind::Surface, "surfaceDestroyed") => {
            log::info!("erika.video(android): surfaceDestroyed");
            detach_sync(shared);
            let mut shared = lock(shared);
            shared.window = None; // Drop → ANativeWindow_release
            shared.size = (0, 0);
        }
        _ => log::info!("erika.video(android): 回调 {method}"), // TEMP(log)
    }
}

/// 把 `SurfaceTexture` 包成 `Surface` → `ANativeWindow`，写进 [`Shared`] 并尝试挂载。
///
/// 老的 `Surface` 会被 `release()`（换尺寸/重复可用时）。**先 detach 再换**：命令是异步的，
/// 引擎可能还在往旧窗口上画。
fn attach_texture(
    shared: &Arc<Mutex<Shared>>,
    env: &mut JNIEnv<'_>,
    texture: &JObject<'_>,
    size: (u32, u32),
) {
    // 0 尺寸的窗口没法配 swapchain（会先建出 1x1 再 resize，白抖一下），
    // 等 `onSurfaceTextureSizeChanged` 再来。
    if size.0 == 0 || size.1 == 0 {
        log::info!("erika.video(android): 跳过 0 尺寸的 texture surface，等 sizeChanged"); // TEMP(log)
        return;
    }
    detach_sync(shared);
    let surface = match env.new_object(
        "android/view/Surface",
        "(Landroid/graphics/SurfaceTexture;)V",
        &[JValue::Object(texture)],
    ) {
        Ok(surface) => surface,
        Err(error) => {
            log::warn!("erika.video(android): new Surface(SurfaceTexture) 失败: {error}");
            return;
        }
    };
    let Some(window) = NativeWindow::from_surface(env, &surface) else {
        log::warn!("erika.video(android): Surface 拿不到 ANativeWindow");
        return;
    };
    let surface = match env.new_global_ref(&surface) {
        Ok(surface) => surface,
        Err(error) => {
            log::warn!("erika.video(android): Surface 转 global ref 失败: {error}");
            return;
        }
    };
    log::info!("erika.video(android): texture surface 就绪 {size:?} window={window:?}");
    {
        let mut state = lock(shared);
        if let Some(previous) = state.surface.replace(surface) {
            let _ = env.call_method(previous.as_obj(), "release", "()V", &[]);
        }
        state.window = Some(window);
        state.size = size;
        state.attached = None; // 新窗口 = 上一次的记录作废
    }
    sync(shared);
}

/// 释放我们自己持有的 Java `Surface`（Texture 路径）。**必须先 `release()` 再 drop**：
/// `ANativeWindow` 是另一份引用，但 producer 连接归这个 `Surface` 所有。
fn release_surface(state: &mut Shared, env: &mut JNIEnv<'_>) {
    if let Some(surface) = state.surface.take() {
        let _ = env.call_method(surface.as_obj(), "release", "()V", &[]);
    }
}

/// 源 / 窗口 / 尺寸都齐了就把窗口交给引擎；不齐就什么都不做。
///
/// 幂等：同一个窗口 + 同一个尺寸连续来几次（`surfaceChanged` 会重复）只发一次命令。
fn sync(shared: &Arc<Mutex<Shared>>) {
    let mut state = lock(shared);
    let Some(source) = state.source.clone() else {
        return;
    };
    let (width, height) = state.size;
    // **0 尺寸不能挂**：`surfaceCreated` 时尺寸还是 (0,0)，真尺寸要等 `surfaceChanged`。
    // 挂了会怎样：引擎那边夹成 1x1 建一次 swapchain，紧接着 resize 重建一次 ——
    // 实测（电视）会留下"同一个 ANativeWindow 上两次 configure"的竞态，恢复时撞
    // `ERROR_NATIVE_WINDOW_IN_USE_KHR`，最后 `Surface is not configured for presentation`
    // 直接 panic。等一帧再挂，代价是 ≤16.7ms 黑屏，换来的是整条路不再抖。
    if width == 0 || height == 0 {
        return;
    }
    // 只在这个小块里借 `window`：借出去期间不能写 `state.attached`。
    let (addr, copy, caps) = match state.window.as_ref() {
        None => return,
        Some(window) => {
            let addr = window.addr();
            if state.attached == Some((addr, (width, height))) {
                return; // 这个窗口这个尺寸已经交过了
            }
            (addr, window.acquire(), state.caps) // 随命令移交的一份引用（命令是异步的）
        }
    };
    state.attached = Some((addr, (width, height)));
    let scale = state.scale;
    drop(state); // 发命令不持锁
    log::info!("erika.video(android): attach {width}x{height} scale={scale} window={addr:#x}");
    source.attach_surface(copy, (width, height), scale, caps);
}

/// 把窗口从引擎上**同步**摘下来（`surfaceDestroyed` / 控件销毁）。幂等。
///
/// 即使 `attached` 已经为空，只要 `source` 还在就仍要发一次同步屏障：引擎命令队列保序，
/// 屏障返回说明此前排队的 `AttachSurface` 和在途 `render_tick` 都已退出、旧
/// `ANativeWindow` 可以安全交给系统回收。
fn detach_sync(shared: &Arc<Mutex<Shared>>) {
    let source = {
        let mut state = lock(shared);
        state.attached = None;
        state.source.clone()
    };
    if let Some(source) = source {
        source.detach_surface_sync(std::time::Duration::from_millis(500));
    }
    log::info!("erika.video(android): detach_sync");
}

/// `Object[]` 里的 `Integer` 拆箱。
fn int_arg(env: &mut JNIEnv<'_>, args: &JObjectArray<'_>, at: i32) -> u32 {
    env.get_object_array_element(args, at)
        .ok()
        .and_then(|object| env.call_method(&object, "intValue", "()I", &[]).ok())
        .and_then(|value| value.i().ok())
        .unwrap_or(0)
        .max(0) as u32
}

/// `Context.getResources().getDisplayMetrics().density`。
///
/// NSH 的 points × density = 像素（它自己的 agent 也是这么换的），而 erika 的
/// `SurfaceMetrics.content_scale` 要的正是这个倍率：它拿它做弹幕/字幕的字号与版面。
fn density_of(env: &mut JNIEnv<'_>, context: &GlobalRef) -> nsh::jni::errors::Result<f64> {
    let resources = env
        .call_method(
            context.as_obj(),
            "getResources",
            "()Landroid/content/res/Resources;",
            &[],
        )?
        .l()?;
    let metrics = env
        .call_method(
            &resources,
            "getDisplayMetrics",
            "()Landroid/util/DisplayMetrics;",
            &[],
        )?
        .l()?;
    Ok(env.get_field(&metrics, "density", "F")?.f()? as f64)
}

/// 宿主对**这块屏 / 这块面**的 HDR 申报（`SurfaceOutputCapabilities`），随 attach 交出去。
///
/// erika 的输出模式固定 `Auto`：它靠 `extended_linear` 判"这块屏能不能吃 HDR10"、
/// `direct_composition` 判"这块面是不是直通层"（`AutoOutput::eligible`），不够就回落
/// SDR 并记一个 `fallback_reason`。探不到当不支持 —— 只记日志，不影响播放。
fn output_capabilities_of(
    env: &mut JNIEnv<'_>,
    context: &GlobalRef,
    kind: SurfaceKind,
) -> erika::SurfaceOutputCapabilities {
    use erika::SurfaceOutputCapabilities;
    use erika::renderer::output::OutputFallbackReason as Reason;

    if kind != SurfaceKind::Surface {
        // `TextureView`：和 UI 同一层、由 hwui 合成 —— HDR10 要 opaque + 直通层，给不了。
        return SurfaceOutputCapabilities {
            direct_composition: false,
            fallback_reason: Reason::HybridCompositionRequired,
            ..Default::default()
        };
    }
    let hdr10 = hdr10_supported(env, context);
    SurfaceOutputCapabilities {
        extended_linear: hdr10,
        // `SurfaceView`：视频独占一层（BLAST），不经混合合成。
        direct_composition: true,
        // 0 = 系统自动（`Auto`→HDR10 用不到 headroom；`set_output_headroom` 是
        // ExtendedLinear(scRGB) 才要的）。
        desired_headroom: 0.0,
        fallback_reason: if hdr10 {
            Reason::None
        } else {
            Reason::DisplayHdrUnsupported
        },
    }
}

/// 这块屏能不能吃 HDR10：`Display.isHdr()`（**已经尊重**用户在系统里关掉的 HDR 类型）
/// 且 `getHdrCapabilities().getSupportedHdrTypes()` 里有 `HDR_TYPE_HDR10`（= 2）。
///
/// 任何一步 JNI 失败都按"不支持"处理（`Auto` 会回落 SDR）—— 探测不该影响播放。
fn hdr10_supported(env: &mut JNIEnv<'_>, context: &GlobalRef) -> bool {
    // `android.view.Display.HDR_TYPE_HDR10`
    const HDR_TYPE_HDR10: i32 = 2;

    let probe = (|| -> nsh::jni::errors::Result<bool> {
        // `Context.WINDOW_SERVICE`（常量值是 "window"）。
        let service = env.new_string("window")?;
        let manager = env
            .call_method(
                context.as_obj(),
                "getSystemService",
                "(Ljava/lang/String;)Ljava/lang/Object;",
                &[JValue::Object(&service)],
            )?
            .l()?;
        let display = env
            .call_method(
                &manager,
                "getDefaultDisplay",
                "()Landroid/view/Display;",
                &[],
            )?
            .l()?;
        if !env.call_method(&display, "isHdr", "()Z", &[])?.z()? {
            return Ok(false);
        }
        let capabilities = env
            .call_method(
                &display,
                "getHdrCapabilities",
                "()Landroid/view/Display$HdrCapabilities;",
                &[],
            )?
            .l()?;
        let types = JIntArray::from(
            env.call_method(&capabilities, "getSupportedHdrTypes", "()[I", &[])?
                .l()?,
        );
        let len = env.get_array_length(&types)?;
        let mut supported = vec![0i32; len.max(0) as usize];
        env.get_int_array_region(&types, 0, &mut supported)?;
        Ok(supported.contains(&HDR_TYPE_HDR10))
    })();

    match probe {
        Ok(supported) => supported,
        Err(error) => {
            log::warn!("erika.video(android): 探测 HDR 能力失败，按不支持处理: {error}");
            false
        }
    }
}

/// `Display.getRefreshRate()` 与当前模式（`Display.Mode`）的刷新率。
///
/// 为什么两样都取：`getRefreshRate()` 在某些电视盒子上是"首选模式"的值，
/// `getMode().getRefreshRate()` 才是**当前正在跑**的那个模式（HDMI 切 50/59.94 时会变）。
/// 两者不一致本身就说明"我们以为的 60Hz 不是现在这个"。
fn display_info_of(
    env: &mut JNIEnv<'_>,
    context: &GlobalRef,
) -> nsh::jni::errors::Result<(f64, f64)> {
    // `Context.WINDOW_SERVICE`（常量值是 "window"）。
    let service = env.new_string("window")?;
    let manager = env
        .call_method(
            context.as_obj(),
            "getSystemService",
            "(Ljava/lang/String;)Ljava/lang/Object;",
            &[JValue::Object(&service)],
        )?
        .l()?;
    let display = env
        .call_method(
            &manager,
            "getDefaultDisplay",
            "()Landroid/view/Display;",
            &[],
        )?
        .l()?;
    let hz = env
        .call_method(&display, "getRefreshRate", "()F", &[])?
        .f()? as f64;
    // `Display.getMode()` 是 API 23+，本项目 minSdk 26，可以直用。
    let mode = env
        .call_method(&display, "getMode", "()Landroid/view/Display$Mode;", &[])?
        .l()?;
    let mode_hz = env.call_method(&mode, "getRefreshRate", "()F", &[])?.f()? as f64;
    Ok((hz, mode_hz))
}

/// 拿锁，**容忍 poison**：某个回调 panic 之后其余代码还该继续跑，而不是层层 `unwrap` 再炸。
fn lock(shared: &Arc<Mutex<Shared>>) -> MutexGuard<'_, Shared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
