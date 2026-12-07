//! `erika.video`：Android 适配层（`SurfaceView` + `SurfaceHolder.Callback`）。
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
//! # 一次挂载的时序（Android 的全部复杂度都在这里）
//!
//! ```text
//! 组件挂载 → 我们建 SurfaceView → NSH 把它塞进自己的视图树并布局
//!   ├ set_prop("source", n)      → ViewSource::resolve(n)      （谁在播）
//!   ├ surfaceCreated(holder)     → holder.getSurface() → ANativeWindow（往哪儿画）
//!   ├ surfaceChanged(w, h)       → 像素尺寸                      （画多大）
//!   └ 两个都齐了 → ViewSource::attach_surface(window, size, scale)
//!                      ↓（crossbeam 通道，唯一顺序保证）
//!                 引擎线程：presenter.attach_surface(PlatformSurface::Wgpu(..))
//! ```
//!
//! `surfaceCreated` 和 `set_prop` 的**先后顺序不保证**，尺寸也不在 `surfaceCreated`
//! 里给 —— 所以三个输入都只写进 [`Shared`]，由 [`sync`] 统一判断"现在能不能挂"。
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
//! 建 `SurfaceView` / 装回调失败时**不 panic**：记日志、退回一块普通 `View`
//! （[`ErikaView::wired`] 是 `None`），页面照常显示，错误留在日志里。回调里也包了
//! `catch_unwind`：panic 穿过 JNI 边界会直接 abort 整个进程，那是"闪退且没有报错"的
//! 典型来源。

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};

use nsh::jni::{
    JNIEnv,
    objects::{GlobalRef, JObjectArray, JValue},
};
use nsh::{ComponentContext, ComponentFactory, NativeComponent, proxy};
use nsh_core::JsonValue;

use crate::android::frames::NativeWindow;
use crate::core::source::ViewSource;

/// 注册用的工厂（`lib.rs::register` 拿它注册 `erika.video`）。
pub(crate) fn factory() -> ComponentFactory {
    Rc::new(|cx: ComponentContext| -> Box<dyn NativeComponent> { Box::new(ErikaView::new(cx)) })
}

/// `erika.video` 的 Android 侧。
pub(crate) struct ErikaView {
    /// 交给 NSH 的那块 View（成功时是 `SurfaceView`，失败时退化成普通 `View`）。
    view: GlobalRef,
    /// 接线用到的两个句柄。`None` = 初始化失败，只剩一块空 View（不 panic）。
    wired: Option<Wired>,
    /// 和回调共享的那份状态。
    shared: Arc<Mutex<Shared>>,
    #[allow(dead_code)]
    context: ComponentContext,
}

/// 接线成功的证据：拿着它们才能装/卸回调。
struct Wired {
    holder: GlobalRef,
    /// `SurfaceHolder.Callback`。**活着才收得到回调** —— 先 removeCallback 再释放。
    callback: proxy::Proxy,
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
    /// 窗口的像素尺寸（`surfaceChanged` 给的；`surfaceCreated` 时还是 (0, 0)）。
    size: (u32, u32),
    /// points → px 的倍率（Android 的 `density`）。
    scale: f64,
    /// 已经交给引擎的 `(窗口地址, 尺寸)`。**不拥有窗口**，只用来判断"要不要再发一次"。
    attached: Option<(usize, (u32, u32))>,
}

impl ErikaView {
    fn new(context: ComponentContext) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let android_context = context.android_context().clone();
        let sink = shared.clone();
        let built = context.with_env(|env| {
            let view = env.new_object(
                "android/view/SurfaceView",
                "(Landroid/content/Context;)V",
                &[JValue::Object(android_context.as_obj())],
            )?;
            let holder = env
                .call_method(&view, "getHolder", "()Landroid/view/SurfaceHolder;", &[])?
                .l()?;
            let density = density_of(env, &android_context)?;
            // SurfaceHolder.Callback：由 `java.lang.reflect.Proxy` 接住，回调落到 Rust
            // （`on_surface`），这样我们不用往 APK 里塞 Java 类。
            let callback = proxy::implement(
                env,
                &["android.view.SurfaceHolder$Callback"],
                move |env, method, args| {
                    // panic 不能穿过 JNI：那会 abort 整个进程（"闪退但没报错"）。
                    let outcome = catch_unwind(AssertUnwindSafe(|| {
                        on_surface(&sink, env, method, args);
                    }));
                    if outcome.is_err() {
                        log::error!("erika.video(android): 回调 {method} panic 了（已兜住）");
                        log::error!("erika.video(android): 回调 {method} panic 了（已兜住）");
                    }
                    Ok(None)
                },
            )?;
            env.call_method(
                &holder,
                "addCallback",
                "(Landroid/view/SurfaceHolder$Callback;)V",
                &[JValue::Object(callback.as_obj())],
            )?;
            let view_global = env.new_global_ref(&view)?;
            let holder_global = env.new_global_ref(&holder)?;
            Ok((
                view_global,
                Wired {
                    holder: holder_global,
                    callback,
                },
                density,
            ))
        });

        match built {
            Ok((view, wired, density)) => {
                lock(&shared).scale = density;
                log::info!("erika.video(android): SurfaceView 就绪 density={density}");
                surface_watchdog(shared.clone());
                Self {
                    view,
                    wired: Some(wired),
                    shared,
                    context,
                }
            }
            Err(error) => {
                // 兜底：一块普通 View，页面活着，错误在日志里。
                log::error!(
                    "erika.video(android): 建 SurfaceView / 装 SurfaceHolder.Callback 失败: {error}"
                );
                log::error!("erika.video(android): 建 SurfaceView 失败: {error}");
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
        detach(&self.shared);
        if let Some(wired) = &self.wired {
            let _ = env.call_method(
                &wired.holder,
                "removeCallback",
                "(Landroid/view/SurfaceHolder$Callback;)V",
                &[JValue::Object(wired.callback.as_obj())],
            );
        }
        let mut shared = lock(&self.shared);
        shared.window = None; // Drop → ANativeWindow_release
        shared.size = (0, 0);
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

/// Java 侧的 `SurfaceHolder.Callback`。**在 UI 线程被调用**。
///
/// 参数注意：`surfaceCreated` 给的是 **holder**，不是 surface —— surface 要问 holder 要
/// （`getSurface()`）；`surfaceChanged` 的 int 是**装箱的 `Integer`**，得走 `intValue()`。
fn on_surface(
    shared: &Arc<Mutex<Shared>>,
    env: &mut JNIEnv<'_>,
    method: &str,
    args: &JObjectArray<'_>,
) {
    match method {
        "surfaceCreated" => {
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
        "surfaceChanged" => {
            // args: (SurfaceHolder holder, int format, int width, int height)
            let width = int_arg(env, args, 2);
            let height = int_arg(env, args, 3);
            log::info!("erika.video(android): surfaceChanged {width}x{height}");
            lock(shared).size = (width, height);
            sync(shared);
        }
        "surfaceDestroyed" => {
            log::info!("erika.video(android): surfaceDestroyed");
            detach(shared);
            let mut shared = lock(shared);
            shared.window = None; // Drop → ANativeWindow_release
            shared.size = (0, 0);
        }
        other => log::debug!("erika.video(android): 回调 {other}"),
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
    // 只在这个小块里借 `window`：借出去期间不能写 `state.attached`。
    let (addr, copy) = match state.window.as_ref() {
        None => return,
        Some(window) => {
            let addr = window.addr();
            if state.attached == Some((addr, (width, height))) {
                return; // 这个窗口这个尺寸已经交过了
            }
            (addr, window.acquire()) // 随命令移交的一份引用（命令是异步的）
        }
    };
    state.attached = Some((addr, (width, height)));
    let scale = state.scale;
    drop(state); // 发命令不持锁
    log::info!("erika.video(android): attach {width}x{height} scale={scale} window={addr:#x}");
    source.attach_surface(copy, (width, height), scale);
}

/// 把窗口从引擎上摘下来（`surfaceDestroyed` / 卸载 / 换绑）。幂等。
fn detach(shared: &Arc<Mutex<Shared>>) {
    let mut state = lock(shared);
    if state.attached.take().is_none() {
        return;
    }
    let source = state.source.clone();
    drop(state);
    if let Some(source) = source {
        source.detach_surface();
    }
    log::info!("erika.video(android): detach");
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

/// 拿锁，**容忍 poison**：某个回调 panic 之后其余代码还该继续跑，而不是层层 `unwrap` 再炸。
fn lock(shared: &Arc<Mutex<Shared>>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
