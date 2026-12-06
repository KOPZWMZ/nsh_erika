//! `erika.video`：Android 适配层。
//!
//! **当前是最小可编译版本**：只把一块 `android.view.SurfaceView` 交给 NSH 布局，
//! 还没有接 surface / 帧源 / 渲染。
//!
//! 与另外两个平台的关键差异：Linux 交出 `GtkWidget`、Windows 直接拿画布画，
//! 而 Android 的 [`NativeComponent::view`] 必须返回一个真实的 `android.view.View`
//! 的全局引用 —— 画什么由那个 View 自己决定。所以这里的选择是 `SurfaceView`：
//! erika 在 Android 上走 `ANativeWindow` → wgpu（Vulkan/GLES），且只有
//! direct-composited 的 `SurfaceView` 能走 extended-linear；
//! `TextureView` 永远只走 SDR path。
//!
//! # TODO（接线，见 `dev_doc/android-bridge-handoff.md`）
//!
//! 1. `set_prop("source")` → `ViewSource::resolve` → `holder.getSurface()` →
//!    `ANativeWindow_fromSurface` → 把指针送进引擎线程；
//! 2. 引擎侧 `ensure_android_surface` attach / resize，`render_tick` 直接画进 surface；
//! 3. `destroy` 里 `detach_surface` + `ANativeWindow_release`；
//! 4. Surface 生命周期（created / destroyed）目前完全没处理 —— 纯 Rust 需要
//!    `Proxy.newProxyInstance` 造 `SurfaceHolder.Callback`，或先轮询 `getSurface().isValid()`。

use std::rc::Rc;

use nsh::jni::JNIEnv;
use nsh::jni::objects::{GlobalRef, JValue};
use nsh::{ComponentContext, ComponentFactory, NativeComponent};
use nsh_core::JsonValue;

/// 注册用的工厂（`lib.rs::register` 拿它注册 `erika.video`）。
pub(crate) fn factory() -> ComponentFactory {
    Rc::new(|cx: ComponentContext| -> Box<dyn NativeComponent> { Box::new(ErikaView::new(cx)) })
}

/// `erika.video` 的 Android 侧：一块 `SurfaceView`。
pub(crate) struct ErikaView {
    /// 持有的 View；NSH 把它塞进原生视图树，所以必须是全局引用。
    view: GlobalRef,
    /// 造 View 时用到的 `android.content.Context`，接线时还要用它找 holder。
    #[allow(dead_code)]
    context: ComponentContext,
}

impl ErikaView {
    fn new(context: ComponentContext) -> Self {
        let android_context = context.android_context().clone();
        let view = context
            .with_env(|env| {
                let view = env.new_object(
                    "android/view/SurfaceView",
                    "(Landroid/content/Context;)V",
                    &[JValue::Object(android_context.as_obj())],
                )?;
                env.new_global_ref(view)
            })
            .expect("erika.video: 创建 SurfaceView 失败");
        Self { view, context }
    }
}

impl NativeComponent for ErikaView {
    fn view(&self) -> &GlobalRef {
        &self.view
    }

    fn set_prop(&mut self, _env: &mut JNIEnv<'_>, _name: &str, _value: Option<&JsonValue>) {
        // 唯一的 prop 是 `source`（帧源号）。接线前先什么都不做：
        // 控制语义（playing / muted / volume / rate）在组件层就被翻成引擎命令，
        // 根本到不了这里 —— 控件不碰播放语义。
    }
}
