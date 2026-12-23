//! 玻璃音量 GlassMixer
//!
//! 放在桌面上的透明玻璃小工具，即時調整每個程式的音量。
//!
//!   main.rs      視窗、滑鼠訊息、拖曳與滑行、畫面迴圈
//!   ui.rs        版面、彈簧動畫、繪製
//!   gfx.rs       Direct2D + Windows 合成器（玻璃模糊）
//!   audio.rs     Core Audio：找出正在用聲音的程式、讀寫音量
//!   procinfo.rs  程式名稱與圖示
//!   settings.rs  設定檔、開機自動啟動
//!   lang.rs      中英文介面文字

#![windows_subsystem = "windows"]

mod audio;
mod gfx;
mod lang;
mod procinfo;
mod settings;
mod ui;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use windows::core::{w, Result};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use audio::{Cmd, Snapshot, WM_AUDIO};
use gfx::{Gfx, Glass};
use settings::Settings;
use ui::{Action, Spring, Ui};

const CLASS: windows::core::PCWSTR = w!("GlassMixerWindow");
const WM_FOREGROUND: u32 = WM_APP + 2;
const WM_REBUILD: u32 = WM_APP + 3;
const WM_SHOW_AGAIN: u32 = WM_APP + 4;
const TIMER_SAVE: usize = 1;

static WINDOW: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// 取得 App 來用。系統有時會在我們處理到一半時又插進新訊息，
/// 這時借不到就跳過，不會當掉。
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

struct Drag {
    /// 滑鼠抓在視窗的哪個位置
    dx: i32,
    dy: i32,
    /// 最近的移動軌跡，放手時用來算慣性
    trail: VecDeque<(Instant, i32, i32)>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Layer {
    Top,
    /// 所有視窗後面，但在桌面前面
    Back,
}

struct App {
    hwnd: HWND,
    gfx: Gfx,
    ui: Ui,
    settings: Settings,
    transparency: bool,
    shared: Arc<Mutex<Snapshot>>,
    audio: Sender<Cmd>,
    scale: f32,
    hz: u32,
    x: Spring,
    y: Spring,
    /// 使用者放的位置。面板變高時會暫時往上讓，縮回去再回到這裡
    home: (i32, i32),
    drag: Option<Drag>,
    placed: (i32, i32, i32),
    tracking: bool,
    dirty: bool,
    springs: bool,
    meters: bool,
    seen: (Instant, bool),
    layer: Layer,
    show_until: Instant,
    layer_checked: Instant,
    last: Instant,
    closing: bool,
}

fn main() {
    if let Err(e) = run() {
        let msg = windows::core::HSTRING::from(match lang::t("zh", "en") {
            "zh" => format!("玻璃音量無法啟動（{}）：\n{e}", gfx::failed_at()),
            _ => format!("GlassMixer could not start ({}):\n{e}", gfx::failed_at()),
        });
        unsafe {
            MessageBoxW(None, &msg, &windows::core::HSTRING::from(lang::app_name()), MB_ICONERROR);
        }
    }
}

fn run() -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        // 已經開著就叫原本那個出來，不重複開
        let _one = CreateMutexW(None, true, w!("Local\\GlassMixer.SingleInstance"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(h) = FindWindowW(CLASS, None) {
                let _ = PostMessageW(Some(h), WM_SHOW_AGAIN, WPARAM(0), LPARAM(0));
            }
            return Ok(());
        }
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);

        let inst: HINSTANCE = GetModuleHandleW(None)?.into();
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: inst,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: LoadIconW(Some(inst), windows::core::PCWSTR(1 as _)).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        });

        let settings = Settings::load();
        // NOREDIRECTIONBITMAP：不要一般視窗的不透明底圖，才能真正透明
        // NOACTIVATE：點它不會搶走你正在用的視窗的焦點
        // TOOLWINDOW：不出現在工作列和 Alt+Tab
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            CLASS,
            &windows::core::HSTRING::from(lang::app_name()),
            WS_POPUP,
            0,
            0,
            ui::WIDTH as i32,
            200,
            None,
            None,
            Some(inst),
            None,
        )?;
        WINDOW.store(hwnd.0 as isize, Ordering::Relaxed);

        let app = App::new(hwnd, settings)?;
        APP.with(|a| *a.borrow_mut() = Some(app));
        with_app(|a| a.frame());
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        with_app(|a| a.set_layer(Layer::Top));

        SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(on_foreground), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS);
        pump()
    }
}

/// 主迴圈：有動畫才畫，沒事就睡著等訊息，待機時幾乎不吃 CPU。
unsafe fn pump() -> Result<()> {
    let mut msg = MSG::default();
    loop {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == WM_QUIT {
                return Ok(());
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        match with_app(|a| a.wants_frame().then_some(a.gfx.waitable)).flatten() {
            // 等「顯示卡準備好接下一張」的信號再畫，跟螢幕更新同步
            Some(ready) if !ready.is_invalid() => {
                let r = MsgWaitForMultipleObjectsEx(Some(&[ready]), 200, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                if r == WAIT_OBJECT_0 || r == WAIT_TIMEOUT {
                    with_app(|a| a.frame());
                }
            }
            Some(_) => {
                with_app(|a| a.frame());
            }
            None => {
                MsgWaitForMultipleObjectsEx(None, INFINITE_WAIT, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
        }
    }
}
const INFINITE_WAIT: u32 = u32::MAX;

fn canvas(scale: f32) -> (u32, u32) {
    ((ui::WIDTH * scale).ceil() as u32, (ui::MAX_HEIGHT * scale).ceil() as u32)
}

fn work_area(x: i32, y: i32) -> RECT {
    unsafe {
        let m = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut i = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(m, &mut i);
        i.rcWork
    }
}

fn refresh_rate() -> u32 {
    unsafe {
        let dc = GetDC(None);
        let hz = GetDeviceCaps(Some(dc), VREFRESH);
        ReleaseDC(None, dc);
        if hz > 1 { hz as u32 } else { 60 }
    }
}

/// 這個前景視窗是不是全螢幕，而且就在小工具所在的螢幕上。
unsafe fn covers_monitor(fg: HWND, class: &str, me: HWND) -> bool {
    if fg.is_invalid() || matches!(class, "Progman" | "WorkerW") {
        return false;
    }
    let mut r = RECT::default();
    let mut m = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    if GetWindowRect(fg, &mut r).is_err() || !GetMonitorInfoW(MonitorFromWindow(me, MONITOR_DEFAULTTONEAREST), &mut m).as_bool() {
        return false;
    }
    let s = m.rcMonitor;
    let covers = r.left <= s.left && r.top <= s.top && r.right >= s.right && r.bottom >= s.bottom;
    // 工作列設成自動隱藏時，一般的最大化視窗也會蓋滿螢幕，那不算全螢幕
    let caption = GetWindowLongW(fg, GWL_STYLE) as u32 & WS_CAPTION.0 == WS_CAPTION.0;
    covers && !(caption && IsZoomed(fg).as_bool())
}

/// 視窗 a 是不是疊在 b 上面。
unsafe fn is_above(a: HWND, b: HWND) -> bool {
    let mut h = a;
    while let Ok(next) = GetWindow(h, GW_HWNDNEXT) {
        if next == b {
            return true;
        }
        h = next;
    }
    false
}

impl App {
    fn new(hwnd: HWND, settings: Settings) -> Result<Self> {
        unsafe {
            // 先把視窗移到要出現的螢幕，才拿得到正確的縮放比例
            let start = settings.pos.filter(|&(x, y)| {
                let r = RECT { left: x, top: y, right: x + 100, bottom: y + 60 };
                !MonitorFromRect(&r, MONITOR_DEFAULTTONULL).is_invalid()
            });
            let first = start.unwrap_or((0, 0));
            let _ = SetWindowPos(hwnd, None, first.0, first.1, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;

            let pos = start.unwrap_or_else(|| {
                let w = work_area(0, 0);
                (w.right - ((ui::WIDTH + 24.0) * scale) as i32, w.top + (24.0 * scale) as i32)
            });

            let glass = if cfg!(feature = "demo") { None } else { Glass::new(hwnd).ok() };
            let (w, h) = canvas(scale);
            let gfx = Gfx::new(hwnd, glass, w, h, scale * 96.0)?;
            let shared = Arc::new(Mutex::new(Snapshot::default()));
            #[cfg(feature = "demo")]
            let audio = audio::spawn_demo(hwnd, shared.clone());
            #[cfg(not(feature = "demo"))]
            let audio = audio::spawn(hwnd, shared.clone());
            Ok(Self {
                hwnd,
                gfx,
                ui: Ui::new(&settings),
                transparency: settings::system_transparency(),
                settings,
                shared,
                audio,
                scale,
                hz: refresh_rate(),
                x: Spring::pixels(pos.0 as f32, 13.0),
                y: Spring::pixels(pos.1 as f32, 13.0),
                home: pos,
                drag: None,
                placed: (i32::MIN, 0, 0),
                tracking: false,
                dirty: true,
                springs: true,
                meters: false,
                seen: (Instant::now(), true),
                layer: Layer::Back,
                show_until: Instant::now() + std::time::Duration::from_secs(4),
                layer_checked: Instant::now(),
                last: Instant::now(),
                closing: false,
            })
        }
    }

    fn wants_frame(&self) -> bool {
        self.dirty || self.springs || self.meters
    }

    /// 畫一張。
    fn frame(&mut self) {
        // 剛從待機醒來時，不要把睡著的時間算進動畫
        let idle = !(self.springs || self.meters);
        let dt = if idle { 1.0 / self.hz as f32 } else { self.last.elapsed().as_secs_f32().min(0.05) };
        self.last = Instant::now();

        let m = self.ui.step(dt);
        let mut cmds = Vec::new();
        self.ui.flush(&mut cmds);
        for c in cmds {
            let _ = self.audio.send(c);
        }
        let gliding = self.drag.is_none() && (self.x.step(dt) | self.y.step(dt));
        self.follow_height();
        self.place();

        let wa = work_area(self.x.x as i32, self.y.x as i32);
        let mid = self.x.x + ui::WIDTH * self.scale / 2.0;
        self.ui.tilt.target = ((mid - wa.left as f32) / (wa.right - wa.left).max(1) as f32 * 2.0 - 1.0).clamp(-1.0, 1.0);

        if let Some(g) = &self.gfx.glass {
            let (w, h) = (ui::WIDTH * self.scale, self.ui.height() * self.scale);
            let blur = if self.transparency { self.ui.blur() } else { 0.0 };
            g.update(w, h, ui::RADIUS * self.scale, blur, self.ui.intro.x);
        }
        // 系統關掉透明效果時沒有模糊，底色加深一點才看得清楚字
        let density = if self.transparency { self.settings.density } else { self.settings.density.max(0.78) };
        self.gfx.begin();
        self.ui.draw(&self.gfx, density);
        // 只有音量計在跳時用約 60fps 就夠；有操作或動畫時用螢幕的最高更新率
        let interval = if m.springs || gliding || self.drag.is_some() { 1 } else { (self.hz as f32 / 60.0).round().clamp(1.0, 4.0) as u32 };
        if self.gfx.end(interval).is_err() {
            self.rebuild();
        }

        self.dirty = false;
        self.springs = m.springs || gliding;
        self.meters = m.meters && self.visible();
        if self.closing && self.ui.intro.x <= 0.01 {
            self.settings.save();
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }

    /// 重建繪圖資源：顯示卡重置（更新驅動、遊戲當掉）或螢幕縮放改變時用。
    fn rebuild(&mut self) {
        let glass = self.gfx.glass.take();
        let (w, h) = canvas(self.scale);
        match Gfx::new(self.hwnd, glass, w, h, self.scale * 96.0) {
            Ok(g) => self.gfx = g,
            Err(_) => std::process::exit(1),
        }
        self.ui.drop_paint();
        self.dirty = true;
    }

    /// 移動視窗並調整高度。高度取「現在」和「最後」較大的，展開時才不會被切掉。
    fn place(&mut self) {
        let h = (self.ui.height().max(self.ui.final_height()) * self.scale).ceil() as i32;
        #[cfg(feature = "demo")]
        let h = h.max(canvas(self.scale).1 as i32); // Wine 會把畫布拉伸，測試版固定視窗高度
        let now = (self.x.x.round() as i32, self.y.x.round() as i32, h);
        if now != self.placed {
            self.placed = now;
            let w = (ui::WIDTH * self.scale).ceil() as i32;
            unsafe {
                #[cfg(feature = "demo")]
                eprintln!("place {} {} final_h={} h={:.0}", now.0, now.1, (self.ui.final_height() * self.scale) as i32, self.ui.height());
                let _ = SetWindowPos(self.hwnd, None, now.0, now.1, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }
    }

    /// 面板變高、底部會超出螢幕時，平滑地往上讓；變矮就回到原位。
    fn follow_height(&mut self) {
        if self.drag.is_some() {
            return;
        }
        let (x, y) = self.fit(self.home.0, self.home.1);
        self.x.target = x as f32;
        self.y.target = y as f32;
    }

    fn fit(&self, x: i32, y: i32) -> (i32, i32) {
        let s = self.scale;
        let (w, h) = ((ui::WIDTH * s) as i32, (self.ui.final_height() * s) as i32);
        let a = work_area(x + w / 2, y + 20);
        let gap = (10.0 * s) as i32;
        let x = x.min(a.right - w - gap).max(a.left + gap);
        let y = y.min(a.bottom - h - gap).max(a.top + gap);
        (x, y)
    }

    // ---- 拖曳 ----

    fn drag_start(&mut self) {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        let (x, y) = (self.x.x.round() as i32, self.y.x.round() as i32);
        self.drag = Some(Drag { dx: p.x - x, dy: p.y - y, trail: VecDeque::from([(Instant::now(), x, y)]) });
    }

    fn drag_move(&mut self) {
        let Some(d) = &mut self.drag else { return };
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        let (x, y) = (p.x - d.dx, p.y - d.dy);
        d.trail.push_back((Instant::now(), x, y));
        while d.trail.len() > 2 && d.trail[0].0.elapsed().as_millis() > 90 {
            d.trail.pop_front();
        }
        self.x.snap(x as f32);
        self.y.snap(y as f32);
        self.place(); // 立刻移動，不等下一張畫面，手感才會黏手
        self.dirty = true;
    }

    /// 放手：帶一點慣性往前滑，靠近螢幕邊緣會吸過去。
    fn drag_end(&mut self) {
        let Some(d) = self.drag.take() else { return };
        let (x, y) = (self.x.x, self.y.x);
        let (mut vx, mut vy) = (0.0, 0.0);
        if let Some(&(t, x0, y0)) = d.trail.front() {
            let dt = t.elapsed().as_secs_f32();
            if (0.004..0.14).contains(&dt) {
                (vx, vy) = ((x - x0 as f32) / dt, (y - y0 as f32) / dt);
            }
        }
        // 輕輕放下就停在原地
        if vx.hypot(vy) < 180.0 * self.scale {
            (vx, vy) = (0.0, 0.0);
        }
        let to = ((x + vx * 0.10) as i32, (y + vy * 0.10) as i32);
        let s = self.scale;
        let (w, h) = ((ui::WIDTH * s) as i32, (self.ui.final_height() * s) as i32);
        let a = work_area(to.0 + w / 2, to.1 + 20);
        let (gap, magnet) = ((10.0 * s) as i32, (26.0 * s) as i32);
        let stick = |p: i32, size: i32, lo: i32, hi: i32| {
            if p < lo + magnet {
                lo + gap
            } else if p + size > hi - magnet {
                hi - size - gap
            } else {
                p
            }
        };
        self.home = (stick(to.0, w, a.left, a.right), stick(to.1, h, a.top, a.bottom).max(a.top + gap));
        self.settings.pos = Some(self.home);
        self.x.v = vx;
        self.y.v = vy;
        self.follow_height();
        self.springs = true;
        self.save_soon();
    }

    // ---- 層級 ----

    /// 決定視窗要放在哪一層。前景視窗改變時、以及每隔一小段時間會檢查一次。
    ///
    ///   平常（沒釘選）：貼在桌面上，任何視窗都可以蓋過它
    ///   釘選：在最上層，但有全螢幕程式時會自動讓開
    ///   按 Win+D 顯示桌面：桌面會升到所有視窗上面，這時跟著浮上來才看得到
    fn restack(&mut self) {
        // 剛打開的頭幾秒先留在上面，讓人看到它在哪裡；滑鼠正在上面操作時也不要突然沉下去
        let using = self.layer == Layer::Top && !self.settings.topmost && self.tracking;
        if Instant::now() < self.show_until || using {
            return;
        }
        unsafe {
            let fg = GetForegroundWindow();
            if fg == self.hwnd {
                return;
            }
            let mut name = [0u16; 64];
            let n = GetClassNameW(fg, &mut name) as usize;
            let class = String::from_utf16_lossy(&name[..n]);
            let layer = if self.settings.topmost {
                if covers_monitor(fg, &class, self.hwnd) { Layer::Back } else { Layer::Top }
            } else {
                match class.as_str() {
                    // 桌面跑到我們上面 = 按了「顯示桌面」。只是點一下桌面的話不會，維持在後面就好
                    "Progman" | "WorkerW" if self.layer == Layer::Back && is_above(fg, self.hwnd) => Layer::Top,
                    // 桌面、工作列、開始選單、工作檢視：維持原樣
                    "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Windows.UI.Core.CoreWindow" | "XamlExplorerHostIslandWindow"
                    | "TopLevelWindowForOverflowXamlIsland" | "" => self.layer,
                    _ => Layer::Back,
                }
            };
            if layer != self.layer {
                self.set_layer(layer);
            }
        }
    }

    fn set_layer(&mut self, layer: Layer) {
        self.layer = layer;
        #[cfg(feature = "demo")]
        eprintln!("layer {layer:?}");
        let after = if layer == Layer::Top { HWND_TOPMOST } else { HWND_BOTTOM };
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        self.seen.0 -= std::time::Duration::from_secs(1); // 重新檢查有沒有被蓋住
    }

    /// 是不是真的看得到（沒被全螢幕遊戲之類的蓋住）。看不到就不用畫音量計。
    fn visible(&mut self) -> bool {
        if self.seen.0.elapsed().as_millis() > 400 {
            let (x, y, h) = self.placed;
            let w = (ui::WIDTH * self.scale) as i32;
            let points = [(w / 2, h / 2), (w / 2, 12), (w / 2, h - 12), (12, h / 2), (w - 12, h / 2)];
            let hit = points.iter().any(|&(px, py)| unsafe { WindowFromPoint(POINT { x: x + px, y: y + py }) } == self.hwnd);
            self.seen = (Instant::now(), hit);
        }
        self.seen.1
    }

    // ---- 其他 ----

    fn act(&mut self, a: Option<Action>) {
        self.dirty = true;
        match a {
            Some(Action::Drag) => self.drag_start(),
            Some(Action::Audio(c)) => {
                let _ = self.audio.send(c);
            }
            Some(Action::Settings) => {
                self.settings.density = self.ui.density();
                self.ui.sync_settings(&self.settings);
                self.save_soon();
            }
            Some(Action::Quit) => self.quit(),
            None => {}
        }
    }

    fn save_soon(&self) {
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_SAVE, 500, None);
        }
    }

    fn quit(&mut self) {
        self.closing = true;
        self.dirty = true;
        self.ui.close();
    }
}

unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    let h = HWND(WINDOW.load(Ordering::Relaxed) as _);
    let _ = PostMessageW(Some(h), WM_FOREGROUND, WPARAM(0), LPARAM(0));
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (px, py) = ((lp.0 & 0xffff) as i16 as f32, ((lp.0 >> 16) & 0xffff) as i16 as f32);
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN => {
            SetCapture(hwnd);
            with_app(|a| {
                let act = a.ui.mouse_down(px / a.scale, py / a.scale);
                a.act(act);
            });
        }
        WM_MOUSEMOVE => {
            with_app(|a| {
                if !a.tracking {
                    let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                    a.tracking = TrackMouseEvent(&mut t).is_ok();
                }
                if a.drag.is_some() {
                    a.drag_move();
                } else {
                    let act = a.ui.mouse_move(px / a.scale, py / a.scale);
                    a.act(act);
                }
            });
        }
        WM_LBUTTONUP => {
            with_app(|a| {
                a.drag_end();
                let mut s = a.settings.clone();
                let act = a.ui.mouse_up(px / a.scale, py / a.scale, &mut s);
                if s.autostart != a.settings.autostart {
                    settings::set_autostart(s.autostart);
                }
                let pin = s.topmost != a.settings.topmost;
                a.settings = s;
                a.act(act);
                if pin {
                    a.show_until = Instant::now();
                    a.set_layer(if a.settings.topmost { Layer::Top } else { Layer::Back });
                }
            });
            let _ = ReleaseCapture();
        }
        WM_CAPTURECHANGED => {
            with_app(|a| {
                a.drag_end();
                a.ui.cancel();
                a.dirty = true;
            });
        }
        WM_RBUTTONUP => {
            with_app(|a| {
                a.ui.toggle_settings();
                a.dirty = true;
            });
        }
        WM_MOUSELEAVE => {
            with_app(|a| {
                a.tracking = false;
                a.ui.mouse_leave();
                a.dirty = true;
            });
        }
        WM_MOUSEWHEEL => {
            // 滾輪的座標是螢幕座標，要換算成視窗內的
            let mut p = POINT { x: px as i32, y: py as i32 };
            let _ = ScreenToClient(hwnd, &mut p);
            let notches = ((wp.0 >> 16) & 0xffff) as i16 as f32 / 120.0;
            with_app(|a| {
                let act = a.ui.wheel(p.x as f32 / a.scale, p.y as f32 / a.scale, notches);
                a.act(act);
            });
        }
        WM_AUDIO => {
            with_app(|a| {
                // 按 F11 或影片全螢幕時前景視窗沒變，不會有通知，所以順便定時檢查
                if a.layer_checked.elapsed().as_millis() > 300 {
                    a.layer_checked = Instant::now();
                    a.restack();
                }
                let snap = a.shared.lock().unwrap().clone();
                a.ui.sync_audio(&snap);
                if a.ui.restless() {
                    let covered = !a.springs && !a.visible();
                    a.dirty |= !covered;
                }
            });
        }
        WM_FOREGROUND => {
            with_app(|a| a.restack());
        }
        WM_DPICHANGED => {
            // 可能在我們移動視窗的途中發生，所以排到後面再處理
            let _ = PostMessageW(Some(hwnd), WM_REBUILD, WPARAM(wp.0 & 0xffff), LPARAM(0));
        }
        WM_REBUILD => {
            with_app(|a| {
                let new = wp.0.max(96) as f32 / 96.0;
                if (new - a.scale).abs() > 0.001 {
                    if let Some(d) = &mut a.drag {
                        d.dx = (d.dx as f32 * new / a.scale) as i32;
                        d.dy = (d.dy as f32 * new / a.scale) as i32;
                    }
                    a.scale = new;
                    a.rebuild();
                }
            });
        }
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
            with_app(|a| {
                a.transparency = settings::system_transparency();
                a.hz = refresh_rate();
                a.dirty = true;
            });
        }
        WM_SHOW_AGAIN => {
            with_app(|a| {
                a.closing = false;
                a.home = a.fit(a.home.0, a.home.1);
                a.ui.flash();
                a.dirty = true;
                a.show_until = Instant::now() + std::time::Duration::from_secs(4);
                a.set_layer(Layer::Top);
            });
        }
        WM_TIMER if wp.0 == TIMER_SAVE => {
            let _ = KillTimer(Some(hwnd), TIMER_SAVE);
            with_app(|a| a.settings.save());
        }
        WM_ENDSESSION => {
            with_app(|a| a.settings.save());
        }
        WM_CLOSE => {
            with_app(|a| a.quit());
        }
        WM_DESTROY => PostQuitMessage(0),
        WM_PAINT => {
            let _ = ValidateRect(Some(hwnd), None);
            with_app(|a| a.dirty = true);
        }
        WM_ERASEBKGND => return LRESULT(1),
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}
