//! `SettingsCmd`:音量 / 倍速 / 音轨 / 字幕轨 / 画布比例 / 超分。
//!
//! 都不改变"在播/不在播",但都会动 presenter 或引擎的出帧状态:
//!
//! - **音量**住在 presenter 的 `audio_output` 上,`erika::Player` 根本没有 —— 而且
//!   `set_volume` 没有失败路径(`AudioOutputBackend::set_volume` 返回 `()`);
//! - **倍速**要让音频环做 time-stretch(变速不变调),直连 `Player` 只会让画面变快;
//! - **换轨**要先 quiesce 再 flush 音频环,否则旧音轨的 PCM 还会响几百毫秒。

use actor_lite::ActorContext;

use erika::core::SubtitleLayout;

use super::ErikaEngine;
use crate::core::cmd::SettingsCmd;
use crate::core::source::CanvasAspect;

impl ErikaEngine {
    /// 参数类命令的总入口。
    ///
    /// 要 `ctx`:换轨 / 变速都可能失败,而失败要走 `fail`(状态 + 事件一起写),
    /// 不是只记一笔。
    pub(super) fn on_settings(&mut self, cmd: SettingsCmd, ctx: &ActorContext<Self>) {
        match cmd {
            SettingsCmd::Rate(rate) => {
                self.control(ctx, "set_rate", move |p| p.set_playback_rate(rate))
            }
            // set_volume / set_muted 都没有失败路径（`AudioOutputBackend::set_volume` 返回 ()）
            SettingsCmd::Volume(v) => self.presenter.set_volume(v),
            SettingsCmd::Muted(on) => self.presenter.set_muted(on),
            SettingsCmd::AudioTrack(id) => {
                self.control(ctx, "select_audio_track", move |p| p.select_audio_track(id))
            }
            SettingsCmd::SubtitleTrack(id) => {
                self.control(ctx, "select_subtitle_track", move |p| {
                    p.select_subtitle_track(id)
                })
            }
            SettingsCmd::CanvasAspect(aspect) => {
                // 画布比例和字幕坐标空间是**一个旋钮**：设了比例（有黑边）字幕就
                // 按整块输出画布排（`Output`），回到 `Source`（跟片源、无黑边）恢复 `Picture`。
                // 之后仍可调 `ErikaSubtitle::set_layout` 手动覆盖。
                //
                // 只有 Linux / Windows 有导出几何（控件按比例算 `export_size`）；**Android
                // 没有**（画布就是元素盒子），所以那边这个开关只剩字幕坐标空间这一步。
                #[cfg(not(target_os = "android"))]
                {
                    self.canvas.set_aspect(aspect);
                    // 暂停时也要重出一帧：先清内容序号让下一拍出一帧（把新尺寸带回控件），
                    // 控件按新比例算出的 `CanvasSize` 再让 `export_changed()` 补一帧。
                    self.content_index = None;
                }
                let layout = canvas_layout(aspect);
                self.control(ctx, "set_subtitle_layout", move |p| {
                    p.set_subtitle_layout(layout)
                });
            }
            // 超分：上游 `set_luma_upscaler` 没有失败路径（不支持的请求由渲染器回退并计数）。
            SettingsCmd::Upscaler(mode) => self.presenter.set_luma_upscaler(mode),
        }
    }
}

/// 画布比例 → 默认的字幕坐标空间：固定比例（有黑边）就用整块输出画布，跟片源则跟视频矩形。
fn canvas_layout(aspect: CanvasAspect) -> SubtitleLayout {
    if aspect == CanvasAspect::Source {
        SubtitleLayout::Picture
    } else {
        SubtitleLayout::Output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canvas_aspect_drives_the_default_subtitle_layout() {
        assert_eq!(
            canvas_layout(CanvasAspect::Ratio4x3),
            SubtitleLayout::Output
        );
        assert_eq!(canvas_layout(CanvasAspect::Source), SubtitleLayout::Picture);
    }
}
