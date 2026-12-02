//! **环境基线**：这台机器的 GTK 帧时钟到底能给多少帧、刷新率是多少。
//!
//! 它和 erika、和视频都无关：只开一个窗口，画一块**便宜到不可能成为瓶颈**的动画。
//! 如果它都稳不住 60/s，那么任何播放器的卡顿都不该归因于播放器。
//!
//! ```sh
//! cargo run --release --example clock_probe
//! CLOCK_PROBE_STATIC=1  cargo run --release --example clock_probe   # 不动，只看屏幕本身的 tick
//! PROBE_SIZE=800x600    cargo run --release --example clock_probe   # 换窗口尺寸
//! GSK_RENDERER=gl       cargo run --release --example clock_probe   # 换渲染器对照
//! ```
//!
//! 每秒一行：
//!
//! ```text
//! [clock] fps=59.8 refresh=16.67ms tick=60/s maxgap=17ms gaps[准=60 +1=0 +2=0 +3↑=0]
//! ```
//!
//! | 字段 | 含义 |
//! |---|---|
//! | `fps` | GTK 自己算的帧率（`GdkFrameClock::fps`） |
//! | `refresh` | GTK 从合成器拿到的**刷新间隔**（`FrameTimings::refresh_interval`）——不是 16.67ms 就说明屏幕不是 60Hz，我们探针里的桶边界全是错的 |
//! | `tick` | 我们的回调每秒被叫几次 |
//! | `maxgap` / `gaps` | 和 `NSH_ERIKA_TRACE` 那行同一套定义，可以直接对比 |

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::prelude::*;
use nsh_platform_linux::gtk4 as gtk;

const REFRESH_MS: f64 = 1000.0 / 60.0;

struct Probe {
    started: Instant,
    ticks: u32,
    max_gap: Duration,
    last: Option<Instant>,
    buckets: [u32; 4],
}

fn main() -> glib::ExitCode {
    gtk::init().expect("gtk::init 失败");
    let static_mode = std::env::var("CLOCK_PROBE_STATIC").is_ok_and(|v| v != "0");
    let (width, height) = std::env::var("PROBE_SIZE")
        .ok()
        .and_then(|v| {
            let (w, h) = v.split_once('x')?;
            Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
        })
        .unwrap_or((1672, 1996));

    let window = gtk::Window::new();
    window.set_title(Some("clock_probe"));
    window.set_default_size(width, height);

    // 便宜到不会有争议的动画：一条随时间移动的色带。
    let phase = Rc::new(RefCell::new(0.0_f64));
    let area = gtk::DrawingArea::new();
    area.set_hexpand(true);
    area.set_vexpand(true);
    let area_for_draw = area.clone();
    area.set_draw_func({
        let phase = phase.clone();
        move |_area, cr, w, h| {
            let p = *phase.borrow();
            cr.set_source_rgb(0.08 + 0.1 * p, 0.1, 0.14);
            cr.paint().ok();
            cr.set_source_rgb(0.9, 0.5 + 0.4 * p, 0.2);
            cr.rectangle(0.0, h as f64 * p as f64 * 0.9, w as f64, 3.0);
            cr.fill().ok();
        }
    });
    window.set_child(Some(&area_for_draw));

    let probe = Rc::new(RefCell::new(Probe {
        started: Instant::now(),
        ticks: 0,
        max_gap: Duration::ZERO,
        last: None,
        buckets: [0; 4],
    }));
    let phase_for_tick = phase.clone();
    area.add_tick_callback(move |_area, _clock| {
        let now = Instant::now();
        // 只有这一行"活"：改个相位 + 请求重绘。
        if !static_mode {
            let mut p = phase_for_tick.borrow_mut();
            *p = (*p + 0.01) % 1.0;
            _area.queue_draw();
        }

        let mut probe = probe.borrow_mut();
        probe.ticks += 1;
        if let Some(last) = probe.last {
            let gap = now.saturating_duration_since(last);
            probe.max_gap = probe.max_gap.max(gap);
            let missed = (gap.as_secs_f64() * 1000.0 / REFRESH_MS).round() as i64 - 1;
            probe.buckets[missed.clamp(0, 3) as usize] += 1;
        }
        probe.last = Some(now);

        if now.saturating_duration_since(probe.started) >= Duration::from_secs(1) {
            let elapsed = now.saturating_duration_since(probe.started);
            let per_second = probe.ticks as f64 / elapsed.as_secs_f64();
            // GTK 自己的两个读数：帧率、合成器给的刷新间隔。
            let (fps, refresh_ms) = _area
                .frame_clock()
                .map(|clock| {
                    // `current_timings()` 的 refresh_interval 常常还没填好（0），
                    // 用 GTK 的 `refresh_info` 直接问合成器给的刷新间隔。
                    let (refresh_us, _scale) = clock.refresh_info(0);
                    let refresh = if refresh_us > 0 {
                        refresh_us as f64 / 1000.0
                    } else {
                        clock
                            .current_timings()
                            .map(|timings| timings.refresh_interval() as f64 / 1000.0)
                            .unwrap_or(0.0)
                    };
                    (clock.fps(), refresh)
                })
                .unwrap_or((0.0, 0.0));
            println!(
                "[clock] fps={fps:.1} refresh={refresh_ms:.2}ms tick≈{per_second:.0}/s maxgap={}ms \
                 gaps[准={} +1={} +2={} +3↑={}] static={static_mode}",
                probe.max_gap.as_millis(),
                probe.buckets[0],
                probe.buckets[1],
                probe.buckets[2],
                probe.buckets[3],
            );
            probe.started = now;
            probe.ticks = 0;
            probe.max_gap = Duration::ZERO;
            probe.buckets = [0; 4];
        }
        glib::ControlFlow::Continue
    });

    window.present();
    glib::MainLoop::new(None, false).run();
    glib::ExitCode::SUCCESS
}
