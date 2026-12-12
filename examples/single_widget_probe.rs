//! 单 widget 对照实验：视频纹理 + 同一个 60Hz 矩形，画在同一个 `GtkWidget` 里。
//!
//! 和 demo 的独立弹幕层（`danmaku_overlay`，原生 `gtk::Picture` + 兄弟 Canvas）
//! 的区别只有一个：这边是**一个自定义 widget 的 snapshot**。
//!
//! ```sh
//! cargo run --release --example single_widget_probe --features escape-hatch -- /path/to/video.mkv
//! PROBE_SIZE=1672x1996 cargo run --release --example single_widget_probe --features escape-hatch -- /path/to/video.mkv
//! PROBE_FPS=60 cargo run --release --example single_widget_probe --features escape-hatch -- /path/to/video.mkv
//! ```
//!
//! `PROBE_FPS` 取 `auto` / `30` / `60`，默认 `auto`（跟视频源）；`NSH_ERIKA_FRAME_HZ`
//! 作为旧实验命令的别名也认。⚠️ **HEAD 上引擎已固定跟源，`PROBE_FPS` 是文档残留**：
//! 2026-12-12 的重构删掉了 `FrameRate`，探针不再设置帧率。
//!
//! `PROBE_CAP=1920x1080` 把**导出尺寸**按比例压到该面积以内（引擎渲染 / dma-buf 导出 /
//! 宿主导入 / 合成器 blit 全都正比于像素数）。生产侧同一个刀口是
//! `core::source::EXPORT_PIXEL_CAP`（**当前在 working tree 里被注释掉了**）。
//! 全屏 4K 源是 2560×1600 导出，设成 1080p 就是 2 倍面积的差距。
//!
//! ⚠️ **必须每 tick 敲一次 `ViewSource::display_tick()`**：引擎只在收到 `DisplayTick`
//! 的那一轮出帧（`engine.rs` 的 `ErikaCmd::DisplayTick => return true`）。不敲的话
//! tick/draw 照样 ≈60/s，但永远没有帧发布过来 —— 窗口全黑。生产路径的
//! `FrameBinder`（`src/linux/frames.rs`）第一件事就是敲这一声。
//!
//! 窗口标题会显示当前视频路径；按 `Esc` 退出。

#![cfg(all(target_os = "linux", feature = "escape-hatch"))]

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd};
use std::time::{Duration, Instant};

use gtk::gio::prelude::ApplicationExtManual;
use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use nsh_erika::video::{CanvasSize, FrameImage, ViewSource};
use nsh_erika::{ErikaDanmakuSession, ErikaPlayer, MediaRequest};
use nsh_platform_linux::gtk4 as gtk;

const FOURCC_ABGR8888: u32 = 0x3432_4241;
const FRAME_EVERY: Duration = Duration::from_nanos(16_666_667);

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct ProbeWidget {
        pub source: RefCell<Option<ViewSource>>,
        pub player: RefCell<Option<ErikaPlayer>>,
        pub layer: RefCell<Option<ErikaDanmakuSession>>,
        pub layer_viewport: Cell<(u32, u32)>,
        pub texture: RefCell<Option<gtk::gdk::Texture>>,
        pub cache: RefCell<HashMap<(u64, u64), gtk::gdk::Texture>>,
        pub cache_size: Cell<(u32, u32)>,
        pub generation: Cell<u64>,
        pub started: Cell<Option<Instant>>,
        pub next_tick: Cell<Option<Instant>>,
        pub frames: Cell<u32>,
        pub draws: Cell<u32>,
        /// 真正换上新纹理的次数：应该 ≈ 内容帧率（24fps 源就是 24/s）。
        /// 一直是 0 = 引擎没出帧（没敲 `display_tick`）或者 dma-buf 导入失败。
        pub new_frames: Cell<u32>,
        pub text_count: Cell<usize>,
        pub draw_rect: Cell<bool>,
        pub last_report: Cell<Option<Instant>>,
        pub last_frame: Cell<Option<Instant>>,
        pub max_gap: Cell<Duration>,
        /// `PROBE_CAP=1920x1080`：导出像素上限（`(0,0)` = 不限）。
        /// 生产侧同一个刀口是 `core::source::EXPORT_PIXEL_CAP`。
        pub cap: Cell<(u32, u32)>,
        /// 上一次真正交给引擎的导出尺寸（只用于打印）。
        pub export: Cell<(u32, u32)>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ProbeWidget {
        const NAME: &'static str = "SingleWidgetProbe";
        type Type = super::ProbeWidget;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for ProbeWidget {}

    impl WidgetImpl for ProbeWidget {
        fn measure(&self, _orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            // 基线和生产控件一样用 -1：返回 0 会被 GTK 当成"报了基线"，
            // 于是刷 "reported a horizontal baseline" 警告。
            (0, 0, -1, -1)
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            self.obj().draw(snapshot);
        }
    }
}

glib::wrapper! {
    pub struct ProbeWidget(ObjectSubclass<imp::ProbeWidget>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl ProbeWidget {
    fn new(source: ViewSource, player: ErikaPlayer, layer: Option<ErikaDanmakuSession>) -> Self {
        let widget: Self = glib::Object::builder().build();
        widget.set_hexpand(true);
        widget.set_vexpand(true);

        let imp = widget.imp();
        *imp.source.borrow_mut() = Some(source);
        *imp.player.borrow_mut() = Some(player);
        *imp.layer.borrow_mut() = layer;
        imp.started.set(Some(Instant::now()));
        imp.text_count.set(
            std::env::var("PROBE_TEXT")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0),
        );
        imp.draw_rect.set(
            std::env::var("PROBE_RECT")
                .map(|value| value != "0")
                .unwrap_or(true),
        );
        imp.cap.set(
            std::env::var("PROBE_CAP")
                .ok()
                .and_then(|value| {
                    let (w, h) = value.split_once('x')?;
                    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
                })
                .unwrap_or((0, 0)),
        );

        let weak = widget.downgrade();
        widget.add_tick_callback(move |_widget, _clock| {
            let Some(widget) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            widget.on_tick();
            glib::ControlFlow::Continue
        });
        widget
    }

    fn on_tick(&self) {
        let imp = self.imp();

        if let Some(layer) = imp.layer.borrow().clone() {
            let viewport = (self.width().max(1) as u32, self.height().max(1) as u32);
            if imp.layer_viewport.get() != viewport {
                imp.layer_viewport.set(viewport);
                layer.set_viewport(viewport.0, viewport.1);
            }
        }

        let Some(source) = imp.source.borrow().clone() else {
            return;
        };

        // 引擎的"敲门"：**每一显示帧一次**。引擎只在收到 `DisplayTick` 的那一轮判
        // `content_due()` 并出帧；这一声不敲，tick/draw 照样 60/s，但帧槽永远是空的
        //（窗口全黑，帧率数字还很漂亮）。生产路径在 `src/linux/frames.rs` 的 tick 回调里。
        source.display_tick();

        // 限 60Hz：和弹幕层同一个呈现节奏；视频本身由引擎按源帧率节流。
        //
        // ⚠️ 必须是"计划时间累加"，不能是"距上次渲染是否满 16.66ms"：
        // GTK 的 tick 间隔本身就是 ~16.67ms，只要差一丁点就被跳过，结果锁在 30fps
        //（maxgap 固定 33ms）。
        let now = Instant::now();
        let next = imp.next_tick.get().unwrap_or(now);
        if now < next {
            return;
        }
        let mut next = next + FRAME_EVERY;
        if next <= now {
            next = now + FRAME_EVERY;
        }
        imp.next_tick.set(Some(next));

        // 每秒一行：和 demo 的 `tick/stalls/maxgap` 对齐，便于比较单 widget 与兄弟 Canvas。
        imp.frames.set(imp.frames.get() + 1);
        if let Some(last) = imp.last_frame.get() {
            imp.max_gap
                .set(imp.max_gap.get().max(now.duration_since(last)));
        }
        imp.last_frame.set(Some(now));
        let report_due = imp
            .last_report
            .get()
            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1));
        if report_due {
            let frames = imp.frames.get();
            let draws = imp.draws.get();
            let new_frames = imp.new_frames.get();
            let max_gap = imp.max_gap.get();
            // 诊断：帧槽空的时候，要能一眼分清"引擎没解码/没出帧"和"出帧了但没导入"。
            let diag = imp.player.borrow().as_ref().map_or_else(
                || "player=无".to_owned(),
                |player| {
                    let counters = player.frame_counters().unwrap_or_default();
                    format!(
                        "play={} pos={:?} dec={} rnd={} present={} size={:?} export={:?} err={:?}",
                        player.is_playing(),
                        player.position(),
                        counters.decoded,
                        counters.rendered,
                        counters.presented,
                        player.video_size(),
                        imp.export.get(),
                        player.last_error(),
                    )
                },
            );
            eprintln!(
                "[single-widget] tick≈{frames}/s draw≈{draws}/s 新帧≈{new_frames}/s maxgap={}ms | {diag}",
                max_gap.as_millis()
            );
            imp.frames.set(0);
            imp.draws.set(0);
            imp.new_frames.set(0);
            imp.max_gap.set(Duration::ZERO);
            imp.last_report.set(Some(now));
        }

        let scale = self.scale_factor() as f64;
        let canvas_w = (self.width() as f64 * scale).round().max(1.0) as f32;
        let canvas_h = (self.height() as f64 * scale).round().max(1.0) as f32;
        // 和生产侧同一套：导出 = 视频比例在画布里的**内接矩形**，再按 `PROBE_CAP` 砍面积。
        // 全屏时这一步很关键：不内接会把 16:9 拉成窗口比例，不设上限则是整窗 4M 像素。
        let aspect = imp
            .player
            .borrow()
            .as_ref()
            .and_then(|player| player.video_aspect());
        let (fit_w, fit_h) = fit_inscribed(aspect, canvas_w, canvas_h);
        let (export_w, export_h) = cap_pixels(fit_w, fit_h, imp.cap.get());
        imp.export.set((export_w, export_h));
        source.set_canvas_size(CanvasSize {
            export: (export_w, export_h),
            scale,
        });

        let (generation, image) = source.frame_snapshot();
        if generation != imp.generation.get() {
            if let Some(image) = image {
                if let Some(frame) = image.as_dmabuf() {
                    self.update_texture(&image, frame, (export_w, export_h));
                }
            }
            imp.generation.set(generation);
        }

        self.queue_draw();
    }

    fn update_texture(
        &self,
        image: &FrameImage,
        frame: &nsh_erika::video::DmabufFrame,
        size: (u32, u32),
    ) {
        let imp = self.imp();
        if imp.cache_size.get() != size {
            imp.cache.borrow_mut().clear();
            imp.cache_size.set(size);
        }

        let texture = match dmabuf_identity_of(image) {
            Some(key) => {
                if let Some(texture) = imp.cache.borrow().get(&key).cloned() {
                    Some(texture)
                } else {
                    let texture = texture_for(frame);
                    if let Some(texture) = &texture {
                        imp.cache.borrow_mut().insert(key, texture.clone());
                    }
                    texture
                }
            }
            None => texture_for(frame),
        };
        let built = texture.is_some();
        *imp.texture.borrow_mut() = texture;
        if built {
            imp.new_frames.set(imp.new_frames.get() + 1);
        }
    }

    fn draw(&self, snapshot: &gtk::Snapshot) {
        self.imp().draws.set(self.imp().draws.get() + 1);
        let width = self.width() as f32;
        let height = self.height() as f32;
        if width <= 0.0 || height <= 0.0 {
            return;
        }

        let imp = self.imp();
        // 黑底：和生产控件一样自己补 letterbox 背景。没有纹理时至少是黑的，
        // 不会让人分不清"没出帧"和"窗口没画"。
        snapshot.append_color(
            &gtk::gdk::RGBA::new(0.0, 0.0, 0.0, 1.0),
            &gtk::graphene::Rect::new(0.0, 0.0, width, height),
        );

        if let Some(texture) = imp.texture.borrow().as_ref() {
            let (tw, th) = (texture.width() as f32, texture.height() as f32);
            let scale = (width / tw).min(height / th);
            let (dw, dh) = (tw * scale, th * scale);
            snapshot.append_texture(
                texture,
                &gtk::graphene::Rect::new((width - dw) / 2.0, (height - dh) / 2.0, dw, dh),
            );
        }

        let elapsed = imp
            .started
            .get()
            .map(|started| started.elapsed().as_secs_f32())
            .unwrap_or(0.0);
        let x = (elapsed * 480.0) % width;
        if imp.draw_rect.get() {
            snapshot.append_color(
                &gtk::gdk::RGBA::new(1.0, 0.2, 0.2, 0.65),
                &gtk::graphene::Rect::new(x, height * 0.2, 120.0, 48.0),
            );
        }

        // 可选：独立弹幕层（PROBE_LAYER），在同一个 widget 里画真实 layout 结果。
        if let (Some(player), Some(layer)) =
            (imp.player.borrow().clone(), imp.layer.borrow().clone())
            && let Some(frame) = layer.frame_layout(player.position())
        {
            for item in &frame.items {
                let layout = self.create_pango_layout(Some(item.text.as_ref()));
                let font = gtk::pango::FontDescription::from_string(&format!(
                    "{:.1}px Sans",
                    item.font_size
                ));
                layout.set_font_description(Some(&font));
                let color = gtk::gdk::RGBA::new(
                    item.color.red,
                    item.color.green,
                    item.color.blue,
                    item.color.alpha * item.opacity,
                );
                snapshot.save();
                snapshot.translate(&gtk::graphene::Point::new(item.x, item.y));
                snapshot.append_layout(&layout, &color);
                snapshot.restore();
            }
        }

        // 可选文字压力：PROBE_TEXT=50 时每帧画 50 条 30px 文本。
        let count = imp.text_count.get();
        if count > 0 {
            let font = gtk::pango::FontDescription::from_string("30px Sans");
            for i in 0..count {
                let text = format!("弹幕测试 {i} 这是第 {i} 条");
                let layout = self.create_pango_layout(Some(&text));
                layout.set_font_description(Some(&font));
                let x = (elapsed * 300.0 + i as f32 * 71.0) % width;
                let y = 20.0 + (i as f32 * 34.0) % (height - 40.0).max(1.0);
                snapshot.save();
                snapshot.translate(&gtk::graphene::Point::new(x, y));
                snapshot.append_layout(&layout, &gtk::gdk::RGBA::new(1.0, 1.0, 1.0, 1.0));
                snapshot.restore();
            }
        }
    }
}

fn texture_for(frame: &nsh_erika::video::DmabufFrame) -> Option<gtk::gdk::Texture> {
    let owned = frame.try_clone_fd().ok()?;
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
            log::warn!("single_widget_probe: dma-buf 导入失败: {error}");
            None
        }
    }
}

fn dmabuf_identity_of(image: &FrameImage) -> Option<(u64, u64)> {
    let frame = image.as_dmabuf()?;
    let owned = frame.try_clone_fd().ok()?;
    dmabuf_identity(owned.as_raw_fd())
}

fn dmabuf_identity(fd: std::os::fd::RawFd) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let file = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    let meta = file.metadata().ok()?;
    Some((meta.dev(), meta.ino()))
}

/// 视频比例在画布里的内接矩形（物理像素）。和 `core::source::fit_size` 同一套算法。
fn fit_inscribed(aspect: Option<f32>, width: f32, height: f32) -> (u32, u32) {
    let Some(aspect) = aspect.filter(|aspect| *aspect > 0.0) else {
        return (
            width.round().max(1.0) as u32,
            height.round().max(1.0) as u32,
        );
    };
    let (w, h) = if width / height > aspect {
        (height * aspect, height)
    } else {
        (width, width / aspect)
    };
    (w.round().max(1.0) as u32, h.round().max(1.0) as u32)
}

/// `PROBE_CAP=WxH`：按比例把导出面积压到上限以内（`(0,0)` = 不限）。
///
/// 这是整条链路最便宜的一刀：引擎渲染 → 导出 dma-buf → 宿主导入 → 合成器 blit，
/// 每一段都正比于像素数。全屏 4K 源导出 2560×1600 是 1080p 的 2 倍面积。
fn cap_pixels(width: u32, height: u32, cap: (u32, u32)) -> (u32, u32) {
    let cap = cap.0 as u64 * cap.1 as u64;
    let pixels = width as u64 * height as u64;
    if cap == 0 || pixels <= cap {
        return (width, height);
    }
    let k = (cap as f32 / pixels as f32).sqrt();
    (
        ((width as f32 * k).floor()).max(1.0) as u32,
        ((height as f32 * k).floor()).max(1.0) as u32,
    )
}

fn window_size() -> (i32, i32) {
    let Ok(value) = std::env::var("PROBE_SIZE") else {
        return (1280, 720);
    };
    let Some((width, height)) = value.split_once('x') else {
        return (1280, 720);
    };
    match (width.parse::<i32>(), height.parse::<i32>()) {
        (Ok(width), Ok(height)) if width > 0 && height > 0 => (width, height),
        _ => (1280, 720),
    }
}

fn main() -> glib::ExitCode {
    let video = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("TEST_VIDEO").ok())
        .unwrap_or_else(|| "../../media/tiny.mp4".to_owned());
    let player = ErikaPlayer::new().expect("引擎起不来");
    let source = player.view().expect("没有 ViewSource");
    let (width, height) = window_size();

    let app = gtk::Application::builder()
        .application_id("com.example.nsh-erika.single-widget-probe")
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();

    app.connect_activate(move |app| {
        player.open(MediaRequest::new(video.clone()));
        player.play();

        // 可选：让 erika 自己把弹幕合成进视频帧，不再用独立弹幕层。
        if let Ok(danmaku) = std::env::var("PROBE_DANMAKU") {
            player.danmaku().set_enabled(true);
            player.danmaku().add_track(danmaku, "probe");
        }

        let layer = match std::env::var("PROBE_LAYER") {
            Ok(path) => match ErikaDanmakuSession::create() {
                Ok(layer) => {
                    layer.add_track(path, "probe");
                    Some(layer)
                }
                Err(error) => {
                    eprintln!("[single-widget] 独立弹幕层起不来: {error}");
                    None
                }
            },
            Err(_) => None,
        };

        let widget = ProbeWidget::new(source.clone(), player.clone(), layer);
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title(format!("single widget probe — {video}"))
            .default_width(width)
            .default_height(height)
            .build();
        window.set_child(Some(&widget));
        window.present();
    });

    app.run_with_args(&["single_widget_probe"])
}
