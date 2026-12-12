//! 独立弹幕层的无头自检：解析 → session → layout → frame。
//!
//! ```sh
//! cargo run --example danmaku_core_probe
//! ```

use std::time::Duration;

fn main() -> Result<(), String> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/media/danmaku.json");
    let layer = nsh_erika::ErikaDanmakuSession::create()?;
    layer.set_viewport(1280, 720);
    layer.add_track(path, "probe");

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        let tracks = layer.state().tracks.len();
        let items = layer
            .frame_layout(Duration::from_secs(1))
            .map_or(0, |frame| frame.items.len());
        if tracks > 0 && items > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    println!(
        "tracks={} prepared={}",
        layer.state().tracks.len(),
        layer.frame_layout(Duration::from_secs(1)).is_some()
    );

    for time in [1_u64, 5, 10] {
        let Some(frame) = layer.frame_layout(Duration::from_secs(time)) else {
            eprintln!("t={time}s: 还没排好版");
            continue;
        };
        println!("t={time}s: {} 条可见", frame.items.len());
        for item in frame.items.iter().take(3) {
            println!(
                "  {:.1},{:.1} {:.1}px {:?} {:?}",
                item.x, item.y, item.font_size, item.mode, item.text
            );
        }
    }

    Ok(())
}
