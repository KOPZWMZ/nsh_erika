//! 视图的"活性"：**Activity 前后台 + vsync 唤醒源**，一个 [`Lifecycle`] 管到底。
//!
//! 这是**两个不同的 Java 接口**（Android 没有统一事件流），各是一个 `Proxy`：
//!
//! | 信号 | Java 接口 | 谁调 / 什么时候 | 注册在 |
//! |---|---|---|---|
//! | 前后台 | `android.app.Application$ActivityLifecycleCallbacks` | Activity 状态变化（Home / 切 App / 锁屏） | `Application` |
//! | vsync | `android.view.Choreographer$FrameCallback` | 显示器每刷新一帧（UI 线程） | `Choreographer` |
//!
//! 规则只有一条：**前台才开 vsync；进后台停 vsync 并通知上层（暂停）**。
//!
//! - `onActivityStarted` → ticker 不在就起；
//! - `onActivityStopped` → 停 ticker + 调 `on_background()`；
//!   但 `isChangingConfigurations()` 的 stop 是转屏 / 分屏 / 字体缩放的重建，不是后台，跳过；
//! - `onActivityPaused` **不用**：弹系统对话框、下拉通知栏只 pause 不 stop。
//!
//! 对外只有 [`Lifecycle::start`] 的两个闭包：`wake`（每显示帧叫一次引擎 → `display_tick`）
//! 和 `on_background`（现在是暂停播放）。之所以把 ticker 和生命周期放同一个模块：**ticker
//! 的开关就是生命周期**（见 `onActivityStopped`），规则只该存在一处。
//!
//! # 踩过的坑
//!
//! - `Choreographer` 是**线程局部**的：`getInstance()` 与 `postFrameCallback()` 必须同线程。
//!   本模块的函数只能在 **UI 线程**调（组件构造 / 生命周期回调本来就在 UI 线程），续投在
//!   `doFrame` 里，还是同一个线程。
//! - 两个 `Proxy` 都必须活着才收得到调用（`Proxy` 一 drop，Java 侧对它调用就变空操作）：
//!   ticker 的 Proxy 由 [`Ticker`] 持有，Activity 的 Proxy 由 [`Lifecycle`] 持有。
//! - 回调里 panic 不能穿过 JNI（会 abort 整个进程）：两个 handler 都 `catch_unwind` 兜住。
//! - `Drop` 只置停止标志（下一帧自己不再续投），**不**跨线程碰 Choreographer。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use nsh::jni::{
    JNIEnv,
    objects::{GlobalRef, JObject, JObjectArray, JValue},
};
use nsh::proxy;

/// 每显示帧投递出去的回调。**跑在 UI 线程，必须立刻返回**：发一条命令，不要在这里干活。
type Wake = Arc<dyn Fn() + Send + Sync>;
/// 进后台时通知上层。**跑在 UI 线程**，同样只做瞬时动作（现在是发一条"暂停"命令）。
type OnBackground = Arc<dyn Fn() + Send + Sync>;

/// 活着的 vsync ticker。`Drop` 让回调停止续投。
struct Ticker {
    stop: Arc<AtomicBool>,
    /// 必须活到结束：`Proxy` 一 drop，Java 侧对它的调用就变成空操作。
    _callback: proxy::Proxy,
}

impl Drop for Ticker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// 一个视图的生命周期监听。`stop()` 注销；剩下靠 `Drop` 收尾。
pub(crate) struct Lifecycle {
    /// `Application` 与回调（`None` = 前后台监听没挂上 —— vsync 照常跑）。
    app: Option<GlobalRef>,
    callbacks: Option<proxy::Proxy>,
    /// 当前这个 ticker（`None` = 后台 / 起失败了）。Activity 回调从这里开/关。
    ticker: Arc<Mutex<Option<Ticker>>>,
}

impl Lifecycle {
    /// 注销 Activity 回调并停 ticker。**在组件 `destroy` 里调**（要 JNIEnv）。
    pub(crate) fn stop(&mut self, env: &mut JNIEnv<'_>) {
        if let (Some(app), Some(callbacks)) = (&self.app, &self.callbacks) {
            if let Err(error) = env.call_method(
                app.as_obj(),
                "unregisterActivityLifecycleCallbacks",
                "(Landroid/app/Application$ActivityLifecycleCallbacks;)V",
                &[JValue::Object(callbacks.as_obj())],
            ) {
                log::warn!("erika.video(android): 注销生命周期回调失败: {error}");
            }
        }
        self.ticker
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
    }
}

/// 起 vsync ticker 并挂前后台回调。**只在 UI 线程调。**
///
/// - `context`：任何 `Context`（组件拿到的 `android_context`），内部取 `getApplicationContext()`；
/// - `wake`：每显示帧叫一次（现在是 `ViewSource::display_tick`）；
/// - `on_background`：进后台时调（现在是暂停）。
///
/// 初始按"在前台"处理（ticker 起不起失败都只记一行：后台回来时 `onActivityStarted` 会再试）。
///
/// ⚠️ **前后台回调挂不上不能把 ticker 带走**：ticker 活在这个函数里的局部 `Arc` 上，返回
/// `Err` 就等于把它 `drop` 掉（`Ticker::drop` 置 stop → 下一帧不再续投）。踩过一次：
/// 接口名写成 `android/app/...`（斜杠，`Class.forName` 只吃 `android.app....`）→
/// `proxy::implement` 报 ClassNotFound → 整个 `start` 失败 → 安卓**彻底没有 DisplayTick**：
/// 出帧退回 `audio_tick` 那条路（掉帧），`上屏/解码` 两个读数也永远是 0。
pub(crate) fn start(
    env: &mut JNIEnv<'_>,
    context: &GlobalRef,
    wake: impl Fn() + Send + Sync + 'static,
    on_background: impl Fn() + Send + Sync + 'static,
) -> nsh::jni::errors::Result<Lifecycle> {
    let wake: Wake = Arc::new(wake);
    let on_background: OnBackground = Arc::new(on_background);
    let ticker: Arc<Mutex<Option<Ticker>>> = Arc::new(Mutex::new(None));

    match start_ticker(env, Arc::clone(&wake)) {
        Ok(started) => *ticker.lock().unwrap_or_else(|error| error.into_inner()) = Some(started),
        Err(error) => log::warn!("erika.video(android): vsync 唤醒源启动失败: {error}"),
    }

    match watch_activity(
        env,
        context,
        Arc::clone(&ticker),
        Arc::clone(&wake),
        Arc::clone(&on_background),
    ) {
        Ok((app, callbacks)) => {
            log::info!("erika.video(android): 生命周期监听已挂（切后台暂停）");
            Ok(Lifecycle {
                app: Some(app),
                callbacks: Some(callbacks),
                ticker,
            })
        }
        Err(error) => {
            log::warn!("erika.video(android): 生命周期监听启动失败（vsync 照常跑）: {error}");
            Ok(Lifecycle {
                app: None,
                callbacks: None,
                ticker,
            })
        }
    }
}

/// 挂 `Application$ActivityLifecycleCallbacks`，返回 `(Application, 回调)`（注销时要用）。
///
/// 失败只是"没有前后台监听"（ticker 仍由 [`start`] 留着），所以这里照常 `?`。
fn watch_activity(
    env: &mut JNIEnv<'_>,
    context: &GlobalRef,
    ticker: Arc<Mutex<Option<Ticker>>>,
    wake: Wake,
    on_background: OnBackground,
) -> nsh::jni::errors::Result<(GlobalRef, proxy::Proxy)> {
    // 回调说的是不是我们这个 view 所在的 Activity：要用到 `context`（`NshView` 的 Context），
    // 它自己不是 `Clone`，所以要另拿一份全局引用给闭包。
    let our_context = env.new_global_ref(context.as_obj())?;
    let callbacks = proxy::implement(
        env,
        // ⚠️ `java.lang.reflect.Proxy` 的 `Class.forName` 要**二进制名（点）**：
        // `android.app.Application$ActivityLifecycleCallbacks`，不是 `android/app/...`。
        &["android.app.Application$ActivityLifecycleCallbacks"],
        move |env, method, args| {
            // panic 不能穿过 JNI（那会 abort 整个进程）。
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match method {
                // `Started` 是… 的开始，`Resumed` 每次回前台（包括弹窗回来、首次）都有：
                // 两个都来一遍，ticker 起失败过也能在下次回来时补上。
                "onActivityStarted" | "onActivityResumed" => {
                    if !is_our_activity(env, args, &our_context) {
                        return;
                    }
                    let mut slot = ticker.lock().unwrap_or_else(|error| error.into_inner());
                    if slot.is_none() {
                        match start_ticker(env, Arc::clone(&wake)) {
                            Ok(started) => *slot = Some(started),
                            Err(error) => {
                                log::warn!("erika.video(android): vsync 唤醒源重启失败: {error}")
                            }
                        }
                    }
                }
                "onActivityStopped" => {
                    if !is_our_activity(env, args, &our_context) {
                        return;
                    }
                    // 转屏 / 分屏重建也走 stop，那不是"切后台"，别当后台。
                    if is_changing_configurations(env, args) {
                        return;
                    }
                    ticker
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .take();
                    log::info!("erika.video(android): 进后台 → 停 vsync + 暂停");
                    on_background();
                }
                _ => {}
            }));
            if outcome.is_err() {
                log::error!("erika.video(android): 生命周期回调 panic 了（已兜住）");
            }
            // 我们自己在下面吞了 JNI 错误（`unwrap_or(false)` 之类），异常还挂在 env 上；
            // 带着它返回 Java 就是一次未捕获异常 —— 在这里清掉（`nsh::proxy` 只在 handler
            // 返回 `Err` 时清，我们这里都是 `Ok`）。
            clear_exception(env);
            Ok(None)
        },
    )?;

    let app = env
        .call_method(
            context.as_obj(),
            "getApplicationContext",
            "()Landroid/content/Context;",
            &[],
        )?
        .l()?;
    let app = env.new_global_ref(&app)?;
    env.call_method(
        app.as_obj(),
        "registerActivityLifecycleCallbacks",
        "(Landroid/app/Application$ActivityLifecycleCallbacks;)V",
        &[JValue::Object(callbacks.as_obj())],
    )?;
    Ok((app, callbacks))
}

/// 清掉 env 上挂着的 Java 异常（有的话）。**吞了 JNI 错误之后必须调**：否则那个异常会
/// 跟着这次 native 调用返回 Java，变成一次"未捕获异常"。
fn clear_exception(env: &mut JNIEnv<'_>) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
}

/// 这次 `onActivity*` 回调说的是**我们这个 view 所在的那个 Activity** 吗？
///
/// `ActivityLifecycleCallbacks` 是挂在 `Application` 上的，同进程里**别的** Activity 起停
/// 也会进来（app 在 `nsh.json android.application` 里声明的 `<activity>`、nsh 的另一个
/// 宿主……）：那些不算"我们的前后台"，不然别的 Activity 一停就暂停视频 + 停 ticker。
///
/// 解析不出来（`context` 不是 Activity / 没有 `getBaseContext` 链）时**按"是"处理** ——
/// 宁可按后台暂停，也不要漏暂停。
fn is_our_activity(env: &mut JNIEnv<'_>, args: &JObjectArray<'_>, context: &GlobalRef) -> bool {
    let Some(our) = activity_of(env, context) else {
        return true;
    };
    let Some(activity) = activity_arg(env, args) else {
        return true;
    };
    env.is_same_object(&activity, &our).unwrap_or(true)
}

/// 回调的第一个参数（`onActivity*(activity, …)` 里那个 Activity）。
fn activity_arg<'local>(
    env: &mut JNIEnv<'local>,
    args: &JObjectArray<'_>,
) -> Option<JObject<'local>> {
    let activity = env.get_object_array_element(args, 0).ok()?;
    (!activity.is_null()).then_some(activity)
}

/// `context`（`NshView` 的 Context，通常是 `MutableContextWrapper`）里包着的 Activity。
///
/// 一层层 `getBaseContext()` 往上找（正常一层就是；每次现查，别缓存 —— 转屏重建之后
/// `MutableContextWrapper` 的 base 会换成新的 Activity）。找不到 → `None`。
fn activity_of<'local>(env: &mut JNIEnv<'local>, context: &GlobalRef) -> Option<GlobalRef> {
    let mut current: JObject<'local> = env.new_local_ref(context.as_obj()).ok()?;
    for _ in 0..8 {
        if env
            .is_instance_of(&current, "android/app/Activity")
            .unwrap_or(false)
        {
            return env.new_global_ref(&current).ok();
        }
        let next = env
            .call_method(
                &current,
                "getBaseContext",
                "()Landroid/content/Context;",
                &[],
            )
            .ok()?
            .l()
            .ok()?;
        if next.is_null() {
            break;
        }
        current = next;
    }
    None
}

/// 这次 stop 是不是配置变更（转屏 / 分屏 / 字体缩放）引起的重建？
///
/// `ActivityLifecycleCallbacks.onActivityStopped(activity)` 的第一个参数就是那个 Activity。
/// 读不到就按"不是"处理（宁可按后台暂停，也不要漏暂停）。
fn is_changing_configurations(env: &mut JNIEnv<'_>, args: &JObjectArray<'_>) -> bool {
    let Ok(activity) = env.get_object_array_element(args, 0) else {
        return false;
    };
    env.call_method(&activity, "isChangingConfigurations", "()Z", &[])
        .and_then(|value| value.z())
        .unwrap_or(false)
}

/// 起一个自我续投的 `Choreographer.FrameCallback`，每格调一次 `wake`。**只在 UI 线程调。**
fn start_ticker(env: &mut JNIEnv<'_>, wake: Wake) -> nsh::jni::errors::Result<Ticker> {
    let stop = Arc::new(AtomicBool::new(false));
    // (Choreographer, 回调自己) —— `GlobalRef` 不 Clone，所以整对放进锁里借用。
    let slot: Arc<Mutex<Option<(GlobalRef, GlobalRef)>>> = Arc::new(Mutex::new(None));

    let stop_in_handler = Arc::clone(&stop);
    let slot_in_handler = Arc::clone(&slot);

    let callback = proxy::implement(
        env,
        &["android.view.Choreographer$FrameCallback"],
        move |env, method, _args| {
            // panic 不能穿过 JNI（那会 abort 整个进程）。
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if method == "doFrame" {
                    wake();
                }
                // 续投：拿自己再投一次。
                if !stop_in_handler.load(Ordering::Relaxed) {
                    repost(env, &slot_in_handler);
                }
            }));
            if outcome.is_err() {
                log::error!("erika.video(android): vsync 回调 panic 了（已兜住，停止续投）");
                stop_in_handler.store(true, Ordering::Relaxed);
            }
            // `repost` 失败只打了日志：异常还挂在 env 上，带回去就是一次未捕获异常。
            clear_exception(env);
            Ok(None)
        },
    )?;

    let choreographer = env
        .call_static_method(
            "android/view/Choreographer",
            "getInstance",
            "()Landroid/view/Choreographer;",
            &[],
        )?
        .l()?;
    let choreographer = env.new_global_ref(&choreographer)?;
    let callback_ref = env.new_global_ref(callback.as_obj())?;
    *slot.lock().unwrap_or_else(|error| error.into_inner()) = Some((choreographer, callback_ref));
    repost(env, &slot);

    log::info!("erika.video(android): vsync 唤醒源已启动");
    Ok(Ticker {
        stop,
        _callback: callback,
    })
}

/// 投下一帧。必须在 `Choreographer` 的线程上调。
fn repost(env: &mut JNIEnv<'_>, slot: &Arc<Mutex<Option<(GlobalRef, GlobalRef)>>>) {
    let guard = slot.lock().unwrap_or_else(|error| error.into_inner());
    let Some((choreographer, callback)) = guard.as_ref() else {
        return;
    };
    let posted = env.call_method(
        choreographer.as_obj(),
        "postFrameCallback",
        "(Landroid/view/Choreographer$FrameCallback;)V",
        &[JValue::Object(callback.as_obj())],
    );
    if let Err(error) = posted {
        log::warn!("erika.video(android): vsync 续投失败: {error}");
    }
}
