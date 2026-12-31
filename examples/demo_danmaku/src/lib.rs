//! **Canvas 独立弹幕层 vs 引擎合成** 的对比 demo。
//!
//! 同一个 `ErikaPlayer`，一个按钮在两条路之间切：
//!
//! | 模式 | 谁画弹幕 | 频率 |
//! |---|---|---|
//! | 引擎合成（默认，桌面） | presenter 把弹幕合成进视频帧 | 跟内容帧率走（24/25/30fps 的片源会一顿一顿） |
//! | Canvas 独立层（默认，Android） | [`danmaku_overlay`]：presenter 只算布局，宿主用 NSH Canvas 画 | 60Hz |
//!
//! 切换就是「挂上 / 卸下 `danmaku_overlay()` 元素」：它挂载时自己 `set_composited(false)`
//! （引擎不再往帧里合成），卸载时 `cleanup` 还原。所以**不用手动**碰合成开关。
//!
//! ```sh
//! TEST_VIDEO=/path/to/video.mkv TEST_DANMAKU=/path/to/danmaku.json nsh run
//! TEST_DANMAKU=off TEST_VIDEO=/path/to/video.mkv nsh run    # 不挂弹幕
//! ```

use std::time::Duration;

use nsh_base::theme;
use nsh_core::element::desktop::window as app_window;
use nsh_core::prelude::*;
use nsh_erika::PlatformComponents;
use nsh_erika::{PlayerState, events::ErikaEvent};
use nsh_erika_demo_common::{bar, clock, fit_video, tap, test_danmaku, test_video};

/// The app's UI set (`nsh.json` `"rust"`).
#[native_module("demo_danmaku/native")]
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
fn register_components_windows(components: &PlatformComponents) {
    nsh_erika::register(components);
}
#[native_components(android)]
fn register_components_android(components: &PlatformComponents) {
    nsh_erika::register(components);
}

#[component]
pub fn App() -> impl IntoElement {
    app_window().id("demo").content(|| danmaku_page())
}

#[component]
fn DanmakuPage() -> impl IntoElement {
    let src = test_video();
    let danmaku_uri = test_danmaku();
    let root = view().flex_col().flex_1().bg(move || theme().background);
    if src.is_empty() {
        return root.child(text("没有片源：设 TEST_VIDEO").flex_1());
    }

    // 句柄：这一行就把引擎建好了（同步），订阅可以立刻接。
    // 它带一张所有权票据：交给组件后组件挂载时认领，卸载即销毁。
    let player = match nsh_erika::ErikaPlayer::new() {
        Ok(player) => player,
        Err(error) => {
            eprintln!("[demo] 引擎起不来: {error}");
            return root.child(text("引擎起不来：看日志").flex_1());
        }
    };
    cleanup(move || eprintln!("[demo] danmaku_page 卸载：引擎应该开始销毁"));

    let initial = player.progress();
    let playing = signal(player.is_playing());
    let position = signal(initial.position);
    let duration = signal(initial.duration);
    let aspect = signal(player.video_aspect());
    // 弹幕谁画：`true` = Canvas 独立层，`false` = 引擎合成。
    // 默认按平台：Android 用宿主自绘（内容帧率低时也保持 60Hz），其它用引擎合成。
    let overlay = signal(cfg!(target_os = "android"));
    let danmaku_on = signal(true);

    // 10Hz 进度。
    let mut progress = player.subscribe_progress();
    spawn(async move {
        while let Some(sample) = progress.next().await {
            position.set(sample.position);
            duration.set(sample.duration);
        }
    });

    // 状态 + 视频宽高比（TracksChanged 之后才有）。
    let aspect_player = player.clone();
    let mut events = player.subscribe_events();
    spawn(async move {
        while let Some(event) = events.recv().await {
            match event {
                ErikaEvent::StateChanged(state) => {
                    playing.set(matches!(state, PlayerState::Playing));
                }
                ErikaEvent::TracksChanged => aspect.set(aspect_player.video_aspect()),
                _ => {}
            }
        }
    });

    // 打开 + 起播，挂弹幕轨。
    player.open(nsh_erika::MediaRequest::new(src.clone()));
    player.play();
    if danmaku_uri != "off" && !danmaku_uri.is_empty() {
        player.danmaku().add_track(danmaku_uri, "弹幕");
    }

    // 渲染探针：`frame_counters()` 每秒差分出「上屏 / 解码 / 白渲」—— 对比两条弹幕路线时
    // 看的就是这个（独立层按显示帧画；引擎合成只跟出帧节奏）。
    let fps_line = signal(String::from("上屏 --/s · 解码 --/s · 白渲 --/s"));
    {
        let player = player.clone();
        let last = std::cell::Cell::new(None::<(u64, u64, u64, std::time::Instant)>);
        let _ticker = stored(set_interval(Duration::from_secs(1), move || {
            let Some(counters) = player.frame_counters() else {
                fps_line.set("上屏 --/s · 解码 --/s · 白渲 --/s（会话已注销）".to_string());
                return;
            };
            let now = std::time::Instant::now();
            let (line, next) = nsh_erika_demo_common::frame_rate_line(
                (counters.presented, counters.decoded, counters.rendered),
                last.get(),
                now,
            );
            fps_line.set(line);
            last.set(Some(next));
        }));
    }

    // HDR 探针：erika 的输出协商结果（`runtime_snapshot().output` 只在 presenter 上，
    // 走逃生舱的 `call_with`）。1Hz 够看清状态变化 —— 另一个 demo 那行数据也来自这里。
    //
    // ⚠️ `call_with` 是同步等回执（最多 200ms），不能放在 UI 线程的 `set_interval` 里：
    // UI 线程正是独立弹幕层逐帧重录 canvas 的地方，等一回执弹幕就"每秒跳一下"。
    // 所以交给后台线程探，UI 每 500ms 只做一次锁读。
    let hdr_line = signal(String::from("输出：还没取到"));
    {
        let hdr_slot = nsh_erika_demo_common::background_probe(Duration::from_secs(1), {
            let player = player.clone();
            move || player.call_with(|presenter| presenter.runtime_snapshot().output)
        });
        let _ticker = stored(set_interval(Duration::from_millis(500), move || {
            if let Some(status) = *hdr_slot.lock().unwrap_or_else(|poison| poison.into_inner()) {
                hdr_line.set(nsh_erika_demo_common::output_line(&status));
            }
        }));
    }

    let toggle = {
        let player = player.clone();
        move || {
            if playing.get() {
                player.pause();
                playing.set(false);
            } else {
                player.play();
                playing.set(true);
            }
        }
    };
    let seek_back = {
        let player = player.clone();
        move || {
            let now = player.position();
            player.seek(now.saturating_sub(Duration::from_secs(10)));
        }
    };
    let seek_forward = {
        let player = player.clone();
        move || player.seek(player.position() + Duration::from_secs(10))
    };
    let toggle_mode = {
        let overlay = overlay;
        move || overlay.update(|overlay| *overlay = !*overlay)
    };
    let toggle_danmaku = {
        let player = player.clone();
        move || {
            danmaku_on.update(|enabled| *enabled = !*enabled);
            player.danmaku().set_enabled(danmaku_on.get());
        }
    };

    // 画面 + 弹幕层：盒子按视频宽高比摆（erika 把画面铺满窗口，不按比例就会拉伸；
    // Android 上 0 面积的 SurfaceView 根本不会创建 Surface）。
    let stage_size = signal(Size::<Points>::default());
    let video = nsh_erika::erika_video_for(player.clone()).flex_1();
    let overlay_player = player.clone();
    let stage: AnyElement = view()
        .flex_1()
        .items_center()
        .justify_center()
        .on_layout(move |bounds: &Bounds<Points>| stage_size.set(bounds.size))
        .child(
            view()
                .relative()
                .w(move || Length::from(Points(fit_video(aspect.get(), stage_size.get()).0)))
                .h(move || Length::from(Points(fit_video(aspect.get(), stage_size.get()).1)))
                .child(video)
                .child(when(overlay, move || {
                    nsh_erika::danmaku_overlay(overlay_player.clone())
                })),
        )
        .into_element();

    root.child(stage).child(
        bar()
            .child(tap(
                move || if playing.get() { "暂停" } else { "播放" }.to_string(),
                toggle,
            ))
            .child(tap(|| "-10s".to_string(), seek_back))
            .child(tap(|| "+10s".to_string(), seek_forward))
            .child(tap(
                move || {
                    if overlay.get() {
                        "弹幕：Canvas 独立层（点一下换引擎合成）"
                    } else {
                        "弹幕：引擎合成（点一下换 Canvas 独立层）"
                    }
                    .to_string()
                },
                toggle_mode,
            ))
            .child(tap(
                move || {
                    if danmaku_on.get() {
                        "弹幕 开"
                    } else {
                        "弹幕 关"
                    }
                    .to_string()
                },
                toggle_danmaku,
            ))
            .child(
                text(move || {
                    let total = duration
                        .get()
                        .map(|duration| clock(duration.as_secs_f64()))
                        .unwrap_or_else(|| "--:--".to_string());
                    format!("{} / {}", clock(position.get().as_secs_f64()), total)
                })
                .text_color(move || theme().muted_foreground),
            )
            .child(text(move || fps_line.get()).text_color(move || theme().muted_foreground))
            .child(text(move || hdr_line.get()).text_color(move || theme().muted_foreground)),
    )
}
