//! `erika.video` 的画面控件（Windows）：把 erika 的 **D3D11 共享纹理**画进 NSH 的 D2D 上下文。
//!
//! 和 Linux 那份的区别是"接缝在哪"，不是"这个控件长什么样"：
//!
//! | | Linux（`linux/native_view.rs`） | Windows（本文件） |
//! |---|---|---|
//! | 宿主给什么 | 交一个 `gtk::Widget` 上去 | 每帧调 `draw(&ID2D1DeviceContext, size)` |
//! | 一帧从哪来 | erika 导出线性 dma-buf | erika 发布 `MISC_SHARED` 快照 |
//! | 怎么上屏 | `GdkDmabufTexture` 贴到 `gtk::Picture` | `OpenSharedResource` → `CreateBitmapFromDxgiSurface` → `DrawBitmap` |
//! | 谁驱动 | GTK frame clock 的 tick（**只取货**） | ticker 线程等 DWM 合成帧（`DwmFlush`；失败退化为 ~16.7ms sleep）后发 `display_tick`；出不出由引擎 `content_due()` 判 |
//!
//! ## 一帧的路径
//!
//! ```text
//! 引擎线程（自驱，按 schedule 的帧节拍）：
//!  render_tick → 发布 MISC_SHARED 快照（只写帧槽，不叫醒宿主）
//! ticker 线程（每 vsync）：display_tick → 发现 generation 变化 → ctx.redraw()
//!                                                                        ↓
//! NSH 调 draw(dc, size)
//!  ├ 从 dc 反查 NSH 的 D3D11 device（ID2D1Device2::GetDxgiDevice → GetParent）
//!  ├ 算物理像素尺寸 + 视频比例的内接矩形 → source.set_canvas(..)  ← 几何是输入，不是请求
//!  ├ frame_snapshot()：generation 变了才重建（QI → GetSharedHandle → OpenSharedResource
//!  │                                       → IDXGISurface → CreateBitmapFromDxgiSurface）
//!  └ DrawBitmap 到控件中间（letterbox 由我们自己留边）
//!
//! 没有周期性时钟：没人叫就不画，画完就停（暂停 = 零重绘）。
//! ```
//!
//! ## 为什么这么绕
//!
//! erika 的 d3d11 渲染器**没有** `export_frame_texture`（那是 Metal / Linux Vulkan 才有的
//! 通用导出接口），所以 Windows 只能借它给 Flutter 准备的那条出口。整条链是 GPU→GPU、
//! 不过 CPU；代价是上游为了交出一张"不可变 + GPU 完成态"的图，每帧多做一次
//! `CopyResource` + 一次 `wait_for_gpu`。可选的上游改法（`_NTHANDLE` + fence）见
//! `docs/api.md`「已知限制」。

use nsh_core::JsonValue;
use nsh_platform_windows::{
    ComponentContext, ComponentFactory, NativeComponent,
    windows::{
        Win32::Graphics::{
            Direct2D::{
                Common::{D2D_RECT_F, D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT},
                D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_INTERPOLATION_MODE_LINEAR,
                ID2D1Bitmap1, ID2D1Device2, ID2D1DeviceContext,
            },
            Direct3D11::{ID3D11Device, ID3D11Texture2D},
            Dxgi::{
                Common::DXGI_FORMAT_B8G8R8A8_UNORM, IDXGIDevice, IDXGIDeviceSubObject,
                IDXGIResource, IDXGISurface,
            },
        },
        core::Interface,
    },
};
use std::rc::Rc;
use std::cell::{Cell, RefCell};

use std::time::Duration;

use crate::core::source::export_size;
use crate::core::source::{CanvasSize, FrameImage, ViewSource};

/// 注册用的工厂。
pub(crate) fn factory() -> ComponentFactory {
    Rc::new(|cx: ComponentContext| -> Box<dyn NativeComponent> { Box::new(ErikaView::new(cx)) })
}

/// erika 的画面控件（Windows）。
///
/// 只认一个 prop：`source`（要显示的帧源号）。控件不自建引擎、也不控制播放。
pub struct ErikaView {
    source: Option<ViewSource>,
    /// 绑定/换源以及 vsync ticker 请求重绘用。
    cx: ComponentContext,
    /// 当前贴着的纹理。设备/画面代号变了就整块重做（`draw` 拿的是 `&self`，所以要 RefCell）。
    cache: RefCell<Option<FrameCache>>,
    /// 已经报过"拿不到 NSH 的 D3D11 device"（只报一次，别每帧刷屏）。
    device_failed: Cell<bool>,
    /// 已经报过"打开共享纹理失败"。
    open_failed: Cell<bool>,
    /// "第一帧"日志只打一次。
    first_frame: Cell<bool>,
    /// **vsync**：Windows 没有可用的 frame clock，由这个线程等 DWM 合成帧（或兜底定时器）
    /// 后敲一次门。
    ///
    /// 换绑 / 卸载时 drop 掉它（线程最多一帧后自己退出）。
    ticker: Option<Ticker>,
}

/// vsync：每次等到下一帧（`DwmFlush`）后：敲引擎的 `display_tick()`，再看帧槽的代号
/// 有没有前进；前进了就 `redraw()` 请宿主去 `draw()` 取货（和 Linux GTK tick 回调
/// "display_tick + frame_snapshot" 同一个模型）。
///
/// 引擎发布不再叫醒宿主（`FrameSlot` 的 waker 已移除）：宿主每个 vsync 自己来发现新帧。
/// 没有这个线程的话，Windows 的 `draw` 是按需调用的，没人会来拉帧。
///
/// 不用固定 `sleep(16ms)`：它是 62.5Hz，会和 60Hz 显示器拍频；而且 Win32 定时器默认
/// ~15.6ms 粒度，`sleep` 会随机多睡一拍。`DwmFlush` 直接等下一次合成帧（60Hz 就是
/// 16.67ms），对齐真正的显示节奏。
struct Ticker {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for Ticker {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        // 不 join：UI 线程上不阻塞，线程最多一帧后自己看到标志退出。
    }
}

impl Ticker {
    /// 没有 DWM 合成（锁屏 / 远程会话等，`DwmFlush` 失败）时的兜底周期。
    /// 16.667ms = 60Hz；比引擎的 16ms 上限略大，每拍都能过。
    const FALLBACK_PERIOD: Duration = Duration::from_nanos(16_666_667);

    /// 等到下一帧。`DwmFlush` 失败说明没有可等的合成帧，退回固定周期。
    fn wait_for_frame() {
        // SAFETY: 无参 Win32 调用，不涉及指针。
        let result =
            unsafe { nsh_platform_windows::windows::Win32::Graphics::Dwm::DwmFlush() };
        if result.is_err() {
            std::thread::sleep(Self::FALLBACK_PERIOD);
        }
    }

    fn start(source: ViewSource, cx: ComponentContext) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&stop);
        let spawned = std::thread::Builder::new()
            .name("erika-video-tick".to_owned())
            .spawn(move || {
                let mut last_generation = source.frame_generation();
                while !flag.load(Ordering::Relaxed) {
                    if !source.is_alive() {
                        break;
                    }
                    Self::wait_for_frame();
                    source.display_tick();
                    let generation = source.frame_generation();
                    if generation != last_generation {
                        last_generation = generation;
                        cx.redraw();
                    }
                }
            });
        if let Err(error) = spawned {
            log::warn!("erika.video(windows): tick 线程起不来: {error}");
        }
        Self { stop }
    }
}

/// 一张已经能画的帧：打开的纹理 + 包在它上面的 D2D 位图。
struct FrameCache {
    /// 帧槽里的代号（`generation`），变了说明有新画面。
    generation: u64,
    /// 建这张位图用的 D2D 上下文。NSH 换 dc（设备重置）时它就会变，变了必须重建。
    dc: usize,
    /// 纹理本身要一起活着：位图是包在它的 DXGI surface 上的。
    _texture: ID3D11Texture2D,
    bitmap: ID2D1Bitmap1,
    /// 纹理尺寸（物理像素），用来算 letterbox。
    size: (u32, u32),
}

impl ErikaView {
    /// 建一个还没有帧源的控件（`set_prop("source", …)` 之后才开始出画面）。
    pub fn new(cx: ComponentContext) -> Self {
        Self {
            source: None,
            cx,
            cache: RefCell::new(None),
            device_failed: Cell::new(false),
            open_failed: Cell::new(false),
            first_frame: Cell::new(false),
            ticker: None,
        }
    }
}

impl Drop for ErikaView {
    fn drop(&mut self) {
        // 控件卸载：先停 vsync ticker，再告诉引擎没有控件接货了。
        self.ticker.take();
        if let Some(source) = self.source.take() {
            source.set_host_attached(false);
        }
    }
}

impl NativeComponent for ErikaView {
    /// NSH 每帧调它把画面画上去：**只取货，不要帧**（出不出帧是引擎自己的事）。
    fn draw(&self, dc: &ID2D1DeviceContext, size: (f32, f32)) {
        let Some(source) = self.source.as_ref() else {
            return;
        };
        // 播放句柄全部 drop 了：控件收工，别再要帧。
        if !source.is_alive() {
            return;
        }

        // NSH 的 dc 以逻辑点为单位；出帧要物理像素。
        let scale = dpi_scale(dc);
        let width = (size.0 as f64 * scale).round().max(1.0) as u32;
        let height = (size.1 as f64 * scale).round().max(1.0) as u32;

        // 和 Linux 同一套几何（`export_size`）：默认渲染视频比例的那块内接矩形；
        // 设了画布比例（`ErikaPlayer::set_canvas_aspect`）就按固定比例、内部留黑。
        // Windows 上这个值还有第二个作用 —— 引擎线程拿它去 attach/resize 出图面
        // （见 `core/engine/render.rs::ensure_win_surface`），所以快照本身就是内接矩形大小，
        // 弹幕/字幕的排版视口也跟 Linux 的 `PlayRes` 一致。
        let aspect = source.aspect().ratio().or(source.video_aspect());
        let export = export_size(aspect, width, height);

        source.set_canvas_size(CanvasSize { export, scale });

        // 取帧：代号变了（或者换了 dc = 设备重置过）才重建位图 —— 建一次要 QI +
        // OpenSharedResource，不能每帧做。
        let (generation, image) = source.frame_snapshot();
        let mut cache = self.cache.borrow_mut();
        let stale = match cache.as_ref() {
            Some(current) => current.generation != generation || current.dc != dc.as_raw() as usize,
            None => image.is_some(),
        };
        let mut painted = false;
        if stale {
            *cache = None;
            if let Some(image) = image.as_deref() {
                *cache = self.rebuild(dc, image, generation);
                painted = cache.is_some();
                if painted {
                    source.mark_taken(); // 真的换上新帧了 = 上屏一次
                }
            }
        }

        // 摆位：视频比例内接控件、居中，多出来的留黑（和 Linux 的 ContentFit::Contain 一致）。
        // 窗口每次重绘都要重画这一帧（NSH 画的是整棵场景树），所以这里不是"新帧才画"。
        if let Some(current) = cache.as_ref() {
            let dest = fit_rect(size, current.size);
            // SAFETY: 调用 NSH 传进来的活上下文；位图与它建在同一个 device 上。
            unsafe {
                dc.DrawBitmap(
                    &current.bitmap,
                    Some(&dest),
                    1.0,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None,
                    None,
                );
            }
        }
        drop(cache);

        // 这里**不再自己续帧**。`draw` 是 NSH 按需调用的；新帧由控件的 vsync ticker
        // 在下一个显示帧发现 generation 变化后 `redraw()` 触发（见 `Ticker::start`）。
    }

    /// 平台层唯一认识的 prop：`source`（要显示的帧源号）。
    ///
    /// 控制类 prop（`playing` / `muted` / `volume` / `rate`）在组件层就被翻译成引擎命令了，
    /// 不经过这里。
    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        if name != "source" {
            return;
        }
        // `null` = "还没有号"（引擎正在异步创建）：保持现状，不解绑也不报错。
        let Some(id) = value.and_then(JsonValue::as_u64) else {
            return;
        };
        // 换绑/解绑：旧位图立刻作废（它属于上一个帧源，甚至可能已经死了）。
        *self.cache.borrow_mut() = None;
        self.first_frame.set(false);
        self.open_failed.set(false);
        match ViewSource::resolve(id) {
            Some(source) => {
                if let Some(previous) = self.source.replace(source.clone()) {
                    previous.set_host_attached(false);
                }
                source.set_host_attached(true);
                // 换源 = 旧 ticker 停、新的起（它只持有 `ViewSource` 的句柄）。
                self.ticker = Some(Ticker::start(source, self.cx.clone()));
                self.cx.redraw();
            }
            None => {
                self.ticker = None; // 没有源就别再敲门了
                if let Some(previous) = self.source.take() {
                    previous.set_host_attached(false);
                }
                log::warn!("erika.video: source={id} 找不到帧源（句柄已经被 drop 了？）");
            }
        }
    }
}

impl ErikaView {
    /// 把一帧共享纹理变成 D2D 位图。失败时返回 `None`（只报一次）。
    fn rebuild(
        &self,
        dc: &ID2D1DeviceContext,
        image: &FrameImage,
        generation: u64,
    ) -> Option<FrameCache> {
        let Some(shared) = image.as_shared_texture() else {
            self.fail_once(
                &self.open_failed,
                "帧载荷不是共享纹理（引擎侧还是旧路径？）",
            );
            return None;
        };
        let Some(device) = d3d_device(dc) else {
            self.fail_once(
                &self.device_failed,
                "从 D2D 上下文拿不到 D3D11 device —— 这个宿主的合成链路不支持外部纹理",
            );
            return None;
        };
        let resource: IDXGIResource = match shared.resource() {
            Some(resource) => resource,
            None => {
                self.fail_once(
                    &self.open_failed,
                    "共享纹理不支持 IDXGIResource（没有共享句柄）",
                );
                return None;
            }
        };
        // SAFETY: 句柄来自活着的快照纹理；`OpenSharedResource` 在同 adapter 的 device 上打开它。
        let texture = unsafe {
            let handle = match resource.GetSharedHandle() {
                Ok(handle) if !handle.is_invalid() => handle,
                Ok(_) => {
                    self.fail_once(&self.open_failed, "GetSharedHandle 返回空句柄");
                    return None;
                }
                Err(e) => {
                    self.fail_once(&self.open_failed, &format!("GetSharedHandle 失败: {e}"));
                    return None;
                }
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            if let Err(e) = device.OpenSharedResource(handle, &mut texture) {
                self.fail_once(
                    &self.open_failed,
                    &format!("OpenSharedResource 失败（erika 与 NSH 是不是不在同一块 GPU？）: {e}"),
                );
                return None;
            }
            texture?
        };

        // SAFETY: 纹理是这张位图唯一的持有者（`_texture` 一起存着），D2D 只借用它的 surface。
        let bitmap = unsafe {
            let surface: IDXGISurface = match texture.cast() {
                Ok(surface) => surface,
                Err(e) => {
                    self.fail_once(&self.open_failed, &format!("纹理转 IDXGISurface 失败: {e}"));
                    return None;
                }
            };
            let properties = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                colorContext: std::mem::ManuallyDrop::new(None),
            };
            match dc.CreateBitmapFromDxgiSurface(&surface, Some(&properties)) {
                Ok(bitmap) => bitmap,
                Err(e) => {
                    self.fail_once(
                        &self.open_failed,
                        &format!("CreateBitmapFromDxgiSurface 失败: {e}"),
                    );
                    return None;
                }
            }
        };

        let size = unsafe { bitmap.GetPixelSize() };
        if !self.first_frame.replace(true) {
            log::info!(
                "erika.video: 第一帧共享纹理 {}x{}（{:#x}）",
                size.width,
                size.height,
                shared.raw() as usize
            );
        }
        Some(FrameCache {
            generation,
            dc: dc.as_raw() as usize,
            _texture: texture,
            bitmap,
            size: (size.width, size.height),
        })
    }

    /// 记一次失败：日志一次 + **上报引擎**。
    ///
    /// 上报很关键：引擎写进 `ErikaStatus::error` 并发 Error 事件，调用者据此知道出画失败。
    /// 不报的话（之前就是这样）调用者什么都看不到，而且我们会每帧默默重试 OpenSharedResource。
    fn fail_once(&self, flag: &Cell<bool>, message: &str) {
        if !flag.replace(true) {
            log::warn!("erika.video: {message}");
            if let Some(source) = self.source.as_ref() {
                source.report_video_unavailable(message.to_owned());
            }
        }
    }
}

/// 从 D2D 上下文反查 NSH 的 D3D11 device。
///
/// 两条路都试：`ID2D1Device2::GetDxgiDevice()`（Win10+ 的 D2D 设备都实现）优先，
/// 失败就退回"当前 target 的 DXGI surface → 它的 device"。都不通用就返回 `None`，
/// 控件只报一次、上报引擎，然后什么也不画（由调用者决定怎么办）。
fn d3d_device(dc: &ID2D1DeviceContext) -> Option<ID3D11Device> {
    // SAFETY: 都是对活的 COM 对象做查询，不转移所有权。
    unsafe {
        if let Ok(device) = dc.GetDevice()
            && let Ok(device2) = device.cast::<ID2D1Device2>()
            && let Ok(dxgi) = device2.GetDxgiDevice()
            && let Ok(d3d) = dxgi.GetParent::<ID3D11Device>()
        {
            log_adapter_once(&dxgi);
            return Some(d3d);
        }
        // 兜底：target 位图背后的 DXGI surface 也是同一个 device 的。
        if let Ok(target) = dc.GetTarget()
            && let Ok(bitmap) = target.cast::<ID2D1Bitmap1>()
            && let Ok(surface) = bitmap.GetSurface()
            && let Ok(sub_object) = surface.cast::<IDXGIDeviceSubObject>()
            && let Ok(d3d) = sub_object.GetDevice::<ID3D11Device>()
        {
            return Some(d3d);
        }
    }
    None
}

/// 打一次 NSH 那边的显卡信息 —— 真机排查"是不是同一块 GPU"时第一眼要看这个。
fn log_adapter_once(dxgi: &IDXGIDevice) {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: 查询活的 device 的 adapter，只读。
        unsafe {
            let Ok(adapter) = dxgi.GetAdapter() else {
                return;
            };
            let Ok(desc) = adapter.GetDesc() else {
                return;
            };
            let end = desc
                .Description
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..end]);
            log::info!(
                "erika.video: NSH 的 D3D11 adapter = {name} (luid={:#x}:{:#x})",
                desc.AdapterLuid.HighPart as u32,
                desc.AdapterLuid.LowPart
            );
        }
    });
}

/// DPI 缩放：NSH 的 dc 是逻辑点，出帧要物理像素。
fn dpi_scale(dc: &ID2D1DeviceContext) -> f64 {
    let mut dpi_x = 96.0_f32;
    let mut dpi_y = 96.0_f32;
    // SAFETY: 只读查询。
    unsafe { dc.GetDpi(&mut dpi_x, &mut dpi_y) };
    if dpi_x.is_finite() && dpi_x > 0.0 {
        f64::from(dpi_x) / 96.0
    } else {
        1.0
    }
}

/// 视频在控件里的摆放矩形（D2D 矩形，单位**逻辑点**）：内接 + 居中，多出来的留黑。
fn fit_rect(size: (f32, f32), video: (u32, u32)) -> D2D_RECT_F {
    let aspect = (video.0 > 0 && video.1 > 0).then(|| video.0 as f32 / video.1 as f32);
    let (width, height) = crate::core::source::fit_size(aspect, size.0, size.1);
    let (left, top) = ((size.0 - width) / 2.0, (size.1 - height) / 2.0);
    D2D_RECT_F {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}
