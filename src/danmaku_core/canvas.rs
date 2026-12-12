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

use erika::danmaku::DanmakuMode;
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

    // 取一次设备像素比；烘焙倍率夹在 1.0~1.5（见 danmaku_core.rs 的说明）。
    let device_scale = pixel_ratio().max(1.0);
    let bake_scale = device_scale.clamp(1.0, 2.0);

    // 帧循环：每个显示帧让 painter 重跑一次；没有可见弹幕就不重绘。
    {
        let player = player.clone();
        let loop_layer = layer.clone();
        // TEMP-PROBE（2026-12-12）：量每帧 `player.position()`（presenter 锁）的耗时。
        // `NSH_ERIKA_DANMAKU_CLOCK_PROBE=1` 时每秒一行；4K 解码下若这里有几毫秒尖峰，
        // 它就是"弹幕层到不了 60"的原因，而不是文字光栅化。
        let clock_probe = std::env::var_os("NSH_ERIKA_DANMAKU_CLOCK_PROBE").is_some();
        spawn(async move {
            let mut had_items = false;
            let mut requested: std::collections::HashSet<u64> = std::collections::HashSet::new();
            let mut generation = 0_u64;
            let mut costs: Vec<std::time::Duration> = Vec::new();
            let mut last_report = std::time::Instant::now();
            loop {
                next_frame().await;
                if !player.is_engine_alive() {
                    break;
                }
                let started = std::time::Instant::now();
                let position = player.position();
                if clock_probe {
                    costs.push(started.elapsed());
                    if last_report.elapsed() >= std::time::Duration::from_secs(1) {
                        costs.sort_unstable();
                        let n = costs.len();
                        let p50 = costs[n / 2];
                        let max = *costs.last().unwrap();
                        let over = costs
                            .iter()
                            .filter(|cost| **cost >= std::time::Duration::from_millis(2))
                            .count();
                        eprintln!(
                            "[danmaku-clock] frames={n} p50={:.2}ms max={:.2}ms >=2ms={over}",
                            p50.as_secs_f64() * 1e3,
                            max.as_secs_f64() * 1e3,
                        );
                        costs.clear();
                        last_report = std::time::Instant::now();
                    }
                }
                let Some(frame) = loop_layer.frame_layout(position) else {
                    if had_items {
                        had_items = false;
                        tick.update(|n| *n += 1);
                    }
                    continue;
                };
                if frame.generation != generation {
                    generation = frame.generation;
                    requested.clear();
                }
                if requested.len() > 4096 {
                    requested.clear();
                }
                // 新进入视口的弹幕：让 worker 用 erika 的 render_plan 烘成一张位图。
                // 带 emoji 的先不烘（DanmakuColorGlyph 没有 item_id，v1 回退画字）。
                for item in &frame.items {
                    if item.text.is_empty()
                        || item.mode == DanmakuMode::Special
                        || has_color_emoji(&item.text)
                    {
                        continue;
                    }
                    if loop_layer.baked(item.item_id).is_none()
                        && requested.insert(item.item_id)
                    {
                        loop_layer.bake_item(item.item_id, position, bake_scale);
                    }
                }
                if frame.items.is_empty() {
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
    // `NSH_ERIKA_DANMAKU_RECT=1` 时用同位置同尺寸的实心矩形代替 fill/stroke_text；
    // `NSH_ERIKA_DANMAKU_RECT=image` 时改成 draw_image（模拟位图缓存的每帧成本）；
    // `NSH_ERIKA_DANMAKU_TEXT=fill|stroke` 只画其中一项（定位成本在填充还是描边）。
    // 其余（布局、条目数、tick、alpha 混合）完全不变。只用于 A/B，不是产品开关。
    let debug_mode = std::env::var("NSH_ERIKA_DANMAKU_RECT")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let debug_rect = matches!(debug_mode.as_str(), "1" | "rect" | "true" | "yes");
    let debug_image = debug_mode == "image";
    // `data` 模式：把同一张 PNG 变成 `data:image/png;base64,…` 交给 draw_image，
    // 验证"没有文件、只有字节"的位图缓存路径（nsh-key 的短 URI 走不通，见分析）。
    let debug_data: Option<String> = (debug_mode == "data").then(|| {
        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/target/probe-item.png"
        ))
        .unwrap_or_default();
        format!("data:image/png;base64,{}", base64(&bytes))
    });
    let text_mode = std::env::var("NSH_ERIKA_DANMAKU_TEXT")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let draw_fill = text_mode != "stroke";
    let draw_stroke = text_mode != "fill";
    let probe_enabled = std::env::var_os("NSH_ERIKA_DANMAKU_PROBE").is_some();
    let probe_frames = std::rc::Rc::new(std::cell::Cell::new(0_u64));
    let probe_items = std::rc::Rc::new(std::cell::Cell::new(0_u64));
    let probe_baked = std::rc::Rc::new(std::cell::Cell::new(0_u64));
    let probe_uri_bytes = std::rc::Rc::new(std::cell::Cell::new(0_u64));
    let probe_since = std::rc::Rc::new(std::cell::Cell::new(std::time::Instant::now()));
    // 逃生口：`NSH_ERIKA_DANMAKU_RASTER=text` 强制回旧路径（每帧 stroke+fill），
    // 用来和位图缓存做 A/B。
    let raster_text = std::env::var("NSH_ERIKA_DANMAKU_RASTER")
        .is_ok_and(|value| value.eq_ignore_ascii_case("text"));

    let layout_probe = std::env::var_os("NSH_ERIKA_DANMAKU_PROBE").is_some();
    let last_layout = std::cell::Cell::new((0_u32, 0_u32));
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
        let mut drawn = 0_u64;
        let mut baked_drawn = 0_u64;

        for item in &layout.items {
            if item.text.is_empty() {
                continue;
            }
            drawn += 1;
            if debug_image || debug_data.is_some() {
                let uri = debug_data
                    .as_deref()
                    .unwrap_or(concat!(env!("CARGO_MANIFEST_DIR"), "/target/probe-item.png"));
                painter = painter.save();
                painter = painter.global_alpha(item.opacity).draw_image(
                    uri,
                    Bounds::new(
                        Point::new(px(item.x), px(item.y)),
                        Size::new(px(item.width.max(1.0)), px(item.height.max(1.0))),
                    ),
                );
                painter = painter.restore();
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
            // 默认路径：用 worker 烘好的位图。图里已经烘进了描边/自送边框/opacity，
            // 所以这里只按逻辑点缩回去，不再乘 alpha。
            let pending = !raster_text
                && item.mode != DanmakuMode::Special
                && !has_color_emoji(&item.text);
            if pending && let Some(baked) = layer.baked(item.item_id) {
                // 原点吸附到设备像素，尺寸用像素尺寸/烘焙倍率：dpr == 烘焙倍率时
                // 源像素和设备像素 1:1，cairo 不做重采样。
                let x = ((item.x + baked.dx) * device_scale).round() / device_scale;
                let y = ((item.y + baked.dy) * device_scale).round() / device_scale;
                let width = baked.pixel_width as f32 / baked.scale.max(1.0);
                let height = baked.pixel_height as f32 / baked.scale.max(1.0);
                if std::env::var_os("NSH_ERIKA_DANMAKU_DRAW_PROBE").is_some() {
                    eprintln!(
                        "[bake-draw] src={}x{} dest_pts={:.2}x{:.2} dpr={:.2} device={:.2}x{:.2}",
                        baked.pixel_width,
                        baked.pixel_height,
                        width,
                        height,
                        device_scale,
                        width * device_scale,
                        height * device_scale,
                    );
                }
                painter = painter.save().draw_image(
                    &baked.uri,
                    Bounds::new(
                        Point::new(px(x), px(y)),
                        Size::new(px(width), px(height)),
                    ),
                );
                painter = painter.restore();
                baked_drawn += 1;
                probe_uri_bytes.set(probe_uri_bytes.get() + baked.uri.len() as u64);
                continue;
            }
            painter = painter.save();
            painter = painter
                .font(&format!("{:.1}px {family}", item.font_size))
                .global_alpha(item.opacity);

            // 位图还没烘好（进入视口的头一两帧）：只填充、不描边，别把 25ms 的
            // stroke 又拉回 UI 线程；图一到就切回去。
            if draw_stroke && item.outline_width > 0.0 && !pending {
                painter = painter
                    .stroke_color(outline_color(item.color))
                    .line_width(item.outline_width)
                    .stroke_text(item.text.as_ref(), item.x, item.y);
            }
            if draw_fill {
                painter = painter.fill_color(fill_color(item.color)).fill_text(
                    item.text.as_ref(),
                    item.x,
                    item.y,
                );
            }
            painter = painter.restore();
        }

        if probe_enabled {
            probe_frames.set(probe_frames.get() + 1);
            probe_items.set(probe_items.get() + drawn);
            probe_baked.set(probe_baked.get() + baked_drawn);
            let now = std::time::Instant::now();
            if now.duration_since(probe_since.get()).as_secs_f64() >= 2.0 {
                let frames = probe_frames.replace(0).max(1);
                let items = probe_items.replace(0);
                let baked = probe_baked.replace(0);
                let uri_kb = probe_uri_bytes.replace(0) as f64 / frames as f64 / 1024.0;
                eprintln!(
                    "[danmaku-probe] frames={frames} items/frame={:.1} baked/frame={:.1} uri={uri_kb:.1}KB/frame",
                    items as f64 / frames as f64,
                    baked as f64 / frames as f64,
                );
                probe_since.set(now);
            }
        }

        painter
    })
    .absolute()
    .inset_0()
    .pointer_events(PointerEvents::None)
    .on_layout(move |bounds: &Bounds<Points>| {
        let width = bounds.size.width.0.max(1.0).round() as u32;
        let height = bounds.size.height.0.max(1.0).round() as u32;
        if layout_probe && last_layout.get() != (width, height) {
            last_layout.set((width, height));
            eprintln!("[danmaku-probe] viewport={width}x{height}");
        }
        layout_layer.set_viewport(width, height);
    })
    .into_element()
}

pub(super) fn fill_color(color: erika::danmaku::DanmakuColor) -> Hsla {
    Rgba {
        r: color.red,
        g: color.green,
        b: color.blue,
        a: color.alpha,
    }
    .into()
}

/// 与 erika 的默认策略一致：近黑正文用白描边，其余用黑描边。
pub(super) fn outline_color(color: erika::danmaku::DanmakuColor) -> Hsla {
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


/// 有彩色 emoji 的条目 v1 不走位图缓存：`DanmakuColorGlyph` 没有 `item_id`，
/// 没法按条归组；先回退 Pango 画字（`NSH_ERIKA_DANMAKU_RASTER=text` 的路径）。
fn has_color_emoji(text: &str) -> bool {
    text.chars().any(|ch| {
        let code = ch as u32;
        (0x1F000..=0x1FAFF).contains(&code)
            || (0x2600..=0x27BF).contains(&code)
            || (0x1F1E6..=0x1F1FF).contains(&code)
            || code == 0xFE0F
            || code == 0x200D
    })
}

/// TEMP-PROBE：给 `data:` 模式用的最小 base64（不引新依赖）。
fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}
