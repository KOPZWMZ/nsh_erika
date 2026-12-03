//! 单 widget 对照实验：视频纹理 + 同一个 60Hz 矩形，画在同一个 `GtkWidget` 里。
//!
//! 和 demo 的 `NSH_ERIKA_OVERLAY_PROBE` 的区别只有一个：
//! 那边是“原生 `gtk::Picture` + 兄弟 Canvas”，这边是**一个自定义 widget 的 snapshot**。
//!
//! ```sh
//! cargo run --release --example single_widget_probe --features escape-hatch -- /path/to/video.mkv
//! PROBE_SIZE=1672x1996 cargo run --release --example single_widget_probe --features escape-hatch -- /path/to/video.mkv
//! PROBE_FPS=60 cargo run --release --example single_widget_probe --features escape-hatch -- /path/to/video.mkv
//! ```
//!
//! `PROBE_FPS` 取 `auto` / `30` / `60`，默认 `auto`（跟视频源）；`NSH_ERIKA_FRAME_HZ`
//! 作为旧实验命令的别名也认。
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
use nsh_erika::video::{FrameImage, FrameRequest, ViewSource};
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
        pub text_count: Cell<usize>,
        pub draw_rect: Cell<bool>,
        pub last_report: Cell<Option<Instant>>,
        pub last_frame: Cell<Option<Instant>>,
        pub max_gap: Cell<Duration>,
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
            (0, 0, 0, 0)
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
            let max_gap = imp.max_gap.get();
            eprintln!(
                "[single-widget] tick≈{frames}/s draw≈{draws}/s maxgap={}ms",
                max_gap.as_millis()
            );
            imp.frames.set(0);
            imp.draws.set(0);
            imp.max_gap.set(Duration::ZERO);
            imp.last_report.set(Some(now));
        }

        let scale = self.scale_factor() as f64;
        let width = (self.width() as f64 * scale).round().max(1.0) as u32;
        let height = (self.height() as f64 * scale).round().max(1.0) as u32;
        source.request_frame(FrameRequest {
            export: (width, height),
            scale,
        });

        let (generation, image) = source.frame_snapshot();
        if generation != imp.generation.get() {
            if let Some(image) = image {
                if let Some(frame) = image.as_dmabuf() {
                    self.update_texture(&image, frame, (width, height));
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
        *imp.texture.borrow_mut() = texture;
    }

    fn draw(&self, snapshot: &gtk::Snapshot) {
        self.imp().draws.set(self.imp().draws.get() + 1);
        let width = self.width() as f32;
        let height = self.height() as f32;
        if width <= 0.0 || height <= 0.0 {
            return;
        }

        let imp = self.imp();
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
    // 旧命令用 `NSH_ERIKA_FRAME_HZ=60`；现在引擎侧没有这个 env 了，探针在这里转成 API。
    if let Ok(value) = std::env::var("PROBE_FPS").or_else(|_| std::env::var("NSH_ERIKA_FRAME_HZ")) {
        match value.parse::<nsh_erika::FrameRate>() {
            Ok(rate) => player.set_frame_rate(rate),
            Err(error) => eprintln!("[single-widget] {error}"),
        }
    }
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
