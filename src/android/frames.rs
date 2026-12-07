//! Android 的"帧载荷"：**一块窗口**，不是一帧像素。
//!
//! 和另外两个平台对齐的是**分层位置**（平台专属、只有本平台编译的那一块），
//! 但内容不对称 —— 这一点要写清楚，免得后来的人以为漏了什么：
//!
//! | 平台 | 引擎交给我们什么 | 我们交给宿主什么 |
//! |---|---|---|
//! | Linux（`linux/frames.rs`） | `DmabufFrame`（线性 dma-buf） | `GdkDmabufTexture` |
//! | Windows（`windows/frames.rs`） | `SharedTexture`（D3D11 共享纹理） | `ID2D1Bitmap1` |
//! | **Android（本文件）** | **什么都不交** | **`NativeWindow`（一块 `ANativeWindow`）** |
//!
//! Android 上 erika 走的是 `PlatformSurface::Wgpu(AndroidNativeWindow)`：
//! 它自己建 Vulkan swapchain，**每帧直接提交到窗口**。我们这边既拿不到帧、
//! 也不需要贴图 —— 所以：
//!
//! - `core/source.rs` 的 [`FrameImage`] **没有** Android 变体（帧槽在 Android 上永远是空的）；
//! - `core/engine/render.rs` 的 Android 分支只调 `render_tick`，不 publish；
//! - 本文件唯一的类型是 [`NativeWindow`]，它描述"往哪儿画"。
//!
//! # 引用计数（这一层唯一需要小心的事）
//!
//! - `ANativeWindow_fromSurface` 返回一份**新**引用（refcount +1）；
//! - 控件的 `SurfaceView` 换 surface / 销毁时，那份引用要还（`Drop` 替我们做）；
//! - 命令是**异步**的：`surfaceCreated` 之后可能立刻来 `surfaceDestroyed`，
//!   所以发命令时要**再 acquire 一份**随命令走（[`NativeWindow::acquire`]），
//!   否则引擎处理命令时指针可能已经失效；
//! - erika 的 `attach_surface` 内部**还会自己 acquire**（渲染器一份 + 恢复通道一份，
//!   见上游 `renderer/wgpu.rs`），所以它不接管我们这两份中的任何一份。

use std::ffi::c_void;

use nsh::jni::{JNIEnv, objects::JObject, sys::jobject};

/// 一份 `ANativeWindow` 引用。`Drop` 即 `ANativeWindow_release`。
///
/// **故意不实现 `Clone`**：多一份引用必须显式 [`acquire`](Self::acquire)，
/// 这样"每一份都恰好有一个 owner"靠类型就成立，而不是靠记性。
pub(crate) struct NativeWindow(*mut c_void);

// SAFETY: 裸指针不是 `Send`，但这里的约定是**独占所有权**：同一时刻只有一份包装
// 被一个线程持有，跨线程只是**移交**而不是共享。`Sync` 故意不实现 —— 没有任何
// 需要"多线程同时读同一份句柄"的场景。
unsafe impl Send for NativeWindow {}

impl NativeWindow {
    /// 从一块 `Surface` 拿一份新引用（refcount +1）。
    ///
    /// `None` = 拿不到（surface 已失效 / 不是 BufferQueue 的 surface）。
    pub(crate) fn from_surface(env: &mut JNIEnv<'_>, surface: &JObject<'_>) -> Option<Self> {
        // SAFETY: `surface` 是同一线程里活着的局部引用（回调参数给的那块）；
        // 返回的是 NDK 新加出来的一份引用，所有权归我们。
        let raw = unsafe { ANativeWindow_fromSurface(env.get_raw(), surface.as_raw()) };
        (!raw.is_null()).then_some(Self(raw))
    }

    /// 再来一份引用（refcount +1）。发异步命令时用它，避免"命令还没处理，控件先把引用还了"。
    pub(crate) fn acquire(&self) -> Self {
        // SAFETY: 拿着 `self` 就说明这份引用还有效。
        unsafe { ANativeWindow_acquire(self.0) }
        Self(self.0)
    }

    /// 裸指针。**只用来**交给 erika（它内部会自己 acquire）；不要存它、不要拿它比身份。
    pub(crate) fn raw(&self) -> *mut c_void {
        self.0
    }

    /// 地址，只用来判断"是不是同一块窗口"（用于决定 `resize_surface` 还是重新 attach）。
    ///
    /// 我们自己持有引用期间窗口对象不会释放，所以地址不会被复用，没有 ABA 问题 ——
    /// 和 Windows 那边用纹理指针判断"同一张"是同一个道理。
    pub(crate) fn addr(&self) -> usize {
        self.0 as usize
    }
}

impl std::fmt::Debug for NativeWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NativeWindow({:p})", self.0)
    }
}

impl Drop for NativeWindow {
    fn drop(&mut self) {
        // SAFETY: 这份引用是我们独占的，且只会在这里释放一次。
        unsafe { ANativeWindow_release(self.0) }
    }
}

// NDK（`libandroid.so`）里的三个符号。**不引 `ndk-sys`**：我们只要这三个。
// `#[link(name = "android")]` 让链接器直接找设备上的系统库。
#[link(name = "android")]
unsafe extern "C" {
    /// `Surface` → 一份**新**的 `ANativeWindow` 引用（用完必须 release）。
    fn ANativeWindow_fromSurface(env: *mut nsh::jni::sys::JNIEnv, surface: jobject) -> *mut c_void;
    fn ANativeWindow_acquire(window: *mut c_void);
    fn ANativeWindow_release(window: *mut c_void);
}
