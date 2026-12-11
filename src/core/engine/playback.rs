//! `PlaybackCmd`:生命周期 + 传输(`open` / `stop` / `play` / `pause` / `seek`)。
//!
//! 这一族的每一条**都要 presenter 参与**才正确:暂停要 cork 音频设备、seek/stop 要
//! flush 音频环、open 要重建解码器并清视觉 —— 那些协调方法在 presenter 上是 private,
//! 所以这一族**没有一条**能直连 `erika::Player`(实测直连就会音画不同步)。

use std::time::Duration;

use actor_lite::ActorContext;
use erika::MediaRequest;
use erika::presenter::PresenterRuntime;

use super::ErikaEngine;
use crate::core::cmd::PlaybackCmd;
use crate::core::engine::video_info_of;
use crate::core::schedule::SLOWEST;

impl ErikaEngine {
    /// 生命周期 / 传输命令的总入口。
    pub(super) fn on_playback(&mut self, cmd: PlaybackCmd, ctx: &ActorContext<Self>) {
        match cmd {
            PlaybackCmd::Open(req) => self.open(req, ctx),
            PlaybackCmd::Stop => self.stop(ctx),
            PlaybackCmd::Play => self.play_or_pause(ctx, true),
            PlaybackCmd::Pause => self.play_or_pause(ctx, false),
            PlaybackCmd::Seek(pos) => self.seek(pos, ctx),
        }
        // 命令改变了内容起点 —— 立刻重画一帧是**必须**的（否则 seek 之后要等下一拍才见到新画面）。
        //
        // 但 vsync 驱动时**不要在这里渲**：那样会 off-grid 提交一次，紧接着下一个
        // vsync tick 的重锚又提交一次 —— seek 之后一格里两次提交，正是那段"乱"的来源。
        // 把媒体时间 deadline 作废即可：下一个 tick 会重锚并渲一帧（≤16.7ms 后，仍在格上）。
        #[cfg(target_os = "android")]
        if self.schedule.is_vsync_driven() {
            self.content_index = None;
        } else {
            self.refresh_frame(ctx);
        }
        #[cfg(not(target_os = "android"))]
        self.refresh_frame(ctx);
        self.schedule.frame_clamp();
    }

    fn open(&mut self, req: MediaRequest, ctx: &ActorContext<Self>) {
        // 这一次到底是"首次打开"还是"换片"？只有换片才清弹幕轨（见下面）。
        // 必须在 `presenter.open` 之前取：它一执行媒体就换了。
        let had_media = self.presenter.player().has_open_media();

        // 作废当前帧（`FrameSlot::clear` 会把代号 +1，控件据此知道"没有画面了"）。
        // 先让 UI 看到"打开中"，再去做阻塞的活。
        self.frames.clear();
        // 清控制面错误（换片了，上一次 open / seek 的失败已经没有意义）。
        // **不动 `video_unavailable`**：那是机器能力（驱动缺扩展 / GSK 接不了 dma-buf），
        // 换片不会让它变好；清了只会让它再失败一次。
        self.error = None;
        self.source_interval = None;
        self.publish(ctx);

        match self.presenter.open(req) {
            Ok(()) => {
                // **换片**自动清空弹幕轨（2026-11-07 拍板）：轨道只是一串 `pts → 文本`，
                // 和媒体不绑定 —— 换片不清就会串到新片上（旧片的弹幕飘在新画面上）。
                //
                // 但**首次打开不清**：那时还没有"旧片"，而在 `open` 之前挂弹幕是合法用法
                // （命令队列保序，先 `add_track` 再 `open` 是自然写法；库自己的 demo 就这么写）。
                // 清掉的话用户会看到"弹幕没了" —— 踩过一次。
                //
                // 另外 `clear_danmaku` 只清轨道/时间轴/计划，**不动全局偏移**
                // （那是"用户偏好"，换片之后照样该保留）；单轨偏移随轨道一起没了。
                // open 失败时也不清：旧片可能还在放，清了等于把它正在显示的弹幕删掉。
                if had_media {
                    self.presenter.clear_danmaku();
                }

                // 视频尺寸：`open` 是同步 probe，这时轨道已经有了。写给控件算内接矩形 ——
                // 漏了这一步 `export_size` 会退回整块画布（5 倍像素）。
                // （`publish` 里还有一层兜底：尺寸仍是"不知道"时会再查一次。）
                let info = video_info_of(&self.presenter);
                self.frames.set_video_size(info.size);
                self.source_interval = info.interval.or(
                    if info.has_video { None } else { Some(SLOWEST) }, // 纯音频：别按 60Hz 空跑
                );
                self.schedule.set_frame(self.frame_period());
            }
            Err(e) => {
                // 锁外阻塞
                self.fail(ctx, format!("open: {e}"));
            }
        }
        self.publish(ctx);
    }
    fn play_or_pause(&mut self, ctx: &ActorContext<Self>, playing: bool) {
        // 和 `stop()` 同一条口径：没媒体时什么都不做、不报错。
        if !self.presenter.player().has_open_media() {
            return;
        }
        let result = if playing {
            self.presenter.play()
        } else {
            self.presenter.pause()
        };
        match result {
            Ok(()) => {}
            // "目标状态已经满足了"不是错误：播放/暂停是幂等意图，而声明式的 prop 会把
            // 同一个意图重复送进来（挂载时补发、外部引擎晚到时再补发、app 自己也调过）。
            // 上游的 `play()` / `pause()` 只**返回**这个错误、不发 `Error` 事件，所以吞掉
            // 它是安全的。判据是"目标状态已经成立"，不是"from == to"：
            //   · play  已满足 = 状态本来就是 `Playing`
            //   · pause 已满足 = 状态本来就不是 `Playing`（例如已经 `Stopped`）
            Err(erika::PlayerError::InvalidStateTransition { from, .. })
                if (playing && from == erika::PlayerState::Playing)
                    || (!playing && from != erika::PlayerState::Playing) =>
            {
                log::debug!(
                    "erika: {} 的目标状态已经成立（当前 {from:?}），忽略重复意图",
                    if playing { "play" } else { "pause" }
                );
            }
            Err(e) => self.fail(
                ctx,
                format!("{}: {e}", if playing { "play" } else { "pause" }),
            ),
        }
    }
    /// 跳转。
    ///
    /// **没媒体时什么都不做、不报错** —— 和 `play_or_pause` / `stop` 同一条口径:
    /// 没有片源只是"还没有东西可做",不是失败。`status.error` 留给真正的失败
    /// (open 失败、解码 / 音频错误、出帧路径不可用);否则组件挂载时那条声明式意图
    /// 会把它覆盖成一句 "no media is open",真正的原因反而看不见了。
    fn seek(&mut self, position: Duration, ctx: &ActorContext<Self>) {
        if !self.presenter.player().has_open_media() {
            return;
        }
        // 在日志里留一条**显式标记**：看节拍/供给曲线时必须能把"seek 造成的
        // 一两秒恢复期"和"稳态卡顿"分开，否则两边混在一起永远说不清。
        log::info!(
            "erika.video: seek → {:.3}s（下方 1~2 秒的抖动属于 preroll，不是稳态问题）",
            position.as_secs_f64()
        );
        self.control(ctx, "seek", move |p| p.seek(position));
    }
    /// 停播。状态由 erika 自己维护:停完是 `PlayerState::Stopped`,而**媒体仍然开着**
    /// (`has_open_media()` 为 true、`duration` 还在、位置归 0)。
    fn stop(&mut self, ctx: &ActorContext<Self>) {
        // 没媒体时**什么都不做**：不投命令、不报错。
        // 命令队列保序，所以这里读到的是真实状态（Open 已经执行过），不是意图。
        if !self.presenter.player().has_open_media() {
            return;
        }
        // 画面作废（代号 +1 → 控件下一拍把纹理撤掉）；不这么做，"停止"之后
        // 屏幕上会一直停着最后一帧。
        self.frames.clear();
        self.control(ctx, "stop", PresenterRuntime::stop);
    }
}
