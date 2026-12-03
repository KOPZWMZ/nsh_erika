//! **对照组**：用 NSH **内置的** `video` 元素放同一个片子。
//!
//! 这条路径和 `erika.video` 没有任何共同代码：
//!
//! ```text
//! 内置 video（这里）: GtkMediaFile → GStreamer 解码 → GdkPaintable → GSK 采样上屏
//! erika.video      : erika(wgpu/Vulkan) → 线性 dma-buf → GdkDmabufTexture → GSK 采样上屏
//! ```
//!
//! 所以它回答一个关键问题：**卡顿是 erika 的传输链造成的，还是这台机器的
//! GTK/GSK/合成器本身就做不到 60fps？**
//!
//! 跑法：
//!
//! ```sh
//! NSH_DEMO_VIDEO=/path/to/video.mkv cargo run --release --example native_video
//! NSH_DEMO_VIDEO=/path/to/video.mkv NSH_DEMO_CONTROLS=1 cargo run --release --example native_video
//! ```
//!
//! 只想看"这台机器 GTK 能不能稳定出 60 帧"时，配上 GTK 自己的逐帧日志：
//!
//! ```sh
//! NSH_DEMO_VIDEO=/path/to/video.mkv GDK_DEBUG=frames \
//!   cargo run --release --example native_video 2>&1 | grep -i "frame" | tail -40
//! ```
//!
//! 判读：
//!
//! | 现象 | 结论 |
//! |---|---|
//! | 内置 video 顺滑、erika 卡 | 问题在 erika 的出帧链（值得继续改） |
//! | **内置 video 也一样规律地卡** | 问题在环境（GPU 负载 / 合成器 / 刷新率），改 erika 没用 |
//! | 内置 video 完全不动/黑屏 | 先装 `gstreamer1.0-plugins-good/bad`（GTK 的媒体支持要它） |

use nsh_core::element::desktop::window as app_window;
use nsh_core::prelude::*;

/// 片源：`NSH_DEMO_VIDEO`，缺省走仓库里的示例片。
fn source() -> String {
    let path = std::env::var("TEST_VIDEO").unwrap_or_else(|_| "../../media/tiny.mkv".to_owned());
    // `video` 收的是 URL / `asset:` URI；本地路径包成 `file://`。
    if path.contains("://") || path.starts_with("asset:") {
        path
    } else {
        let absolute = std::path::Path::new(&path);
        let absolute = std::fs::canonicalize(absolute).unwrap_or_else(|_| absolute.to_path_buf());
        format!("file://{}", absolute.display())
    }
}

/// 整窗就是一个视频，不带任何 NSH 控件（和 `erika.video` 的裸画面条件一致）。
#[component]
pub fn App() -> impl IntoElement {
    let url = source();
    let controls = std::env::var("NSH_DEMO_CONTROLS").is_ok_and(|value| value != "0");
    let label = url.clone();
    eprintln!("[native_video] 片源 = {label}（controls={controls}）");

    app_window().id("native-video").content(move || {
        view()
            .flex_1()
            .flex_col()
            .child(video(url.clone()).controls(controls).flex_1())
    })
}

#[cfg(target_os = "linux")]
fn main() -> impl std::process::Termination {
    use nsh_platform_linux as platform;
    let options = platform::AppOptions {
        title: "native video (对照组)".to_owned(),
        app_id: "dev.nsherika.native_video".to_owned(),
        size: (1672, 1996),
        ..Default::default()
    };
    platform::run_app(
        platform::AppSource::Rust(platform::Root::of::<App>()),
        options,
    )
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("这个对照 demo 只用于 Linux/GTK 后端");
}
