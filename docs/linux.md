# Linux：依赖准备与验证

目标：**Linux + Vulkan + 线性 dma-buf**。画面由 erika 导出 dma-buf，GDK 直接导入成纹理，
GSK 采样上屏 —— 我们这侧不建 Vulkan 设备、不做任何像素拷贝。

实测环境：Arch Linux + RADV（AMD iGPU）+ GTK 4.24 + FFmpeg 8。

---

## 1. Rust 与系统库

- **Rust 1.92+**（erika 的 `rust-version`；本库自己只要 edition 2024）
- 需要 `cargo`、`rustc`、`pkg-config`、`bash`、`meson`、`ninja`、`patch`、`curl`、`sha256sum`
- GPU：能跑 Vulkan 的驱动 + `/dev/dri`（硬解还要 VA-API 驱动）

Arch：

```sh
sudo pacman -S --needed base-devel pkgconf meson ninja patch curl \
  gtk4 vulkan-icd-loader vulkan-headers \
  libpulse ffmpeg \
  freetype2 harfbuzz fribidi fontconfig \
  mesa                     # AMD/Intel：RADV + VA-API；N 卡按你的驱动来
```

Debian / Ubuntu：

```sh
sudo apt install build-essential pkg-config meson ninja-build patch curl \
  libgtk-4-dev libvulkan-dev \
  libpulse-dev \
  libavcodec-dev libavformat-dev libavutil-dev libavdevice-dev libswscale-dev libswresample-dev \
  libfreetype-dev libharfbuzz-dev libfribidi-dev libfontconfig-dev \
  mesa-vulkan-drivers libva2 libva-drm2
```

说明：

| 库 | 谁要 | 没有会怎样 |
| --- | --- | --- |
| `gtk4` | NSH 的 Linux 后端（宿主） | 编译期就找不到 |
| Vulkan loader + headers | erika 的 wgpu/Vulkan 直通 | `Linux GPU interop requires Vulkan development headers` |
| `libpulse` | erika 的音频输出 | `Linux audio requires libpulse development files` |
| FFmpeg 8 开发包 | 解码/解封装 | `Linux GPU interop requires FFmpeg 8 development headers` |
| freetype/harfbuzz/fribidi/fontconfig | 补丁版 libass 的编译与运行时 | 补丁 libass 编不出来 |
| `/dev/dri` + VA-API 驱动 | 硬解（软解不需要） | 掉到软解，CPU 高很多 |

---

## 2. 两个"补丁前置"（这是 Linux 唯一麻烦的地方）

erika 在 Linux 上有两样东西**上游没发给外部消费者**，必须自己备：

| 前置 | 为什么必须 | 怎么备 |
| --- | --- | --- |
| **补丁版 `wgpu-hal`** | erika 的 Vulkan 直接导入要用 `Texture::set_external_initial_usage`（只在 liberika 仓内的 `third_party/wgpu-hal` 里，29.0.3 + `initial_usage`） | 自己根 `Cargo.toml` 里写 `[patch.crates-io]`（**下面 §2.1**） |
| **补丁版 `libass` 0.17.5** | 加了"有序内存字体回退"；**系统 libass 不能替代** | 跑 upstream 的 `scripts/build_linux_libass.sh`（**下面 §2.2**，脚本一键） |

### 2.1 `wgpu-hal`：写在清单里的 `[patch.crates-io]`

Cargo **不会**把依赖仓库里的 `[patch.crates-io]` 传下来，所以每个外部 workspace 都得自己写一份
（liberika `docs/linux.zh.md`「仓库外的 Cargo workspace」）：

```toml
[dependencies]
erika = { git = "https://github.com/AimesSoft/liberika", branch = "main", features = ["wgpu"] }

[patch.crates-io]
wgpu-hal = { git = "https://github.com/AimesSoft/liberika", branch = "main" }
```

- **两个来源必须一致**（同 tag 或同 branch）：HAL 和引擎来自同一个 commit，否则可能对不上。
- ⚠️ **不要用 Cargo 的 `paths`（`.cargo/config.toml`）覆盖**。上游明确要求这一点，原因也很实在：
  `paths` 是"解析之后硬改源码位置"，会带一条
  `path override for crate wgpu-hal has altered the original list of dependencies` 警告，
  而且 `.cargo/config.toml` 通常不入 git —— 别人 clone 下来编不过。
  `[patch]` 是解析阶段换源，`Cargo.lock` 里记的是真实来源。
- 本地改 `wgpu-hal` 本身时才临时换成 path 形式：
  `wgpu-hal = { path = "../liberika/third_party/wgpu-hal" }`（仍在 `[patch.crates-io]` 下）。
- 锁文件里如果还指着 registry 的 HAL：

  ```sh
  cargo update -p wgpu-hal --precise 29.0.3
  cargo tree -i wgpu-hal     # 来源应显示 liberika
  ```

#### 用 `nsh run` 时的额外一步（nsh 0.5.0 的限制）

`[patch]` **只在 workspace 根 manifest 生效**。nsh 0.5.0 会把生成的 `.nsh/rust/Cargo.toml`
当作虚拟 workspace 根，应用自己 manifest 里那份 `[patch]` 因此被忽略（cargo 只打一条
"patch for the non root package will be ignored"），`nsh run` 于是退回 registry 的 `wgpu-hal`，
报 `no method named set_external_initial_usage`。而 `cargo check` / `cargo run` 是好的
（那时应用的 manifest 就是根）。

所以 `nsh run` 还要在 `.cargo/config.toml` 里放一条**配置级**覆盖 —— 它不受 workspace 根限制：

```toml
# 路径按「本 config 所在目录的上一级」解析
paths = [".vendor/wgpu-hal"]
```

代价是 cargo 会打一条 `path override for crate wgpu-hal has altered the original list of
dependencies` 警告（`paths` 是在解析之后硬改源码位置，cargo 自己说这"不保证行为正确"）。
它没有实际影响，只是噪音：**等 nsh 支持把应用的 `[patch]` 带进生成的根之后就能删掉。**

### 2.2 `libass`：跑一次 upstream 的构建脚本

```sh
bash scripts/prepare-linux-deps.sh          # 幂等，已就绪就跳过
bash scripts/prepare-linux-deps.sh --force  # 强制重建
```

它做的事：

1. 从 `Cargo.toml` 读 erika 的 tag，再从 `Cargo.lock` 找对应 commit，定位 cargo 给 erika 拉的
   checkout（`$CARGO_HOME/git/checkouts/liberika-*/<rev>/`）；
2. 校验 `[patch.crates-io]` 里的 `wgpu-hal` tag 和 erika 的 tag 一致（不一致直接报错）；
3. 用 checkout 里的 `scripts/build_linux_libass.sh`（meson/ninja + 打补丁）编出补丁版 libass，
   安装到 `.vendor/libass`；
4. 写 `.cargo/config.toml`（**不进 git**，只放这一项）：

   ```toml
   [env]
   ERIKA_LIBASS_DIR = { value = ".vendor/libass", relative = true }
   ```

5. 写 `.vendor/erika-deps.stamp`（tag + libass 补丁集 hash）作为幂等依据。
   **libass 的补丁集会随 erika 版本变**，所以升级 erika 后 hash 变了会自动重建 ——
   复用旧的 `.a` 能编过但会静默退回旧行为。

不想要 `.vendor/` 也行：直接在 **erika 的 checkout 里**跑 `bash scripts/build_linux_libass.sh`，
产物落在 `<checkout>/third_party/dist/<triple>/system/libass`，`erika/build.rs` 默认就去那儿找，
不必设 `ERIKA_LIBASS_DIR`。缺点是它在 `~/.cargo` 里，换机器要重做、也容易忘。

### 2.3 可选：`-fPIC`

上游还给 Linux Rust 消费者准备了这组环境变量（内嵌 `soundtouch-ffi` 默认非 PIC，而 erika 会编
共享库）。我们的构建没它也能过，所以默认没加；一旦遇到
`relocation R_X86_64_PC32 against symbol … can not be used when making a shared object`，
在 `.cargo/config.toml` 里加上：

```toml
[env]
CFLAGS_x86_64_unknown_linux_gnu = "-fPIC"
CXXFLAGS_x86_64_unknown_linux_gnu = "-fPIC"
```

---

## 3. 构建与运行

```sh
cargo check --all-targets                   # 编译体检
cargo run -p nsh-app-erika-demo-handle      # 从仓库根跑一个示例（四个 demo 见 examples/README.md）
```

示例里用环境变量换片源：

```sh
cd examples/demo_danmaku
TEST_VIDEO=/path/to/video.mkv TEST_DANMAKU=/path/to/danmaku.json nsh run
TEST_DANMAKU=off TEST_VIDEO=/path/to/video.mkv nsh run      # 不挂弹幕（量性能的对照组）
```

（`nsh` 必须在有 `nsh.json` 的目录里跑；`cargo run` 走 `main.rs` 那条路径，两者需要各自注册一次
原生控件，示例里都已经写好。）

---

## 4. 验证

**① 硬解生效**（`RUST_LOG=nsh_erika=info` 或看 erika 的 event 日志）：

```json
{"event":"video_decoder_changed","activeBackend":"vaapi","codec":"hevc","requestedBackend":"vaapi"}
```

看到 `software` 就说明硬解没接上（驱动/权限/`/dev/dri`）。

**② 出帧节奏**（`NSH_ERIKA_TRACE=1`）：

```
[nsh-erika] tick ≈60/s paint ≈60/s maxgap=17ms stalls=0 gaps[准=58 +1=2 +2=0 +3↑=0] export=1.2ms gdk=0.6ms busy=0.1/1.7ms
```

- `tick` = GTK 帧时钟每秒叫我们几次；`paint` = 真的换上屏幕了几次（引擎发的新帧数）；
- `gaps[准/+1/+2/+3↑]` = 每两拍的间隔按"丢了几个刷新周期"分桶，`stalls` 是丢掉 ≥1 拍的总数；
- 有弹幕时 `paint ≈ 输出帧率`（弹幕每帧都在动），无弹幕时 `≈ 片源帧率`；
- 暂停时 `paint` 掉到 0（引擎不发布新帧），`tick` 照旧 —— 出帧节奏在引擎里，宿主只是取货。

**③ 集成测试**（需要 GPU + `/dev/dri`）：

```sh
bash scripts/test-integration.sh --keep-going
```

四个用例：`engine_state` / `engine_open` / `engine_playback` / `frame_output`。
`frame_output` 会 mmap 读 dma-buf 断言"不是纯黑、画面在动"——**RADV 不允许 mmap dma-buf**，
所以脚本会额外用 lavapipe（`vulkan-swrast`）再跑一遍像素级断言；装了软件 Vulkan 才有这一遍。

---

## 5. 已知限制

| 限制 | 说明 |
| --- | --- |
| 需要两个补丁前置 | 见 §2，一步脚本；升级 erika 要重跑 |
| 只能"拉"模式 | GTK4 没有 per-widget 原生窗口，Wayland 也不允许外来 subsurface，所以注入/直通两条路都不可行 |
| 出帧在引擎里 | 引擎自驱（推模型）：按 `FrameRate` 的节拍渲一帧、发布进帧槽，GTK 的帧时钟只取**最新**一帧，不判断节奏。`Auto`（默认）跟源（24fps 的片子就 24 次/秒），也可以显式设成 30 / 60，见下面的规矩 |
| 弹幕与视频同纹理 | 弹幕是画进同一张 dma-buf 的，所以**合成模式下弹幕帧率 = 输出帧率**。要 60 弹幕把 `FrameRate` 设成 `Fps60`（视频内容重复合成）；要"视频 24 + 弹幕 60"用**独立弹幕层**（`danmaku_layer` + `ErikaDanmakuSession`，宿主侧 Canvas 画，和视频解耦） |
| 4K 高帧率未实测 | dma-buf 路本来没有拷贝，风险主要在导出/提交开销 |

### 5.1 默认规矩：**按源的节奏出帧**

这个策略现在是一个显式设置 [`FrameRate`](../src/core/schedule.rs)：

- `Auto`（默认）：按源的出帧节奏；
- `Fps30` / `Fps60`：固定目标节奏，覆盖源的节奏（合成模式下弹幕也跟着它走）。

下面说的是 `Auto`。GTK 的帧时钟是 60Hz，但内容的节奏不是：24fps 的视频只有 24 次新画面。如果每个 tick 都渲染一帧：

- 24fps 的内容会被重新渲染 + 重新拷贝 60 次/秒，**GPU 白烧约 2.5 倍**（实测 80~90% 对 48%）；
- 60 次发布里混着 24 次真内容，采样相位一直在漂，60Hz 上的 3:2 节奏被打乱成
  2/3/2/4 —— 眼睛看到的就是"**一跳一跳**"，而且**帧率数字看起来还挺高**。

所以**节流在引擎侧**，不在宿主侧：

```
宿主每个 tick：更新几何（导出尺寸 / DPI）+ 从帧槽取最新一帧   ← 60Hz，很便宜
引擎 pump_frame：schedule.frame_due() 到点才渲一帧并发布      ← 周期 = FrameRate
引擎主循环：Auto 时容器声明变了 / 手动改设置时更新周期
```

`Auto` 的周期由 `core/schedule.rs::interval_for_source` 算（源间隔 × 0.95，夹在 16.7~50ms），
`Fps30` / `Fps60` 直接取固定周期；机制是同一个文件里的 `Tick`。三件事不能改：

1. **计划时间要累加**（`next += every`）。写成"从现实时刻重新起算"会从当前唤醒往上取整，
   41.7ms 落在 16.7ms 的网格上永远变成 50ms —— 24fps 被压成 20fps。
2. **落后太多只补一次**（窗口被遮挡、机器卡一下之后不能爆发式补跑）。

3. **60Hz 输出要和宿主的取帧对齐**：周期等于宿主刷新周期时两个等周期时钟会拍频，所以
   `pump_frame` 用上屏计数（`FrameSlot::painted`）做背压 + 相位伺服 —— 撞到"上一帧还在飞"就把
   下一拍推后 3ms，但**照常发帧**（只是修正相位，不是等待；纯等待会一起卡在坏稳定点上）。

都有测试：`cargo test --lib schedule`。

宿主是 60Hz 的帧时钟，它**不判断节奏**，只负责把几何送过去、把最新一帧取走；渲不渲由引擎
自己按节拍（+ 上屏计数的伺服）决定。这样三平台共用同一条出帧路径，也不会出现"宿主和引擎各排
一次程"互相拍频。

## 6. 常见报错

| 报错 | 原因 / 处理 |
| --- | --- |
| `Patched Linux libass is missing at … Run bash scripts/build_linux_libass.sh first` | 没备前置 → 跑 `scripts/prepare-linux-deps.sh` |
| `Linux audio requires libpulse development files` | 缺 `libpulse-dev` / `libpulse` |
| `Linux GPU interop requires Vulkan development headers` | 缺 `vulkan-headers` / `libvulkan-dev` |
| `Linux GPU interop requires FFmpeg 8 development headers` | FFmpeg 版本太旧；要 8.x 的开发包 |
| `no method named set_external_initial_usage` | `Cargo.toml` 里没有 `[patch.crates-io]`，或 tag 与 erika 不一致 → 按 §2.1 补上，再 `cargo update -p wgpu-hal --precise 29.0.3` |
| `path override for crate wgpu-hal has altered the original list of dependencies` | 你在 `.cargo/config.toml` 里用了 `paths` 覆盖 → 删掉它，改用 `[patch.crates-io]`（§2.1） |
| 画面黑但 `frames` 在涨 | 控件的 dma-buf 导入失败：看 `status.error` 与一次性日志 |
