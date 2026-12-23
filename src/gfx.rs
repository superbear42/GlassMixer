//! 繪圖層。畫面由兩層疊起來，全部在顯示卡上合成：
//!
//!   1. 玻璃：Windows 合成器的 HostBackdropBrush，會即時模糊視窗「後面」的畫面
//!   2. 內容：Direct2D 畫的滑桿、文字、反光，放在支援透明的交換鏈上

use crate::lang::t;
use windows::core::{w, Interface, Result, BOOL};
use windows::System::DispatcherQueueController;
use windows::Win32::Foundation::{HANDLE, HMODULE, HWND};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::WinRT::Composition::{ICompositorDesktopInterop, ICompositorInterop};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::WinRT::{DispatcherQueueOptions, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT};
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;
use windows_numerics::{Matrix3x2, Vector2, Vector3};

pub type Color = [f32; 4];

thread_local!(static STAGE: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") });
/// 記下啟動到哪一步，失敗時顯示在錯誤訊息裡，方便查問題。
pub fn stage(s: &'static str) {
    STAGE.set(s);
}
pub fn failed_at() -> &'static str {
    match STAGE.get() {
        "" => t("建立視窗", "creating the window"),
        stage => stage,
    }
}

pub fn v2(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
    pub fn inset(&self, d: f32) -> Self {
        Self::new(self.x + d, self.y + d, self.w - 2.0 * d, self.h - 2.0 * d)
    }
    pub fn center(&self) -> (f32, f32) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
    fn d2d(&self) -> D2D_RECT_F {
        D2D_RECT_F { left: self.x, top: self.y, right: self.x + self.w, bottom: self.y + self.h }
    }
    fn rounded(&self, r: f32) -> D2D1_ROUNDED_RECT {
        let r = r.min(self.w / 2.0).min(self.h / 2.0).max(0.0);
        D2D1_ROUNDED_RECT { rect: self.d2d(), radiusX: r, radiusY: r }
    }
}

fn color(c: Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: c[0], g: c[1], b: c[2], a: c[3] }
}

/// 合成器與玻璃層。顯示卡重置時這部分不用重建。
pub struct Glass {
    _queue: Option<DispatcherQueueController>,
    _target: DesktopWindowTarget,
    compositor: Compositor,
    root: ContainerVisual,
    backdrop: SpriteVisual,
    shape: CompositionRoundedRectangleGeometry,
    content: SpriteVisual,
}

impl Glass {
    pub fn new(hwnd: HWND) -> Result<Self> {
        unsafe {
            // 告訴 DWM：這個視窗要用「後方畫面」筆刷（DWMWA_USE_HOSTBACKDROPBRUSH = 17）
            let on = BOOL(1);
            let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(17), &on as *const _ as _, 4);

            let queue = dispatcher_queue()?;
            let compositor = Compositor::new()?;
            let target = compositor.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, true)?;
            let root = compositor.CreateContainerVisual()?;
            target.SetRoot(&root)?;

            let backdrop = compositor.CreateSpriteVisual()?;
            backdrop.SetBrush(&compositor.CreateHostBackdropBrush()?)?;
            let shape = compositor.CreateRoundedRectangleGeometry()?;
            backdrop.SetClip(&compositor.CreateGeometricClipWithGeometry(&shape)?)?;
            root.Children()?.InsertAtBottom(&backdrop)?;

            let content = compositor.CreateSpriteVisual()?;
            root.Children()?.InsertAtTop(&content)?;
            Ok(Self { _queue: Some(queue), _target: target, compositor, root, backdrop, shape, content })
        }
    }

    fn attach(&self, swap: &IDXGISwapChain1, w: u32, h: u32) -> Result<()> {
        unsafe {
            let surface = self.compositor.cast::<ICompositorInterop>()?.CreateCompositionSurfaceForSwapChain(swap)?;
            let brush = self.compositor.CreateSurfaceBrushWithSurface(&surface)?;
            brush.SetStretch(CompositionStretch::None)?;
            brush.SetHorizontalAlignmentRatio(0.0)?;
            brush.SetVerticalAlignmentRatio(0.0)?;
            self.content.SetBrush(&brush)?;
            self.content.SetSize(v2(w as f32, h as f32))
        }
    }

    /// 更新玻璃的大小、圓角、模糊程度，以及整體的淡入淡出。單位都是實際像素。
    pub fn update(&self, w: f32, h: f32, radius: f32, blur: f32, intro: f32) {
        let _ = (|| -> Result<()> {
            let size = v2(w, h);
            self.backdrop.SetSize(size)?;
            self.shape.SetSize(size)?;
            self.shape.SetCornerRadius(v2(radius, radius))?;
            self.backdrop.SetOpacity(blur.clamp(0.0, 1.0))?;
            self.root.SetOpacity(intro.clamp(0.0, 1.0))?;
            let s = 0.94 + 0.06 * intro;
            self.root.SetCenterPoint(Vector3 { X: w / 2.0, Y: h / 2.0, Z: 0.0 })?;
            self.root.SetScale(Vector3 { X: s, Y: s, Z: 1.0 })
        })();
    }
}

/// 合成器需要這條執行緒有「派送佇列」。執行時才載入，舊系統沒有這個 DLL 也不會打不開。
unsafe fn dispatcher_queue() -> Result<DispatcherQueueController> {
    type Create = unsafe extern "system" fn(DispatcherQueueOptions, *mut *mut core::ffi::c_void) -> windows::core::HRESULT;
    let dll = LoadLibraryW(w!("coremessaging.dll"))?;
    let f = GetProcAddress(dll, windows::core::s!("CreateDispatcherQueueController")).ok_or_else(windows::core::Error::from_thread)?;
    let create: Create = std::mem::transmute(f);
    let options = DispatcherQueueOptions {
        dwSize: size_of::<DispatcherQueueOptions>() as u32,
        threadType: DQTYPE_THREAD_CURRENT,
        apartmentType: DQTAT_COM_NONE,
    };
    let mut raw = std::ptr::null_mut();
    create(options, &mut raw).ok()?;
    Ok(DispatcherQueueController::from_raw(raw))
}

/// 一組漸層色標。
pub type Stops = ID2D1GradientStopCollection;

/// 向量小圖示（都畫在 24×24 的格子裡）。
struct Shapes {
    speaker: ID2D1PathGeometry1,
    waves: [ID2D1PathGeometry1; 3],
    pin: ID2D1PathGeometry1,
    half: ID2D1PathGeometry1,
    round: ID2D1StrokeStyle1,
}

pub struct Gfx {
    pub glass: Option<Glass>,
    d2d: ID2D1DeviceContext,
    swap: IDXGISwapChain1,
    /// 顯示卡準備好接下一張畫面時會亮的信號；系統不支援時是空的
    pub waitable: HANDLE,
    dwrite: IDWriteFactory,
    brush: ID2D1SolidColorBrush,
    shapes: Shapes,
    pub fonts: Fonts,
    base: Matrix3x2,
    #[cfg(feature = "demo")]
    wall: Option<(ID2D1Bitmap1, ID2D1BitmapBrush)>,
}

pub struct Fonts {
    pub title: IDWriteTextFormat,
    pub body: IDWriteTextFormat,
    pub small: IDWriteTextFormat,
    pub number: IDWriteTextFormat,
    pub center: IDWriteTextFormat,
}

impl Gfx {
    /// `w`、`h` 是畫布的實際像素大小；`dpi` 是螢幕縮放（96 = 100%）。
    pub fn new(hwnd: HWND, glass: Option<Glass>, w: u32, h: u32, dpi: f32) -> Result<Self> {
        unsafe {
            stage(t("建立 Direct3D 裝置", "creating the Direct3D device"));
            let d3d = create_device()?;
            let dxgi: IDXGIDevice1 = d3d.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;

            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w,
                Height: h,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: if glass.is_some() { DXGI_SCALING_STRETCH } else { DXGI_SCALING_NONE },
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: if glass.is_some() { DXGI_ALPHA_MODE_PREMULTIPLIED } else { DXGI_ALPHA_MODE_IGNORE },
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
                ..Default::default()
            };
            stage(t("建立交換鏈", "creating the swap chain"));
            let swap: IDXGISwapChain1 = match &glass {
                Some(g) => {
                    let s = factory.CreateSwapChainForComposition(&d3d, &desc, None)?;
                    g.attach(&s, w, h)?;
                    s
                }
                // 合成器不能用時的退路：一般視窗，沒有模糊
                None => factory.CreateSwapChainForHwnd(&d3d, hwnd, &desc, None, None)?,
            };
            let mut waitable = HANDLE::default();
            if let Ok(s) = swap.cast::<IDXGISwapChain2>() {
                // 只排一張畫面，滑鼠到畫面的延遲最低
                let _ = s.SetMaximumFrameLatency(1);
                waitable = s.GetFrameLatencyWaitableObject();
            }

            stage(t("建立 Direct2D", "creating Direct2D"));
            let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d2d = factory.CreateDevice(&dxgi)?.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let surface: IDXGISurface = swap.GetBuffer(0)?;
            let target = d2d.CreateBitmapFromDxgiSurface(
                &surface,
                Some(&D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: if glass.is_some() { D2D1_ALPHA_MODE_PREMULTIPLIED } else { D2D1_ALPHA_MODE_IGNORE },
                    },
                    dpiX: dpi,
                    dpiY: dpi,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                    ..Default::default()
                }),
            )?;
            d2d.SetTarget(&target);
            d2d.SetDpi(dpi, dpi);
            d2d.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE); // 透明底不能用 ClearType

            let brush = d2d.CreateSolidColorBrush(&color([1.0; 4]), None)?;
            stage(t("建立字型", "loading fonts"));
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let fonts = Fonts::new(&dwrite)?;
            let shapes = Shapes::new(&factory)?;
            #[cfg(feature = "demo")]
            let wall = load_wall(&d2d);
            Ok(Self {
                glass,
                d2d,
                swap,
                waitable,
                dwrite,
                brush,
                shapes,
                fonts,
                base: Matrix3x2::identity(),
                #[cfg(feature = "demo")]
                wall,
            })
        }
    }

    pub fn begin(&self) {
        unsafe {
            self.d2d.BeginDraw();
            self.d2d.SetTransform(&self.base);
            self.d2d.Clear(Some(&color(if self.glass.is_some() { [0.0; 4] } else { [0.10, 0.12, 0.16, 1.0] })));
        }
    }

    /// 送出畫面。`interval` 是每隔幾次螢幕更新換一張。失敗通常代表顯示卡重置，要重建。
    pub fn end(&self, interval: u32) -> Result<()> {
        unsafe {
            self.d2d.EndDraw(None, None)?;
            self.swap.Present(interval, DXGI_PRESENT(0)).ok()
        }
    }

    #[cfg(feature = "demo")]
    pub fn draw_wall(&self, r: Rect, radius: f32, blur: bool) {
        if let Some((sharp, blurred)) = &self.wall {
            unsafe {
                self.d2d.DrawBitmap(sharp, None, 1.0, D2D1_INTERPOLATION_MODE_LINEAR, None, None);
                if blur {
                    self.d2d.FillRoundedRectangle(&r.rounded(radius), blurred);
                }
            }
        }
    }

    // ---- 基本圖形 ----

    fn solid(&self, c: Color) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&color(c)) };
        &self.brush
    }

    pub fn fill(&self, r: Rect, radius: f32, c: Color) {
        if c[3] > 0.002 && r.w > 0.0 && r.h > 0.0 {
            unsafe { self.d2d.FillRoundedRectangle(&r.rounded(radius), self.solid(c)) }
        }
    }

    pub fn stroke(&self, r: Rect, radius: f32, width: f32, c: Color) {
        if c[3] > 0.002 {
            unsafe { self.d2d.DrawRoundedRectangle(&r.rounded(radius), self.solid(c), width, None) }
        }
    }

    pub fn circle(&self, x: f32, y: f32, r: f32, c: Color) {
        self.fill(Rect::new(x - r, y - r, r * 2.0, r * 2.0), r, c);
    }

    pub fn line(&self, a: (f32, f32), b: (f32, f32), width: f32, c: Color) {
        if c[3] > 0.002 {
            unsafe { self.d2d.DrawLine(v2(a.0, a.1), v2(b.0, b.1), self.solid(c), width, &self.shapes.round) }
        }
    }

    pub fn stops(&self, list: &[(f32, Color)]) -> Option<Stops> {
        // 測試用的 Wine 沒有幫漸層預乘透明度，測試版自己補；真正的 Windows 不需要
        #[cfg(feature = "demo")]
        let list: &Vec<(f32, Color)> = &list.iter().map(|(p, c)| (*p, [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]])).collect();
        let s: Vec<D2D1_GRADIENT_STOP> = list.iter().map(|(p, c)| D2D1_GRADIENT_STOP { position: *p, color: color(*c) }).collect();
        let target: &ID2D1RenderTarget = &self.d2d;
        unsafe { target.CreateGradientStopCollection(&s, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok() }
    }

    fn linear(&self, stops: &Stops, a: (f32, f32), b: (f32, f32), opacity: f32) -> Option<ID2D1LinearGradientBrush> {
        let p = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: v2(a.0, a.1), endPoint: v2(b.0, b.1) };
        let o = D2D1_BRUSH_PROPERTIES { opacity, transform: Matrix3x2::identity() };
        unsafe { self.d2d.CreateLinearGradientBrush(&p, Some(&o), stops).ok() }
    }

    pub fn fill_linear(&self, r: Rect, radius: f32, stops: &Stops, a: (f32, f32), b: (f32, f32), opacity: f32) {
        if opacity > 0.002 && r.w > 0.0 {
            if let Some(br) = self.linear(stops, a, b, opacity) {
                unsafe { self.d2d.FillRoundedRectangle(&r.rounded(radius), &br) }
            }
        }
    }

    pub fn stroke_linear(&self, r: Rect, radius: f32, width: f32, stops: &Stops, a: (f32, f32), b: (f32, f32), opacity: f32) {
        if opacity > 0.002 {
            if let Some(br) = self.linear(stops, a, b, opacity) {
                unsafe { self.d2d.DrawRoundedRectangle(&r.rounded(radius), &br, width, None) }
            }
        }
    }

    pub fn fill_radial(&self, r: Rect, radius: f32, stops: &Stops, c: (f32, f32), size: f32, opacity: f32) {
        if opacity > 0.002 {
            let p = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                center: v2(c.0, c.1),
                gradientOriginOffset: v2(0.0, 0.0),
                radiusX: size,
                radiusY: size,
            };
            let o = D2D1_BRUSH_PROPERTIES { opacity, transform: Matrix3x2::identity() };
            unsafe {
                if let Ok(br) = self.d2d.CreateRadialGradientBrush(&p, Some(&o), stops) {
                    self.d2d.FillRoundedRectangle(&r.rounded(radius), &br);
                }
            }
        }
    }

    pub fn clip(&self, r: Rect, draw: impl FnOnce()) {
        unsafe {
            self.d2d.PushAxisAlignedClip(&r.d2d(), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            draw();
            self.d2d.PopAxisAlignedClip();
        }
    }

    /// 以某點為中心縮放後再畫（按下滑桿時的微微放大）。
    pub fn scaled(&self, s: f32, center: (f32, f32), draw: impl FnOnce()) {
        unsafe {
            self.d2d.SetTransform(&Matrix3x2::scale_around(s, s, v2(center.0, center.1)));
            draw();
            self.d2d.SetTransform(&self.base);
        }
    }

    // ---- 文字與圖片 ----

    pub fn layout(&self, text: &str, format: &IDWriteTextFormat, w: f32, h: f32) -> Option<IDWriteTextLayout> {
        let t: Vec<u16> = text.encode_utf16().collect();
        unsafe { self.dwrite.CreateTextLayout(&t, format, w.max(1.0), h.max(1.0)).ok() }
    }

    pub fn text_width(&self, layout: &IDWriteTextLayout) -> f32 {
        let mut m = DWRITE_TEXT_METRICS::default();
        unsafe {
            let _ = layout.GetMetrics(&mut m);
        }
        m.width.min(m.layoutWidth)
    }

    pub fn text(&self, layout: &IDWriteTextLayout, x: f32, y: f32, c: Color) {
        if c[3] > 0.002 {
            unsafe {
                self.d2d.DrawTextLayout(
                    v2(x, y),
                    layout,
                    self.solid(c),
                    D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                )
            }
        }
    }

    pub fn bitmap(&self, w: u32, h: u32, bgra: &[u8]) -> Option<ID2D1Bitmap1> {
        let p = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        unsafe { self.d2d.CreateBitmap(D2D_SIZE_U { width: w, height: h }, Some(bgra.as_ptr() as _), w * 4, &p).ok() }
    }

    pub fn image(&self, b: &ID2D1Bitmap1, r: Rect, opacity: f32) {
        unsafe {
            self.d2d.DrawBitmap(b, Some(&r.d2d()), opacity, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
        }
    }

    // ---- 小圖示 ----

    fn in_box(&self, r: Rect, draw: impl FnOnce()) {
        unsafe {
            let mut old = Matrix3x2::identity();
            self.d2d.GetTransform(&mut old);
            let s = r.w / 24.0;
            let m = Matrix3x2 { M11: s, M12: 0.0, M21: 0.0, M22: s, M31: r.x, M32: r.y };
            self.d2d.SetTransform(&(m * old));
            draw();
            self.d2d.SetTransform(&old);
        }
    }

    /// 喇叭。音波數量隨音量變化；`mute` 0→1 時劃出一條斜線。
    pub fn icon_speaker(&self, r: Rect, c: Color, level: f32, mute: f32) {
        self.in_box(r, || unsafe {
            let dim = [c[0], c[1], c[2], c[3] * (1.0 - 0.35 * mute)];
            self.d2d.FillGeometry(&self.shapes.speaker, self.solid(dim), None);
            for (i, g) in self.shapes.waves.iter().enumerate() {
                let on = ((level * 3.0 - i as f32) * 2.5).clamp(0.0, 1.0) * (1.0 - mute);
                let a = c[3] * (0.16 + 0.84 * on) * (1.0 - mute);
                self.d2d.DrawGeometry(g, self.solid([c[0], c[1], c[2], a]), 1.7, &self.shapes.round);
            }
            self.slash(c, mute);
        });
    }

    fn slash(&self, c: Color, mute: f32) {
        if mute > 0.01 {
            let (a, b) = (4.5, 4.5 + 15.0 * mute);
            self.line((a, a), (b, b), 2.0, c);
        }
    }

    pub fn icon_slash(&self, r: Rect, c: Color, mute: f32) {
        self.in_box(r, || self.slash(c, mute));
    }

    pub fn icon_pin(&self, r: Rect, c: Color, on: f32) {
        self.in_box(r, || unsafe {
            self.d2d.FillGeometry(&self.shapes.pin, self.solid([c[0], c[1], c[2], c[3] * on]), None);
            self.d2d.DrawGeometry(&self.shapes.pin, self.solid(c), 1.5, &self.shapes.round);
            self.line((9.2, 14.8), (5.0, 19.0), 1.6, c);
        });
    }

    /// 設定（兩條拉桿）。打開時兩顆圓點對調位置。
    pub fn icon_tune(&self, r: Rect, c: Color, open: f32) {
        self.in_box(r, || {
            for (y, x) in [(8.5, 15.0 - 6.0 * open), (15.5, 9.0 + 6.0 * open)] {
                self.line((5.0, y), (x - 2.6, y), 1.6, c);
                self.line((x + 2.6, y), (19.0, y), 1.6, c);
                self.stroke(Rect::new(x - 2.4, y - 2.4, 4.8, 4.8), 2.4, 1.6, c);
            }
        });
    }

    pub fn icon_half(&self, r: Rect, c: Color) {
        self.in_box(r, || unsafe {
            self.stroke(Rect::new(4.5, 4.5, 15.0, 15.0), 7.5, 1.7, c);
            self.d2d.FillGeometry(&self.shapes.half, self.solid(c), None);
        });
    }
}

impl Drop for Gfx {
    fn drop(&mut self) {
        unsafe {
            if !self.waitable.is_invalid() {
                let _ = windows::Win32::Foundation::CloseHandle(self.waitable);
            }
        }
    }
}

fn create_device() -> Result<ID3D11Device> {
    let mut last = None;
    // 先用顯示卡；不行（例如遠端桌面）就用 CPU 模擬
    for kind in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut dev = None;
        let r = unsafe {
            D3D11CreateDevice(None, kind, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, None)
        };
        match (r, dev) {
            (Ok(()), Some(d)) => return Ok(d),
            (Err(e), _) => last = Some(e),
            _ => {}
        }
    }
    Err(last.unwrap_or_else(windows::core::Error::from_thread))
}

impl Fonts {
    fn new(f: &IDWriteFactory) -> Result<Self> {
        let make = |size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT| -> Result<IDWriteTextFormat> {
            unsafe {
                // 英數用 Segoe UI Variable，中文系統會自動換成微軟正黑體
                let t = f.CreateTextFormat(
                    w!("Segoe UI Variable Text"),
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("zh-TW"),
                )?;
                t.SetTextAlignment(align)?;
                t.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                t.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                // 名稱太長就用「…」結尾
                let dots = f.CreateEllipsisTrimmingSign(&t)?;
                let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
                t.SetTrimming(&trim, &dots)?;
                Ok(t)
            }
        };
        let (left, right, mid) = (DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_ALIGNMENT_CENTER);
        Ok(Self {
            title: make(13.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, left)?,
            body: make(13.0, DWRITE_FONT_WEIGHT_NORMAL, left)?,
            small: make(11.0, DWRITE_FONT_WEIGHT_NORMAL, left)?,
            number: make(12.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, right)?,
            center: make(13.0, DWRITE_FONT_WEIGHT_NORMAL, mid)?,
        })
    }
}

impl Shapes {
    fn new(f: &ID2D1Factory1) -> Result<Self> {
        let polygon = |pts: &[(f32, f32)]| -> Result<ID2D1PathGeometry1> {
            unsafe {
                let g = f.CreatePathGeometry()?;
                let s = g.Open()?;
                s.BeginFigure(v2(pts[0].0, pts[0].1), D2D1_FIGURE_BEGIN_FILLED);
                for p in &pts[1..] {
                    s.AddLine(v2(p.0, p.1));
                }
                s.EndFigure(D2D1_FIGURE_END_CLOSED);
                s.Close()?;
                Ok(g)
            }
        };
        let arc = |cx: f32, cy: f32, r: f32, from: f32, to: f32, end: D2D1_FIGURE_END| -> Result<ID2D1PathGeometry1> {
            unsafe {
                let g = f.CreatePathGeometry()?;
                let s = g.Open()?;
                let at = |d: f32, k: f32| {
                    // 圓上一點；k 是沿切線方向的偏移，用來算貝茲控制點
                    let (sin, cos) = d.to_radians().sin_cos();
                    v2(cx + r * (cos - k * sin), cy + r * (sin + k * cos))
                };
                s.BeginFigure(at(from, 0.0), D2D1_FIGURE_BEGIN_FILLED);
                // 每段最多 90 度，用三次貝茲曲線逼近圓弧
                let n = ((to - from) / 90.0).ceil().max(1.0);
                let d = (to - from) / n;
                let k = 4.0 / 3.0 * (d.to_radians() / 4.0).tan();
                for i in 0..n as i32 {
                    let a = from + d * i as f32;
                    s.AddBezier(&D2D1_BEZIER_SEGMENT { point1: at(a, k), point2: at(a + d, -k), point3: at(a + d, 0.0) });
                }
                s.EndFigure(end);
                s.Close()?;
                Ok(g)
            }
        };
        let open = D2D1_FIGURE_END_OPEN;
        // 圖釘先畫直的，再旋轉 45 度
        let pin: Vec<(f32, f32)> = [(8.6, 3.6), (15.4, 3.6), (14.6, 5.4), (14.6, 9.6), (17.4, 12.6), (6.6, 12.6), (9.4, 9.6), (9.4, 5.4)]
            .iter()
            .map(|&(x, y)| {
                let (dx, dy) = (x - 12.0, y - 12.0);
                let k = std::f32::consts::FRAC_1_SQRT_2;
                (12.0 + (dx - dy) * k, 12.0 + (dx + dy) * k)
            })
            .collect();
        let round = unsafe {
            f.CreateStrokeStyle(
                &D2D1_STROKE_STYLE_PROPERTIES1 {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    dashCap: D2D1_CAP_STYLE_ROUND,
                    lineJoin: D2D1_LINE_JOIN_ROUND,
                    miterLimit: 10.0,
                    ..Default::default()
                },
                None,
            )?
        };
        Ok(Self {
            speaker: polygon(&[(2.6, 9.4), (6.2, 9.4), (11.0, 5.2), (11.0, 18.8), (6.2, 14.6), (2.6, 14.6)])?,
            waves: [
                arc(10.2, 12.0, 4.4, -42.0, 42.0, open)?,
                arc(10.2, 12.0, 7.9, -44.0, 44.0, open)?,
                arc(10.2, 12.0, 11.4, -45.0, 45.0, open)?,
            ],
            pin: polygon(&pin)?,
            half: arc(12.0, 12.0, 7.5, -90.0, 89.9, D2D1_FIGURE_END_CLOSED)?,
            round,
        })
    }
}

/// 開發測試：讀兩張預先算好的桌布（清楚版、模糊版），模擬玻璃後面的畫面。
#[cfg(feature = "demo")]
fn load_wall(d2d: &ID2D1DeviceContext) -> Option<(ID2D1Bitmap1, ID2D1BitmapBrush)> {
    let read = |p: &str| -> Option<ID2D1Bitmap1> {
        let d = std::fs::read(p).ok()?;
        let w = u32::from_le_bytes(d[0..4].try_into().ok()?);
        let h = u32::from_le_bytes(d[4..8].try_into().ok()?);
        let p = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        unsafe { d2d.CreateBitmap(D2D_SIZE_U { width: w, height: h }, Some(d[8..].as_ptr() as _), w * 4, &p).ok() }
    };
    let sharp = read("wall.raw")?;
    let blurred = read("wall_blur.raw")?;
    let brush = unsafe { d2d.CreateBitmapBrush(&blurred, None, None).ok()? };
    Some((sharp, brush.into()))
}
