//! **纯 props 控制**的 demo：从头到尾没有一句 `ErikaPlayer` 句柄。
//!
//! 一个 `erika_video()` 元素上挂：
//!
//! - 状态 prop：`src` / `playing` / `muted` / `volume` / `rate`（都是信号的闭包 = 控制端）；
//! - 读回：`on_progress` / `on_ended`（没有句柄可读，全靠事件）；
//! - 动作：`command` 传 `VideoCommand::Seek` / `SetCanvasAspect`（没有等价 prop，所以是命令）；
//! - 帧率读数：`on_frames`（每秒一份累计计数器）+ 自己差分出 `上屏 / 解码 / 白渲`。
//!
//! 引擎由组件自己建、自己销毁（挂载即建，卸载即销毁）。
//!
//! ```sh
//! TEST_VIDEO=/path/to/video.mkv nsh run
//! ```

use std::time::Duration;

use nsh_base::theme;
use nsh_core::element::desktop::window as app_window;
use nsh_core::prelude::*;
use nsh_erika::PlatformComponents;
use nsh_erika::simple::{CanvasAspect, CommandRequest, VideoCommand};
use nsh_erika_demo_common::{bar, canvas_aspect_label, clock, next_canvas_aspect, tap, test_video};

/// The app's UI set (`nsh.json` `"rust"`).
#[native_module("demo_props/native")]
fn register_ui(registry: &mut Registry) {
    registry.register::<App>();
}

/// `nsh-erika` 的原生控件。入口必须写在应用 crate 的根：nsh 生成的宿主按平台
/// 来这里找固定名字的函数。

#[native_components(linux)]
fn register_components_linux(components: &PlatformComponents) {
    nsh_erika::register(components);
}

#[native_components(windows)]
fn register_components_window(components: &PlatformComponents) {
    nsh_erika::register(components);
}
#[native_components(android)]
fn register_components_android(components: &PlatformComponents) {
    nsh_erika::register(components);
}

#[component]
pub fn App() -> impl IntoElement {
    app_window().id("demo").content(|| props_page())
}

/// 纯 props 的那一页：没有句柄，控制全走 `erika_video()` 的 props / 事件 / command。
#[component]
fn PropsPage() -> impl IntoElement {
    let src = test_video();

    // 打开就播：固定值之外的另一种用法 —— 绑定到信号（= 控制端）。
    let playing = signal(true);
    // 读侧：**没有句柄**，全靠组件事件（`on_progress` / `on_ended`）。
    let position = signal(Duration::ZERO);
    let duration = signal(Option::<Duration>::None);
    let ended = signal(false);
    // 纯命令：没有"当前值"可读的动作走这里（每次都要新建 request，token 让它能重复触发）。
    let command = signal(Option::<CommandRequest>::None);
    let muted = signal(false);
    let volume = signal(1.0_f32);
    // 倍速在 0.5 / 1 / 1.5 / 2 之间循环
    let rate = signal(1.0_f64);
    // 画布比例（`None` = 跟片源）：自动 → 4:3 → 16:9 → 21:9，走 `command`
    let canvas_aspect = signal(CanvasAspect::Source);
    // 帧率读数：props 路线没有句柄读 `frame_counters()`，靠组件的 `on_frames` 事件
    // （每秒一份**累计值**），自己差分出 `上屏 / 解码 / 白渲` 三个速率。
    let fps_line = signal(String::from("上屏 --/s · 解码 --/s · 白渲 --/s"));
    let last_frames = std::cell::Cell::new(None::<(u64, u64, u64, std::time::Instant)>);

    let toggle_playing = {
        let playing = playing;
        move || playing.update(|p| *p = !*p)
    };
    let toggle_muted = {
        let muted = muted;
        move || muted.update(|m| *m = !*m)
    };
    let quieter = {
        let volume = volume;
        move || volume.update(|v| *v = (*v - 0.1).max(0.0))
    };
    let louder = {
        let volume = volume;
        move || volume.update(|v| *v = (*v + 0.1).min(1.0))
    };
    let cycle_rate = {
        let rate = rate;
        move || {
            rate.update(|r| {
                *r = match *r {
                    x if x < 0.75 => 1.0,
                    x if x < 1.25 => 1.5,
                    x if x < 1.75 => 2.0,
                    _ => 0.5,
                }
            })
        }
    };
    let src = src.clone();
    view()
        .flex_col()
        .flex_1()
        .bg(move || theme().background)
        .child(
            nsh_erika::erika_video()
                .src(src)
                .playing(move || playing.get())
                .muted(move || muted.get())
                .volume(move || volume.get())
                .rate(move || rate.get())
                .on_progress(move |progress: &nsh_erika::simple::VideoProgress| {
                    position.set(Duration::from_millis(progress.position_ms));
                    duration.set(progress.duration_ms.map(Duration::from_millis));
                })
                .on_ended(move || ended.set(true))
                .on_frames(move |frames: &nsh_erika::simple::VideoFrames| {
                    let now = std::time::Instant::now();
                    if let Some((prev_presented, prev_decoded, prev_rendered, at)) =
                        last_frames.get()
                    {
                        let dt = now.duration_since(at).as_secs_f64().max(0.001);
                        let presented = frames.presented.saturating_sub(prev_presented) as f64 / dt;
                        let decoded = frames.decoded.saturating_sub(prev_decoded) as f64 / dt;
                        let wasted = (frames.rendered.saturating_sub(prev_rendered) as f64 / dt
                            - presented)
                            .max(0.0);
                        fps_line.set(format!(
                            "上屏 {presented:.1}/s · 解码 {decoded:.1}/s · 白渲 {wasted:.1}/s"
                        ));
                        if std::env::var_os("NSH_ERIKA_FPS_LOG").is_some() {
                            eprintln!("[demo] {}", fps_line.get());
                        }
                    }
                    last_frames.set(Some((
                        frames.presented,
                        frames.decoded,
                        frames.rendered,
                        now,
                    )));
                })
                .command(move || command.get())
                .flex_1(),
        )
        .child(
            bar()
                .child(tap(
                    move || {
                        if playing.get() {
                            "暂停".to_string()
                        } else {
                            "播放".to_string()
                        }
                    },
                    toggle_playing,
                ))
                .child(tap(|| "-10s".to_string(), {
                    let command = command;
                    move || {
                        command.set(Some(CommandRequest::new(VideoCommand::Seek(
                            position.get().saturating_sub(Duration::from_secs(10)),
                        ))))
                    }
                }))
                .child(tap(|| "+10s".to_string(), {
                    let command = command;
                    move || {
                        command.set(Some(CommandRequest::new(VideoCommand::Seek(
                            position.get() + Duration::from_secs(10),
                        ))))
                    }
                }))
                .child(tap(|| "音量 -".to_string(), quieter))
                .child(tap(|| "音量 +".to_string(), louder))
                .child(tap(
                    move || {
                        if muted.get() {
                            "取消静音".to_string()
                        } else {
                            "静音".to_string()
                        }
                    },
                    toggle_muted,
                ))
                .child(tap(move || format!("倍速 {:.1}x", rate.get()), cycle_rate))
                .child(tap(
                    move || format!("比例: {}", canvas_aspect_label(canvas_aspect.get())),
                    {
                        let command = command;
                        move || {
                            let next = next_canvas_aspect(canvas_aspect.get());
                            canvas_aspect.set(next);
                            command.set(Some(CommandRequest::new(VideoCommand::SetCanvasAspect(
                                next,
                            ))));
                        }
                    },
                ))
                .child(
                    text(move || {
                        let total = duration
                            .get()
                            .map(|duration| clock(duration.as_secs_f64()))
                            .unwrap_or_else(|| "--:--".to_string());
                        let line = format!("{} / {}", clock(position.get().as_secs_f64()), total);
                        if ended.get() {
                            format!("{line}   播完了")
                        } else {
                            line
                        }
                    })
                    .text_color(move || theme().muted_foreground),
                )
                .child(text(move || fps_line.get()).text_color(move || theme().muted_foreground)),
        )
}
