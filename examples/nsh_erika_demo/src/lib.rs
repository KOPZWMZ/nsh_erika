//! The app's Rust UI: its root component, which `nsh run`, `nsh package`
//! and `cargo run` mount.
//!
//! 这是 `nsh-erika` 的示例应用，同时是**手动验收台**。它有三个页面，分别验证一件事：
//!
//! | 页面 | 建引擎的是 | 有控制条吗 | 验证什么 |
//! |---|---|---|---|
//! | ① 生命周期 | `ErikaPlayer::new()`（页面建） | ❌ 只有「返回」 | **进出页面 = 建/销引擎**（首页有线程数读数） |
//! | ② 外部句柄 | 同上 | ✅ 句柄方法 | 全能力控制：播放/seek/音量/静音/停止 + 进度与事件订阅 + **渲染/解码帧率读数** |
//! | ③ 内部自建 | `erika_video().src(uri)`（组件建） | ✅ 只走 props | 纯声明式：`playing` / `volume` / `muted` / `rate` 控制 + `on_progress` / `on_ended` 读回 + `command` 做 seek |
//!
//! 三个页面都是**独立组件**，所以「进入 = 建实例」「返回 = 实例销毁」。引擎的生死：
//!
//! - ①② 的引擎由页面 `ErikaPlayer::new()` 建，句柄里带一张**所有权票据**；组件挂载时
//!   `adopt()` 认领它，从此关机权归组件 —— 返回即停、摘表、画面解绑。
//! - ③ 的引擎由组件自己建，守卫直接放在组件 owner 里。
//!
//! 片源从环境变量读，方便不改代码就换文件：
//!
//! ```sh
//! TEST_VIDEO=/path/to/video.mkv TEST_DANMAKU=/path/to/danmaku.json nsh run
//! TEST_DANMAKU=off TEST_VIDEO=/path/to/video.mkv nsh run   # 不挂弹幕
//! ```
//!
//! 出帧速率**没有设置**：引擎按"片源的内容帧间隔"出帧（媒体时间 ÷ 格子 的整数商），
//! 宿主只负责每显示帧敲一次门。② 的控制条上有 `上屏/解码/白渲` 三个读数观察这个过程。
//!
//! 弹幕三条路，**默认走引擎驱动的独立层（overlay）**，要对照就换 `NSH_ERIKA_DANMAKU_MODE`：
//!
//! ```sh
//! # ① 默认（overlay）：布局/窗口/图集都在 presenter 里，宿主只用 NSH Canvas 画
//! #    （控制仍然走 player.danmaku()，没有第二份弹幕状态）
//! TEST_VIDEO=... TEST_DANMAKU=... cargo run --release
//!
//! # ② 引擎合成：presenter 把弹幕画进视频帧（弹幕速率 = 内容速率）
//! NSH_ERIKA_DANMAKU_MODE=engine TEST_VIDEO=... TEST_DANMAKU=... cargo run --release
//!
//! # ③ 旧的独立层（自己的布局 worker + PNG 烘焙），留作 A/B
//! NSH_ERIKA_DANMAKU_MODE=canvas TEST_VIDEO=... TEST_DANMAKU=... cargo run --release
//! ```
//!
//! ③ 的观测开关：`NSH_ERIKA_DANMAKU_PROBE=1`（每秒一行 `frames/redraws/max_items`）、
//! `NSH_ERIKA_DANMAKU_TEXT=fill`（不画描边，Linux 上便宜一个量级，用来分离描边成本）。

use std::time::Duration;

use nsh_base::{button, nav_page, nav_stack, theme};
use nsh_core::element::desktop::window as app_window;
use nsh_core::prelude::*;
use nsh_erika::simple::{CommandRequest, VideoCommand};
use nsh_erika::{PlatformComponents, PlayerState, events::ErikaEvent};

/// The app's UI set (`nsh.json` `"rust"`): what a TSX entry may import from
/// `nsh_erika_demo/native`.
#[native_module("nsh_erika_demo/native")]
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
/// 当前在哪个页面。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    /// ① 只验证创建/销毁：没有控制条。
    Lifecycle,
    /// ② 外部句柄 + 控制条。
    External,
    /// ③ 组件自建引擎 + props 控制。
    Internal,
}

/// 三个页面共用的跳转状态。`Signal` 是 `Copy`，整包塞进 context。
#[derive(Clone, Copy)]
struct Pages {
    page: Signal<Page>,
    /// 进过几次播放页 —— 用来确认"反复进出"真的发生了。
    visits: Signal<u32>,
    /// 线程/RSS 的基线：第一次进首页时抓一次，之后一直跟它比。
    /// 放这里是因为它必须活得比页面长（进页面时首页会卸载）。
    base: Stored<Option<Snapshot>>,
}

impl Pages {
    fn enter(self, page: Page) {
        self.visits.update(|n| *n += 1);
        self.page.set(page);
    }
    fn back(self) {
        self.page.set(Page::Home);
    }
}

/// 应用根：**只决定"在哪个页面"，不持有任何引擎**。
///
/// 每个页面放在 [`when`] 的一个分支里，所以它随条件建/销：返回首页 = 实例销毁 =
/// 它建的东西（引擎、订阅任务、元素闭包）一起释放。
#[component]
pub fn App() -> impl IntoElement {
    let pages = Pages {
        page: signal(Page::External), // TEMP: 本地 FPS 测试用，测完改回 Home
        visits: signal(0),
        base: stored(None),
    };
    provide_context(pages);

    let on = move |page: Page| computed(move || pages.page.get() == page);

    // 0.7 的 window model v2：**宿主自己不显窗口**（`MainWindowOptions::visible_at_launch`
    // 恒为 false，见 nsh-core `desktop/window.rs`），窗口由应用在树里声明 ——
    // 树里的**第一个** window 继承启动默认值（nsh.json `"window"` / `AppOptions` 的
    // 标题与尺寸），所以它是 `id("main")` 的主窗口。没有它 = 一个窗口都不开 = "打不开"。
    app_window().id("demo").content(move || {
        view()
            .flex_col()
            .flex_1()
            .bg(move || theme().background)
            .child(when(on(Page::Lifecycle), || lifecycle_page()))
            .child(when(on(Page::External), || external_page()))
            .child(when(on(Page::Internal), || internal_page()))
            .child(when(on(Page::Home), || home_page()))
    })
}

/// 首页：三个入口 + 生命周期读数。
#[component]
pub fn HomePage() -> impl IntoElement {
    let pages = use_context::<Pages>().expect("App 应该 provide 了 Pages");

    // 进程级快照：**全部线程**（不只是 erika-engine）+ RSS，每 300ms 采一次。
    // `set_interval` 返回的 `Spawned` 一被 drop 就会取消任务，而组件体**返回即结束** ——
    // 所以必须把它存进 owner（`stored`），不能只用 `let _ = …`。
    let snap = signal(Snapshot::now());
    if pages.base.get().is_none() {
        pages.base.replace(Some(Snapshot::now())); // 基线：还没进过任何播放页时的那一份
    }
    let _ticker = stored(set_interval(Duration::from_millis(300), move || {
        snap.set(Snapshot::now())
    }));

    view()
        .flex_col()
        .flex_1()
        .items_center()
        .justify_center()
        .gap_4()
        .px(px(24.0))
        .child(text("nsh-erika 示例").text_color(move || theme().foreground))
        .child(tap(
            || "① 生命周期：进入即建、返回即销（无控制条）".to_string(),
            {
                let pages = pages;
                move || pages.enter(Page::Lifecycle)
            },
        ))
        .child(tap(
            || "② 外部句柄 + 控制条（ErikaPlayer::new + slot 控制）".to_string(),
            {
                let pages = pages;
                move || pages.enter(Page::External)
            },
        ))
        .child(tap(
            || "③ 组件自建引擎 + props 控制（纯声明式）".to_string(),
            {
                let pages = pages;
                move || pages.enter(Page::Internal)
            },
        ))
        .child(
            text(move || {
                let now = snap.get();
                let base = pages.base.get().unwrap_or_else(Snapshot::now);
                format!(
                    "线程 {}（基线 {}，{:+}）· RSS {:.1} MiB（{:+.1}）· erika-engine {}",
                    now.threads,
                    base.threads,
                    now.threads as i64 - base.threads as i64,
                    now.rss_mib(),
                    now.rss_mib() - base.rss_mib(),
                    now.erika()
                )
            })
            .text_color(move || theme().foreground),
        )
        // 泄漏指纹：**名字级**的增量。erika-engine 归零但这里还在涨，就是底层池没退。
        .child(
            text(move || {
                let now = snap.get();
                let base = pages.base.get().unwrap_or_else(Snapshot::now);
                let grew = now.grew_by(&base);
                if grew.is_empty() {
                    "没有线程在累积（和基线一致）".to_string()
                } else {
                    format!(
                        "累积：{}",
                        grew
                            .iter()
                            .take(8)
                            .map(|(name, count)| format!("{name} +{count}"))
                            .collect::<Vec<_>>()
                            .join(" · ")
                    )
                }
            })
            .text_color(move || theme().muted_foreground),
        )
        .child(tap(
            || "重新取基线 =".to_string(),
            {
                let pages = pages;
                move || {
                    pages.base.replace(Some(Snapshot::now()));
                }
            },
        ))
        .child(
            text(move || format!("进入次数：{}", pages.visits.get()))
                .text_color(move || theme().muted_foreground),
        )
        .child(
            text("反复进出：erika-engine 应回到 0，且「累积」那行应该一直是空的。一个活着的引擎约 20~40 个线程。")
                .text_color(move || theme().muted_foreground),
        )
}

/// ① 只验证创建/销毁：**没有任何控制方法**，进去出画面，返回就销毁。
#[component]
pub fn LifecyclePage() -> impl IntoElement {
    let pages = use_context::<Pages>().expect("App 应该 provide 了 Pages");
    let src = test_video();
    let root = view().flex_col().flex_1().bg(move || theme().background);
    let back = {
        let pages = pages;
        move || pages.back()
    };

    let player = match nsh_erika::ErikaPlayer::new() {
        Ok(player) => player,
        Err(error) => {
            eprintln!("[demo] 引擎起不来: {error}");
            return root
                .child(text("引擎起不来：看日志").flex_1())
                .child(bar().child(tap(|| "← 返回".to_string(), back)));
        }
    };
    {
        let now = Snapshot::now();
        let base = pages.base.get().unwrap_or_else(Snapshot::now);
        eprintln!(
            "[demo] LifecyclePage 挂载：{}  累积相对基线：{}",
            now.line(),
            now.grew_line(&base)
        );
    }
    cleanup(move || eprintln!("[demo] LifecyclePage 卸载：引擎应该开始销毁"));

    // 句柄交给组件即完成使命（组件在挂载时认领票据）；这一页不调任何控制方法。
    // `playing(true)` 是**固定值**：等于"初始配置"—— 不写它组件不会替你做决定（不自动播）。
    root.child(
        nsh_erika::erika_video()
            .src(src)
            .playing(true)
            .bind_player(player)
            .flex_1(),
    )
    .child(
        bar()
            .child(tap(|| "← 返回（销毁引擎）".to_string(), back))
            .child(
                text("这一页没有控制条：只看画面，返回即销毁")
                    .text_color(move || theme().muted_foreground),
            ),
    )
}

/// 对照实验：只在视频上叠一个 60fps 的纯 Canvas 动画（无文字、无弹幕）。
///
/// ```sh
/// NSH_ERIKA_OVERLAY_PROBE=1 TEST_DANMAKU=off TEST_VIDEO=... cargo run --release
/// ```
fn overlay_probe() -> impl IntoElement {
    let tick = signal(0_u64);
    let size = signal(Size::<Points>::default());

    spawn(async move {
        // 固定 60Hz：和弹幕层同一条呈现路径，只是内容退化成矩形。
        let interval = Duration::from_nanos(16_666_667);
        let mut last: Option<std::time::Instant> = None;
        loop {
            next_frame().await;
            let now = std::time::Instant::now();
            if last.is_some_and(|last| now.duration_since(last) < interval) {
                continue;
            }
            last = Some(now);
            tick.update(|n| *n += 1);
        }
    });

    canvas(move || {
        let n = tick.get();
        let Size { width, height } = size.get();
        let w = width.0.max(1.0);
        let h = height.0.max(1.0);
        let x = (n as f32 * 8.0) % w;
        let y = h * 0.2;
        Painter::new()
            .fill_color(nsh_core::color::hsla(0.0, 0.8, 0.5, 0.65))
            .fill_rect(px(x), px(y), px(120.0), px(48.0))
    })
    .absolute()
    .inset_0()
    .pointer_events(PointerEvents::None)
    .on_layout(move |bounds: &Bounds<Points>| size.set(bounds.size))
}

/// ② 外部句柄 + 控制条：句柄在页面里建，控制条直接调它的方法。
#[component]
pub fn ExternalPage() -> impl IntoElement {
    let pages = use_context::<Pages>().expect("App 应该 provide 了 Pages");
    let src = test_video();
    let danmaku_uri = test_danmaku();
    let overlay_probe_enabled = std::env::var("NSH_ERIKA_OVERLAY_PROBE")
        .is_ok_and(|value| !value.is_empty() && value != "0");
    // Linux 的 wgpu 呈现实验：`NSH_ERIKA_DANMAKU_RENDERER=wgpu`。
    let wgpu_danmaku = std::env::var("NSH_ERIKA_DANMAKU_RENDERER")
        .is_ok_and(|value| value.eq_ignore_ascii_case("wgpu"));
    if wgpu_danmaku {
        eprintln!("[demo] 弹幕呈现 = wgpu_view");
    }
    // 临时诊断：把视频舞台包进 koplay 那套 nav_stack/nav_page（Screen + backdrop），
    // 用来复现"同样的片源/窗口，demo 60 顺、koplay 60 跳"的宿主层差异。
    //   NSH_ERIKA_NAV_PROBE=1      → nav_stack + 1 页
    //   NSH_ERIKA_NAV_PROBE=multi  → nav_stack + 3 个空页 + 播放页（模拟 koplay 的多页面栈）
    let nav_probe = std::env::var("NSH_ERIKA_NAV_PROBE").ok();
    let nav_probe_enabled = nav_probe
        .as_deref()
        .is_some_and(|value| !value.is_empty() && value != "0");
    let nav_probe_multi = nav_probe
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("multi"));
    if nav_probe_enabled {
        eprintln!(
            "[demo] nav probe = {}（Screen/backdrop）",
            if nav_probe_multi {
                "nav_stack + 3 pages"
            } else {
                "nav_stack + 1 page"
            }
        );
    }
    // 弹幕三条路，对照用：
    // - **默认（canvas）**：独立布局 worker + 兄弟 NSH Canvas —— 独立弹幕层，60Hz 自己画；
    // - 不设 / `overlay`（**默认**）：引擎驱动的独立层 —— 布局由 presenter 算、宿主只用
    //   NSH Canvas 画（没有第二份弹幕状态，阴影/描边跟着引擎配置走）；
    // - `canvas`：旧的独立层（自己的布局 worker + PNG 烘焙），留作 A/B；
    // - `engine`：presenter 把弹幕合成进视频帧（弹幕速率 = 内容速率）。
    //
    // ⚠️ Android 上**没有环境变量**（app 由 zygote 拉起），所以那边这条开关只能用
    // 系统属性 / 应用内设置；默认值就是为了让电视上不用设任何东西也走这条新路。
    let danmaku_mode = std::env::var("NSH_ERIKA_DANMAKU_MODE").unwrap_or_default();
    let engine_overlay = danmaku_mode.is_empty() || danmaku_mode.eq_ignore_ascii_case("overlay");
    let canvas_danmaku = danmaku_mode.eq_ignore_ascii_case("canvas");
    eprintln!(
        "[demo] 弹幕模式 = {}",
        if engine_overlay {
            "overlay（引擎布局 + canvas 绘制，默认）"
        } else if canvas_danmaku {
            "canvas（旧独立层，A/B 用）"
        } else {
            "engine（presenter 合成）"
        }
    );
    let root = view().flex_col().flex_1().bg(move || theme().background);
    let back = {
        let pages = pages;
        move || pages.back()
    };

    if src.is_empty() {
        return root
            .child(text("没有片源：设 TEST_VIDEO").flex_1())
            .child(bar().child(tap(|| "← 返回".to_string(), back)));
    }

    // 句柄：**这一行就把引擎建好了**（同步），所以三条订阅可以立刻接 —— 不用等挂载。
    // 它带一张"所有权票据"：交给组件后，组件在挂载时认领，卸载即销毁。
    let player = match nsh_erika::ErikaPlayer::new() {
        Ok(player) => player,
        Err(error) => {
            eprintln!("[demo] 引擎起不来: {error}");
            return root
                .child(text("引擎起不来：看日志").flex_1())
                .child(bar().child(tap(|| "← 返回".to_string(), back)));
        }
    };

    eprintln!("[demo] ExternalPage 挂载：{}", Snapshot::now().line());
    cleanup(move || eprintln!("[demo] ExternalPage 卸载：引擎应该开始销毁"));

    let initial = player.progress();
    let playing = signal(player.is_playing());
    let position = signal(initial.position);
    let duration = signal(initial.duration);
    let volume = signal(player.volume());
    let muted = signal(player.is_muted());
    let error = signal(player.last_error());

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
        while let Some(snapshot) = status.next().await {
            volume.set(snapshot.volume);
            muted.set(snapshot.muted);
            error.set(snapshot.error);
        }
    });

    // 给 canvas 模式建独立布局 worker；engine 模式不建，直接用 presenter 的轨。
    // 对照实验只画 Canvas 矩形，不需要弹幕 worker。
    let canvas_layer = if overlay_probe_enabled || !canvas_danmaku {
        None
    } else {
        match nsh_erika::ErikaDanmakuSession::create() {
            Ok(layer) => Some(layer),
            Err(error) => {
                eprintln!("[demo] 独立弹幕层起不来，退回 presenter 合成: {error}");
                None
            }
        }
    };

    // 打开 + 起播（命令进队列，立刻返回）
    player.open(nsh_erika::MediaRequest::new(src.clone()));
    player.play();
    if !overlay_probe_enabled && danmaku_uri != "off" && !danmaku_uri.is_empty() {
        if let Some(layer) = &canvas_layer {
            // 旧独立层接管弹幕：关掉 presenter 的合成，否则会画两遍。
            player.danmaku().set_enabled(false);
            layer.add_track(danmaku_uri, "弹幕");
        } else {
            // 引擎侧（合成模式或 overlay 模式都一样）：弹幕只有一个真相源。
            // overlay 模式下 `danmaku_overlay` 自己会 `set_composited(false)`。
            player.danmaku().add_track(danmaku_uri, "弹幕");
        }
    }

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
                // TEMP-PROBE（2026-12-12）：同一份读数也进日志，A/B 脚本可解析。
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
    let stage: AnyElement = if overlay_probe_enabled {
        view()
            .flex_1()
            .items_center()
            .justify_center()
            .on_layout(move |bounds: &Bounds<Points>| stage_size.set(bounds.size))
            .child(
                view()
                    .w(move || Length::from(Points(fit_video(aspect.get(), stage_size.get()).0)))
                    .h(move || Length::from(Points(fit_video(aspect.get(), stage_size.get()).1)))
                    .child(video)
                    .child(overlay_probe()), // 自己 absolute().inset_0()
            )
            .into_element()
    } else if engine_overlay {
        view()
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
                    .child(nsh_erika::danmaku_overlay(player.clone())),
            )
            .into_element()
    } else if let Some(layer) = canvas_layer {
        let layer_element: AnyElement = if wgpu_danmaku {
            #[cfg(target_os = "linux")]
            {
                view()
                    .absolute()
                    .left_0()
                    .top_0()
                    .w(move || Length::from(Points(fit_video(aspect.get(), stage_size.get()).0)))
                    .h(move || Length::from(Points(fit_video(aspect.get(), stage_size.get()).1)))
                    .child(nsh_erika::danmaku_gpu_layer(player.clone(), layer))
                    .into_element()
            }
            #[cfg(not(target_os = "linux"))]
            {
                nsh_erika::danmaku_layer(player.clone(), layer).into_element()
            }
        } else {
            nsh_erika::danmaku_layer(player.clone(), layer).into_element()
        };
        view()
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
                    .child(layer_element),
            )
            .into_element()
    } else {
        view()
            .flex_1()
            .items_center()
            .justify_center()
            .on_layout(move |bounds: &Bounds<Points>| stage_size.set(bounds.size))
            .child(
                view()
                    .w(move || Length::from(Points(fit_video(aspect.get(), stage_size.get()).0)))
                    .h(move || Length::from(Points(fit_video(aspect.get(), stage_size.get()).1)))
                    .child(video),
            )
            .into_element()
    };
    // 复现 koplay：视频在 Screen 里（nav_stack/nav_page），而不是直接挂 window content。
    let stage = if nav_probe_enabled {
        let stack = nav_stack().flex_1();
        let stack = if nav_probe_multi {
            stack
                .child(
                    nav_page()
                        .key("probe-home")
                        .child(view().flex_1().bg(move || theme().background)),
                )
                .child(
                    nav_page()
                        .key("probe-browse")
                        .child(view().flex_1().bg(move || theme().background)),
                )
                .child(
                    nav_page()
                        .key("probe-detail")
                        .child(view().flex_1().bg(move || theme().background)),
                )
        } else {
            stack
        };
        stack
            .child(nav_page().key("probe-play").child(stage))
            .into_element()
    } else {
        stage.into_element()
    };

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
            .child(tap(|| "← 返回（销毁引擎）".to_string(), back))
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

/// ③ 组件自建引擎：**没有句柄**，控制全走 props。
#[component]
pub fn InternalPage() -> impl IntoElement {
    let pages = use_context::<Pages>().expect("App 应该 provide 了 Pages");
    let src = test_video();

    let back = {
        let pages = pages;
        move || pages.back()
    };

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
                .child(tap(|| "← 返回（销毁引擎）".to_string(), back))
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
                ),
        )
}

/// 片源：`TEST_VIDEO`，默认仓库里的 `media/tiny.mkv`。
fn test_video() -> String {
    std::env::var("TEST_VIDEO")
        .unwrap_or_else(|_| "http://192.168.110.22:8765/video.mkv".to_string())
}

/// 弹幕：`TEST_DANMAKU`，`off` = 不挂。
/// 把 `aspect` 的矩形内接到容器里（宽 / 高，居中由父容器负责）。
///
/// 和 `nsh_erika` 内部那份 `fit_size` 是同一个公式：erika 把画面铺满窗口，
/// 所以窗口必须恰好是视频矩形。
fn fit_video(aspect: Option<f32>, size: Size<Points>) -> (f32, f32) {
    let (width, height) = (size.width.0, size.height.0);
    match aspect {
        Some(aspect) if aspect.is_finite() && aspect > 0.0 && width > 0.0 && height > 0.0 => {
            if width / height > aspect {
                (height * aspect, height)
            } else {
                (width, width / aspect)
            }
        }
        _ => (width, height),
    }
}

fn test_danmaku() -> String {
    std::env::var("TEST_DANMAKU")
        .unwrap_or_else(|_| "http://192.168.110.22:8765/danmaku.json".to_string())
}

/// 一次进程级快照：**全部**线程名的直方图 + RSS。
///
/// 为什么不再只数 `erika-engine`：那只是一个线程名，erika 底下的 mpv / libplacebo /
/// wgpu / Mesa 会起一堆 `disk$0` / `sh_opt0` / `gl0` / `gdrv0` 之类的**池子线程** ——
/// 引擎的 `erika-engine` 退了，这些池子不一定退。真实泄漏就长在这些名字上，
/// 所以要看全量，并且要能跟"刚启动时"的基线做差。
#[derive(Clone, PartialEq)]
struct Snapshot {
    threads: usize,
    rss_kb: u64,
    /// 打开的 fd 数：dma-buf / DRM prime 泄漏最直接的证据。
    fds: usize,
    /// 其中 dma-buf 与 /dev/dri 的个数（看是谁在漏）。
    fd_dmabuf: usize,
    fd_dri: usize,
    /// PSS 拆分（MiB）：匿名 / 文件 / 共享内存。匿名涨=堆，shmem 涨=GPU/dma-buf 类。
    pss_anon: f64,
    pss_file: f64,
    pss_shmem: f64,
    /// 线程名 → 个数（排好序，方便直接比）。
    names: Vec<(String, usize)>,
}

/// Windows：取一个线程的描述名（`GetThreadDescription`，Win10 1607+）。
///
/// 拿不到就返回 `<none>`：线程数照样算，只是名字归到 `<none>` 一栏。
#[cfg(target_os = "windows")]
fn thread_name(tid: u32) -> String {
    use windows::Win32::Foundation::{CloseHandle, HLOCAL, LocalFree};
    use windows::Win32::System::Threading::{
        GetThreadDescription, OpenThread, THREAD_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let Ok(handle) = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, tid) else {
            return "<none>".to_owned();
        };
        let name = match GetThreadDescription(handle) {
            Ok(description) => {
                let text = description
                    .to_string()
                    .unwrap_or_else(|_| "<none>".to_owned());
                // 描述字符串是 LocalAlloc 出来的，必须还回去。
                let _ = LocalFree(Some(HLOCAL(description.0 as *mut core::ffi::c_void)));
                text
            }
            Err(_) => "<none>".to_owned(),
        };
        let _ = CloseHandle(handle);
        name
    }
}

impl Snapshot {
    /// Linux **和 Android**：两边都是 Linux 内核，`/proc/self` 都能读（App 读自己的
    /// `/proc` 是允许的）。Rust 里 `target_os = "linux"` 对 Android **不成立**，所以这里
    /// 两个都得列上。
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn now() -> Self {
        let mut names: std::collections::BTreeMap<String, usize> = Default::default();
        let mut threads = 0;
        if let Ok(entries) = std::fs::read_dir("/proc/self/task") {
            for entry in entries.flatten() {
                let name = std::fs::read_to_string(entry.path().join("comm"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                *names.entry(name).or_insert(0) += 1;
                threads += 1;
            }
        }
        let rss_kb = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|line| line.starts_with("VmRSS:"))
                    .and_then(|line| line.split_whitespace().nth(1).map(str::to_string))
            })
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let mut fds = 0;
        let mut fd_dmabuf = 0;
        let mut fd_dri = 0;
        if let Ok(entries) = std::fs::read_dir("/proc/self/fd") {
            for entry in entries.flatten() {
                let Ok(target) = std::fs::read_link(entry.path()) else {
                    continue;
                };
                let target = target.to_string_lossy();
                fds += 1;
                // Android 的图形设备不叫 /dev/dri：kgsl（高通）、mali、dma_heap 都可能出现。
                if target.contains("dma-buf")
                    || target.contains("dmabuf")
                    || target.contains("dma_heap")
                {
                    fd_dmabuf += 1;
                } else if target.contains("/dev/dri")
                    || target.contains("/dev/kgsl")
                    || target.contains("/dev/mali")
                    || target.contains("/dev/kgsl-3d0")
                {
                    fd_dri += 1;
                }
            }
        }
        let (mut pss_anon, mut pss_file, mut pss_shmem) = (0.0, 0.0, 0.0);
        if let Ok(rollup) = std::fs::read_to_string("/proc/self/smaps_rollup") {
            for line in rollup.lines() {
                let kb = || {
                    line.split_whitespace()
                        .nth(1)
                        .and_then(|v| v.parse::<f64>().ok())
                        .map(|kb| kb / 1024.0)
                        .unwrap_or(0.0)
                };
                if line.starts_with("Pss_Anon:") {
                    pss_anon = kb();
                } else if line.starts_with("Pss_File:") {
                    pss_file = kb();
                } else if line.starts_with("Pss_Shmem:") {
                    pss_shmem = kb();
                }
            }
        }
        Self {
            threads,
            rss_kb,
            fds,
            fd_dmabuf,
            fd_dri,
            pss_anon,
            pss_file,
            pss_shmem,
            names: names.into_iter().collect(),
        }
    }

    /// Windows：没有 `/proc`，用 Win32 的等价物（见下面 `now` 的那份实现）。
    ///
    /// | 指标 | Linux/Android | Windows |
    /// |---|---|---|
    /// | 线程数 + 名字 | `/proc/self/task/*/comm` | ToolHelp 快照 + `GetThreadDescription` |
    /// | RSS | `VmRSS` | `GetProcessMemoryInfo().WorkingSetSize` |
    /// | fd 数 | `/proc/self/fd` | `GetProcessHandleCount`（句柄数） |
    /// | dma-buf / GPU fd | fd 的 link target | **无等价**：恒为 0，只能看句柄总数趋势 |
    /// | PSS 拆分 | `smaps_rollup` | **无等价**：恒为 0 |
    ///
    /// ⚠️ 这份实现**没有在 Windows 上编译验证过**（开发机只编 Linux/Android）。
    #[cfg(target_os = "windows")]
    fn now() -> Self {
        use std::collections::BTreeMap;

        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::{
                GetCurrentProcess, GetCurrentProcessId, GetProcessHandleCount,
                GetThreadDescription, OpenThread, THREAD_QUERY_LIMITED_INFORMATION,
            },
        };

        let mut names: BTreeMap<String, usize> = Default::default();
        let mut threads = 0;
        let pid = unsafe { GetCurrentProcessId() };
        // 线程：一遍 ToolHelp 快照，按 owner pid 过滤；名字走 GetThreadDescription（Win10 1607+）。
        match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) } {
            Ok(snapshot) => {
                let mut entry = THREADENTRY32 {
                    dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
                    ..Default::default()
                };
                if unsafe { Thread32First(snapshot, &mut entry) }.is_ok() {
                    loop {
                        if entry.th32OwnerProcessID == pid {
                            threads += 1;
                            let name = thread_name(entry.th32ThreadID);
                            *names.entry(name).or_insert(0) += 1;
                        }
                        if unsafe { Thread32Next(snapshot, &mut entry) }.is_err() {
                            break;
                        }
                    }
                }
                let _ = unsafe { CloseHandle(snapshot) };
            }
            Err(_) => {}
        }

        // 内存：工作集字节数 / 1024 = KiB，和 Linux 那边的 `VmRSS` 同量级。
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        let rss_kb = if unsafe {
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut counters,
                std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            )
        }
        .is_ok()
        {
            counters.WorkingSetSize as u64 / 1024
        } else {
            0
        };

        // 句柄数：Windows 上的"fd 数"。GPU/驱动泄漏会体现在这里（分不出对象类型）。
        let mut handles = 0u32;
        let fds = if unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut handles) }.is_ok() {
            handles as usize
        } else {
            0
        };

        Self {
            threads,
            rss_kb,
            fds,
            // 这两项在 Windows 上没有等价物：**0 不代表没有泄漏**。
            fd_dmabuf: 0,
            fd_dri: 0,
            pss_anon: 0.0,
            pss_file: 0.0,
            pss_shmem: 0.0,
            names: names.into_iter().collect(),
        }
    }

    /// 其它平台（macOS 等）还没有等价实现：返回 0，界面上显示 0
    /// —— **不代表没有泄漏**。
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "windows")))]
    fn now() -> Self {
        Self {
            threads: 0,
            rss_kb: 0,
            fds: 0,
            fd_dmabuf: 0,
            fd_dri: 0,
            pss_anon: 0.0,
            pss_file: 0.0,
            pss_shmem: 0.0,
            names: Vec::new(),
        }
    }

    fn rss_mib(&self) -> f64 {
        self.rss_kb as f64 / 1024.0
    }

    fn count(&self, name: &str) -> usize {
        self.names
            .iter()
            .find(|(each, _)| each == name)
            .map_or(0, |(_, count)| *count)
    }

    /// `erika-engine`：nsh_erika 自己起的那个引擎线程。0 = 引擎本体已回收。
    fn erika(&self) -> usize {
        self.count("erika-engine")
    }

    /// 相对基线**变多**的线程名，按增量降序。判断泄漏最直接的一行。
    fn grew_by(&self, base: &Snapshot) -> Vec<(String, usize)> {
        let mut grew: Vec<(String, usize)> = self
            .names
            .iter()
            .map(|(name, count)| (name.clone(), count.saturating_sub(base.count(name))))
            .filter(|(_, delta)| *delta > 0)
            .collect();
        grew.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        grew
    }

    /// 相对基线的线程名增量，一行（终端日志用）。
    fn grew_line(&self, base: &Snapshot) -> String {
        let grew = self.grew_by(base);
        if grew.is_empty() {
            "（无）".to_string()
        } else {
            grew.iter()
                .map(|(name, count)| format!("{name}+{count}"))
                .collect::<Vec<_>>()
                .join(" ")
        }
    }

    /// 一行摘要：终端日志用。
    fn line(&self) -> String {
        format!(
            "线程 {} · RSS {:.1} MiB · PSS a/{:.1} f/{:.1} s/{:.1} · fd {} (dma-buf {} / dri {}) · erika-engine {}",
            self.threads,
            self.rss_mib(),
            self.pss_anon,
            self.pss_file,
            self.pss_shmem,
            self.fds,
            self.fd_dmabuf,
            self.fd_dri,
            self.erika()
        )
    }
}

/// 控制条的外壳（一行按钮 + 状态行）。
fn bar() -> nsh_core::element::View {
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_4()
        .px(px(12.0))
        .py(px(8.0))
        .bg(move || theme().card)
}

/// 控制条上的一个按钮（示例用的最小样式：不做 `ui` 层，只取主题里的两三个 token）。
///
/// **电视上必须一眼看出"选中了哪个"**，所以：
///
/// - 常驻 2px 边框**占位**，颜色和底色相同（平时看不见）—— 焦点环出现时布局不跳动；
/// - `focus` / `hover` 都把边框换成 `theme().ring` 并提亮底色，遥控器（指针式）和
///   键盘/焦点两条路都能看到同一个高亮；
/// - 不用 `outline` 之类的"往外画"的环：外层 `overflow: hidden` 会把它裁掉。
fn tap(label: impl Fn() -> String + 'static, on_press: impl Fn() + 'static) -> impl IntoElement {
    button()
        .px(px(12.0))
        .py(px(6.0))
        .rounded(move || theme().radius)
        .border_2()
        .border_color(move || theme().secondary)
        .bg(move || theme().secondary)
        .hover(|style| {
            style
                .bg(move || theme().accent)
                .border_color(move || theme().ring)
        })
        .focus(|style| {
            style
                .bg(move || theme().accent)
                .border_color(move || theme().ring)
        })
        .active(|style| style.bg(move || theme().accent))
        .on_press(on_press)
        .child(text(label).text_color(move || theme().secondary_foreground))
}

/// 状态行：`1:23 / 4:56 · 音量 80%`，出错时把 `status.error` 接在后面。
fn status_line(
    position: Duration,
    duration: Option<Duration>,
    volume: f32,
    muted: bool,
    error: Option<String>,
) -> String {
    // 时间显示只到秒，两个字段都来自同一次进度采样（不会出现 position > duration）。
    let position = position.as_secs_f64();
    let duration = duration.map_or(0.0, |d| d.as_secs_f64());
    let time = if duration > 0.0 {
        format!("{} / {}", clock(position), clock(duration))
    } else {
        clock(position)
    };
    let volume = if muted {
        "静音".to_string()
    } else {
        format!("音量 {:.0}%", volume * 100.0)
    };
    match error {
        Some(error) => format!("{time} · {volume} · ⚠ {error}"),
        None => format!("{time} · {volume}"),
    }
}

/// 秒 → `m:ss`（超过一小时补 `h:mm:ss`）。
fn clock(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}
