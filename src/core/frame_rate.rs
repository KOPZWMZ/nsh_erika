//! 输出帧率设置。
//!
//! 引擎按这个节奏决定"多久渲一帧"（`frame_tick`）。它和**源帧率**是两件事：
//! 24fps 的片子也可以按 30/60 输出（重复合成），60fps 的源也可以降到 30。
//!
//! 四个值覆盖常见用法：
//!
//! - [`FrameRate::Auto`]：跟源 —— 按解码器的实际出帧节奏估计，24fps 就 24；
//! - [`FrameRate::Fps30`] / [`FrameRate::Fps45`] / [`FrameRate::Fps60`]：固定目标节奏。
//!
//! ⚠️ 60Hz 屏上 **45fps 天生不匀**（60 : 45 = 4 : 3，每 4 拍出 3 帧 = 1/1/2 拍交替）。
//! 它不是"更平滑的 30"——要绝对匀的节奏，60Hz 屏只能选 60、30、20（整除）或 `Auto`。
//!
//! ⚠️ **合成模式下弹幕帧率 = 输出帧率**：要 60 弹幕就选 `Fps60`；`Auto` 会让弹幕
//! 跟视频源（24fps 的片子就是 24）。这是刻意的取舍，不是 bug —— 真正"视频 24 + 弹幕 60"
//! 需要独立弹幕层（M2），不是这个设置能表达的。

use std::fmt;
use std::str::FromStr;

/// 输出帧率目标。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FrameRate {
    /// 跟视频源：按解码器的实际出帧节奏（24fps 的片子就 24）。
    ///
    /// 还没测出来时先按 60Hz（`FASTEST`）跑，估计出来再收紧。
    #[default]
    Auto,
    /// 固定 30Hz。60Hz 宿主上正好每两拍一帧。
    Fps30,
    /// 固定 60Hz。宿主刷新率低于 60 时，实际会被 host tick 限制在刷新率。
    Fps60,
}

impl FrameRate {
    /// 固定帧率对应的赫兹数；`Auto` 返回 `None`。
    pub fn as_hz(self) -> Option<u32> {
        match self {
            Self::Auto => None,
            Self::Fps30 => Some(30),
            Self::Fps60 => Some(60),
        }
    }
}

impl fmt::Display for FrameRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Fps30 => f.write_str("30"),
            Self::Fps60 => f.write_str("60"),
        }
    }
}

impl FromStr for FrameRate {
    type Err = String;

    /// 接受 `auto` / `source` / `video`、`30` / `30fps`、`45` / `45fps`、`60` / `60fps`
    /// （大小写不敏感）。
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim().to_ascii_lowercase();
        match value.as_str() {
            "auto" | "source" | "video" => Ok(Self::Auto),
            "30" | "30fps" => Ok(Self::Fps30),
            "60" | "60fps" => Ok(Self::Fps60),
            other => Err(format!(
                "无效的输出帧率 `{other}`（可选 auto / 30 / 45 / 60）"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing_and_display_round_trip() {
        for (text, rate) in [
            ("auto", FrameRate::Auto),
            ("AUTO", FrameRate::Auto),
            ("source", FrameRate::Auto),
            ("30", FrameRate::Fps30),
            ("30fps", FrameRate::Fps30),
            ("60", FrameRate::Fps60),
            ("60fps", FrameRate::Fps60),
        ] {
            assert_eq!(text.parse::<FrameRate>().unwrap(), rate);
        }
        assert_eq!(
            FrameRate::Fps30.to_string().parse::<FrameRate>().unwrap(),
            FrameRate::Fps30
        );
    }

    #[test]
    fn invalid_values_are_errors() {
        assert!("90".parse::<FrameRate>().is_err());
        assert!("".parse::<FrameRate>().is_err());
    }

    #[test]
    fn default_is_auto_and_hz_matches() {
        assert_eq!(FrameRate::default(), FrameRate::Auto);
        assert_eq!(FrameRate::Auto.as_hz(), None);
        assert_eq!(FrameRate::Fps30.as_hz(), Some(30));
        assert_eq!(FrameRate::Fps60.as_hz(), Some(60));
    }
}
