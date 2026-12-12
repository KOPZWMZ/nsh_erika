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
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use actor_lite::{ActorContext, ActorCore, ActorHandle, CmdWait, ThreadActor};
use erika::danmaku::{
    DanmakuGlyphAtlas, DanmakuGlyphInstance, DanmakuLayoutConfig, DanmakuPlacedItem,
    DanmakuRenderPlan, DanmakuSession, DanmakuTimeline, DanmakuTrackSource, DanmakuViewport,
    DfmLayoutEngine, DfmPreparedLayout,
};

use crate::{
    core::cmd::DanmakuCmd,
    danmaku::{
        DanmakuDensity, DanmakuFilter, DanmakuPaint, DanmakuPlacement, DanmakuSnapshot, DanmakuText,
    },
};

pub use canvas::danmaku_layer;
pub use overlay::danmaku_overlay;
#[cfg(target_os = "linux")]
pub use gpu::danmaku_gpu_layer;

/// 一次排版的不可变快照：`generation` 必须和 `layout` 一起读，否则 UI 可能拿到
/// “新 layout + 旧 generation”的组合。
#[derive(Clone)]
pub(crate) struct DanmakuPreparedFrame {
    pub(crate) generation: u64,
    pub(crate) layout: Arc<DfmPreparedLayout>,
}

/// 一条弹幕烘出来的位图。`dx/dy` 是图像左上角相对 `DanmakuPlacedItem.x/y` 的偏移
/// （描边/自送边框会让它变成负数），画的时候用“当前 x/y + 偏移”。
#[derive(Clone)]
pub(crate) struct BakedItem {
    pub(crate) uri: Arc<str>,
    pub(crate) dx: f32,
    pub(crate) dy: f32,
    /// 图像的像素尺寸，以及烘焙倍率；画的时候用 `pixel_width / scale` 作逻辑宽，
    /// 再把原点吸附到设备像素，保证 1:1 blit（否则 cairo 每帧重采样会糊）。
    pub(crate) pixel_width: u32,
    pub(crate) pixel_height: u32,
    pub(crate) scale: f32,
}

/// 默认烘焙倍率。cairo 的 `draw_image` 按源像素搬：33 条 1.875x 约 4ms/60fps，
/// 2.0x 实测 14ms/30fps（阈值很怪，但可复现）；9 条 2x 也只有 6ms/60fps。
/// 所以默认 1.875（几乎等于 2x 屏，密度高时仍 60），要极限清晰可用
/// `NSH_ERIKA_DANMAKU_BAKE_SCALE=2`（密集场景会掉到 30）。
const DEFAULT_BAKE_SCALE: f32 = 2.0;
const MAX_BAKE_SCALE: f32 = 2.0;

/// 位图缓存上限。超过就整批清掉，下一次出现重新烘（比无限涨内存划算）。
const MAX_BAKED: usize = 4096;

/// 一次会话的烘焙目录；最后一个引用掉了就整个删掉（进程被 SIGKILL 时留给系统清）。
struct BakeDir(PathBuf);

impl Drop for BakeDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_BAKE_DIR: AtomicU64 = AtomicU64::new(0);

/// 独立弹幕层的句柄：Clone 很便宜，可以放进信号 / 闭包。
pub struct ErikaDanmakuSession {
    engine: ActorHandle<DanmakuEngine>,
    prepared: Arc<RwLock<Option<DanmakuPreparedFrame>>>,
    baked: Arc<RwLock<HashMap<u64, Arc<BakedItem>>>>,
    /// 只用来保活目录；真正的路径在 worker 里。
    _dir: Arc<BakeDir>,
}

impl Clone for ErikaDanmakuSession {
    fn clone(&self) -> Self {
        Self {
            engine: self.engine.clone(),
            prepared: self.prepared.clone(),
            baked: self.baked.clone(),
            _dir: self._dir.clone(),
        }
    }
}

impl ErikaDanmakuSession {
    /// 建一台布局引擎并启动 worker。
    pub fn create() -> Result<Self, String> {
        let prepared = Arc::new(RwLock::new(None));
        let baked = Arc::new(RwLock::new(HashMap::new()));
        // 用 NSH 的应用缓存目录（Android 是 cacheDir/nsh/<id>，Linux 是
        // ~/.cache/<app id>）；拿不到就退 tmp。每次会话一个子目录，Drop 时删。
        let base = nsh_core::cache_dir().unwrap_or_else(std::env::temp_dir);
        let dir = base.join("nsh-erika-danmaku").join(format!(
            "{}-{}",
            std::process::id(),
            NEXT_BAKE_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        if let Err(error) = std::fs::create_dir_all(&dir) {
            log::warn!("nsh-erika: 建弹幕缓存目录失败 {dir:?}: {error}");
        }
        let dir = Arc::new(BakeDir(dir));
        let actor_prepared = prepared.clone();
        let actor_baked = baked.clone();
        let actor_dir = dir.clone();
        let engine = actor_lite::try_spawn_thread("danmaku", move || {
            DanmakuEngine::new(actor_prepared, actor_baked, actor_dir)
        })
        .map_err(|error| format!("弹幕引擎启动失败: {error}"))?;
        Ok(Self {
            engine,
            prepared,
            baked,
            _dir: dir,
        })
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

    /// 请求把一条弹幕烘成位图（worker 线程上做，不卡 UI）。
    pub(crate) fn bake_item(&self, item_id: u64, media_time: Duration, scale: f32) {
        self.send(DanmakuCmd::BakeItem {
            item_id,
            media_time_micros: media_time.as_micros().min(u64::MAX as u128) as u64,
            scale,
        });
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
        result.recv_timeout(Duration::from_millis(200)).ok().flatten()
    }

    /// 已经烘好的位图；`None` 表示还在烘（UI 先回退到 fill_text）。
    pub(crate) fn baked(&self, item_id: u64) -> Option<Arc<BakedItem>> {
        self.baked
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&item_id)
            .cloned()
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
    /// 当前这一版排版（和 `generation - 1` 对应），烘焙时直接用。
    current_layout: Option<Arc<DfmPreparedLayout>>,
    current_generation: u64,
    baked: Arc<RwLock<HashMap<u64, Arc<BakedItem>>>>,
    dir: Arc<BakeDir>,
}

impl DanmakuEngine {
    fn new(
        prepared: Arc<RwLock<Option<DanmakuPreparedFrame>>>,
        baked: Arc<RwLock<HashMap<u64, Arc<BakedItem>>>>,
        dir: Arc<BakeDir>,
    ) -> Self {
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
            baked,
            dir,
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
        // 排版/样式/视口变了：旧的 x/y 和字形都不再有效，整批作废。
        self.baked
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        clear_bake_dir(&self.dir.0);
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
            // 合成开关只属于 presenter；这一层自己就是"独立层"。
            DanmakuCmd::Composited(_) => {}
            DanmakuCmd::BakeItem {
                item_id,
                media_time_micros,
                scale,
            } => {
                self.bake_item(item_id, Duration::from_micros(media_time_micros), scale);
            }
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

    /// 把一条弹幕的字形掩码合成成一张 RGBA → PNG → data URI。
    ///
    /// 用 erika 的 `render_prepared_plan`（public）：它已经在 `prepare` 时把字形
    /// 光栅进 atlas，这里只做“按 item_id 取四边形 → 采样 fill/outline 掩码 → 上色”。
    fn bake_item(&self, item_id: u64, media_time: Duration, scale: f32) {
        let Some(prepared) = self.current_layout.as_ref() else {
            return;
        };
        let layout = prepared.frame_layout(media_time, self.current_generation);
        let Some(item) = layout.items.iter().find(|item| item.item_id == item_id) else {
            return;
        };
        if item.text.is_empty() {
            return;
        }
        let plan =
            self.engine
                .render_prepared_plan(prepared, media_time, self.current_generation);
        let Some(atlas) = plan.atlas.as_ref() else {
            return;
        };
        let glyphs: Vec<&DanmakuGlyphInstance> = plan
            .items
            .iter()
            .filter(|glyph| glyph.item_id == item_id)
            .collect();
        let scale = if scale.is_finite() {
            scale.clamp(1.0, MAX_BAKE_SCALE)
        } else {
            DEFAULT_BAKE_SCALE
        };
        let Some(baked) = bake_rgba(
            item,
            &glyphs,
            atlas,
            &self.dir.0,
            self.current_generation,
            scale,
        ) else {
            return;
        };
        let mut baked_map = self
            .baked
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if baked_map.len() >= MAX_BAKED {
            // 一集里通常到不了；真到了就整批清掉（下一次出现重新烘）。
            baked_map.clear();
            clear_bake_dir(&self.dir.0);
        }
        baked_map.insert(item_id, Arc::new(baked));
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

/// 把一条弹幕的字形四边形合成成 RGBA。
///
/// 坐标系：`DanmakuGlyphInstance.rect` 是**逻辑点**，`tex_rect` 是 atlas 的
/// **归一化 UV**（`[u, v, du, dv]`）。这里按 [`BAKE_SCALE`] 放大成像素，
/// 再交给 `draw_image` 按逻辑点缩回去。
fn bake_rgba(
    item: &DanmakuPlacedItem,
    glyphs: &[&DanmakuGlyphInstance],
    atlas: &DanmakuGlyphAtlas,
    dir: &Path,
    generation: u64,
    scale: f32,
) -> Option<BakedItem> {
    if glyphs.is_empty() || !atlas.is_valid() {
        return None;
    }
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for glyph in glyphs {
        let [x, y, w, h] = glyph.rect;
        if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
            continue;
        }
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + w);
        max_y = max_y.max(y + h);
    }
    if !min_x.is_finite() || max_x <= min_x || max_y <= min_y {
        return None;
    }
    // 1px 余量，避免描边/自送边框在图像边缘被切掉。
    let min_x = (min_x - 1.0).floor();
    let min_y = (min_y - 1.0).floor();
    let max_x = (max_x + 1.0).ceil();
    let max_y = (max_y + 1.0).ceil();
    let width = max_x - min_x;
    let height = max_y - min_y;
    let pw = (width * scale).round().max(1.0) as u32;
    let ph = (height * scale).round().max(1.0) as u32;
    // 超长/超高的弹幕不烘（回退画字），避免一张图吃到几 MB。
    if pw > 4096 || ph > 4096 || pw as u64 * ph as u64 > 4096 * 2048 {
        return None;
    }
    let mut rgba = vec![0_u8; (pw * ph * 4) as usize];
    let mut probe_once = std::env::var_os("NSH_ERIKA_DANMAKU_BAKE_PROBE").is_some();
    for glyph in glyphs {
        let [gx, gy, gw, gh] = glyph.rect;
        let [u, v, du, dv] = glyph.tex_rect;
        if gw <= 0.0 || gh <= 0.0 {
            continue;
        }
        let tx0 = u * atlas.width as f32;
        let ty0 = v * atlas.height as f32;
        let tw = du * atlas.width as f32;
        let th = dv * atlas.height as f32;
        if probe_once {
            probe_once = false;
            let mut fill_max = 0_u8;
            let mut outline_max = 0_u8;
            for y in (ty0 as i32)..((ty0 + th) as i32).min(atlas.height as i32) {
                for x in (tx0 as i32)..((tx0 + tw) as i32).min(atlas.width as i32) {
                    let index = y as usize * atlas.stride + x as usize;
                    fill_max = fill_max.max(atlas.fill_alpha[index]);
                    outline_max = outline_max.max(atlas.outline_alpha[index]);
                }
            }
            eprintln!(
                "[bake-probe] color={:?} outline={:?} rect={:?} tex={:?} atlas={}x{} fill_max={fill_max} outline_max={outline_max}",
                glyph.color_rgba, glyph.outline_rgba, glyph.rect, glyph.tex_rect,
                atlas.width, atlas.height,
            );
        }
        let dx0 = ((gx - min_x) * scale).round() as i32;
        let dy0 = ((gy - min_y) * scale).round() as i32;
        let dw = (gw * scale).round().max(1.0);
        let dh = (gh * scale).round().max(1.0);
        for py in 0..dh as i32 {
            // 像素中心映射，再减 0.5 落到 texel 中心；1:1 时就是原样。
            let ty = ty0 + ((py as f32 + 0.5) / dh) * th - 0.5;
            let iy = dy0 + py;
            if iy < 0 || iy >= ph as i32 {
                continue;
            }
            for px in 0..dw as i32 {
                let tx = tx0 + ((px as f32 + 0.5) / dw) * tw - 0.5;
                let fill = sample_mask(&atlas.fill_alpha, atlas.stride, atlas.width, atlas.height, tx, ty);
                let outline = sample_mask(&atlas.outline_alpha, atlas.stride, atlas.width, atlas.height, tx, ty);
                let fill_a = fill * glyph.color_rgba[3];
                let outline_a = outline * glyph.outline_rgba[3];
                let alpha = fill_a + outline_a * (1.0 - fill_a);
                if alpha <= 0.0 {
                    continue;
                }
                let r = (glyph.color_rgba[0] * fill_a
                    + glyph.outline_rgba[0] * outline_a * (1.0 - fill_a))
                    / alpha;
                let g = (glyph.color_rgba[1] * fill_a
                    + glyph.outline_rgba[1] * outline_a * (1.0 - fill_a))
                    / alpha;
                let b = (glyph.color_rgba[2] * fill_a
                    + glyph.outline_rgba[2] * outline_a * (1.0 - fill_a))
                    / alpha;
                let ix = dx0 + px;
                if ix < 0 || ix >= pw as i32 {
                    continue;
                }
                let index = ((iy as usize * pw as usize) + ix as usize) * 4;
                // source-over 到已有像素（相邻字形/自送边框可能重叠）。
                let dst = &mut rgba[index..index + 4];
                let dst_a = dst[3] as f32 / 255.0;
                let out_a = alpha + dst_a * (1.0 - alpha);
                if out_a <= 0.0 {
                    continue;
                }
                for (channel, color) in [(0, r), (1, g), (2, b)] {
                    let dst_color = dst[channel] as f32 / 255.0;
                    let value = (color * alpha + dst_color * dst_a * (1.0 - alpha)) / out_a;
                    dst[channel] = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
                dst[3] = (out_a.clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }
    }
    let png = encode_png(&rgba, pw, ph)?;
    let path = dir.join(format!("dm-{generation}-{}.png", item.item_id));
    std::fs::write(&path, &png).ok()?;
    let uri: Arc<str> = path.to_string_lossy().into_owned().into();
    Some(BakedItem {
        uri,
        dx: min_x - item.x,
        dy: min_y - item.y,
        pixel_width: pw,
        pixel_height: ph,
        scale,
    })
}

/// 双线性采样 R8 掩码（atlas 是 2x，烘焙可能是 1.5x，最近邻会毛）。
fn sample_mask(mask: &[u8], stride: usize, width: u32, height: u32, x: f32, y: f32) -> f32 {
    let max_x = width.saturating_sub(1) as f32;
    let max_y = height.saturating_sub(1) as f32;
    let x = x.clamp(0.0, max_x);
    let y = y.clamp(0.0, max_y);
    let x0 = x.floor();
    let y0 = y.floor();
    let x1 = (x0 + 1.0).min(max_x);
    let y1 = (y0 + 1.0).min(max_y);
    let fx = x - x0;
    let fy = y - y0;
    let at = |x: f32, y: f32| -> f32 {
        mask[y as usize * stride + x as usize] as f32
    };
    let top = at(x0, y0) * (1.0 - fx) + at(x1, y0) * fx;
    let bottom = at(x0, y1) * (1.0 - fx) + at(x1, y1) * fx;
    (top * (1.0 - fy) + bottom * fy) / 255.0
}

/// 换排版/样式时把旧图删掉；文件名的 generation 也保证不会读到旧缓存。
fn clear_bake_dir(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let _ = std::fs::remove_file(entry.path());
    }
}

fn encode_png(rgba: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(rgba).ok()?;
    }
    Some(bytes)
}
