//! 独立弹幕层的 NSH Canvas 接线。
//!
//! 三件事，没有第四件：
//!
//! 1. `on_layout` 把画布尺寸告诉 worker（`DanmakuViewport`）；
//! 2. 每个**显示帧**（`next_frame()`）读一次 `player.position()`，用不可变的
//!    `DfmPreparedLayout` 查 `frame_layout`；
//! 3. 把 `DanmakuPlacedItem` 翻译成 `Painter` 的 `fill_text` / `stroke_text`。
//!
//! **没有限帧、没有墙钟相位、没有诊断开关**：有可见弹幕就每个显示帧重绘一次，
//! 没有就停手（空 canvas 也会让整窗按 60 次/秒重绘，白烧）。
//! `frame_layout` 是纯查询，这一层**不向 worker 要帧**。

use nsh_core::canvas::{CanvasTextAlign, CanvasTextBaseline};
use nsh_core::prelude::*;

use crate::{ErikaDanmakuSession, ErikaPlayer};

/// 把独立弹幕层接到一个已经建好的播放器上。
///
/// 用法：放进**同一个 `view()`**（不是 `stack()` —— 那是原生导航栈，只渲染栈顶页面），
/// 让它 `absolute().inset_0()` 盖在 `erika_video` 上；它的 `pointer_events` 是 `None`，
/// 不会挡住视频的点击/手势。
///
/// ⚠️ 这个 `view()` 必须是**按视频宽高比算好尺寸的那个盒子**（播放器里通常叫 stage /
/// video box），不是含黑边的外层舞台：这一层的 `on_layout` 直接决定 `set_viewport`，
/// 尺寸取错 = 弹幕排版按错的高度算，还会飘到黑边里。
pub fn danmaku_layer(player: ErikaPlayer, layer: ErikaDanmakuSession) -> impl IntoElement {
    let tick = signal(0_u64);
    let family = signal("sans-serif".to_owned());

    // 注册 erika 自带的弹幕字体，尽量让 NSH 的度量与 DFM 排版一致。
    {
        let family = family;
        spawn(async move {
            let Some(bytes) = erika::font::embedded_fallback_font() else {
                return;
            };
            let Ok(name) = nsh_core::font_family(bytes) else {
                return;
            };
            // 重复注册在有些平台会报错；字体已经在了就直接用 family。
            let _ = register_font(bytes.to_vec()).await;
            family.set(name);
        });
    }

    // 帧循环：每个显示帧让 painter 重跑一次；没有可见弹幕就不重绘。
    {
        let player = player.clone();
        let loop_layer = layer.clone();
        spawn(async move {
            let mut had_items = false;
            loop {
                next_frame().await;
                if !player.is_engine_alive() {
                    break;
                }
                let has_items = loop_layer
                    .frame_layout(player.position())
                    .is_some_and(|frame| !frame.items.is_empty());
                if !has_items {
                    // 从"有"到"没有"：再画一次把上一帧清掉，然后停手。
                    if had_items {
                        had_items = false;
                        tick.update(|n| *n += 1);
                    }
                    continue;
                }
                had_items = true;
                tick.update(|n| *n += 1);
            }
        });
    }

    // TEMP-PROBE（2026-12-12）：确认"每帧文字光栅化"是不是 Linux 掉帧的唯一差异。
    // `NSH_ERIKA_DANMAKU_RECT=1` 时用同位置同尺寸的实心矩形代替 fill/stroke_text，
    // 其余（布局、条目数、tick、alpha 混合）完全不变。只用于 A/B，不是产品开关。
    let debug_rect = std::env::var_os("NSH_ERIKA_DANMAKU_RECT").is_some();

    let layout_layer = layer.clone();
    canvas(move || {
        let _ = tick.get(); // 订阅：`tick` 变了就让 painter 重跑
        let Some(frame) = layer.prepared() else {
            return Painter::new();
        };
        let layout = frame
            .layout
            .frame_layout(player.position(), frame.generation);
        let family = family.get();

        let mut painter = Painter::new()
            .text_baseline(CanvasTextBaseline::Top)
            .text_align(CanvasTextAlign::Left);

        for item in &layout.items {
            if item.text.is_empty() {
                continue;
            }
            if debug_rect {
                painter = painter.save();
                painter = painter
                    .global_alpha(item.opacity)
                    .fill_color(fill_color(item.color))
                    .fill_rect(
                        px(item.x),
                        px(item.y),
                        px(item.width.max(1.0)),
                        px(item.height.max(1.0)),
                    );
                painter = painter.restore();
                continue;
            }
            painter = painter.save();
            painter = painter
                .font(&format!("{:.1}px {family}", item.font_size))
                .global_alpha(item.opacity);

            if item.outline_width > 0.0 {
                painter = painter
                    .stroke_color(outline_color(item.color))
                    .line_width(item.outline_width)
                    .stroke_text(item.text.as_ref(), item.x, item.y);
            }
            painter = painter.fill_color(fill_color(item.color)).fill_text(
                item.text.as_ref(),
                item.x,
                item.y,
            );
            painter = painter.restore();
        }

        painter
    })
    .absolute()
    .inset_0()
    .pointer_events(PointerEvents::None)
    .on_layout(move |bounds: &Bounds<Points>| {
        let width = bounds.size.width.0.max(1.0).round() as u32;
        let height = bounds.size.height.0.max(1.0).round() as u32;
        layout_layer.set_viewport(width, height);
    })
    .into_element()
}

fn fill_color(color: erika::danmaku::DanmakuColor) -> Hsla {
    Rgba {
        r: color.red,
        g: color.green,
        b: color.blue,
        a: color.alpha,
    }
    .into()
}

/// 与 erika 的默认策略一致：近黑正文用白描边，其余用黑描边。
fn outline_color(color: erika::danmaku::DanmakuColor) -> Hsla {
    let brightest = color.red.max(color.green).max(color.blue);
    let value = if brightest <= 64.0 / 255.0 { 1.0 } else { 0.0 };
    Rgba {
        r: value,
        g: value,
        b: value,
        a: color.alpha,
    }
    .into()
}
