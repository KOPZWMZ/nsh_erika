//! 独立弹幕层的 NSH Canvas 接线。
//!
//! 这一层只做三件事：
//!
//! 1. 用 `on_layout` 把画布尺寸告诉 worker（`DanmakuViewport`）；
//! 2. 每帧读 `player.position()`，用不可变的 `DfmPreparedLayout` 查 `frame_layout`；
//! 3. 把 `DanmakuPlacedItem` 翻译成 `Painter` 的 `fill_text` / `stroke_text`。
//!
//! 它**不发“要帧”命令**：`frame_layout` 是纯查询，UI 自己算。

use std::time::{Duration, Instant};

use nsh_core::canvas::{CanvasTextAlign, CanvasTextBaseline};
use nsh_core::prelude::*;

use crate::{ErikaDanmakuSession, ErikaPlayer};

/// 把独立弹幕层接到一个已经建好的播放器上。
///
/// 用法：放在 `stack()` 里、盖在 `erika_video` 上；它的 `pointer_events` 是 `None`，
/// 不会挡住视频的点击/手势。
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

    // UI 帧循环：只负责让 canvas 的 painter 重跑；不向 worker 要帧。
    //
    // 这里有两个闸门，都是被实测逼出来的：
    // - **没有可见弹幕时不 tick**：否则空 canvas 也会让整窗 60fps 重绘，
    //   视频的 tick 会被拖到 50 上下；
    // - **限帧**：`next_frame()` 跟的是显示器刷新率，120/144Hz 上会白烧。
    //   `NSH_ERIKA_DANMAKU_FPS` 可覆盖，默认 60。
    {
        let player = player.clone();
        let loop_layer = layer.clone();
        let fps = std::env::var("NSH_ERIKA_DANMAKU_FPS")
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|fps| fps.is_finite() && *fps >= 1.0 && *fps <= 240.0)
            .unwrap_or(60.0);
        let interval = Duration::from_secs_f64(1.0 / fps);
        spawn(async move {
            let mut last = Instant::now() - interval;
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
                    // 从有到无：再画一次把上一帧清掉，然后停手。
                    if had_items {
                        had_items = false;
                        tick.update(|n| *n += 1);
                    }
                    continue;
                }
                had_items = true;
                let now = Instant::now();
                if now.saturating_duration_since(last) < interval {
                    continue;
                }
                last = now;
                tick.update(|n| *n += 1);
            }
        });
    }

    let layout_layer = layer.clone();
    canvas(move || {
        let _ = tick.get();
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
