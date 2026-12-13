//! 独立弹幕层：**引擎算，宿主画**。
//!
//! # 只有一份数据
//!
//! | 要什么 | 从哪来 | 频率 |
//! |---|---|---|
//! | 每条弹幕**现在在哪** | `player.danmaku_prepared()` 拿窗口快照 + **自己读的** `player.position()` 查 `frame_layout` | 每帧 |
//!
//! 位置**不经过任何跨线程发布**：发布是"别人算好、你来读"，两个时钟会错开，宿主偶尔读到
//! 同一个 `media_time` → 重录出的绘制和上一帧逐字节相同 → 没有变化就没有新帧，上屏掉一格
//! （电视上实测 8~16% 的 vsync 直接跳两个周期，而每帧只花 6.8ms、一帧都没超预算）。
//!
//! # 为什么直接画字
//!
//! 每帧用 Canvas 画字（阴影 / 描边 / 填充）。曾经做过"worker 把字形掩码烘成 PNG、宿主贴图"
//! 的位图缓存，实测反而更慢、而且偶发跳变，已删除：
//!
//! | （BRAVIA 4K，54 条在屏） | 每帧画字 | 烘位图贴图 |
//! |---|---|---|
//! | 应用窗口 p50 / p90 | 16.72 / 18.5ms | 16.82 / 21.7ms |
//! | 上屏 | **58~60fps** | 55fps |
//! | CPU（单核合计） | **114%** | 130% |
//!
//! Android 的 hwui 有字形缓存，画字很便宜；位图路径反而多出 PNG 解码、纹理上传、缩放，
//! 引擎侧还要为烘焙发布逐字形计划。（Linux 的 cairo 是另一回事，那里画字贵得多。）
//!
//! # 三条约束
//!
//! 1. 这一层必须**正好盖住画面**（布局坐标是引擎出帧视口，按"画布点 / 视口像素"换算）；
//! 2. 只能有一层：进来先 `set_composited(false)`，卸载时还原；
//! 3. 暂停时不重画：`position` 不变就重录出同样的绘制，NSH 判定无变化，自然不画。

use std::rc::Rc;

use erika::danmaku::{DanmakuColor, DanmakuPlacedItem};
use nsh_core::canvas::{CanvasTextAlign, CanvasTextBaseline};
use nsh_core::prelude::*;

use crate::ErikaPlayer;

/// 独立弹幕层：盖在 `erika_video` 上，不挡交互。
///
/// ```ignore
/// let player = nsh_erika::ErikaPlayer::new()?;
/// player.danmaku().add_track(uri, "弹幕");
/// view()
///     .w(..)                       // 按视频宽高比算好的盒子
///     .h(..)
///     .relative()
///     .child(nsh_erika::erika_video_for(player.clone()))
///     .child(nsh_erika::danmaku_overlay(player))
/// ```
pub fn danmaku_overlay(player: ErikaPlayer) -> impl IntoElement {
    // 引擎只算布局，不合成进视频帧（卸载时还原）。
    player.danmaku().set_composited(false);
    {
        let player = player.clone();
        cleanup(move || player.danmaku().set_composited(true));
    }

    let tick = signal(0_u64);
    // ⚠️ 普通 `Cell`，不是 signal：`on_layout` 写信号就是一次额外 invalidate。
    let size = Rc::new(std::cell::Cell::new(Size::<Points>::default()));
    let size_layout = size.clone();
    let family = signal("sans-serif".to_owned());

    // 画字用的字体（和引擎那份一致，度量才不会差太远）。
    spawn(async move {
        let Some(bytes) = erika::font::embedded_fallback_font() else {
            return;
        };
        let Ok(name) = nsh_core::font_family(bytes) else {
            return;
        };
        let _ = register_font(bytes.to_vec()).await;
        family.set(name);
    });

    // 帧循环：有窗口时每帧重录一次（位置由闭包当场读，绘制一定在变）。
    {
        let player = player.clone();
        spawn(async move {
            loop {
                next_frame().await;
                if !player.is_engine_alive() {
                    break;
                }
                if player.danmaku_prepared().is_none() {
                    continue;
                }
                tick.update(|n| *n += 1);
            }
        });
    }

    canvas(move || {
        let _ = tick.get(); // 订阅：`tick` 变了就让 painter 重跑
        let Some((window, generation)) = player.danmaku_prepared() else {
            return Painter::new();
        };
        // **当场读位置、当场算布局**：这是不掉帧的关键。
        let layout = window.frame_layout(player.position(), generation);
        let Size { width, height } = size.get();
        if layout.viewport.width == 0 || layout.viewport.height == 0 {
            return Painter::new();
        }
        let scale_x = width.0 / layout.viewport.width as f32;
        let scale_y = height.0 / layout.viewport.height as f32;
        if !(scale_x.is_finite() && scale_y.is_finite()) || scale_x <= 0.0 || scale_y <= 0.0 {
            return Painter::new();
        }
        // 布局坐标是出帧视口的物理像素，画布是逻辑点：换算在数值里做并吸附设备像素，
        // 不用 canvas 变换（hwui 自己已经按 density 缩放过）。
        let dpr = pixel_ratio().max(1.0);
        let family = family.get();
        let mut painter = Painter::new()
            .text_baseline(CanvasTextBaseline::Top)
            .text_align(CanvasTextAlign::Left);
        for item in &layout.items {
            if item.text.is_empty() {
                continue;
            }
            painter = draw_text(painter, item, &family, scale_x, scale_y, dpr);
        }
        painter
    })
    .absolute()
    .inset_0()
    .pointer_events(PointerEvents::None)
    .on_layout(move |bounds: &Bounds<Points>| size_layout.set(bounds.size))
    .into_element()
}

/// 画一条弹幕（和引擎合成用的是同一组参数）。
fn draw_text(
    painter: Painter,
    item: &DanmakuPlacedItem,
    family: &str,
    scale_x: f32,
    scale_y: f32,
    dpr: f32,
) -> Painter {
    let to_points = |value: f32, scale: f32| -> f32 { (value * scale * dpr).round() / dpr };
    let outline = item.outline_width.max(0.0) * scale_y;
    let [shadow_dx, shadow_dy] = item.shadow_offset;
    let x = to_points(item.x, scale_x);
    let y = to_points(item.y, scale_y);
    let mut painter = painter
        .save()
        .font(&format!("{:.1}px {family}", item.font_size * scale_y))
        .global_alpha(item.opacity);
    if item.shadow_alpha > 0.0 {
        let shadow: Hsla = Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: item.shadow_alpha,
        }
        .into();
        painter = painter.fill_color(shadow).fill_text(
            item.text.as_ref(),
            to_points(item.x + shadow_dx, scale_x),
            to_points(item.y + shadow_dy, scale_y),
        );
    }
    if outline > 0.0 {
        painter = painter
            .stroke_color(outline_color(item.color))
            .line_width(outline)
            .stroke_text(item.text.as_ref(), x, y);
    }
    painter
        .fill_color(fill_color(item.color))
        .fill_text(item.text.as_ref(), x, y)
        .restore()
}

/// 正文字色：引擎的颜色就是 RGBA。
fn fill_color(color: DanmakuColor) -> Hsla {
    Rgba {
        r: color.red,
        g: color.green,
        b: color.blue,
        a: color.alpha,
    }
    .into()
}

/// 描边色：和引擎一致 —— 近黑正文用白描边，其余用黑描边。
fn outline_color(color: DanmakuColor) -> Hsla {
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
