use std::{
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use actor_lite::ActorHandle;

use crate::{
    ErikaPlayer,
    core::{
        capabilities::Capabilities,
        engine::ErikaEngine,
        source::{Canvas, DanmakuSlot, FrameSlot, ViewSource},
    },
};
/// 进程级引擎（`RESIDENT_ENGINE` 模式用）：第一次访问时创建，之后全程复用。
///
/// 取舍：
/// - 它**永不 Drop**（`LazyLock` 不做析构），所以退出时不摘表也不 `stop()` —— 进程要退了，
///   交给操作系统即可；也意味着**没有"重启引擎"的入口**（需要的话换 `OnceLock<Mutex<Option<_>>>`）；
/// - 常驻期间 `registry` 里那台 `ViewSource` 同样一直注册着，页面反复挂载/卸载不会再
///   `unregister` —— 这是有意的，不要当泄漏修；
/// - 里面是 `Option`，所以 `ErikaPlayer::new_static()` 起不来时**返回 `Err` 且不缓存失败**，
///   下次调用会重试；目前没有公开的关机入口（真需要时把它 `take()` 掉即可）。
pub static RESIDENT_SESSION: LazyLock<Mutex<Option<ErikaSession>>> =
    LazyLock::new(|| Mutex::new(None));

/// 唯一所有者：不可克隆。Drop 即关机。
pub struct ErikaSession {
    pub(crate) id: u64,
    pub(crate) engine: ActorHandle<ErikaEngine>,
    pub(crate) player: erika::Player,
    /// 独立弹幕层的邮箱（引擎写、UI 读）。和帧槽一样由会话持有、克隆给引擎。
    pub(crate) danmaku: Arc<DanmakuSlot>,
    /// 这台引擎的能力（引擎写一次、句柄直读）。
    pub(crate) capabilities: Capabilities,
}
impl ErikaSession {
    /// 建一台引擎。**唯一的所有者**由此产生：`Drop` 时摘表 + 停引擎。
    ///
    /// 一般由 [`ErikaPlayer::new`](crate::ErikaPlayer::new) 调 —— 那边会把它装进句柄的票据里，
    /// 等组件挂载时认领。直接调它意味着你自己负责关机（测试 / 无头脚本）。
    pub fn create() -> Result<Self, String> {
        let frames = Arc::new(FrameSlot::new());
        let danmaku = Arc::new(DanmakuSlot::new());
        let canvas = Canvas::new();
        // 这台引擎的能力（不变的那部分）：引擎建好时写一次，句柄直读。
        let capabilities = Capabilities::default();
        let (tx, rx) = std::sync::mpsc::channel();
        // `try_spawn_thread` 把"构造阶段 panic"变成可回传的错误
        // (没有 Vulkan 时 `ErikaEngine::new` 就是在这里炸的)。
        let engine = actor_lite::try_spawn_thread("erika-engine", {
            let frames = frames.clone();
            let danmaku = danmaku.clone();
            let canvas = canvas.clone();
            let capabilities = capabilities.clone();
            move || {
                let engine = ErikaEngine::new(frames, danmaku, canvas, capabilities);
                let player = engine.player_clone();
                let _ = tx.send(player);
                engine
            }
        })
        .map_err(|error| format!("引擎线程启动失败: {error}"))?;
        let player = rx
            .recv_timeout(Duration::from_millis(500))
            .map_err(|error| format!("引擎线程没能交出 Player: {error}"))?;

        let id = crate::core::registry::next_id();
        let source = ViewSource::new(id, frames, canvas, engine.clone());
        crate::core::registry::register(id, source);
        Ok(Self {
            id,
            engine,
            player,
            danmaku,
            capabilities,
        })
    }
    /// 借出一个**无票**句柄：它永远不能被认领，只用来发命令 / 读状态。
    pub fn player(&self) -> ErikaPlayer {
        ErikaPlayer {
            id: self.id,
            player: self.player.clone(),
            engine: self.engine.clone(),
            danmaku: self.danmaku.clone(),
            capabilities: self.capabilities.clone(),
            session: None,
        }
    }
}
impl Drop for ErikaSession {
    fn drop(&mut self) {
        crate::core::registry::unregister(self.id);
        self.engine.stop();
    }
}
/// 组件"我要自己搞一台引擎"时统一走这里：
/// Linux → 常驻（不持守卫）；其它平台 → 每页（守卫交给组件）。
pub(crate) fn component_engine() -> Result<(Option<ErikaSession>, ErikaPlayer), String> {
    if cfg!(target_os = "linux") {
        Ok((None, ErikaPlayer::new_static()?))
    } else {
        let session = ErikaSession::create()?;
        let player = session.player();
        Ok((Some(session), player))
    }
}
