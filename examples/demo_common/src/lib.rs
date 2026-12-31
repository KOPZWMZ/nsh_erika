//! 四个 `nsh_erika` 示例共用的东西：进程快照、控制条小控件、片源/弹幕地址、`cargo run` 入口。
//!
//! 这里**不放任何一页的业务** —— 每个 demo 自己只有 `App` 和一两块画面，想看某个功能直接去
//! 对应目录（见 `examples/README.md`）。`Snapshot` 只有生命周期 demo 用，放这里是因为它
//! 几十行、和 nsh 无关，抄四份没意义。
//!
//! `run_native` 是 `cargo run` 那条路径的入口（不经过 nsh 生成的宿主，所以原生控件要在这里
//! 自己注册）；`nsh run` 走各 demo `src/lib.rs` 里的 `#[native_components(...)]`。

use std::time::Duration;

use nsh_base::{button, theme};
use nsh_core::prelude::*;
use nsh_erika::simple::CanvasAspect;

/// 片源：`TEST_VIDEO`（环境变量）。空串 = 没有媒体。
pub fn test_video() -> String {
    std::env::var("TEST_VIDEO")
        .unwrap_or_else(|_| "http://192.168.110.22:8765/video.mkv".to_string())
}

/// 弹幕：`TEST_DANMAKU`，`off` = 不挂。
pub fn test_danmaku() -> String {
    std::env::var("TEST_DANMAKU")
        .unwrap_or_else(|_| "http://192.168.110.22:8765/danmaku.json".to_string())
}

/// 把 `aspect` 的矩形内接到容器里（宽 / 高，居中由父容器负责）。
///
/// 和 `nsh_erika` 内部那份 `fit_size` 是同一个公式：erika 把画面铺满窗口，
/// 所以窗口必须恰好是视频矩形。
pub fn fit_video(aspect: Option<f32>, size: Size<Points>) -> (f32, f32) {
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

/// 「画布比例」测试按钮的档位：自动（跟片源）→ 4:3 → 16:9 → 21:9 → 自动。
pub const CANVAS_ASPECTS: [CanvasAspect; 4] = [
    CanvasAspect::Source,
    CanvasAspect::Ratio4x3,
    CanvasAspect::Ratio16x9,
    CanvasAspect::Ratio21x9,
];

/// 档位的显示名：`自动` / `4:3` / `16:9` / `21:9`。
pub fn canvas_aspect_label(aspect: CanvasAspect) -> &'static str {
    match aspect {
        CanvasAspect::Source => "自动",
        CanvasAspect::Ratio4x3 => "4:3",
        CanvasAspect::Ratio16x9 => "16:9",
        CanvasAspect::Ratio21x9 => "21:9",
    }
}

/// 下一个档位（当前值不在表里就从「自动」的下一格开始）。
pub fn next_canvas_aspect(current: CanvasAspect) -> CanvasAspect {
    let index = CANVAS_ASPECTS
        .iter()
        .position(|candidate| *candidate == current)
        .unwrap_or(0);
    CANVAS_ASPECTS[(index + 1) % CANVAS_ASPECTS.len()]
}

/// 一次进程级快照：**全部**线程名的直方图 + RSS。
///
/// 为什么不再只数 `erika-engine`：那只是一个线程名，erika 底下的 mpv / libplacebo /
/// wgpu / Mesa 会起一堆 `disk$0` / `sh_opt0` / `gl0` / `gdrv0` 之类的**池子线程** ——
/// 引擎的 `erika-engine` 退了，这些池子不一定退。真实泄漏就长在这些名字上，
/// 所以要看全量，并且要能跟"刚启动时"的基线做差。
#[derive(Clone, PartialEq)]
pub struct Snapshot {
    pub threads: usize,
    pub rss_kb: u64,
    /// 打开的 fd 数：dma-buf / DRM prime 泄漏最直接的证据。
    pub fds: usize,
    /// 其中 dma-buf 与 /dev/dri 的个数（看是谁在漏）。
    pub fd_dmabuf: usize,
    pub fd_dri: usize,
    /// PSS 拆分（MiB）：匿名 / 文件 / 共享内存。匿名涨=堆，shmem 涨=GPU/dma-buf 类。
    pub pss_anon: f64,
    pub pss_file: f64,
    pub pss_shmem: f64,
    /// 线程名 → 个数（排好序，方便直接比）。
    pub names: Vec<(String, usize)>,
}

/// Windows：取一个线程的描述名（`GetThreadDescription`，Win10 1607+）。
///
/// 拿不到就返回 `<none>`：线程数照样算，只是名字归到 `<none>` 一栏。
#[cfg(target_os = "windows")]
pub fn thread_name(tid: u32) -> String {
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
    pub fn now() -> Self {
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
    pub fn now() -> Self {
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
    pub fn now() -> Self {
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

    pub fn rss_mib(&self) -> f64 {
        self.rss_kb as f64 / 1024.0
    }

    pub fn count(&self, name: &str) -> usize {
        self.names
            .iter()
            .find(|(each, _)| each == name)
            .map_or(0, |(_, count)| *count)
    }

    /// `erika-engine`：nsh_erika 自己起的那个引擎线程。0 = 引擎本体已回收。
    pub fn erika(&self) -> usize {
        self.count("erika-engine")
    }

    /// 相对基线**变多**的线程名，按增量降序。判断泄漏最直接的一行。
    pub fn grew_by(&self, base: &Snapshot) -> Vec<(String, usize)> {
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
    pub fn grew_line(&self, base: &Snapshot) -> String {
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
    pub fn line(&self) -> String {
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
pub fn bar() -> nsh_core::element::View {
    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_3()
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
pub fn tap(
    label: impl Fn() -> String + 'static,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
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
pub fn status_line(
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
pub fn clock(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// 后台线程周期跑 `probe`，把最近一次 `Some` 的结果放进共享槽（给 UI 读）。
///
/// 为什么必须放后台：逃生舱的 `call_with` 是**同步等引擎线程回执**（最多 200ms），
/// 而 `set_interval` 的回调跑在 UI 线程上 —— 那里正是独立弹幕层逐帧重录 canvas 的地方，
/// 在 UI 线程上等一回执就会让弹幕"每秒跳一下"。放后台线程后，UI 那边只做一次锁读。
///
/// 连续 3 次 `None`（引擎没了 / 查询一直超时）就停。
pub fn background_probe<T: Clone + Send + Sync + 'static>(
    every: std::time::Duration,
    mut probe: impl FnMut() -> Option<T> + Send + 'static,
) -> std::sync::Arc<std::sync::Mutex<Option<T>>> {
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let out = slot.clone();
    std::thread::spawn(move || {
        let mut misses = 0;
        loop {
            match probe() {
                Some(value) => {
                    *slot.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(value);
                    misses = 0;
                }
                None => {
                    misses += 1;
                    if misses >= 3 {
                        break;
                    }
                }
            }
            std::thread::sleep(every);
        }
    });
    out
}

/// 输出模式读数（HDR 探针）：erika 的协商结果（`OutputRuntimeStatus`）。
///
/// 上游类型，从 `ErikaPlayer::call_with` 的 `runtime_snapshot().output` 来
/// （用它的 demo 为此开了 `escape-hatch`）。探测结果没有公开读法，但它就体现在
/// 这里：屏不支持 / 不是 `SurfaceView` 时 `fallback_reason` 是
/// `display_hdr_unsupported` / `hybrid_composition_required`；升上了就是
/// `active_encoding = hdr10-pq`。
pub fn output_line(output: &nsh_erika::erika::renderer::output::OutputRuntimeStatus) -> String {
    format!(
        "输出：请求 {:?} · 实际 {} · 回落 {}（×{}）· headroom {:.2}",
        output.requested_mode,
        output.active_encoding.label(),
        output.fallback_reason.label(),
        output.fallback_count,
        output.active_headroom,
    )
}

/// 渲染速率探针：`frame_counters()` 单调递增，按秒差分出「上屏 / 解码 / 白渲」。
///
/// `prev` 传上一次的 `(presented, decoded, rendered, at)`；返回（这一秒的读数，新基线）。
/// 第一次调用（没有基线）只建基线、返回占位文本。
///
/// - `上屏`：宿主真的把新帧换到屏幕上的次数（`presented`）；
/// - `解码`：解码器交出新内容的次数（`decoded`）；
/// - `白渲`：引擎渲了但没上屏的帧（`rendered - presented`）。
pub fn frame_rate_line(
    counters: (u64, u64, u64),
    prev: Option<(u64, u64, u64, std::time::Instant)>,
    now: std::time::Instant,
) -> (String, (u64, u64, u64, std::time::Instant)) {
    let (presented_now, decoded_now, rendered_now) = counters;
    let next = (presented_now, decoded_now, rendered_now, now);
    let Some((prev_presented, prev_decoded, prev_rendered, at)) = prev else {
        return ("上屏 --/s · 解码 --/s · 白渲 --/s".to_string(), next);
    };
    let dt = now.duration_since(at).as_secs_f64().max(0.001);
    let presented = presented_now.saturating_sub(prev_presented) as f64 / dt;
    let decoded = decoded_now.saturating_sub(prev_decoded) as f64 / dt;
    let wasted = (rendered_now.saturating_sub(prev_rendered) as f64 / dt - presented).max(0.0);
    (
        format!("上屏 {presented:.1}/s · 解码 {decoded:.1}/s · 白渲 {wasted:.1}/s"),
        next,
    )
}

/// `cargo run` / 直接跑二进制时的入口：标题 + app id + 根组件。
///
/// 不经过 nsh 生成的宿主，所以原生控件要在这里注册（`nsh run` 走
/// `#[native_components(...)]` 那个入口，不用这一步）。
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub fn run_native<C>(title: &str, app_id: &str) -> impl std::process::Termination
where
    C: nsh_core::prelude::Component,
    C::Props: Default,
{
    #[cfg(target_os = "linux")]
    use nsh_platform_linux as platform;
    #[cfg(target_os = "macos")]
    use nsh_platform_macos as platform;
    #[cfg(target_os = "windows")]
    use nsh_platform_windows as platform;

    env_logger::init();
    let options = platform::AppOptions {
        title: title.to_owned(),
        app_id: app_id.to_owned(),
        size: std::env::var("NSH_ERIKA_WINDOW")
            .ok()
            .and_then(|value| {
                let (w, h) = value.split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?))
            })
            .unwrap_or((1280, 720)),
        ..Default::default()
    };
    nsh_erika::register(&options.components);
    platform::run_app(
        platform::AppSource::Rust(platform::Root::of::<C>()),
        options,
    )
}
