# examples

`nsh-erika` 的示例应用拆成了**四个小 demo**（外加一个共用 crate）：每个只测一件事，不用在几个页面之间跳。

| 目录 | 测什么 |
| --- | --- |
| `demo_props` | **纯 props 控制**（没有句柄）：`src` / `playing` / `volume` / `muted` / `rate` + `on_progress` / `on_ended` 读回 + `command` 做 seek / 改画布比例 |
| `demo_handle` | **标准句柄控制**：`ErikaPlayer::new()` + 控制条 + 进度 / 事件 / 状态订阅 + `frame_counters()` 的 `上屏 / 解码 / 白渲` 读数；带「全屏」切换（测 Android 出图面重建）和「比例」按钮（画布比例：自动 / 4:3 / 16:9 / 21:9） |
| `demo_lifecycle` | **线程 / 引擎销毁 / 内存**：首页线程 + RSS + fd 快照（跟基线做差），一块无控制条的画面，反复进出看是否回落；底栏一行**输出模式读数**（HDR 协商：实际编码 / 回落原因，走逃生舱的 `call_with` —— 这个 demo 为此开了 `escape-hatch`） |
| `demo_danmaku` | **弹幕两条路**：Canvas 独立弹幕层（`danmaku_overlay`，60Hz）↔ 引擎合成，按钮实时切；底栏同 `demo_handle` 的**渲染读数**（上屏 / 解码 / 白渲）和 `demo_lifecycle` 的**输出模式读数**（HDR 协商，走逃生舱的 `call_with` —— 这个 demo 也为此开了 `escape-hatch`） |
| `demo_common` | 四个共用的：进程快照、`bar/tap` 小控件、片源环境变量、`cargo run` 入口 |

## 跑

`nsh` 必须在有 `nsh.json` 的目录里跑；`cargo run` 走各 demo 的 `src/main.rs`（`run_native`），不经过 nsh：

```sh
cd examples/demo_handle
TEST_VIDEO=/path/to/video.mkv nsh run

# 或者从仓库根跑（不经 nsh 生成的宿主）：
cargo run -p nsh-app-erika-demo-handle
```

四个都是 workspace 成员（共用 `Cargo.lock`），`cargo check --all-targets` 一次编到。

## 环境变量

| 变量 | 作用 | 默认 |
| --- | --- | --- |
| `TEST_VIDEO` | 片源路径 / URL | `http://192.168.110.22:8765/video.mkv` |
| `TEST_DANMAKU` | 弹幕轨道（bilibili/json/…）；`off` = 不挂 | `http://192.168.110.22:8765/danmaku.json` |
| `NSH_ERIKA_WINDOW` | `cargo run` 的窗口尺寸（`1280x720`） | 同左 |

`media/` 里带了能跑的素材：`tiny.mkv`（64×64 / 10fps，只验"有没有画面"）、`danmaku.json`、`tiny.ass`、`tone.m4a`、`silent.mp4`。

## 量性能

```sh
PKG=nsh-app-erika-demo-handle ./examples/measure.sh
MEASURE_PID=$(pgrep -f nsh-app-erika-demo-danmaku) ./examples/measure.sh
```

输出：进程 CPU%、最费 CPU 的线程、GPU busy%（有 amdgpu `gpu_busy_percent` 时）、以及日志里的告警。

## 每个 demo 的 `Cargo.toml` 都带一份 `[patch.crates-io]`

`wgpu-hal` 要的是 liberika fork 里那个带 `initial_usage` 字段的版本（见仓库根 `Cargo.toml` 顶部的
说明），而 `nsh run` / `nsh build` 的 workspace 根是 nsh 生成的 manifest —— 它只带 **app 自己
manifests** 里的 `[patch]`（nsh 0.10 起；`#6641`），所以四个 demo 的 `Cargo.toml` 里各写了一份
同样的 `wgpu-hal` patch。少了它，`nsh run` 会拿到 crates.io 的 wgpu-hal，erika 报
`no method named set_external_initial_usage`。

从仓库根用 `cargo` 构建时用根 `Cargo.toml` 里的那份；demo 里那几份在非根 package 里会被
cargo 忽略（四条无害的 "patch for the non root package will be ignored" 警告）。

**本地开发暂时全走路径依赖**：根与四个 demo 的 `erika` / `wgpu-hal` 现在都是 `path = "../liberika/…"`
（`../../../liberika/…`）；原来那行 git 依赖留在上面注释里，发版 / CI 换回去即可。

## 两个注册入口（每个 demo 都有）

| 路径 | 入口 |
| --- | --- |
| `nsh run` | `src/lib.rs` 里的 `#[native_components(linux)]` / `(windows)` / `(android)` |
| `cargo run` | `src/main.rs` → `nsh_erika_demo_common::run_native` |

少一个，那条路径上 `erika.video` 就是未知组件。

## `nsh.json` 的 `capabilities`

四个 demo 的 `nsh.json` 都声明了同一份能力：`process.env`（`TEST_VIDEO` / `TEST_DANMAKU`，
`nsh run --target android` 要它才转发）+ `"windows": true`。

⚠️ 一旦 `nsh.json` 写了 `capabilities`，nsh 生成的 capability 集就是**白名单**（没列的
全拒）—— 所以必须带 `windows: true`，否则 `nsh run` 会报
`nsh/desktop: windows of the app's own are not granted by capabilities.windows`
并且**窗口不开**（日志里只有一行 WARN）。反过来，完全不写 `capabilities` 就是默认不受限。

## Android

AAR 是**一份共享的**：`.vendor/libcxx-shared.aar`（仓库根，不进 git）；四个 `nsh.json` 都写
`"android": { "libraries": ["../../.vendor/libcxx-shared.aar"] }`。

```sh
bash scripts/prepare-android-deps.sh              # 生成共享 AAR + 检查四个 nsh.json 都声明了
bash scripts/prepare-android-deps.sh verify       # 检查已构建的产物
NSH_ERIKA_APP=examples/demo_handle bash scripts/prepare-android-deps.sh   # verify 只看一个 app
```
