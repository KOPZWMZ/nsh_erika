//! 帧源 → 自定义 `GtkWidget` 的纹理槽：tick 回调里请求帧、导入 dma-buf、交给 widget 重绘。
//!
//! 这是唯一"每个 tick 都在跑"的地方（纹理换入 + 诊断探针）。
//!
//! 出帧**只有一条路**：erika 导出线性 dma-buf，这里用 `GdkDmabufTexture` 导入。
//! 没有 CPU 回读兜底（见 dev_doc §8），导不进来就没有画面。
//!
//! 这里只维护"当前 `GdkTexture`"（[`TextureSlot`]），怎么画由
//! `native_view.rs` 的 `ErikaSurface::draw` 决定 —— 一个 widget / 一个 snapshot。

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd};
use std::rc::Rc;
use std::time::Instant;

use gtk::prelude::*;
use nsh_platform_linux::gtk4 as gtk;

use crate::core::source::{CanvasSize, FrameImage, ViewSource, export_size};

/// `DRM_FORMAT_ABGR8888`（内存里是 R,G,B,A，对应 erika 的 R8G8B8A8_UNORM）。
const FOURCC_ABGR8888: u32 = 0x3432_4241;

/// 控件当前该画的纹理。`FrameBinder` 写、`ErikaSurface::snapshot` 读，都在 UI 线程。
pub(crate) type TextureSlot = Rc<RefCell<Option<gtk::gdk::Texture>>>;

/// 把帧源绑在一个自定义 widget 上：绑上就开始每帧请帧、换纹理；解绑就停。
pub(crate) struct FrameBinder {
    /// 画面控件：tick 回调挂在它上面，换纹理后 `queue_draw()`。
    widget: gtk::Widget,
    /// 控件当前该画的纹理；和 `ErikaSurface::snapshot` 共享。
    texture: TextureSlot,
    /// 正在显示的帧源（`bind` 成功时才有）。
    source: Option<ViewSource>,
    /// 当前 tick 回调还该不该活着：换绑 / 解绑时先置 `false`，旧回调自己 `Break`。
    ticking: Rc<Cell<bool>>,
}

impl FrameBinder {
    pub(crate) fn new(widget: gtk::Widget, texture: TextureSlot) -> Self {
        Self {
            widget,
            texture,
            source: None,
            ticking: Rc::new(Cell::new(false)),
        }
    }

    /// 绑一个帧源：装上 tick 回调，开始请帧。
    ///
    /// 换绑时旧回调靠 [`Self::ticking`] 自己 `Break`（`add_tick_callback` 没有撤销接口），
    /// 所以每次绑定都新建一套状态。
    pub(crate) fn bind(&mut self, source: ViewSource) {
        // 同一个帧源重复投递（比如 prop 被重新求值）时什么都不做：重建回调会白丢一帧状态。
        if self.ticking.get() && self.source.as_ref() == Some(&source) {
            return;
        }
        self.unbind();
        let ticking = Rc::new(Cell::new(true));
        self.ticking = ticking.clone();
        self.source = Some(source.clone());

        let ticks = Rc::new(Cell::new(0_u64));
        // 上一次贴上去的帧代号：没变就说明没有新帧，别重复建纹理。
        let painted = Rc::new(Cell::new(u64::MAX));
        let first = Rc::new(Cell::new(false));
        let trace = crate::core::trace::enabled();
        // 诊断：`NSH_ERIKA_TRACE=1` 时每秒一行 GTK tick 统计（实现在 `trace.rs`）。
        // `add_tick_callback` 收的是 `Fn`，所以要内部可变性。
        // ⚠️ TEMP-PROBE 2026-12-02 卡顿调查：临时诊断，收尾时删除（见 dev_doc/frame-pacing.md）
        let tick_probe = Rc::new(RefCell::new(crate::core::trace::TickProbe::from_env()));
        // 按**底层缓冲身份**复用 `GdkDmabufTexture`。
        //
        // erika 的导出池只有 3 个槽，底层 dma-buf 反复用；不复用时每帧都新建一个
        // `GdkDmabufTexture`，GSK 就得每帧重新做一次外部内存导入 —— 实测每来一张新纹理就
        // 掉一拍（冻结画面时 tick=60/s、stalls=0，一换纹理就掉）。
        // 复用以后 GSK 只在 3 个对象之间轮换，每帧只剩下"写纹理槽 + 重绘"。
        //
        // 没有开关：这是唯一正确的做法（新建一帧一个新对象纯属浪费），
        // 2026-12-02 收尾时把 `NSH_ERIKA_REUSE` 删了。
        let texture_cache: Rc<RefCell<HashMap<(u64, u64), gtk::gdk::Texture>>> =
            Rc::new(RefCell::new(HashMap::new()));
        // 导出尺寸一变，底层缓冲就换成另一组（身份也是新的）—— 旧纹理全部作废，
        // 不清就会一直涨（每换一次尺寸留一批）。
        //
        // 键用 `export`（物理导出尺寸）而不是 widget 的逻辑尺寸：换片 / 改比例 /
        // HiDPI 变化时，widget 尺寸可能不变，但导出尺寸已经变了。
        let cache_size = Rc::new(Cell::new((0u32, 0u32)));

        // 导入失败之后**不再尝试**（没有兜底路径，重试只会每帧白建一次纹理）：
        // 置上就等于"这条路死了"，同时也就等于"只报一次"。
        let import_failed = Rc::new(Cell::new(false));

        // tick 回调每帧写这个槽，widget 的 `snapshot` 读它。
        let slot = self.texture.clone();

        self.widget.add_tick_callback(move |widget, _clock| {
            let tick_started = Instant::now();
            let scale = widget.scale_factor() as f64;
            let width = (widget.width() as f64 * scale).round().max(1.0) as u32;
            let height = (widget.height() as f64 * scale).round().max(1.0) as u32;
            
            // 按**视频宽高比**出帧：exports 是视频比例在控件里的内接矩形，不是整块控件。
            // 两个好处：
            //   1. 少合成/少搬运一大截像素（竖版控件里放 16:9 的片子能省一半以上）；
            //   2. erika 拿这个尺寸当 libass 的 `PlayRes`，所以字幕按它排版后不会再被
            //      aspect-fit 拉伸 —— 非全屏时字幕变扁那个 bug 顺带没了。
            let export = export_size(source.video_aspect(), width, height);
            // 每个 tick 都更新几何 + 置"要画面"的旗标；**渲不渲由引擎的节流决定**
            // （`core/schedule.rs` 的 `Schedule::frame`：按 `FrameRate` 设置，Auto=源节奏，30/60=固定）。
            //
            // 为什么节流在引擎侧：宿主只有一个 60Hz 的帧时钟，拿它去猜"内容该多久一帧"
            // 要么被取整（24 → 20fps），要么要自己维护相位。引擎手里有解码器的真实出帧
            // 计数，判断"该不该渲"在那里最准。
            source.set_canvas_size(CanvasSize {
                export,
                scale,
            });

            let (generation, image) = source.frame_snapshot();
            let count = ticks.get() + 1;
            ticks.set(count);
            // 诊断：`NSH_ERIKA_TRACE=1` 时每 2 秒打一行状态。
            if count % 120 == 1 && trace {
                log::info!(
                    "erika.video: tick {width}x{height} export={}x{} gen={generation} painted={} has_frame={} aspect={:?}",
                    export.0,
                    export.1,
                    painted.get(),
                    source.has_frame(),
                    source.video_aspect(),
                );
            }
            let mut changed = false;
            let mut swapped = false;
            if generation != painted.get() {
                match image {
                    Some(image) => {
                        if cache_size.get() != export {
                            texture_cache.borrow_mut().clear();
                            cache_size.set(export);
                        }
                        let import_started = Instant::now();
                        let imported = match dmabuf_identity_of(&image) {
                            Some(key) => {
                                let cached = texture_cache.borrow().get(&key).cloned();
                                match cached {
                                    Some(texture) => Some(texture),
                                    None => match texture_for(&image) {
                                        Some(texture) => {
                                            texture_cache
                                                .borrow_mut()
                                                .insert(key, texture.clone());
                                            Some(texture)
                                        }
                                        None => None,
                                    },
                                }
                            }
                            // 不是 dma-buf（别的平台/别的路径）：直接建一张，不缓存。
                            None => texture_for(&image),
                        };
                        // ⚠️ TEMP-PROBE 2026-12-02 卡顿调查：临时诊断，收尾时删除（见 dev_doc/frame-pacing.md）
                        crate::core::timings::record_gdk_import(
                            import_started.elapsed().as_micros() as u64,
                        );
                        match imported {
                            Some(texture) => {
                                *slot.borrow_mut() = Some(texture);
                                changed = true;
                                swapped = true;
                                source.mark_taken();  
                                if !first.get() {
                                    first.set(true);
                                    // ⚠️ TEMP-PROBE 2026-12-02 卡顿调查：临时诊断，收尾时删除（见 dev_doc/frame-pacing.md）（这条一次性日志也是临时的）
                                    if let Some(frame) = image.as_dmabuf() {
                                        log::info!(
                                            "erika.video: 第一帧 dma-buf {}x{} stride={} offset={}",
                                            frame.width(),
                                            frame.height(),
                                            frame.stride(),
                                            frame.offset(),
                                        );
                                    }
                                }
                            }
                            // 导入失败（GSK 后端接不了 dma-buf）：没有兜底路径。
                            // 记下来（下一帧直接 Break）并告诉引擎；怎么办由调用者决定。
                            None => {
                                if !import_failed.replace(true) {
                                    log::warn!(
                                        "erika.video: dma-buf 导入失败，这个宿主没有可用的出帧路径"
                                    );
                                    source.report_video_unavailable(
                                        "GdkDmabufTexture 导入失败（GSK 后端接不了 dma-buf）"
                                            .to_owned(),
                                    );
                                }
                            }
                        }
                    }
                    // 代号前进但槽里没有帧 = 引擎 `FrameSlot::clear()` 过（`open` 换片 / `stop`）：
                    // 把画面撤掉。否则会停在上一帧，直到新片第一帧到达（可能几百 ms）。
                    //
                    // 暂停不会走到这里：那时引擎不 publish 也不 clear，代号压根不变。
                    None => {
                        *slot.borrow_mut() = None;
                        changed = true;
                        // 换片了，下一张就是新片的"第一帧"（日志再打一次，方便按片排查）。
                        first.set(false);
                    }
                }
                painted.set(generation);
            }
            
            // 换了纹理 / 撤了画面就重绘。放在这里 = 所有 borrow 都已释放；
            // `queue_draw` 可能同步触发 snapshot，绝不能在 borrow_mut 里调。
            if changed {
                widget.queue_draw();
            }
            // 诊断（`NSH_ERIKA_TRACE=1`，实现在 `trace.rs`）
            if let Some(probe) = tick_probe.borrow_mut().as_mut() {
                let now = Instant::now();
                probe.note_busy(now.saturating_duration_since(tick_started));
                if probe.tick(now, swapped) {
                    probe.print(now);
                }
            }
            // ⚠️ TEMP-PROBE 2026-12-04「音频提前量 A/B」：相邻两拍间隔 ≥25ms 就算掉了一拍
            // （33ms = 丢 1 拍，50/67ms = 丢 2~4 拍）。收尾时删除。
            // 判据永远是 **eprintln**：`log::info!` 在 NSH 宿主里没有 logger，会被静默丢掉。
            {
                static LAST_TICK: std::sync::Mutex<Option<std::time::Instant>> =
                    std::sync::Mutex::new(None);
                let now = std::time::Instant::now();
                let previous = LAST_TICK
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .replace(now);
                let gap_ms = previous.map_or(0.0, |previous| {
                    now.saturating_duration_since(previous).as_secs_f64() * 1000.0
                });
                if gap_ms >= 25.0 {
                    let t_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |elapsed| elapsed.as_millis());
                    eprintln!("[nsh-erika] 慢拍 t={t_ms} gap={gap_ms:.1}ms");
                }
            }
            gtk::glib::ControlFlow::Continue
        });
    }

    /// 解绑：旧回调下一帧自己退出，画面清空。
    pub(crate) fn unbind(&mut self) {
        self.ticking.set(false);
        self.ticking = Rc::new(Cell::new(false));
        self.source = None;
        *self.texture.borrow_mut() = None;
        self.widget.queue_draw();
    }
}

impl Drop for FrameBinder {
    fn drop(&mut self) {
        self.ticking.set(false); // 下一帧回调 Break → 闭包释放 → ViewSource 释放
    }
}
/// 把引擎给的 dma-buf 帧变成 GTK 能贴的纹理。
/// 从一帧拿到它的 dma-buf 身份（非 dma-buf 就 `None`）。
fn dmabuf_identity_of(image: &FrameImage) -> Option<(u64, u64)> {
    let frame = image.as_dmabuf()?;
    let owned = frame.try_clone_fd().ok()?;
    dmabuf_identity(owned.as_raw_fd())
}

/// dma-buf 的"底层缓冲身份"。
///
/// erika 导出走的是 3 槽环形池（`DmabufExportPool::SLOTS = 3`），所以底层只有 3 块缓冲
/// 在轮转；但每帧交出来的是 **dup 过的 fd**，编号每次都变。dup 出来的 fd 指向同一块
/// 缓冲时 `st_dev + st_ino` 相同 —— 这就是可以拿来做缓存的稳定身份。
fn dmabuf_identity(fd: std::os::fd::RawFd) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    // ManuallyDrop：这个 File 只是借来 fstat，**绝不能**关掉调用方的 fd
    let file = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    let meta = file.metadata().ok()?;
    Some((meta.dev(), meta.ino()))
}

fn texture_for(image: &FrameImage) -> Option<gtk::gdk::Texture> {
    // 交给 GDK 一份自己的 fd：它会在 release 回调里关掉，引擎那份不受影响。
    let frame = image.as_dmabuf()?;
    let owned = match frame.try_clone_fd() {
        Ok(fd) => fd,
        Err(error) => {
            log::warn!("erika.video: 复制 fd 失败: {error}");
            return None;
        }
    };
    let raw = owned.as_raw_fd();
    let built = unsafe {
        gtk::gdk::DmabufTextureBuilder::new()
            .set_width(frame.width())
            .set_height(frame.height())
            .set_fourcc(FOURCC_ABGR8888)
            .set_modifier(0)
            .set_n_planes(1)
            .set_stride(0, frame.stride())
            .set_offset(0, frame.offset())
            .set_fd(0, raw)
            .build_with_release_func(move || drop(owned))
    };
    match built {
        Ok(texture) => Some(texture),
        Err(error) => {
            log::trace!("erika.video: dmabuf 导入失败: {error}");
            None
        }
    }
}
