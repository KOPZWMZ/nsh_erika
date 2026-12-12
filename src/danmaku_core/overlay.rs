//! 独立弹幕层（引擎驱动版）：布局由 presenter 算，NSH Canvas 只负责画。
//!
//! 和 [`canvas`](super::canvas) 里那版的区别只有**数据来源**：
//!
//! | | 旧版 `danmaku_layer(player, session)` | 本文件 `danmaku_overlay(player)` |
//! |---|---|---|
//! | 布局 | 自己跑一份 `DfmLayoutEngine`（第二条弹幕状态） | presenter 里那份（`AsyncDanmakuPlanner` + 窗口化） |
//! | 加轨 / 样式 | 发给 `ErikaDanmakuSession` | 还是 `player.danmaku()`，一套 API |
//! | 每帧拿什么 | `frame_layout(player.position())` | `player.danmaku_layout()`（引擎每显示帧发布的布局） |
//! | 视频帧里的弹幕 | `danmaku().set_enabled(false)` 关掉 | `set_composited(false)` 只关"合成进帧里" |
//!
//! 三条约束：
//!
//! 1. **只能有一层**：第一句就是 `set_composited(false)`（引擎从此不把弹幕合成进视频帧），
//!    卸载时还原 —— 否则同一批弹幕会被画两遍，或者一层都不剩；
//! 2. **坐标属于视频画面矩形**：布局的 `viewport` 是引擎的出帧视口（物理像素），
//!    画的时候按"画布点 / 视口像素"整体缩放，所以这一层必须**正好盖住画面**
//!    （放进按视频宽高比算好尺寸的那个盒子里，不要铺满含黑边的舞台）；
//! 3. **暂停不重画**：`media_time` 不动就不刷新 Canvas（它只有读到变化的信号才重录）。

use erika::danmaku::DanmakuPlacedItem;
use nsh_core::canvas::{CanvasTextAlign, CanvasTextBaseline};
use nsh_core::prelude::*;

use crate::ErikaPlayer;
use crate::danmaku_core::canvas::{fill_color, outline_color};

/// 引擎驱动的独立弹幕层：盖在 `erika_video` 上，`pointer_events` 是 `None`（不挡交互）。
///
/// ```ignore
/// let player = nsh_erika::ErikaPlayer::new()?;
/// player.danmaku().add_track(uri, "弹幕");     // 还是 presenter 那套弹幕 API
/// view().child(
///     view()
///         .w(..)                                   // 按视频宽高比算好的盒子
///         .h(..)
///         .relative()
///         .child(nsh_erika::erika_video_for(player.clone()))
///         .child(nsh_erika::danmaku_overlay(player)),
/// )
/// ```
pub fn danmaku_overlay(player: ErikaPlayer) -> impl IntoElement {
    // 引擎只算布局，不合成进视频帧（卸载时还原，别把弹幕留在"没人画"的状态）。
    player.danmaku().set_composited(false);
    {
        let player = player.clone();
        cleanup(move || player.danmaku().set_composited(true));
    }

    let tick = signal(0_u64);
    let size = signal(Size::<Points>::default());
    let family = signal("sans-serif".to_owned());

    // 用引擎那份字体：不回退到系统字体，度量才不会和排版差太远。
    {
        let family = family;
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
    }

    // 帧循环：有变化才让 Canvas 重录。
    //
    // `media_time` 是布局的唯一时间输入：它不动（暂停）就没有新位置，重画纯属白烧；
    // 有条目 ↔ 没条目的边界要画一次（把上一帧擦掉）。
    {
        let player = player.clone();
        spawn(async move {
            let mut drawn = None::<(std::time::Duration, bool)>;
            loop {
                next_frame().await;
                if !player.is_engine_alive() {
                    break;
                }
                let state = player
                    .danmaku_layout()
                    .map(|frame| (frame.media_time, frame.items.is_empty()));
                if state != drawn {
                    drawn = state;
                    tick.update(|n| *n += 1);
                }
            }
        });
    }

    canvas(move || {
        let _ = tick.get(); // 订阅：`tick` 变了才重录
        let Some(frame) = player.danmaku_layout() else {
            return Painter::new();
        };
        let bounds = size.get();
        let viewport_width = frame.viewport.width.max(1) as f32;
        let viewport_height = frame.viewport.height.max(1) as f32;
        // 布局坐标是引擎出帧视口的**物理像素**，画布是**逻辑点**：整体缩放一次，
        // 条目自己就不用管 DPI（也让 4K 窗口 > 1080p 上限时跟着向上缩）。
        let scale_x = bounds.width.0 / viewport_width;
        let scale_y = bounds.height.0 / viewport_height;
        if !(scale_x.is_finite() && scale_y.is_finite()) || scale_x <= 0.0 || scale_y <= 0.0 {
            return Painter::new();
        }

        let family = family.get();
        let mut painter = Painter::new()
            .text_baseline(CanvasTextBaseline::Top)
            .text_align(CanvasTextAlign::Left)
            .scale(scale_x, scale_y);
        for item in &frame.items {
            if item.text.is_empty() {
                continue;
            }
            painter = draw_item(painter, item, &family);
        }
        painter
    })
    .absolute()
    .inset_0()
    .pointer_events(PointerEvents::None)
    .on_layout(move |bounds: &Bounds<Points>| size.set(bounds.size))
    .into_element()
}

/// 一条弹幕：阴影 → 描边 → 正文。
///
/// 三者的参数全部来自引擎（`shadow_alpha` / `shadow_offset` / `color` / `outline_width`），
/// 所以 `danmaku().set_paint(..)` 改什么这里就跟着变；阴影按引擎的默认做法画成
/// 黑色硬阴影（偏移那份填充），不额外加模糊。
fn draw_item(painter: Painter, item: &DanmakuPlacedItem, family: &str) -> Painter {
    let mut painter = painter
        .save()
        .font(&format!("{:.1}px {family}", item.font_size))
        .global_alpha(item.opacity);
    let [shadow_dx, shadow_dy] = item.shadow_offset;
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
            item.x + shadow_dx,
            item.y + shadow_dy,
        );
    }
    if item.outline_width > 0.0 {
        painter = painter
            .stroke_color(outline_color(item.color))
            .line_width(item.outline_width)
            .stroke_text(item.text.as_ref(), item.x, item.y);
    }
    painter
        .fill_color(fill_color(item.color))
        .fill_text(item.text.as_ref(), item.x, item.y)
        .restore()
}
