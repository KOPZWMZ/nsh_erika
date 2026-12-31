//! 能力（[`Capabilities`]）：**这台引擎**支持什么 —— 渲染器 / GPU /（以后）显示器。
//!
//! 和帧槽 / 画布几何不一样：那些是**视图侧**的共享几何（平台控件要读，所以挂
//! [`ViewSource`](crate::core::source::ViewSource)、走注册表）；能力只有引擎写、
//! 只有 [`ErikaPlayer`](crate::ErikaPlayer) 读，控件根本不关心 —— 所以直接挂在句柄上
//! （和弹幕邮箱一样由会话克隆给引擎和句柄）。

use std::sync::{Arc, OnceLock};

use erika::renderer::pipeline::UpscalerCapabilities;

/// 这台引擎的能力。
///
/// 为什么不是进程级 `static`：能力里有些跟着窗口所在的**显示器**走（刷新率、HDR 支持 ——
/// 插拔 / 切换就变），换一台引擎就换一份答案。不变的（超分）用 `OnceLock` 写一次；
/// 会变的那部分以后再加字段（那时就不是 `OnceLock` 了）。
///
/// 为什么不用引擎线程回执查询：值只住 `PresenterRuntime` / renderer 里（引擎线程），
/// 每次读都过一趟引擎线程（还要等回执、能超时）不值当。
#[derive(Clone, Default)]
pub(crate) struct Capabilities {
    /// 超分模式与着色器能力。**建好引擎就不变**。
    upscalers: Arc<OnceLock<UpscalerCapabilities>>,
}

impl Capabilities {
    /// 引擎线程在 [`ErikaEngine::new`](crate::core::engine::ErikaEngine::new) 里调一次
    /// （之后 `set` 是 no-op）。
    pub(crate) fn publish_upscalers(&self, capabilities: UpscalerCapabilities) {
        let _ = self.upscalers.set(capabilities);
    }
    /// `None` = 还没写（引擎没建好 / 已销毁）。
    pub(crate) fn upscalers(&self) -> Option<&UpscalerCapabilities> {
        self.upscalers.get()
    }
}
