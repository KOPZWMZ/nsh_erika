//! `Choreographer` 回调 —— **vsync 唤醒源**（Android 上默认启用，无开关）。
//!
//! 只做一件事：每格给引擎发一条 [`CanvasCmd::Vsync`](crate::core::cmd::CanvasCmd)，
//! 把引擎从 sleep 里叫醒。**渲不渲仍然由 `frame_due()` 决定**（25fps 内容还是 25 次/秒），
//! 变的只是"什么时候能开拍"由显示器的网格给，而不是我们按墙钟猜。
//!
//! 为什么：`Tick` 的 deadline 是墙钟累加出来的，和显示器是两个独立时钟，相位必然漂；
//! 由 vsync 叫醒之后，拍子天然挂在网格上，而内容 deadline 仍然精确（`mark()` 还是 `+= every`）。
//!
//! 结构：一个**自我续投**的 `Choreographer.FrameCallback`（用 `java.lang.reflect.Proxy`
//! 实现，见 `nsh::proxy`）。回调跑在 UI 线程，只发一条命令（微秒级），**不在回调里干活**。
//!
//! - 续投需要两样东西：`Choreographer` 与**回调对象自己**的全局引用（`Proxy` 一 drop，
//!   Java 侧的调用就什么也不做）；两者都放进闭包共享的 `slot` 里。
//! - `Choreographer` 是**线程局部**的：`getInstance()` 与 `postFrameCallback()` 必须同线程。
//!   所以 [`start`] 只能在 UI 线程调（组件构造就在 UI 线程），续投发生在 `doFrame` 里，
//!   同一个线程，合法。
//! - `Drop` 只置停止标志（下一帧自己不再续投），**不**跨线程碰 Choreographer。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use nsh::jni::{
    JNIEnv,
    objects::{GlobalRef, JValue},
};
use nsh::proxy;

/// 每格要投递出去的回调。**跑在 UI 线程，必须立刻返回**：发一条命令，不要在这里干活。
pub(crate) type FrameSink = Box<dyn Fn() + Send + Sync>;

/// 活着的 ticker。`Drop` 让回调停止续投。
pub(crate) struct VsyncTicker {
    stop: Arc<AtomicBool>,
    /// 必须活到结束：`Proxy` 一 drop，Java 侧对它的调用就变成空操作。
    _callback: proxy::Proxy,
}

impl Drop for VsyncTicker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// 起一个自我续投的 `Choreographer.FrameCallback`，每格调一次 `sink`。**只在 UI 线程调。**
pub(crate) fn start(
    env: &mut JNIEnv<'_>,
    sink: FrameSink,
) -> nsh::jni::errors::Result<VsyncTicker> {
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
                    sink();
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
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((choreographer, callback_ref));
    repost(env, &slot);

    log::info!("erika.video(android): vsync 唤醒源已启动");
    Ok(VsyncTicker {
        stop,
        _callback: callback,
    })
}

/// 投下一帧。必须在 `Choreographer` 的线程上调。
fn repost(env: &mut JNIEnv<'_>, slot: &Arc<Mutex<Option<(GlobalRef, GlobalRef)>>>) {
    let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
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
