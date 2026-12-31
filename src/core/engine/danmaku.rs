//! `DanmakuCmd`:弹幕开关 / 加轨 / 样式读改写 / 清空。
//!
//! 弹幕整块都住在 presenter 上,`erika::Player` 完全不知道
//! 它的存在 —— 所以这一族**没有"直连"这个选项**,只能走队列。
//!
//! 解析不用我们写:`DanmakuTimeline::parse_auto` 已经能吃 B 站 XML / JSON / JSONL,
//! 并且自带整份容错契约(缺正文跳过、非法字段回默认、id 顺序分配、u64 精确解析)。

use actor_lite::ActorContext;
use erika::danmaku::{DanmakuTimeline, DanmakuTrackSource};
use std::sync::Arc;

use super::ErikaEngine;
use crate::core::cmd::DanmakuCmd;
use crate::core::listener::ErikaEvent;

impl ErikaEngine {
    /// 弹幕命令的总入口。
    ///
    /// 要 `ctx`:上游这几个都是 `bool` 返回(找不到轨道 = false),失败要走 `fail`
    /// (状态 + 事件一起写),不是只记一笔。
    pub(super) fn on_danmaku(&mut self, cmd: DanmakuCmd, ctx: &ActorContext<Self>) {
        match cmd {
            DanmakuCmd::Enabled(on) => self.presenter.set_danmaku_enabled(on),
            DanmakuCmd::Composited(composited) => {
                // 上游只关"合成进帧里"，排版 / 规划 / 图集照旧跟随播放 —— 这正是宿主要的那一半。
                self.presenter.set_danmaku_composited(composited);
                self.danmaku_overlay = !composited;
                // 立刻对齐一次：切到独立层时别让第一帧空着，切回合成时把邮箱清掉。
                self.danmaku_last_prepared = None;
                self.publish_danmaku_state();
            }
            DanmakuCmd::AddTrack { uri, name } => self.add_danmaku_track_uri(uri, name, ctx),
            DanmakuCmd::AddTrackText { text, name } => {
                self.add_danmaku_track_text(text, name, ctx, DanmakuTrackSource::Json);
            }
            DanmakuCmd::UpdateConfig(f) => {
                // 读改写：UI 不用持有整份 config，也就不会把别的字段冲掉
                let mut config = self.presenter.danmaku_config().cloned().unwrap_or_default();
                f(&mut config);
                self.presenter.set_danmaku_config(config);
            }
            DanmakuCmd::Clear => self.presenter.clear_danmaku(),
            // 上游这几个都返回 `bool`(找不到轨道 = false)。命令是单向的,所以失败只能
            // 通过 `fail` 告诉 UI(状态 + 事件),比静默 no-op 好排查。
            DanmakuCmd::RemoveTrack(track_id) => {
                if !self.presenter.remove_danmaku_track(track_id) {
                    self.fail(ctx, format!("移除弹幕轨失败:没有 id = {track_id} 的轨道"));
                }
            }
            DanmakuCmd::TrackEnabled { track_id, enabled } => {
                if !self.presenter.set_danmaku_track_enabled(track_id, enabled) {
                    self.fail(ctx, format!("切换弹幕轨失败:没有 id = {track_id} 的轨道"));
                }
            }
            DanmakuCmd::TrackOffset {
                track_id,
                offset_micros,
            } => {
                if !self
                    .presenter
                    .set_danmaku_track_offset(track_id, offset_micros)
                {
                    self.fail(
                        ctx,
                        format!("设置弹幕轨偏移失败:没有 id = {track_id} 的轨道"),
                    );
                }
            }
            DanmakuCmd::GlobalOffset(offset_micros) => {
                self.presenter.set_danmaku_global_offset(offset_micros)
            }
        }
    }

    /// 解析弹幕源(本地路径**或 URL**)并加成一条命名轨。
    ///
    /// 用 `parse_auto`(按内容嗅探)而不是 `from_file`(按扩展名分派):URL 没有扩展名,
    /// 而 `read_uri_to_end` 对文件和 http 是同一套接口 —— 两条路必须行为一致。
    ///
    /// 解析在引擎线程上做,所以大文件(十万条 B 站 XML,几百毫秒)不会卡 UI。
    /// 独立弹幕层：把 erika 算好的这一帧布局发布给宿主（每个显示帧一次）。
    ///
    /// **布局是 `media_time` 的纯函数**（窗口内二分 + 算 x），所以这里不碰解码、不要求新的
    /// 视频帧：视频仍按 `content_due()` 出帧（Android 是内容帧率；Linux / Windows 是
    /// 16ms 上限），弹幕按显示帧走（宿主自己画）。
    /// 合成模式下没人读这格邮箱，直接返回 —— 不发就是零成本。
    /// 把 presenter 的窗口快照（以及正在烘图时的逐字形计划）交给宿主。
    ///
    /// **不发布"每帧的结果"**：窗口变了才换（`Arc` 指针比较），宿主自己用读到的
    /// `media_time` 查布局 —— 见 [`DanmakuSlot`](crate::core::source::DanmakuSlot)。
    pub(super) fn publish_danmaku_state(&mut self) {
        if !self.danmaku_overlay {
            self.danmaku.clear();
            self.danmaku_last_prepared = None;
            return;
        }

        // 窗口：换了才发布（约一秒一次），宿主每帧只做一次克隆。
        let window = self.presenter.danmaku_prepared();
        let changed = match (&window, &self.danmaku_last_prepared) {
            (Some((next, _)), Some((last, _))) => !Arc::ptr_eq(next, last),
            (None, None) => false,
            _ => true,
        };
        if changed {
            self.danmaku_last_prepared = window.clone();
            self.danmaku.publish_prepared(window.map(Arc::new));
        }
    }
    fn add_danmaku_track_uri(&mut self, uri: String, name: String, ctx: &ActorContext<Self>) {
        let text = erika::source::read_uri_to_end(&uri)
            .map_err(|error| format!("读取弹幕源失败: {error}"))
            .and_then(|bytes| {
                String::from_utf8(bytes).map_err(|error| format!("弹幕源不是 UTF-8: {error}"))
            })
            .map(|text| text.strip_prefix('\u{feff}').unwrap_or(&text).to_string());
        match text {
            Ok(text) => {
                let source = if uri.starts_with("http://") || uri.starts_with("https://") {
                    DanmakuTrackSource::Remote(uri.clone())
                } else {
                    DanmakuTrackSource::File(std::path::PathBuf::from(&uri))
                };
                self.add_danmaku_track_text(text, name, ctx, source);
            }
            Err(error) => {
                self.fail(ctx, error);
            }
        }
    }

    fn add_danmaku_track_text(
        &mut self,
        text: String,
        name: String,
        ctx: &ActorContext<Self>,
        source: DanmakuTrackSource,
    ) {
        let parsed =
            DanmakuTimeline::parse_auto(&text).map_err(|error| format!("弹幕解析失败: {error}"));
        match parsed {
            Ok(timeline) => {
                // id 是 add_danmaku_track 的返回值 —— 顺手把整项(`id` / `name` / `source` /
                // `item_count`)当事件发出去,UI 不用再去快照里 diff 认领。
                let track_id = self.presenter.add_danmaku_track(timeline, name, source, 0);
                if let Some(info) = self
                    .presenter
                    .danmaku_tracks()
                    .into_iter()
                    .find(|track| track.id == track_id)
                {
                    ctx.send_event(ErikaEvent::DanmakuTrackAdded(info));
                }
            }
            Err(error) => {
                self.fail(ctx, error);
            }
        }
    }
}
