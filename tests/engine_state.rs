//! 纯状态机测试：**不需要任何素材，也不需要音频设备或显卡**。
//!
//! 从 `examples/lifecycle.rs` 的 ① ② 拆出来。这两个步骤只关心
//! "句柄在没东西可播时的行为"，和具体片源无关 —— 所以它们最容易自动化，
//! 也最适合作为 CI 的第一道网。
//!
//! 运行：
//! ```bash
//! cargo test --test state
//! ```

use nsh_erika::PlayerState;
use nsh_erika::upscaler::LumaUpscalerMode;
use std::sync::Mutex;
use std::time::Duration;
mod common;
use common::*;
/// 每个用例都会建一个 `ErikaPlayer`（内部会起引擎线程、建渲染资源）。
/// 并行跑会互相抢资源、日志也会串在一起，所以这里**串行化**。
static LOCK: Mutex<()> = Mutex::new(());

#[test]
fn upscaler_capabilities_are_queryable_and_setting_is_quiet() {
    let s = session(&LOCK);

    // 能力是渲染器 / GPU 的事，没有媒体也能问；回执走引擎线程（最多等 200ms）。
    let caps = s.player.supported_upscalers().expect("引擎线程应该有回执");
    assert!(
        caps.modes.iter().all(|d| d.mode != LumaUpscalerMode::Off),
        "`modes` 是能选的内置模式（`Off` 由默认值表达），不该含它: {:?}",
        caps.modes
    );
    assert!(
        caps.modes
            .iter()
            .all(|d| !d.id.is_empty() && !d.name.is_empty()),
        "每个模式都要有可存的 id 和给人看的名字: {:?}",
        caps.modes
    );

    // 设置没有失败路径：不支持的请求由渲染器自己回退（不写 `status.error`）。
    let mode = caps.modes.first().map_or(LumaUpscalerMode::Off, |d| d.mode);
    s.player.set_upscaler(mode);
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        s.player.last_error().is_none(),
        "set_upscaler 不该写 error: {:?}",
        s.player.last_error()
    );
    assert_eq!(s.player.state(), PlayerState::Idle, "改超分不该动播放状态");
    s.player.set_upscaler(LumaUpscalerMode::Off);
}

#[test]
fn new_player_starts_idle() {
    let s = session(&LOCK);

    assert_eq!(s.player.state(), PlayerState::Idle);
    assert!(!s.player.has_media(), "刚开始不该有媒体");
    assert!(!s.player.is_playing(), "刚开始不该在播");
    assert!(s.player.duration().is_none(), "没媒体时不该有总时长");
}

#[test]
fn play_without_media_is_a_no_op() {
    let s = session(&LOCK);

    // 没有媒体就播 —— 这正是"用户手滑点了播放"的场景，
    // 而且声明式的 `paused` prop 本来就会在 `open()` **之前**到达。
    // 所以口径是：**不 panic、不报错、什么都不做**（和 `stop()` / `seek` 一致）；
    // 0.2.0 之前这里会写一条 error，等于把正常时序当成错误报给用户。
    s.player.play();
    std::thread::sleep(Duration::from_millis(100));

    assert!(
        s.player.last_error().is_none(),
        "无媒体 play 不该报错（它只是还没东西可播）: {:?}",
        s.player.last_error()
    );
    assert_eq!(s.player.state(), PlayerState::Idle, "状态不该被弄乱");
    assert!(!s.player.is_playing());
    assert!(!s.player.has_media());
}

#[test]
fn seek_stop_pause_without_media_are_noops() {
    let s = session(&LOCK);

    // 这一族在"没有媒体"时都必须是安全的 no-op —— 它们都可能被 UI 在任意时刻触发
    // （组件挂载时的声明式意图、组件卸载、快捷键）。
    //
    // **而且不许写 error**：没有片源只是"还没有东西可做"，不是失败。
    // `status.error` 只留给真正的失败（open 失败、解码 / 音频错误、出帧路径不可用）——
    // 曾经 `seek` 这一条漏了 guard，会把 "no media is open" 写进 status，
    // 挂载期的声明式意图一覆盖，真正的原因就看不见了。
    s.player.seek(Duration::from_secs(5));
    s.player.stop();
    s.player.pause();
    s.player.set_playing(true); // 目标值版 toggle:两个方向都不该凭空变出媒体
    s.player.set_playing(false);

    // 给引擎线程一点时间处理这些命令，确认它没有把状态搞乱。
    std::thread::sleep(Duration::from_millis(200));

    assert!(!s.player.is_playing(), "没有媒体时不该进到 playing 状态");
    assert!(!s.player.has_media(), "这些操作不该凭空变出媒体");
    assert_eq!(s.player.state(), PlayerState::Idle, "状态不该被弄乱");
    assert!(
        s.player.last_error().is_none(),
        "无媒体的命令不该写 error: {:?}",
        s.player.last_error()
    );
}
