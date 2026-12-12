//! 独立弹幕层：在宿主侧复用 `erika` 的公开布局引擎，把结果画到 NSH Canvas。
//!
//! 这个模块**不碰 presenter 的弹幕合成**：它自己持有 `DanmakuSession` + `DfmLayoutEngine`，
//! 排版结果通过 [`DanmakuPreparedFrame`] 发布给 UI；UI 每帧用 `player.position()` 查询
//! `DfmPreparedLayout::frame_layout`，再交给 [`canvas`](crate::danmaku_layer) 画。
//!
//! 与 `ErikaEngine` 的关系：
//!
//! - `DanmakuEngine` 是**独立的布局 actor**，不持有 `PresenterRuntime`、不建 GPU；
//! - 视频引擎继续按源帧率出帧；presenter 的弹幕在独立模式下应被关掉，
//!   否则同一批弹幕会画两遍。

pub(crate) mod canvas;
#[cfg(target_os = "linux")]
pub(crate) mod gpu;
pub(crate) mod overlay;

use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use actor_lite::{ActorContext, ActorCore, ActorHandle, CmdWait, ThreadActor};
use erika::danmaku::{
    DanmakuLayoutConfig, DanmakuRenderPlan, DanmakuSession, DanmakuTimeline, DanmakuTrackSource,
    DanmakuViewport, DfmLayoutEngine, DfmPreparedLayout,
};

use crate::{
    core::cmd::DanmakuCmd,
    danmaku::{
        DanmakuDensity, DanmakuFilter, DanmakuPaint, DanmakuPlacement, DanmakuSnapshot, DanmakuText,
    },
};

pub use canvas::danmaku_layer;
#[cfg(target_os = "linux")]
pub use gpu::danmaku_gpu_layer;
pub use overlay::danmaku_overlay;

/// 一次排版的不可变快照：`generation` 必须和 `layout` 一起读，否则 UI 可能拿到
/// “新 layout + 旧 generation”的组合。
#[derive(Clone)]
pub(crate) struct DanmakuPreparedFrame {
    pub(crate) generation: u64,
    pub(crate) layout: Arc<DfmPreparedLayout>,
}

/// 独立弹幕层的句柄：Clone 很便宜，可以放进信号 / 闭包。
pub struct ErikaDanmakuSession {
    engine: ActorHandle<DanmakuEngine>,
    prepared: Arc<RwLock<Option<DanmakuPreparedFrame>>>,
}

impl Clone for ErikaDanmakuSession {
    fn clone(&self) -> Self {
        Self {
            engine: self.engine.clone(),
            prepared: self.prepared.clone(),
        }
    }
}

impl ErikaDanmakuSession {
    /// 建一台布局引擎并启动 worker。
    pub fn create() -> Result<Self, String> {
        let prepared = Arc::new(RwLock::new(None));
        let actor_prepared = prepared.clone();
        let engine =
            actor_lite::try_spawn_thread("danmaku", move || DanmakuEngine::new(actor_prepared))
                .map_err(|error| format!("弹幕引擎启动失败: {error}"))?;
        Ok(Self { engine, prepared })
    }

    /// 当前排版快照；还没排过 / viewport 还没设置时为 `None`。
    pub(crate) fn prepared(&self) -> Option<DanmakuPreparedFrame> {
        self.prepared
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 当前轨道 / 样式快照。
    pub fn state(&self) -> DanmakuSnapshot {
        self.engine.get_state()
    }

    /// 查询 `media_time` 这一刻的可见弹幕；还没排过版时返回 `None`。
    ///
    /// Canvas 内部用的是同一个查询；单独开这个口，方便无头测试或别的渲染宿主。
    pub fn frame_layout(&self, media_time: Duration) -> Option<erika::danmaku::DanmakuFrameLayout> {
        let frame = self.prepared()?;
        Some(frame.layout.frame_layout(media_time, frame.generation))
    }

    /// 给 GPU 呈现路径取某一刻的逐字形 plan。worker 上算好再回传；
    /// 同步等待（render thread 每帧一次），200ms 上限。
    #[cfg(target_os = "linux")]
    pub(crate) fn render_plan(&self, media_time: Duration) -> Option<DanmakuRenderPlan> {
        let (reply, result) = crossbeam_channel::bounded(1);
        self.send(DanmakuCmd::RenderPlan {
            media_time_micros: media_time.as_micros().min(u64::MAX as u128) as u64,
            reply,
        });
        result
            .recv_timeout(Duration::from_millis(200))
            .ok()
            .flatten()
    }

    /// 画布尺寸（逻辑点）。只在尺寸变化时发命令。
    pub fn set_viewport(&self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.send(DanmakuCmd::SetViewport { width, height });
    }

    /// 追加一条弹幕轨（本地路径或 URL）。
    pub fn add_track(&self, uri: impl Into<String>, name: impl Into<String>) {
        self.send(DanmakuCmd::AddTrack {
            uri: uri.into(),
            name: name.into(),
        });
    }

    /// 总开关。
    pub fn set_enabled(&self, enabled: bool) {
        self.send(DanmakuCmd::Enabled(enabled));
    }

    /// 清空所有轨道。
    pub fn clear(&self) {
        self.send(DanmakuCmd::Clear);
    }

    fn send(&self, cmd: DanmakuCmd) {
        let _ = self.engine.send_cmd(cmd);
    }
}

struct DanmakuEngine {
    engine: DfmLayoutEngine,
    session: DanmakuSession,
    config: DanmakuLayoutConfig,
    /// 画布还没 layout 之前是 `None`：此时不 prepare，避免先用 1×1 排一遍。
    viewport: Option<DanmakuViewport>,
    generation: u64,
    prepared: Arc<RwLock<Option<DanmakuPreparedFrame>>>,
    /// 当前这一版排版（和 `generation - 1` 对应），取 `render_plan` 时用。
    current_layout: Option<Arc<DfmPreparedLayout>>,
    current_generation: u64,
}

impl DanmakuEngine {
    fn new(prepared: Arc<RwLock<Option<DanmakuPreparedFrame>>>) -> Self {
        let mut session = DanmakuSession::new();
        let config = DanmakuLayoutConfig::default();
        let engine = DfmLayoutEngine::new(session.active_timeline_clone(), config.clone());
        Self {
            engine,
            session,
            config,
            viewport: None,
            generation: 0,
            prepared,
            current_layout: None,
            current_generation: 0,
        }
    }

    fn add_danmaku_track(&mut self, uri: String, name: String) {
        let parsed = erika::source::read_uri_to_end(&uri)
            .map_err(|error| format!("读取弹幕源失败: {error}"))
            .and_then(|bytes| {
                String::from_utf8(bytes).map_err(|error| format!("弹幕源不是 UTF-8: {error}"))
            })
            .and_then(|text| {
                let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
                DanmakuTimeline::parse_auto(text).map_err(|error| format!("弹幕解析失败: {error}"))
            });
        match parsed {
            Ok(timeline) => {
                let source = if uri.starts_with("http://") || uri.starts_with("https://") {
                    DanmakuTrackSource::Remote(uri.clone())
                } else {
                    DanmakuTrackSource::File(std::path::PathBuf::from(&uri))
                };
                self.session.add_track(timeline, name, source);
            }
            Err(error) => log::warn!("nsh-erika: {error}"),
        }
    }

    /// 合并轨 → 排版 → 发布不可变快照。
    ///
    /// 只有“内容 / 配置 / 视口”变化时调用；`media_time` 变化不重建。
    fn rebuild(&mut self, ctx: &ActorContext<Self>) {
        let Some(viewport) = self.viewport else {
            return;
        };
        let timeline = self.session.active_timeline_clone(); // 合并轨 + 偏移
        self.engine.set_timeline(timeline); // 内容/偏移变了，重置布局历史
        self.engine.set_config(self.config.clone());
        let prepared = Arc::new(self.engine.prepare(viewport, self.generation));
        let frame = DanmakuPreparedFrame {
            generation: self.generation,
            layout: prepared.clone(),
        };
        self.current_layout = Some(prepared);
        self.current_generation = self.generation;
        self.generation += 1;
        *self
            .prepared
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(frame);
        ctx.update_state(self.snapshot());
    }

    fn snapshot(&self) -> DanmakuSnapshot {
        DanmakuSnapshot {
            enabled: self.config.enabled,
            tracks: self.session.track_infos(),
            paint: DanmakuPaint::from(&self.config),
            text: DanmakuText::from(&self.config),
            placement: DanmakuPlacement::from(&self.config),
            density: DanmakuDensity::from(&self.config),
            filter: DanmakuFilter::from(&self.config),
        }
    }

    fn on_cmd(&mut self, cmd: DanmakuCmd, ctx: &ActorContext<Self>) {
        match cmd {
            DanmakuCmd::AddTrack { uri, name } => {
                self.add_danmaku_track(uri, name);
                self.rebuild(ctx);
            }
            DanmakuCmd::SetViewport { width, height } => {
                let viewport = DanmakuViewport::new(width.max(1), height.max(1));
                if self.viewport != Some(viewport) {
                    self.viewport = Some(viewport);
                    self.rebuild(ctx);
                }
            }
            DanmakuCmd::UpdateConfig(f) => {
                f(&mut self.config);
                self.rebuild(ctx);
            }
            DanmakuCmd::Enabled(enabled) => {
                self.config.enabled = enabled;
                self.rebuild(ctx);
            }
            DanmakuCmd::RemoveTrack(track_id) => {
                if !self.session.remove_track(track_id) {
                    log::warn!("nsh-erika: 移除弹幕轨失败: 没有 id = {track_id} 的轨道");
                }
                self.rebuild(ctx);
            }
            DanmakuCmd::TrackEnabled { track_id, enabled } => {
                if !self.session.set_track_enabled(track_id, enabled) {
                    log::warn!("nsh-erika: 切换弹幕轨失败: 没有 id = {track_id} 的轨道");
                }
                self.rebuild(ctx);
            }
            DanmakuCmd::TrackOffset {
                track_id,
                offset_micros,
            } => {
                if !self.session.set_track_offset(track_id, offset_micros) {
                    log::warn!("nsh-erika: 设置弹幕轨偏移失败: 没有 id = {track_id} 的轨道");
                }
                self.rebuild(ctx);
            }
            DanmakuCmd::GlobalOffset(offset_micros) => {
                self.session.set_global_offset(offset_micros);
                self.rebuild(ctx);
            }
            DanmakuCmd::Clear => {
                self.session.clear();
                self.rebuild(ctx);
            }
            // 合成开关只属于 presenter；旧层本来就是独立层。
            DanmakuCmd::Composited(_) => {}
            DanmakuCmd::RenderPlan {
                media_time_micros,
                reply,
            } => {
                let plan = self.current_layout.as_ref().map(|prepared| {
                    self.engine.render_prepared_plan(
                        prepared,
                        Duration::from_micros(media_time_micros),
                        self.current_generation,
                    )
                });
                let _ = reply.send(plan);
            }
        }
    }
}

impl ActorCore for DanmakuEngine {
    type Cmd = DanmakuCmd;
    type Event = ();
    type State = DanmakuSnapshot;
    type Progress = ();

    fn init_state_and_progress(&self) -> (Self::State, Self::Progress) {
        (self.snapshot(), ())
    }
}

impl ThreadActor for DanmakuEngine {
    fn run(mut self, mut ctx: ActorContext<Self>) {
        loop {
            match ctx.recv_cmd_timeout(Duration::from_secs(1)) {
                Ok(cmd) => self.on_cmd(cmd, &ctx),
                Err(CmdWait::Timeout) if ctx.is_cancelled() => break,
                Err(CmdWait::Closed) => break,
                _ => {}
            }
        }
    }
}
