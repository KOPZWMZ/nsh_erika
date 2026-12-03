//! `erika.video`：只要画面、不带控制条的原生控件（Linux/GTK 版）。
//!
//! 这是 **Linux 适配层**：一个自定义 `GtkWidget`（[`ErikaSurface`]）+ `FrameBinder`。
//! Windows 的那份在 `src/windows/native_view.rs`（`draw(&ID2D1DeviceContext, size)`）。
//! `lib.rs` 用 `backend` 别名按平台指过来，外面只看见一个 `ErikaView`。
//!
//! ## 一个 widget / 一个 snapshot
//!
//! 帧由引擎线程导出成线性 dma-buf；[`FrameBinder`] 在 tick 回调里导入成
//! `GdkDmabufTexture`，写进 [`ErikaSurface`] 的 texture slot（那套在
//! [`crate::linux::frames`] 里）。`snapshot` 只做一件事：算 letterbox、`append_texture`，
//! 再交给 `draw_overlay`。
//!
//! **不要再加兄弟 Canvas**：`Picture` + 兄弟 Canvas 的两个 widget 合成路径就是
//! 2026-12-03 定位到的卡顿源（见 `dev_doc/linux-bridge-handoff.md`）。
//!
//! ## 控件只有"画"
//!
//! 引擎归组件层（[`ErikaVideo`](crate::ErikaVideo)）：外部给了句柄就用外部那个，没给就自己
//! 异步建一个。控件拿到的是一个**号**，`ViewSource::resolve` 之后只做两件事：每帧要帧、
//! 把帧交给 snapshot。没有号就只显示黑底。
//!
//! ## prop
//!
//! | prop | 类型 | 含义 |
//! |---|---|---|
//! | `source` | number \| null | **要显示的帧源号**；`null` = "还没有号"，保持现状（不解绑、不报错） |
//!
//! 只有这一个 prop。它是"身份"不是"控制"：`playing` / `muted` / `volume` / `rate` 这些
//! prop 在组件层就被翻译成引擎命令，**根本到不了这里** —— 控件不碰播放语义。

use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use nsh_core::JsonValue;
use nsh_platform_linux::{ComponentContext, ComponentFactory, NativeComponent, gtk4 as gtk};

use crate::core::source::{ViewSource, fit_size};
use crate::linux::frames::{FrameBinder, TextureSlot};

/// 注册用的工厂。
pub(crate) fn factory() -> ComponentFactory {
    Rc::new(|cx: ComponentContext| -> Box<dyn NativeComponent> { Box::new(ErikaView::new(cx)) })
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct ErikaSurface {
        /// 当前画面纹理；由 FrameBinder 在 tick 里替换。
        pub texture: TextureSlot,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ErikaSurface {
        const NAME: &'static str = "NshErikaSurface";
        type Type = super::ErikaSurface;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for ErikaSurface {}

    impl WidgetImpl for ErikaSurface {
        fn measure(&self, _orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            // 没有内容尺寸，也没有文字基线：基线用 -1 表示"不支持"，
            // 返回 0 会让 GTK 警告 "reported a horizontal baseline"。
            (0, 0, -1, -1)
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            self.obj().draw(snapshot);
        }
    }
}

glib::wrapper! {
    pub struct ErikaSurface(ObjectSubclass<imp::ErikaSurface>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl ErikaSurface {
    fn new() -> Self {
        let widget: Self = glib::Object::builder().build();
        widget.set_hexpand(true);
        widget.set_vexpand(true);
        widget
    }

    fn texture_slot(&self) -> TextureSlot {
        self.imp().texture.clone()
    }

    fn draw(&self, snapshot: &gtk::Snapshot) {
        let width = self.width() as f32;
        let height = self.height() as f32;
        if width <= 0.0 || height <= 0.0 {
            return;
        }

        // 黑底：原来 Picture 的 letterbox 是黑的，这里自己补上。
        snapshot.append_color(
            &gtk::gdk::RGBA::new(0.0, 0.0, 0.0, 1.0),
            &gtk::graphene::Rect::new(0.0, 0.0, width, height),
        );

        // 先 clone 出 GObject，再释放 RefCell 借用：snapshot 里绝不能让
        // borrow 跨过 append_*（gl_area 那次 RefCell 重入 panic 的教训）。
        let texture = self
            .imp()
            .texture
            .try_borrow()
            .ok()
            .and_then(|slot| slot.as_ref().cloned());
        let Some(texture) = texture else {
            return;
        };

        let (tw, th) = (texture.width() as f32, texture.height() as f32);
        if tw <= 0.0 || th <= 0.0 {
            return;
        }
        // 纹理是物理像素、widget 是逻辑点；同一 scale_factor 在比例里约掉。
        let (dw, dh) = fit_size(Some(tw / th), width, height);
        snapshot.append_texture(
            &texture,
            &gtk::graphene::Rect::new((width - dw) / 2.0, (height - dh) / 2.0, dw, dh),
        );

        self.draw_overlay(snapshot);
    }

    /// M2 的 overlay 钩子；M1 空实现。以后独立弹幕层在这里画 Pango layout。
    fn draw_overlay(&self, _snapshot: &gtk::Snapshot) {}
}

/// erika 的画面控件：一块只负责显示的自定义 `GtkWidget`。
pub struct ErikaView {
    surface: ErikaSurface,
    frames: FrameBinder,
    /// "source 无效"只报一次。
    warned: bool,
}

impl ErikaView {
    /// 建一个还没有帧源的控件（`set_prop("source", …)` 之后才开始出画面）。
    pub fn new(_cx: ComponentContext) -> Self {
        let surface = ErikaSurface::new();
        let frames = FrameBinder::new(surface.clone().upcast(), surface.texture_slot());
        Self {
            surface,
            frames,
            warned: false,
        }
    }
}

impl NativeComponent for ErikaView {
    fn widget(&self) -> gtk::Widget {
        self.surface.clone().upcast()
    }

    /// 平台层唯一认识的 prop：`source`（要显示的帧源号）。
    ///
    /// 控制类 prop（`playing` / `muted` / `volume` / `rate`）**不经过这里** —— 它们在组件层
    /// 就被翻译成引擎命令了。控件只回答"显示谁的帧"，别的什么都不管。
    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        match name {
            "source" => {
                // `null` = "还没有号"（引擎正在异步创建）：保持现状，不解绑也不报错。
                let Some(id) = value.and_then(JsonValue::as_u64) else {
                    return;
                };
                match ViewSource::resolve(id) {
                    Some(source) => {
                        self.warned = false;
                        self.frames.bind(source);
                    }
                    None => {
                        self.frames.unbind();
                        if !self.warned {
                            self.warned = true;
                            log::warn!(
                                "erika.video: source={id} 找不到帧源（句柄已经被 drop 了？）"
                            );
                        }
                    }
                }
            }
            other => log::warn!("erika.video: 没有名为 `{other}` 的 prop"),
        }
    }
}
