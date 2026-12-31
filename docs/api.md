# API 用法

库对外的全部东西就三块：**一个句柄**（`ErikaPlayer`）、**一块画面**（`erika_video()`）、
**两个附加句柄**（弹幕 / 字幕）。**原生控件**的 prop 表只有 `source`（帧源号）；
控制面有两条路：句柄方法（全能力），或者画面元素自己的 props（`src` / `playing` /
`volume` / `muted` / `rate`，引擎由组件建、也由组件销毁）。

出帧是**宿主敲 vsync、引擎定节奏**：宿主每显示帧发一次 `DisplayTick`，引擎的 `content_due()`
决定这一拍能不能渲 —— **Linux / Windows 走 16ms 上限（≈62.5Hz，合成弹幕需要）**，
**Android 只按内容帧序号**（视频跟片源帧率，弹幕走独立层按显示帧画）。宿主只负责把最新
一帧取走画上去。

谁负责关机只有一条规则：**引擎归组件**。组件创建或认领引擎，卸载即销毁 ——
页面拿到的句柄只有"使用权"（见「生命周期与线程」）。

```rust
use nsh_core::prelude::*;

let player = nsh_erika::ErikaPlayer::new()?;   // ① 建引擎（设备 + 音频，没有媒体）
player.open(nsh_erika::MediaRequest::new(uri)); // ② 打开片源（这才会起解码线程）
player.play();                                  // ③ 播

view()
    .flex_col()
    .flex_1()
    .child(nsh_erika::erika_video().bind_player(player.clone()).flex_1())  // ④ 画面（组件接管引擎）
    .child(/* 你自己的控制条，直接调 player */)
```

---

## 路径：从哪儿 import

根上只留"每个 app 都要手写"的几个名字，其余按**屏幕上的关注点**分模块（内部的 `core::`
永远私有，模块只是出口）。

**简化模式（只用 props）的全部出口在 `simple` 一个模块里**，根上的名字是给句柄 / 注册用的。

| 你要的东西 | 路径 |
|---|---|
| **简化模式的入口**（画面 / props） | `nsh_erika::{erika_video, ErikaVideo, ErikaVideoProps}` |
| **简化模式的数据结构**（`src` 载荷 / 命令 / 事件） | `nsh_erika::simple::*`（`MediaSource`、`CommandRequest`、`VideoCommand`、`VideoEvent`、`VideoState`、`VideoProgress`、`VideoFrames`、`VideoTrack`、`VideoDanmakuTrack` …） |
| 播放器句柄 / 注册 / 控件名 / **画面（句柄路线）** | `nsh_erika::{ErikaPlayer, erika_video_for, register, COMPONENT_NAME, PlatformComponents}` |
| 打开媒体的请求、播放状态 | `nsh_erika::{MediaRequest, PlayerState}`（高频，特意留在根上） |
| 画布比例（枚举：跟片源 / 4:3 / 16:9 / 21:9） | `nsh_erika::CanvasAspect`（`simple` 里也有一份，给 `VideoCommand` 用） |
| 超分：模式枚举 + 能力查询 | `nsh_erika::upscaler::*`（`LumaUpscalerMode` / `UpscalerCapabilities` / `UpscalerDescriptor` / `UpscalerFamily`；`LumaUpscalerMode` 在 `simple` 里也有一份） |
| 弹幕：句柄 + 快照 + 五组样式 | `nsh_erika::danmaku::*` |
| 字幕：句柄 + 快照 + 外观 / 版面 / 延迟 | `nsh_erika::subtitle::*` |
| 轨道：列表 / 选择 / 外挂字幕 | `nsh_erika::tracks::*` |
| 状态快照 `ErikaStatus` / `ErikaProgress` / `FrameCounters` | `nsh_erika::state::*` |
| **句柄侧**事件 `ErikaEvent` + 三个 Listener | `nsh_erika::events::*` |
| 会话 / 帧（只有自写控件才用） | `nsh_erika::video::{ViewSource, FrameImage, CanvasSize}` ← **需要 `escape-hatch` feature** |
| **其它一切上游类型** | `nsh_erika::erika::…`（全量兜底） |

⚠️ 上游类型**只从 `nsh_erika::erika` 拿**，别在 `Cargo.toml` 里再直接依赖 liberika：
git rev 对不齐就是两个 crate、两套类型，报错会变成 `expected erika::X, found erika::X`。

---

## 逃生舱（`escape-hatch` feature）

有一小批 API 是**给你绕开封装**用的，默认**不导出** —— 它们出现在 rustdoc 首页，会让新用户
以为"正常用法需要它们"。要用就开 feature：

```toml
# 应用自己的 Cargo.toml
nsh-erika = { path = "…", features = ["escape-hatch"] }
```

现在它解锁：

| 打开后多出什么 | 用来干什么 |
|---|---|
| `ErikaSession`（**根**上） | 自己建引擎、自己负责关机：`ErikaSession::create()` → `session.player()` 借一个**无票**句柄。集成测试 / 无头脚本 / 出帧自检用它 |
| `ErikaPlayer::view()` | 帧源本体（`ViewSource`）：`set_canvas_size` + `frame_snapshot` + `frame_counters`，自写控件或出帧自检用。宿主每帧只做两件事 —— 报画布尺寸、取最新一帧；**节奏由引擎自己掌握** |
| `video::{FrameImage, CanvasSize}`（外加平台的 `DmabufFrame` / `SharedTexture`） | 上面那条路的载荷类型 |
| `ErikaPlayer::call()` / `call_with()` | 在引擎线程上跑 presenter 独有能力：超分 / HDR / 截图 / HUD，以及还没封装的上游 getter |
| `ErikaPlayer::raw()` | 裸 `erika::Player`。⚠️ 它的**写方法全部绕过 presenter 的音频协调**（实测：直连 `set_playback_rate` 画面变快声音不变）—— 只用来读 |
| `danmaku::ErikaDanmaku::update_config()` / `danmaku::DanmakuLayoutConfig` | 上游**整包**样式的写侧（24 字段）。未成组的字段（`scroll_duration_seconds` / `custom_font_face_index` …）只能走它；日常改样式用五组类型化视图。**读**整包也走逃生舱：`player.call_with(\|p\| p.danmaku_config().cloned())` —— 快照里不再放第二份 |

约定：**逃生舱里的东西不进日常路径**。关掉 feature 时它们不是"消失了"，而是"不推荐、
不承诺"：上游类型照样能从 `nsh_erika::erika::…` 摸到，我们自己的那几个（`ErikaSession`
等）才真的不导出。

对 99% 的应用来说，正确的做法一直是 `erika_video_for(player)`（= `erika_video().bind_player(player)`）
—— 那条路不需要这个 feature。

---

## 句柄

| 句柄（路径） | 拿法 | 能干什么 |
|---|---|---|
| `ErikaPlayer`（根） | `ErikaPlayer::new()` | 控制播放、读状态、派发弹幕/字幕/轨道 |
| `danmaku::ErikaDanmaku` | `player.danmaku()` | 弹幕开关、轨道、样式、偏移 |
| `subtitle::ErikaSubtitle` | `player.subtitle()` | 字幕样式、位置、延迟 |
| `tracks::ErikaTracks` | `player.tracks()` | 轨道列表与选择、外挂字幕 |
| `ErikaSession`（**逃**，根上） | `ErikaSession::create()` | 引擎的**唯一所有者**（不可克隆，`Drop` 即关机）。有画面时它归 `ErikaVideo`，正常用法拿不到 |

`ErikaPlayer` 很便宜可以随便 clone：`Clone` = 几次引用计数加一；`PartialEq` 比**号**
（号单调递增、永不复用），所以能直接塞 `signal()`（信号是 `Copy`，闭包捕获它就不用每个闭包
都写一次 `clone()`）。

⚠️ **句柄不是所有者**：把句柄交给组件后，关机权就在组件手里了。卸载之后再留着 clone 也没用 ——
命令静默失败、读侧冻结在最后一帧，`status().error` 是 `"engine thread is gone"`。

```rust
let player = signal(player);                       // Signal<ErikaPlayer>，Copy
button().on_press(move || player.get().pause());   // .get() 返回一份 clone（2 条原子指令）
```

---

## 注册控件

必须写在**应用 crate 的根**：nsh 生成的宿主按平台去那里找固定名字的入口函数。

```rust
use nsh_erika::PlatformComponents;

#[native_components(linux)]
fn components_linux(components: &PlatformComponents) { nsh_erika::register(components); }

#[native_components(windows)]
fn components_windows(components: &PlatformComponents) { nsh_erika::register(components); }
```

- `#[native_components(<平台>)]` 自己会补 `#[cfg(target_os = …)]`，所以**两个函数平铺写**即可；
  千万别把两个属性叠在同一个函数上（外层展开后内层会被 cfg 剥掉，那个平台就悄悄没有注册）。
- `cargo run` 直跑（不经 `nsh run`）时，`main.rs` 里也要调一次 `nsh_erika::register(&options.components)`。

---

## 显示

```rust
// ① 只用 props：组件自己建引擎、自己关机
nsh_erika::erika_video().src(uri).playing(true).volume(0.8)

// ② 要句柄控制：把句柄交出去，组件挂载时认领它
nsh_erika::erika_video_for(player.clone())   // = erika_video().bind_player(player.clone())
```

- `src` 接受 `&str` / `String` / `MediaRequest`：需要 HTTP 头（鉴权 / Cookie）或中途续播时，
  用 builder 构造好再传 —— `erika_video().src(MediaRequest::new(url).with_http_headers(headers))`。
- `bind_player` 的参数是 `impl Into<Prop<Option<ErikaPlayer>>>`：给 `player` 或 `player.clone()` 都行，
  **`&player` 不行**。
- 返回的是普通 NSH 元素，`.flex_1()` 之类的样式照常链式调用。
- 组件内部把句柄换成一个号、生成 `native("erika.video")` 元素、把号挂到 `source` prop 上。
  **手写 `native(...)` 走不通**：号是 `pub(crate)` 的，`erika_video()` 是唯一入口。

**props 的三种写法**（`src` / `bind_player` / `playing` / `muted` / `volume` / `rate` /
`command`）：

| 写法 | 含义 |
|---|---|
| 固定值（`.playing(true)` / `.volume(0.8)`） | 初始配置：挂载时应用一次 |
| 闭包（`.playing(move \|\| want.get())`） | 控制端：读到变化就发一条命令 |
| 不写 | 不干预：用引擎默认值（`playing` 不写**不会自动播**） |

**画面比例**：控件按视频宽高比内接并居中，多出来的留黑（等价 `ContentFit::Contain`）。
画面尺寸由控件自己按「控件尺寸 × DPI」算，跟随窗口 resize 与 DPI 变化自动重挂出图面。

---

## 控制

```rust
player.open(MediaRequest::new(uri));  // 打开（异步：命令进队列，立刻返回）
player.play();                        // 播放
player.pause();                       // 暂停
player.set_playing(true);            // 按**目标值**设（幂等；切换请配自己的乐观 signal）
player.stop();                        // 位置归 0、画面清空，**媒体仍然开着**（能立刻再 play）
player.seek(Duration::from_secs(30)); // 跳转
player.set_volume(0.8);               // 0.0..=1.0（f32）
player.set_muted(true);               // 静音（**不改变** volume）
player.set_rate(1.5);                 // 倍速
player.set_upscaler(LumaUpscalerMode::Off); // 超分（见下面「超分」）
```

- 这些方法**都是立即返回**的：命令进引擎的队列，引擎在自己的线程里处理。
- `open` 换片时旧画面会被作废（帧槽清空），控件下一帧自己撤掉上一张图。
- `stop()` 之后 `play()` 可以直接续上：媒体没关，不需要重新 `open`。
- **出帧节奏**没有可调项：宿主每显示帧发 `DisplayTick`，引擎自己判该不该渲：
  - **Linux / Windows**：16ms 上限（≈62.5Hz；留 0.67ms 余量防 vsync 抖动）。这两边弹幕由
    引擎合成，所以通常会每个显示帧出一帧；
  - **Android**：按内容帧序号（视频跟片源帧率走；弹幕用独立弹幕层 `danmaku_overlay` 由宿主
    按显示帧画）。
  合成模式下**弹幕帧率 = 出帧帧率**；要"视频按内容 + 弹幕 60"用独立弹幕层。
- **没有媒体时 `play` / `pause` / `seek` / `stop` 全是安全的 no-op**（不报错）：
  没有片源只是"还没有东西可做"，不是失败。`status.error` 只装真正的失败
  （`open` 失败、解码 / 音频错误、出帧路径不可用）—— 否则组件挂载时那条声明式意图
  会把真正的原因覆盖成一句 `no media is open`。

`MediaRequest` 是 erika 的类型（本库直接 re-export），字段：

| 字段 | 作用 |
|---|---|
| `uri` | 路径 / `http(s)://` / 其它 FFmpeg 认的 URL |
| `source_hint` | 来源提示（影响某些 demux 选择） |
| `http_headers` | HTTP 头（`Authorization`、Cookie…；`Debug` 刻意不打印它们） |
| `http_read_ahead_bytes` / `http_back_buffer_bytes` | HTTP 预读与回退缓存（`None` = 引擎默认） |
| `start_position` | 打开后立刻定位到哪（片头跳过、续播） |

---

## 命令（props 路线的"动作口"）

对外只暴露三样东西：**状态**（props）、**事件**（`on_*`）、**命令**（`command`）。
判据只有一条：**能回读的才配当状态**。

| 东西 | 归属 | 理由 |
|---|---|---|
| `src` / `playing` / `volume` / `muted` / `rate` | 状态 prop | 引擎持有，挂载/重开要能恢复 |
| `seek` / 停播 / 弹幕开关 / 加删弹幕轨 / 选轨 … | **命令** | 没有等价 prop，也没有"当前值"可读 |

规则：**有等价 prop 的动作一律不进命令** —— 播放/暂停用 `playing`，音量/静音/倍速用
`volume` / `muted` / `rate`。命令只留给"没有状态可表达"的动作。

```rust
use nsh_erika::simple::{CommandRequest, VideoCommand};

// 每次动作**新建**一个 request（它带自增 token，所以同样的动作再来一次也生效）
let command = signal(Option::<CommandRequest>::None);
button().on_press(move || {
    command.set(Some(CommandRequest::new(VideoCommand::Seek(Duration::from_secs(30)))))
});
erika_video().src(uri).command(move || command.get())
```

- **边沿触发**：`command` prop 变了才执行；重复设置同一个值不会再次触发 —— 要重复就再 `new` 一个。
- **挂载时执行一次**：组件重挂 = 新引擎，所以重放当前值通常是你要的。
- **没有返回值**：失败进 `status.error`（句柄路线）或 `VideoEvent::Error`。
- ⚠️ `SelectAudio` / `SelectSubtitle` 需要已有媒体；还没打开时会被忽略（打 debug 日志）。
  等 `StateChange` 到 `Ready` 之后再发。
- ⚠️ 别在组件 body 里现造 request：每次重渲染都会发一条。放在事件处理器里。

---

## 读状态

控制是"发命令"，读是"拉值"——**没有回调链**：`ErikaPlayer` 上那批只读方法全是直连
`erika::Player`，零延迟、不需要订阅。另有三条**订阅通道**（各是一对"轮询读 + 订阅"）：

| 通道 | 装什么 | 出口 | 语义 |
|---|---|---|---|
| 状态 | presenter 侧：`volume` / `muted` / 弹幕字幕配置 / `error` | `status()` / `subscribe_status()` | **命令侧快照**：只在命令处理完之后是新的 |
| 进度 | 位置 + 总时长（引擎算好） | `progress()` / `subscribe_progress()` | 10Hz，中间值可丢 |
| 事件 | erika 的离散事件：状态 / **播完** / 缓冲 / 轨道 / 选轨 / 弹幕轨 / 错误 | `subscribe_events()` | **每条转发**，晚订阅看不到 |

三条规矩：

1. **要"值"就直读**——`is_playing()` / `state()` / `position()` / `duration()` / `tracks()`
   都是一次锁、永远新鲜，别等订阅；
2. **要"发生的那一刻"用事件**——播完切下一集、弹缓冲指示器、出错弹提示；
3. **事件不刷新状态**：收到事件后 `status()` 里那几项可能还是旧值，读直读方法。

**播完**有专门的事件：`events::ErikaEvent::Ended`（紧跟在 `StateChanged(Stopped)` 之后，
上游判好的"媒体自己放完了，不是 `stop()`"）。连播 / 结算用它，**别**拿
`position ≈ duration` 去猜（seek 到片尾、没有 duration 的源都会误判）。
要读 level 版用 `raw().is_stopped_at_end()`（逃生舱，默认关闭）。

**弹幕轨**：`ErikaEvent::DanmakuTrackAdded` 在 `danmaku().add_track()` / `add_track_text()`
成功解析后发出，带整条 `DanmakuTrackInfo`（`id` 就是后续偏移 / 开关 / 删除的句柄）。props
路线没有句柄，由 `VideoEvent::DanmakuTrackAdded(VideoDanmakuTrack)` 转发，挂载时还会补发
当前已有的弹幕轨。props 路线同样没有句柄可读 `frame_counters()`，组件每秒随进度推一份
`VideoEvent::Frames(VideoFrames)`（累计值，速率自己差分）。

| 方法 | 语义 | 来源 |
|---|---|---|
| `position()` | 当前位置（一次锁，永远新鲜） | 直连 `Player` |
| `duration()` | 总时长 | 直连 |
| `progress()` | `state::ErikaProgress`：位置 + 时长，**同一次采样** | 引擎 10Hz |
| `state()` | `PlayerState` 8 态（**已提交**，不是意图） | 直连 |
| `is_playing()` | 布尔版 | 直连 |
| `rate()` | 当前**生效**的倍速（变速提交后才变） | 直连 |
| `tracks()` / `chapters()` | 轨道列表 / 章节 | 直连 |
| `has_media()` / `generation()` | 有没有媒体 / 换片计数 | 直连 |
| `status()` | `state::ErikaStatus`：音量 / 静音 / 弹幕字幕配置 / `error` | 引擎（**命令侧快照**） |
| `volume()` / `is_muted()` | `status()` 里那两个字段的便捷读法（音量是 **f32**，比较用容差） | 同上 |
| `last_error()` | `status().error` 的快捷方式 | 同上 |
| `frame_counters()` | `state::FrameCounters`：`decoded`（真解出的帧）/ `rendered`（引擎出帧次数）/ `presented`（真上屏次数）+ `wasted()`。**单调递增不清零**，速率自己差分；常驻导出，不需要 `escape-hatch` | 引擎 |
| `video_size()` | 视频原始宽高（宿主按比例摆画面用；Android 必须用） | 直连 |
| `canvas_size()` | 画布/导出尺寸（物理像素，决定出帧分辨率与字幕排版视口）；`None` = 还没算出来 / Android 没有导出几何 | 共享几何 |
| `canvas_aspect()` | 当前画布比例（`CanvasAspect`，默认 `Source` = 跟片源；读共享几何，最多滞后一条命令。Android 恒为 `Source`） | 引擎 |
| `supported_upscalers()` | 本机支持的超分模式（`Option<UpscalerCapabilities>`；建引擎时探一次，之后直读） | 共享能力（`OnceLock`） |

**UI 推荐做法**：低频界面 `set_interval(200ms)` 拉一次就够（按钮按下时再乐观写一遍）；
要"发生那一刻立刻反应"（播完切下一集、缓冲指示器、错误提示）就订阅事件，见上面三条通道。
示例见 [`examples/`](../examples/README.md)（`demo_handle` 是句柄路线的完整一页）。

```rust
let playing = signal(player.is_playing());
let ticker = player.clone();
set_interval(Duration::from_millis(200), move || {
    playing.set(ticker.is_playing());
    // …
});
```

---

## 弹幕

```rust
let danmaku = player.danmaku();

danmaku.add_track(uri, "bilibili");        // 挂轨道（bilibili/xml/json/…；见 erika 文档）
danmaku.add_track_text(xml_or_json, "内嵌"); // 内容直接给，不读文件 / URL
danmaku.set_enabled(true);
danmaku.set_composited(false);             // 不烧进视频帧；独立层自己画
danmaku.set_track_enabled(track_id, true);
danmaku.set_track_offset(track_id, -1_500_000);  // 单轨时间偏移（微秒）
danmaku.set_global_offset(0);
// 整包样式（需要 escape-hatch）：未成组的字段只能这样改；日常用 set_paint/set_text/…
// danmaku.update_config(|config| { config.scroll_duration_seconds = 8.0; });
danmaku.clear();
let snapshot = danmaku.state();                  // 面板初始值：轨道、paint/text/placement/density/filter
```

- 弹幕有两种画法：**引擎合成**（Linux / Windows 默认，画进视频纹理，帧率跟出帧节奏）和
  **独立弹幕层** `danmaku_overlay(player)`（Android 默认；引擎只算布局，宿主 Canvas 按显示帧画，
  所以可以"视频按内容帧率 + 弹幕按显示帧"）。两者别同时开。
- 自己写独立层时：先 `set_composited(false)`，再读 `player.danmaku_layout()`（这一帧的可见
  条目布局；合成模式下是 `None`）；`danmaku_overlay()` 会自动做前者。`set_composited(false)`
  只关"烧进视频帧"，排版 / 窗口规划照常推进。
- 样式配置读 `danmaku::DanmakuSnapshot` 的**类型化视图**（`paint`/`text`/`placement`/`density`/
  `filter`）当初始值，别用 `default()`，否则会冲掉用户上次的设置。
- 类型都在 `nsh_erika::danmaku::` 下（`DanmakuPaint` / `DanmakuText` / `DanmakuPlacement` /
  `DanmakuDensity` / `DanmakuFilter` / `FilterRule` / `BlockedModes`）。

## 字幕

```rust
use nsh_erika::subtitle::{SubtitleLayout, SubtitlePlacement, SubtitleTextStyle};

let subtitle = player.subtitle();
subtitle.set_style(SubtitleTextStyle { … });     // 外观
subtitle.set_placement(SubtitlePlacement { … }); // 版面
subtitle.set_delay(250_000);                     // 微秒
subtitle.set_layout(SubtitleLayout::Output);     // 坐标空间：整块输出画布（含黑边）
let snapshot = subtitle.state();                 // subtitle::SubtitleSnapshot
```

外挂字幕走轨道句柄：

```rust
player.tracks().add_external_subtitle(path, …);
player.tracks().select_subtitle(Some(track_id));
player.tracks().select_audio(Some(track_id));
player.tracks().remove_subtitle(track_id);
```

---

## 画布比例与字幕布局

默认画布就是**视频自己的比例**（没有黑边）。想固定成 4:3 / 16:9 / 21:9 这种比例（视频在内部
内接、多出来的留黑），一行就够：

```rust
use nsh_erika::CanvasAspect;

player.set_canvas_aspect(CanvasAspect::Ratio4x3);   // CanvasAspect::Source = 跟片源（默认）
```

- 枚举只有四个：`Source`（跟片源）/ `Ratio4x3` / `Ratio16x9` / `Ratio21x9`；
  `CanvasAspect::ratio() -> Option<f32>` 给需要数值的场合（`Source` = `None`）。
- 设了画布比例，字幕**自动**换成整块输出画布坐标（`SubtitleLayout::Output`，能落进黑边）；
  回到 `Source` 自动恢复 `Picture`。要单独指定坐标空间就调
  `player.subtitle().set_layout(SubtitleLayout::Picture | Output)`，它会覆盖自动设定。
- `SubtitleLayout::Picture`（默认）：字幕相对**内接后的视频矩形**排版；
  `SubtitleLayout::Output`：按**整块输出画布**排版，包括 letterbox / pillarbox 黑边。
  后者也用于 `capture_frame_rgba` 等截图。
- **弹幕没有这个开关**：它始终按整块输出画布排（含黑边），视频按比例内接 —— 两个尺寸
  是分开的：视频尺寸（`video_size()`，片源原始宽高）和画布/导出尺寸（决定输出分辨率）。
- `set_canvas_aspect` 的几何部分只在 **Linux（dma-buf）与 Windows（共享纹理）** 生效 ——
  那两个平台由控件按目标比例算 `export_size`。**Android 没有导出几何**：画布就是 NSH
  元素的盒子，想 4:3 就把元素做成 4:3；`set_canvas_aspect(..)` 在安卓上只剩
  “切字幕坐标空间”那一步（`canvas_aspect()` 也恒为 `Source`）。
- 元素尺寸最好也做成目标比例：控件会把导出帧再内接进自己的盒子，盒子比例不对就多一层黑边。
- 这些设置都**立即返回**（走引擎队列）；暂停时改也会重出一帧。
- 读回：`player.canvas_aspect()`、`player.subtitle().state().layout`。
- props 路线（`erika_video()`）对应 `VideoCommand::SetCanvasAspect`
  （同样自动带字幕布局）/ `VideoCommand::SetSubtitleLayout`（手动覆盖）。

---

## 超分（luma upscaler）

```rust
use nsh_erika::upscaler::LumaUpscalerMode;

// 这台机器能选什么（建好引擎时探一次，之后就是直读）
if let Some(caps) = player.supported_upscalers() {
    for descriptor in &caps.modes {
        // descriptor.id（存这个字符串）/ name / group_name / family
    }
}
player.set_upscaler(LumaUpscalerMode::ArtCnnC4F16);   // 立即返回
```

- **模式**：`LumaUpscalerMode`（默认 `Off`；ArtCNN 家族 / Anime4K / FSR / 平台模式…）。
  它有 `label()`（存字符串 id）和 `parse()`（读回来），适合 app 持久化。
- **能力**：`supported_upscalers() -> Option<UpscalerCapabilities>`：
  `modes: Vec<UpscalerDescriptor>`（**排除了 `Off` 与 `Custom`**，带 `group_id` / `group_name`
  可直接做分组菜单）+ `supports_custom_network`（能不能跑运行时加载的 `.esr` 模型）+
  `supports_post_process`。能力建好渲染器后就不变，所以建引擎时探一次存进共享的
  `OnceLock`，之后是直读：**不过引擎线程、不等回执**。
- `set_upscaler` **没有失败路径**：这台机器不支持的请求由渲染器自己回退并计数（不写
  `status.error`）。想读"现在实际生效的模式 / 回退原因 / 出帧耗时"走后面的诊断接口。
- props 路线：`VideoCommand::SetUpscaler(mode)`（读侧只有诊断，没有 state prop）。

---

## 失败语义

**这个库只上报，不降级。** 出帧路径挂掉时（Linux 导不出 dma-buf、Windows 拿不到共享纹理、
宿主 device 不兼容…）：

1. 原因写进 `player.status().error`；
2. 同时发出 `ErikaEvent::Error`；**不会锁死出帧路径**，下一拍还会继续尝试（瞬时问题可能自行恢复）。
   如果每次都失败，会反复设置同一个 error / 反复发 Error 事件，调用方可以据此停止或换实现；
3. 上一张画面继续显示，音频照旧由帧节拍喂。

要不要换别的实现、要不要提示用户、要不要整页换掉，**是调用者的事** —— 库不知道宿主还有没有
别的播放器可用。所以给用户看的界面里最好把 `status.error` 显示出来（示例的状态行就是这么做的）。

`ErikaPlayer::new()` 失败（没有可用的 GPU 设备 / 引擎线程起不来）是**同步 `Err(String)`**，
那时压根别建控件。

---

## 生命周期与线程

**一条规则：引擎归组件。** 组件创建或认领引擎，卸载即销毁；页面拿到的句柄只有使用权。

| 用法 | 引擎谁建 | 控制 | 关机 |
|---|---|---|---|
| `erika_video().src(uri)`（纯 props） | 组件（挂载时同步建） | 只能 props | 组件 |
| `ErikaPlayer::new()` + `erika_video_for(p)` | 页面（`new()` 那一刻） | 句柄全能力 | 组件（挂载时**认领票据**后） |
| `ErikaSession::create()` + `session.player()`（**逃生舱**） | 你自己 | 借用句柄 | 你自己（守卫 `Drop`） |

"认领"就是 `ErikaPlayer::new()` 在句柄里放的那张**所有权票据**：组件挂载时取走它、放进自己的
owner。所以：**卸载 = 关机**（摘表 + `engine.stop()`）；没人认领的票据随最后一根 clone drop；
同一个句柄挂两次（镜像）时第二次只按同一个号显示；卸载之后句柄的 clone 也不再能让引擎活过来。

| 档 | 内容 | 何时建 / 收 |
|---|---|---|
| 会话级 | 引擎线程 + GPU 设备 + 音频输出 + 解码线程 + libass | 组件挂载（或 `new()`）时建；**组件卸载**时收 |
| 媒体级 | demux / 解码 / preroll | `open()` 起；`stop()` 保持打开；换片重建 |
| 进程级 | 会话注册表（空表时什么都不留） | 应用期 |

- **没有 `shutdown()`**：关机只有一个入口（守卫 `Drop`）。`engine.stop()` 是**协作式取消**
  （不 join），所以"卸载返回"≠"GPU 设备已析构"；要确认真的干净就看线程数
  （示例首页那个读数就是这么用的）。
- 线程名：`erika-engine` / `erika-demux` / `erika-playback` / `erika-danmaku` / `erika-audio`。
- 想在**退出进程前**确定地收干净：先卸载画面，再确认线程都退了（`examples/drop_probe.rs`
  就是压这条的探针）。别在引擎还在析构时直接 `exit`。

页面级就够了：离开播放页 → 组件卸载 → 引擎跟着没。只有当你要**离开播放页还继续出声出画**
（后台播放 / 画中画 / 迷你播放器）时，才需要把画面元素和句柄抬到应用级常驻。

**Android 的前后台由组件自己管**：进后台（`onActivityStopped`）→ 暂停 + 停 vsync；回前台只
重启 vsync，**不自动续播**（要续播由页面把 `playing` prop 绑定到用户意图）。播放页挂载期间
屏幕常亮，卸载即清。应用层不用写生命周期代码。

---

## 平台差异（调用方需要知道的）

| | Linux | Windows | Android |
|---|---|---|---|
| 出帧 | erika 导出线性 dma-buf，GDK 直接当纹理 | erika 发布 `MISC_SHARED` 快照，`OpenSharedResource` → D2D bitmap | erika 自建 Vulkan swapchain，直接画进 `ANativeWindow` |
| 每帧额外成本 | 无（池化 3 张，隐式 fence） | 一次 `CopyResource` + 一次 GPU 同步等待 | 无（宿主拿不到帧，也没有回读） |
| 出帧节奏 | 宿主 GTK frame clock 发 `DisplayTick`；引擎 `content_due()` 按 16ms 上限（≈60/s） | ticker 线程固定每 16ms 发 `DisplayTick`；发现帧槽 generation 变了再 `redraw()` 让控件取货；16ms 上限；无控件接货只泵音频、不出帧 | 宿主发 `DisplayTick`；只按内容帧序号（视频跟片源帧率）；独立弹幕层由宿主按显示帧画 |
| 暂停时 | 不发布新帧，控件继续显示上一张 | 没有 publish 就没有重绘 | 同上 |
| 后端 | `WgpuFallback`（Vulkan） | `PlatformNative`（D3D11） | Wgpu（Vulkan swapchain） |
| 硬解 | VA-API 直通 | D3D11VA | 未实测 |
| 输出模式 | SDR（导出路径硬编码） | SDR（D3D11） | 固定 `Auto`：建视图时探显示器（`Display.isHdr()` + `HDR_TYPE_HDR10`），随 attach 把 `SurfaceOutputCapabilities` 交给 erika —— HDR 源 + 支持 HDR10 + `SurfaceView` 才升 HDR10 PQ，否则回落 SDR 并记原因 |

调用方看到的 API 三边完全一致，差异只在成本与内部机制上。

## 已知限制

| 限制 | 影响 | 备注 |
|---|---|---|
| Windows 每帧一次 `CopyResource` + 一次 GPU 同步等待 | 4K 高帧率时的成本大头 | 上游 legacy `MISC_SHARED` 句柄没有 fence/keystate 原语，生产者只能等完再交 |
| Windows 输出钉死 SDR | HDR 片源会被 tone-map | 想保留 HDR 要上游动渲染管线 |
| Android HDR 只在建视图时探一次 | 系统里改 HDR 开关 / 换显示器要重新 attach（页面重挂、窗口变化）才生效 | 没有 DisplayListener；`set_output_headroom` 也还没接（`Auto`→HDR10 用不到它） |
| 老版本 Android 的 HDR | Android 12/13/14 目前还不兼容 HDR，会自动回退 SDR | 修复已完成，需等上游更新后才能发版 |
| Windows 每帧新纹理 + 每帧 `OpenSharedResource` | 分配器压力 | 由上游池化解决 |
| Linux 需要两个**补丁前置**（wgpu-hal、libass） | 外部消费者必须自己备 | 见 [linux.md](linux.md)，一步脚本 |
| 引擎合成模式下弹幕与视频同一张纹理 | 出帧频率 = max(视频帧率, 弹幕平滑度) | 用独立弹幕层 `danmaku_overlay` 可解耦（Android 默认；Linux / Windows 也能用）；分层导出要上游改动 |
| Linux / Windows 4K 高帧率未实测 | — | 成本主要在导出 / 合成 |
| Android 没有帧载荷 | 宿主侧拿不到像素（截图 / 自绘彩色内容请走宿主 Canvas） | erika 直接画 `ANativeWindow`；`frame_counters()` 照样有值 |
| 出帧尺寸不封顶 | 4K 画布按 4K 出帧（不再缩到 1920×1080） | 导出/合成成本随像素数走 |
| Android 4K HDR 60Hz | HDR 源 + 字幕或引擎合成弹幕会走 HDR10 linear composition（FP16 中间层 + encode pass），4K 下可能吃不满 60Hz；SDR 色调映射每拍多一次全屏 blit | dev 实测 4K24 HDR + 字幕约 46~54 tick/s |
