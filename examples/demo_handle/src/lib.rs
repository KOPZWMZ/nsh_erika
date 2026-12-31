//! **标准句柄控制**的 demo：`ErikaPlayer::new()` 建引擎，控制条直接调句柄的方法。
//!
//! - 控制：play / pause / seek / 音量 / 静音 / stop（全部立即返回，命令进队列）；
//! - 读回：`subscribe_progress`（10Hz 进度）+ `subscribe_events`（状态/错误/换轨）+
//!   `subscribe_status`（音量/静音/错误快照）；
//! - 每帧读数：`frame_counters()` 差分出 `上屏 / 解码 / 白渲` 三个速率。
//! - 全屏切换：「全屏」按钮把视频画面盒子切成铺满整个窗口（触发 SurfaceView 尺寸变化，
//!   用来测 Android 转屏 / 全屏时的出图面重建）。
//! - 画布比例：「比例」按钮在 自动 → 4:3 → 16:9 → 21:9 之间循环
//!   （`set_canvas_aspect`，字幕坐标空间会自动跟着切 `Output`/`Picture`）。
//!
//! 引擎所有权：`new()` 的句柄带票据 → `bind_player` 交给组件 → 组件挂载时认领，卸载即销毁。
//! 这一页**不挂弹幕**（弹幕见 `demo_danmaku`）。
//!
//! ```sh
//! TEST_VIDEO=/path/to/video.mkv nsh run
//! ```

use std::time::Duration;

use nsh_base::theme;
use nsh_core::element::desktop::window as app_window;
use nsh_core::prelude::*;
use nsh_erika::PlatformComponents;
use nsh_erika::{CanvasAspect, PlayerState, events::ErikaEvent};
use nsh_erika_demo_common::{
    Snapshot, bar, canvas_aspect_label, fit_video, next_canvas_aspect, status_line, tap, test_video,
};

/// The app's UI set (`nsh.json` `"rust"`).
#[native_module("demo_handle/native")]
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
    app_window().id("demo").content(|| handle_page())
}

/// 句柄控制的那一页：`ErikaPlayer::new()` 建引擎，控制条直接调它的方法。
#[component]
fn HandlePage() -> impl IntoElement {
    let src = test_video();
    let root = view().flex_col().flex_1().bg(move || theme().background);

    if src.is_empty() {
        return root
            .child(text("没有片源：设 TEST_VIDEO").flex_1())
            .child(bar());
    }

    // 句柄：**这一行就把引擎建好了**（同步），所以三条订阅可以立刻接 —— 不用等挂载。
    // 它带一张"所有权票据"：交给组件后，组件在挂载时认领，卸载即销毁。
    let player = match nsh_erika::ErikaPlayer::new() {
        Ok(player) => player,
        Err(error) => {
            eprintln!("[demo] 引擎起不来: {error}");
            return root.child(text("引擎起不来：看日志").flex_1()).child(bar());
        }
    };

    eprintln!("[demo] handle_page 挂载：{}", Snapshot::now().line());
    cleanup(move || eprintln!("[demo] handle_page 卸载：引擎应该开始销毁"));

    let initial = player.progress();
    let playing = signal(player.is_playing());
    let position = signal(initial.position);
    let duration = signal(initial.duration);
    let volume = signal(player.volume());
    let muted = signal(player.is_muted());
    let error = signal(player.last_error());
    // 「全屏」测试按钮：画面盒子从"按视频比例内接"切成"铺满舞台"，再点一次还原。
    let fullscreen = signal(false);
    // 「比例」测试按钮：画布比例（`None` = 跟片源）。盒子也按它算，这样 4:3 时导出帧正好铺满盒子。
    let canvas_aspect = signal(CanvasAspect::Source);

    // ① 进度：10Hz，位置 + 时长引擎已经算好
    let mut progress = player.subscribe_progress();
    spawn(async move {
        while let Some(p) = progress.next().await {
            position.set(p.position);
            duration.set(p.duration);
        }
    });

    // 视频宽高比：打开后 probe 完才有，`TracksChanged` 到了就更新。
    let aspect = signal(player.video_aspect());
    let aspect_player = player.clone();

    // ② 事件：只在"发生的那一刻"用（`StateChanged` 自带新状态，所以这条任务不用持句柄）
    let mut events = player.subscribe_events();
    spawn(async move {
        while let Some(event) = events.recv().await {
            match event {
                ErikaEvent::StateChanged(state) => {
                    playing.set(matches!(state, PlayerState::Playing));
                    println!("状态改变了: {state:?}");
                }
                ErikaEvent::Ended => {
                    playing.set(false);
                    println!("播完了");
                }
                ErikaEvent::Error(text) => {
                    error.set(Some(text.clone()));
                    println!("Erika 引擎出错了: {text}");
                }
                ErikaEvent::TracksChanged => {
                    // 打开后 probe 完才知道视频宽高比：拿到了就更新，画面按它摆。
                    aspect.set(aspect_player.video_aspect());
                    println!("轨道改变了");
                }
                ErikaEvent::TrackSelectionChanged(_) => println!("选择了轨道"),
                ErikaEvent::Buffering(buffering) => println!("缓冲状态: {buffering}"),
                ErikaEvent::Resync { missed } => println!("事件落后，丢了 {missed} 条"),
                _ => {}
            }
        }
    });

    // ③ presenter 侧的观测量（音量 / 静音 / 错误）
    let mut status = player.subscribe_status();
    spawn(async move {
        let mut last_layout = None;
        while let Some(snapshot) = status.next().await {
            volume.set(snapshot.volume);
            muted.set(snapshot.muted);
            error.set(snapshot.error);
            // 字幕坐标空间：设了画布比例会自动变 `Output`（能看见它确实跟着切）。
            if last_layout != Some(snapshot.subtitle.layout) {
                last_layout = Some(snapshot.subtitle.layout);
                println!("字幕坐标空间: {:?}", snapshot.subtitle.layout);
            }
        }
    });

    // 打开 + 起播（命令进队列，立刻返回）
    player.open(nsh_erika::MediaRequest::new(src.clone()));
    player.play();

    // 控制条：句柄 clone 只是引用计数 +1，动作直接调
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
    let stop = {
        let player = player.clone();
        move || {
            player.stop();
            playing.set(false);
        }
    };
    // 音量按 10% 一档：信号当"下一档"的基准，避免读引擎状态时的滞后。
    let quieter = {
        let player = player.clone();
        move || {
            let next = (volume.get() - 0.1).max(0.0);
            player.set_volume(next);
            volume.set(next);
        }
    };
    let louder = {
        let player = player.clone();
        move || {
            let next = (volume.get() + 0.1).min(1.0);
            player.set_volume(next);
            volume.set(next);
        }
    };
    let mute = {
        let player = player.clone();
        move || {
            let next = !muted.get();
            player.set_muted(next);
            muted.set(next);
        }
    };
    let toggle_fullscreen = move || fullscreen.update(|fullscreen| *fullscreen = !*fullscreen);
    let cycle_aspect = {
        let player = player.clone();
        move || {
            let next = next_canvas_aspect(canvas_aspect.get());
            player.set_canvas_aspect(next);
            canvas_aspect.set(next);
        }
    };
    // 帧率读数：**每秒**采一次 `frame_counters()`，看两个数。
    //
    // - `上屏`：宿主**真的把新帧换到屏幕上**的次数（`presented`，由控件的 tick / draw 上报）
    //   —— 这才是"用户实际看到多少帧"；
    // - `解码`：上游**解出**的新内容帧数（`decoded`）—— 24fps 的源就是 ≈24/s；
    // - `白渲`：引擎渲了但没上屏的帧数（`rendered - presented`）—— 帧被帧槽合并、
    //   或者宿主没接住。**持续 > 0 就是浪费**（伺服在推后相位，或合成预算不够）。
    //
    // 三个数一起看（引擎按内容出帧，所以理想就是 1:1）：
    //   `上屏 25 / 解码 25 / 白渲 0`  → 理想：每个内容帧恰好上屏一次
    //   `上屏 <解码`                  → 宿主没接住（tick 频率低于内容帧率 / 合成预算不够）
    //   `白渲` 持续涨                 → 引擎发得比宿主接得快（帧槽合并，算浪费）
    //
    // 计数器是**单调递增**的，没有"每秒清零"这种接口 —— 基线放在本地（`Cell`），
    // 所以这个读数只影响自己，不会干扰引擎。
    let fps_line = signal(String::from("上屏 --/s · 解码 --/s · 白渲 --/s"));
    let _fps_ticker = stored(set_interval(Duration::from_secs(1), {
        let player = player.clone();
        // (上一次的 presented, decoded, rendered, 采样时刻)
        let last = std::cell::Cell::new(None::<(u64, u64, u64, std::time::Instant)>);
        move || {
            let Some(counters) = player.frame_counters() else {
                fps_line.set("上屏 --/s · 解码 --/s · 白渲 --/s（会话已注销）".to_string());
                return;
            };
            let now = std::time::Instant::now();
            if let Some((prev_presented, prev_decoded, prev_rendered, at)) = last.get() {
                let dt = now.duration_since(at).as_secs_f64().max(0.001);
                let presented = counters.presented.saturating_sub(prev_presented) as f64 / dt;
                let decoded = counters.decoded.saturating_sub(prev_decoded) as f64 / dt;
                let wasted = (counters.rendered.saturating_sub(prev_rendered) as f64 / dt
                    - presented)
                    .max(0.0);
                fps_line.set(format!(
                    "上屏 {presented:.1}/s · 解码 {decoded:.1}/s · 白渲 {wasted:.1}/s"
                ));
                // 同一份读数也进日志（`NSH_ERIKA_FPS_LOG=1`），脚本可解析。
                if std::env::var_os("NSH_ERIKA_FPS_LOG").is_some() {
                    eprintln!("[demo] {}", fps_line.get());
                }
            }
            last.set(Some((
                counters.presented,
                counters.decoded,
                counters.rendered,
                now,
            )));
        }
    }));

    // 画面容器的尺寸（`on_layout` 给），配合视频宽高比算内接矩形。
    let stage_size = signal(Size::<Points>::default());

    // 页面自己 open + play + 挂弹幕：所以**不传 `src`**（组件不该再开一遍 —— 换片那条
    // 路径会清掉弹幕轨），也不写 `playing`（不干预）。画面只负责显示。
    let video = nsh_erika::erika_video_for(player.clone()).flex_1();
    // ⚠️ 视频**必须自己带尺寸**（按视频宽高比算出的内接矩形）。
    //
    // `stack()` 不做 flex 布局：把 `erika_video()` 直接放进去会得到 0×0，而 Android 上
    // **0 面积的 SurfaceView 根本不会创建 Surface** —— 表现就是控件建好了、3 秒后
    // watchdog 报"3 秒内没收到 Surface"，画面永远黑。
    // 所以叠层时先把视频包进一个铺满舞台的绝对定位容器，再按宽高比给内层定尺寸。
    // ⚠️ 叠层用**普通 `view()`**，不能用 `stack()`：
    // `stack()` 是 **原生导航栈**（`nsh_core::element::host::stack`），它的子元素是"页面"，
    // 只渲染栈顶那一个。把 `erika_video()` 和弹幕层一起塞进 `stack()`，等于让视频
    // 变成"非栈顶页面"→ 控件不挂载 → **Android 上永远不会创建 Surface** →
    // 引擎拿不到画布、不解码（读数"解码 0"），3 秒后 watchdog 报"3 秒内没收到 Surface"。
    //
    // 正确的叠法：`view()` 里视频走正常流，弹幕层自己 `absolute().inset_0()` 盖在上面。
    //
    // ⚠️ 叠层要放进**按视频宽高比算好尺寸的那个盒子**里，而不是放在舞台上：
    // 舞台含黑边（letterbox），放在舞台上弹幕会飘到黑边里，而且 `set_viewport` 会拿到
    // 整个舞台尺寸 → 排版按错的高度算。放进去以后 `inset_0` 正好等于视频矩形。
    let stage: AnyElement = view()
        .flex_1()
        .items_center()
        .justify_center()
        .on_layout(move |bounds: &Bounds<Points>| stage_size.set(bounds.size))
        .child(
            view()
                .relative()
                .w(move || {
                    let stage = stage_size.get();
                    let width = if fullscreen.get() {
                        stage.width.0
                    } else {
                        fit_video(canvas_aspect.get().ratio().or(aspect.get()), stage).0
                    };
                    Length::from(Points(width))
                })
                .h(move || {
                    let stage = stage_size.get();
                    let height = if fullscreen.get() {
                        stage.height.0
                    } else {
                        fit_video(canvas_aspect.get().ratio().or(aspect.get()), stage).1
                    };
                    Length::from(Points(height))
                })
                .child(video),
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
            .child(tap(|| "音量 -".to_string(), quieter))
            .child(tap(|| "音量 +".to_string(), louder))
            .child(tap(
                move || {
                    if muted.get() {
                        "取消静音"
                    } else {
                        "静音"
                    }
                    .to_string()
                },
                mute,
            ))
            .child(tap(|| "停止".to_string(), stop))
            .child(tap(
                move || {
                    if fullscreen.get() {
                        "退出全屏"
                    } else {
                        "全屏"
                    }
                    .to_string()
                },
                toggle_fullscreen,
            ))
            .child(tap(
                move || format!("比例: {}", canvas_aspect_label(canvas_aspect.get())),
                cycle_aspect,
            ))
            .child(
                text(move || {
                    status_line(
                        position.get(),
                        duration.get(),
                        volume.get(),
                        muted.get(),
                        error.get(),
                    )
                })
                .text_color(move || theme().muted_foreground),
            )
            .child(text(move || fps_line.get()).text_color(move || theme().muted_foreground)),
    )
}
