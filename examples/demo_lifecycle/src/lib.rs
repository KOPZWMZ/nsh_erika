//! 生命周期 / 线程 / 内存探针：**进出播放页 = 建引擎 / 销引擎**。
//!
//! 只有两块：首页（进程级线程 / RSS / fd 快照，跟基线做差）+ 一块**没有控制条**的画面。
//! 反复进出看：`erika-engine` 是否回到 0、有没有线程名在累积、RSS 是否回落。
//!
//! ```sh
//! TEST_VIDEO=/path/to/video.mkv nsh run
//! ```
//!
//! 引擎由页面 `ErikaPlayer::new()` 建（句柄里带所有权票据）→ 组件挂载时 `adopt()` 认领 →
//! 返回即停、摘表、画面解绑。别的 demo 测控制，这个只测生死。

use std::time::Duration;

use nsh_base::theme;
use nsh_core::element::desktop::window as app_window;
use nsh_core::prelude::*;
use nsh_erika::PlatformComponents;
use nsh_erika::erika::renderer::output::OutputRuntimeStatus;
use nsh_erika_demo_common::{Snapshot, bar, tap, test_video};

/// The app's UI set (`nsh.json` `"rust"`): what a TSX entry may import from
/// `demo_lifecycle/native`.
#[native_module("demo_lifecycle/native")]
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
    /// 只验证创建/销毁：没有控制条。
    Lifecycle,
}

/// 两个页面共用的跳转状态。`Signal` 是 `Copy`，整包塞进 context。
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
        page: signal(Page::Home),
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
            .child(when(on(Page::Home), || home_page()))
    })
}

/// 首页：进入按钮 + 生命周期读数。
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
        .child(text("nsh-erika 示例 · 生命周期 / 内存").text_color(move || theme().foreground))
        .child(tap(
            || "进入播放页（进入即建、返回即销 · 无控制条）".to_string(),
            {
                let pages = pages;
                move || pages.enter(Page::Lifecycle)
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

/// 只验证创建/销毁：**没有任何控制方法**，进去出画面，返回就销毁。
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

    // erika 的**输出协商结果**（HDR）：请求什么模式、实际跑成什么、回落原因。
    // 探测结果（`SurfaceOutputCapabilities`）没有公开读法，但它就体现在这里 ——
    // 屏不支持 / 不是 `SurfaceView` 时 `fallback_reason` 是 `display_hdr_unsupported` /
    // `hybrid_composition_required`；升上了就是 `active_encoding = hdr10-pq`。
    //
    // 走逃生舱的 `call_with`（`runtime_snapshot()` 只在 presenter 上）——**这个 demo 临时
    // 开 `escape-hatch` 就是为了这一行**；1Hz，够看清状态变化。
    let output = signal(String::from("输出：还没取到"));
    {
        let player = player.clone();
        let _ticker = stored(set_interval(Duration::from_millis(1000), move || {
            if let Some(status) = player.call_with(|presenter| presenter.runtime_snapshot().output)
            {
                output.set(output_line(&status));
            }
        }));
    }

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
            .child(text(move || output.get()).text_color(move || theme().muted_foreground))
            .child(
                text("这一页没有控制条：只看画面，返回即销毁")
                    .text_color(move || theme().muted_foreground),
            ),
    )
}

/// 一行输出模式读数：erika 的协商结果（`OutputRuntimeStatus`）。
fn output_line(output: &OutputRuntimeStatus) -> String {
    format!(
        "输出：请求 {:?} · 实际 {} · 回落 {}（×{}）· headroom {:.2}",
        output.requested_mode,
        output.active_encoding.label(),
        output.fallback_reason.label(),
        output.fallback_count,
        output.active_headroom,
    )
}
