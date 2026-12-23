//! 介面：版面配置、動畫、繪製、滑鼠互動。座標單位是 DIP（100% 縮放時 = 1 像素）。

use crate::lang::{self, t};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;
use windows::Win32::Graphics::DirectWrite::IDWriteTextLayout;

use crate::audio::{Cmd, Snapshot};
use crate::gfx::{Color, Gfx, Rect, Stops};
use crate::procinfo::Meta;
use crate::settings::Settings;

pub const WIDTH: f32 = 296.0;
pub const RADIUS: f32 = 26.0;
const PAD: f32 = 12.0;
const HEAD: f32 = 42.0;
const MASTER_H: f32 = 46.0;
const ROW_H: f32 = 40.0;
const GAP: f32 = 7.0;
const TOGGLE_H: f32 = 34.0;
const SETTINGS_H: f32 = 14.0 + ROW_H + 8.0 + TOGGLE_H * 4.0 + 8.0 + 34.0 + 5.0;
const ROW_R: f32 = 14.0;
/// 滑桿左邊固定放圖示的寬度
const ICON_W: f32 = 44.0;
pub const MAX_ROWS: usize = 14;
/// 畫布高度：全部展開時的最大值，先開好就不用在動畫途中重建
pub const MAX_HEIGHT: f32 = HEAD + MASTER_H + 6.0 + MAX_ROWS as f32 * (ROW_H + GAP) + SETTINGS_H + PAD;

// ---------------------------------------------------------------- 彈簧動畫

/// 臨界阻尼彈簧：不管中途目標怎麼變，都會平滑地追過去、不會抖。
/// 這是整個介面「絲滑」的來源，滑桿、展開、視窗滑行都用它。
#[derive(Clone, Copy)]
pub struct Spring {
    pub x: f32,
    pub v: f32,
    pub target: f32,
    speed: f32,
    eps: f32,
}

impl Spring {
    pub fn new(x: f32, speed: f32) -> Self {
        Self { x, v: 0.0, target: x, speed, eps: 0.0006 }
    }
    /// 用在像素單位（視窗位置）時，誤差可以放寬
    pub fn pixels(x: f32, speed: f32) -> Self {
        Self { eps: 0.2, ..Self::new(x, speed) }
    }
    pub fn snap(&mut self, x: f32) {
        self.x = x;
        self.v = 0.0;
        self.target = x;
    }
    /// 往前走 dt 秒，回傳是否還在動。用精確解，掉幀也不會爆掉。
    pub fn step(&mut self, dt: f32) -> bool {
        let d = self.x - self.target;
        if d.abs() < self.eps && self.v.abs() < self.eps * 10.0 {
            self.x = self.target;
            self.v = 0.0;
            return false;
        }
        let w = self.speed;
        let e = (-w * dt).exp();
        let k = self.v + w * d;
        self.x = self.target + (d + k * dt) * e;
        self.v = (self.v - w * k * dt) * e;
        true
    }
}

// ---------------------------------------------------------------- 滑桿

enum Art {
    Speaker,
    Half,
    App { meta: Arc<OnceLock<Meta>>, bitmap: Option<ID2D1Bitmap1>, letter: Option<IDWriteTextLayout> },
}

struct Row {
    app: u32,
    name: String,
    label: Option<IDWriteTextLayout>,
    label_w: f32,
    art: Art,
    glow: Option<Stops>,
    ready: bool,
    volume: Spring,
    muted: bool,
    mute: Spring,
    peak_in: f32,
    peak: f32,
    hover: Spring,
    press: Spring,
    /// 0 = 還沒出現，1 = 完全展開
    show: Spring,
    gone: bool,
    /// 使用者正在調（或剛調完、彈簧還沒停），這段時間由畫面決定音量
    driving: bool,
    touched: Option<Instant>,
    sent: f32,
    rect: Rect,
}

impl Row {
    fn new(app: u32, name: &str, art: Art, volume: f32, shown: bool) -> Self {
        let mut show = Spring::new(if shown { 1.0 } else { 0.0 }, 13.0);
        show.target = 1.0;
        Self {
            app,
            name: name.to_string(),
            label: None,
            label_w: 0.0,
            art,
            glow: None,
            ready: false,
            volume: Spring::new(volume, 30.0),
            muted: false,
            mute: Spring::new(0.0, 20.0),
            peak_in: 0.0,
            peak: 0.0,
            hover: Spring::new(0.0, 18.0),
            press: Spring::new(0.0, 22.0),
            show,
            gone: false,
            driving: false,
            touched: None,
            sent: volume,
            rect: Rect::default(),
        }
    }

    /// 系統回報的音量。使用者正在拖的時候不理它，免得互相打架。
    fn sync(&mut self, volume: f32, muted: bool, peak: f32) {
        self.peak_in = if muted { 0.0 } else { peak };
        let busy = self.driving || self.touched.is_some_and(|t| t.elapsed() < Duration::from_millis(500));
        if !busy {
            self.volume.target = volume;
            self.sent = volume;
            self.muted = muted;
            self.mute.target = muted as u32 as f32;
        }
    }

    fn drive(&mut self, v: f32) {
        self.volume.target = v.clamp(0.0, 1.0);
        self.driving = true;
        self.touched = Some(Instant::now());
    }

    fn set_mute(&mut self, on: bool) {
        self.muted = on;
        self.mute.target = on as u32 as f32;
        self.touched = Some(Instant::now());
    }

    /// 滑鼠 x → 音量
    fn value_at(&self, x: f32) -> f32 {
        ((x + 7.0 - self.rect.x - ICON_W) / (self.rect.w - ICON_W)).clamp(0.0, 1.0)
    }

    fn step(&mut self, dt: f32) -> (bool, bool) {
        let mut moving = false;
        for s in [&mut self.volume, &mut self.mute, &mut self.hover, &mut self.press, &mut self.show] {
            moving |= s.step(dt);
        }
        // 音量計：衝上去快、掉下來慢，看起來才像在呼吸而不是閃爍
        let tau = if self.peak_in > self.peak { 0.035 } else { 0.17 };
        self.peak += (self.peak_in - self.peak) * (1.0 - (-dt / tau).exp());
        if self.peak < 0.002 && self.peak_in < 0.002 {
            self.peak = 0.0;
        }
        (moving, self.peak > 0.0)
    }

    /// 把畫面上的音量送給系統。音量跟著彈簧一起平滑移動，所以聲音也不會突然爆大。
    fn flush(&mut self) -> Option<f32> {
        if !self.driving {
            return None;
        }
        let settled = self.volume.x == self.volume.target;
        if settled {
            self.driving = false;
        }
        if (self.volume.x - self.sent).abs() > 0.0015 || (settled && self.volume.x != self.sent) {
            self.sent = self.volume.x;
            return Some(self.sent);
        }
        None
    }
}

// ---------------------------------------------------------------- 整個介面

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Hit {
    None,
    Master,
    MasterIcon,
    App(u32),
    AppIcon(u32),
    Density,
    Pin,
    Tune,
    Toggle(usize),
    Quit,
}

pub enum Action {
    /// 開始拖動視窗
    Drag,
    Audio(Cmd),
    /// 設定被改了，要套用並存檔
    Settings,
    Quit,
}

#[derive(Default, Clone, Copy)]
pub struct Motion {
    pub springs: bool,
    pub meters: bool,
}

fn toggle_labels() -> [&'static str; 4] {
    [
        t("背景模糊", "Background blur"),
        t("永遠在最上層", "Always on top"),
        t("淺色玻璃", "Light glass"),
        t("開機自動啟動", "Start with Windows"),
    ]
}

struct Paint {
    rim: Stops,
    gloss: Stops,
    sheen: Stops,
    device: Option<IDWriteTextLayout>,
    title: Option<IDWriteTextLayout>,
    /// 標題文字的寬度，裝置名稱接在它後面。
    title_w: f32,
    empty: Option<IDWriteTextLayout>,
    quit: Option<IDWriteTextLayout>,
    toggles: Vec<Option<IDWriteTextLayout>>,
}

pub struct Ui {
    master: Row,
    density: Row,
    rows: Vec<Row>,
    device: String,
    has_master: bool,
    open: Spring,
    empty: Spring,
    light: Spring,
    grab: Spring,
    pin_on: Spring,
    pin_hover: Spring,
    tune_hover: Spring,
    quit_hover: Spring,
    toggle_on: [Spring; 4],
    toggle_hover: [Spring; 4],
    glint_x: Spring,
    glint_y: Spring,
    glint: Spring,
    blur: Spring,
    pub tilt: Spring,
    pub intro: Spring,
    held: Hit,
    started: bool,
    paint: Option<Paint>,
}

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn fade(c: Color, a: f32) -> Color {
    [c[0], c[1], c[2], c[3] * a]
}

impl Ui {
    pub fn new(s: &Settings) -> Self {
        let mut intro = Spring::new(0.0, 11.0);
        intro.target = 1.0;
        let flag = |b: bool| Spring::new(b as u32 as f32, 18.0);
        let hover = || Spring::new(0.0, 18.0);
        Self {
            master: Row::new(0, t("主音量", "Master volume"), Art::Speaker, 0.0, true),
            density: Row::new(0, t("玻璃濃度", "Glass density"), Art::Half, s.density, true),
            rows: Vec::new(),
            device: String::new(),
            has_master: true,
            open: Spring::new(0.0, 14.0),
            empty: Spring::new(0.0, 14.0),
            light: Spring::new(s.light as u32 as f32, 9.0),
            grab: hover(),
            pin_on: flag(s.topmost),
            pin_hover: hover(),
            tune_hover: hover(),
            quit_hover: hover(),
            toggle_on: [flag(s.blur), flag(s.topmost), flag(s.light), flag(s.autostart)],
            toggle_hover: [hover(), hover(), hover(), hover()],
            glint_x: Spring::pixels(WIDTH * 0.3, 12.0),
            glint_y: Spring::pixels(0.0, 12.0),
            glint: Spring::new(0.0, 8.0),
            blur: Spring::new(s.blur as u32 as f32, 9.0),
            tilt: Spring::new(0.0, 6.0),
            intro,
            held: Hit::None,
            started: false,
            paint: None,
        }
    }

    /// 顯示卡資源失效（重置或換縮放比例）時呼叫，下次繪製會重建。
    pub fn drop_paint(&mut self) {
        self.paint = None;
        for r in self.rows.iter_mut().chain([&mut self.master, &mut self.density]) {
            r.ready = false;
        }
    }

    pub fn sync_settings(&mut self, s: &Settings) {
        self.light.target = s.light as u32 as f32;
        self.blur.target = s.blur as u32 as f32;
        self.pin_on.target = s.topmost as u32 as f32;
        for (t, v) in self.toggle_on.iter_mut().zip([s.blur, s.topmost, s.light, s.autostart]) {
            t.target = v as u32 as f32;
        }
    }

    /// 套用音量引擎的最新狀態。
    pub fn sync_audio(&mut self, snap: &Snapshot) {
        if self.device != snap.device || self.has_master != snap.has_master {
            self.device = snap.device.clone();
            self.has_master = snap.has_master;
            if let Some(p) = &mut self.paint {
                p.device = None;
            }
        }
        let first = !self.started;
        self.started = !snap.pending;
        self.master.sync(snap.volume, snap.muted, snap.peak);
        if first {
            self.master.volume.snap(snap.volume);
        }
        for a in &snap.apps {
            if let Some(r) = self.rows.iter_mut().find(|r| r.app == a.id) {
                r.gone = false;
                r.show.target = 1.0;
                r.sync(a.volume, a.muted, a.peak);
            } else if self.rows.len() < MAX_ROWS {
                let name = a.meta.get().map(|m| m.name.as_str()).unwrap_or("");
                let art = Art::App { meta: a.meta.clone(), bitmap: None, letter: None };
                let mut r = Row::new(a.id, name, art, a.volume, first);
                r.sync(a.volume, a.muted, a.peak);
                self.rows.push(r);
            }
        }
        for r in &mut self.rows {
            if !snap.apps.iter().any(|a| a.id == r.app) {
                r.gone = true;
                r.show.target = 0.0;
                r.peak_in = 0.0;
            }
        }
        self.empty.target = if snap.apps.is_empty() && !snap.pending { 1.0 } else { 0.0 };
    }

    /// 所有動畫往前走一步。
    pub fn step(&mut self, dt: f32) -> Motion {
        let mut m = Motion::default();
        for r in self.rows.iter_mut().chain([&mut self.master, &mut self.density]) {
            let (a, b) = r.step(dt);
            m.springs |= a;
            m.meters |= b;
        }
        self.rows.retain(|r| !(r.gone && r.show.x <= 0.0));
        for s in [
            &mut self.open,
            &mut self.empty,
            &mut self.light,
            &mut self.grab,
            &mut self.pin_on,
            &mut self.pin_hover,
            &mut self.tune_hover,
            &mut self.quit_hover,
            &mut self.glint_x,
            &mut self.glint_y,
            &mut self.glint,
            &mut self.blur,
            &mut self.tilt,
            &mut self.intro,
        ]
        .into_iter()
        .chain(self.toggle_on.iter_mut())
        .chain(self.toggle_hover.iter_mut())
        {
            m.springs |= s.step(dt);
        }
        self.place();
        m
    }

    /// 有沒有東西需要動起來（待機時用來判斷要不要畫）。
    pub fn restless(&self) -> bool {
        self.rows.iter().chain([&self.master]).any(|r| {
            !r.ready
                || r.peak_in > 0.002
                || r.volume.x != r.volume.target
                || r.mute.x != r.mute.target
                || r.show.x != r.show.target
        }) || self.empty.x != self.empty.target
            || self.paint.as_ref().is_none_or(|p| p.device.is_none())
    }

    /// 需要送給系統的音量變化。
    pub fn flush(&mut self, out: &mut Vec<Cmd>) {
        if let Some(v) = self.master.flush() {
            out.push(Cmd::MasterVolume(v));
        }
        for r in &mut self.rows {
            if let Some(v) = r.flush() {
                out.push(Cmd::AppVolume(r.app, v));
            }
        }
        self.density.flush();
    }

    pub fn density(&self) -> f32 {
        self.density.volume.target
    }
    pub fn blur(&self) -> f32 {
        self.blur.x
    }
    pub fn close(&mut self) {
        self.intro.target = 0.0;
    }
    /// 再次開啟程式時，閃一下讓人看到在哪裡
    pub fn flash(&mut self) {
        self.glint.x = 2.2;
        self.intro.x = self.intro.x.min(0.75);
        self.intro.target = 1.0;
    }

    fn sum_height(&self, rows: f32, empty: f32, open: f32) -> f32 {
        HEAD + MASTER_H + GAP + rows * (ROW_H + GAP) + empty * 34.0 + open * SETTINGS_H + PAD - GAP
    }
    pub fn height(&self) -> f32 {
        self.sum_height(self.rows.iter().map(|r| r.show.x).sum(), self.empty.x, self.open.x)
    }
    /// 動畫結束後會是多高
    pub fn final_height(&self) -> f32 {
        self.sum_height(self.rows.iter().map(|r| r.show.target).sum(), self.empty.target, self.open.target)
    }

    /// 計算每個東西的位置。
    fn place(&mut self) {
        let w = WIDTH - PAD * 2.0;
        let mut y = HEAD;
        self.master.rect = Rect::new(PAD, y, w, MASTER_H);
        y += MASTER_H + GAP;
        for r in &mut self.rows {
            r.rect = Rect::new(PAD, y, w, ROW_H);
            y += (ROW_H + GAP) * r.show.x;
        }
        y += 34.0 * self.empty.x;
        self.density.rect = Rect::new(PAD, y + 14.0 - GAP, w, ROW_H);
    }

    fn pin_rect(&self) -> Rect {
        Rect::new(WIDTH - PAD - 58.0, 8.0, 28.0, 28.0)
    }
    fn tune_rect(&self) -> Rect {
        Rect::new(WIDTH - PAD - 28.0, 8.0, 28.0, 28.0)
    }
    fn toggle_rect(&self, i: usize) -> Rect {
        let d = self.density.rect;
        Rect::new(PAD, d.y + ROW_H + 8.0 + TOGGLE_H * i as f32, d.w, TOGGLE_H)
    }
    fn quit_rect(&self) -> Rect {
        let t = self.toggle_rect(4);
        Rect::new(PAD, t.y + 8.0, t.w, 34.0)
    }

    pub fn hit(&self, x: f32, y: f32) -> Hit {
        let icon = |r: &Rect| x < r.x + ICON_W - 6.0;
        if self.pin_rect().contains(x, y) {
            return Hit::Pin;
        }
        if self.tune_rect().contains(x, y) {
            return Hit::Tune;
        }
        if self.has_master && self.master.rect.contains(x, y) {
            return if icon(&self.master.rect) { Hit::MasterIcon } else { Hit::Master };
        }
        for r in &self.rows {
            if r.show.x > 0.7 && !r.gone && r.rect.contains(x, y) {
                return if icon(&r.rect) { Hit::AppIcon(r.app) } else { Hit::App(r.app) };
            }
        }
        if self.open.target > 0.5 {
            if self.density.rect.contains(x, y) {
                return Hit::Density;
            }
            if let Some(i) = (0..4).find(|&i| self.toggle_rect(i).contains(x, y)) {
                return Hit::Toggle(i);
            }
            if self.quit_rect().contains(x, y) {
                return Hit::Quit;
            }
        }
        Hit::None
    }

    fn row(&mut self, h: Hit) -> Option<&mut Row> {
        match h {
            Hit::Master | Hit::MasterIcon => Some(&mut self.master),
            Hit::Density => Some(&mut self.density),
            Hit::App(id) | Hit::AppIcon(id) => self.rows.iter_mut().find(|r| r.app == id),
            _ => None,
        }
    }

    fn hover(&mut self, h: Hit) {
        let on = |b: bool| b as u32 as f32;
        self.master.hover.target = on(matches!(h, Hit::Master | Hit::MasterIcon));
        self.density.hover.target = on(h == Hit::Density);
        for r in &mut self.rows {
            r.hover.target = on(h == Hit::App(r.app) || h == Hit::AppIcon(r.app));
        }
        self.pin_hover.target = on(h == Hit::Pin);
        self.tune_hover.target = on(h == Hit::Tune);
        self.quit_hover.target = on(h == Hit::Quit);
        for (i, t) in self.toggle_hover.iter_mut().enumerate() {
            t.target = on(h == Hit::Toggle(i));
        }
    }

    // ---- 滑鼠 ----

    pub fn mouse_move(&mut self, x: f32, y: f32) -> Option<Action> {
        if self.glint.target == 0.0 && self.glint.x < 0.05 {
            // 光點從滑鼠進來的地方亮起，不要從遠處飛過來
            self.glint_x.snap(x);
            self.glint_y.snap(y);
        }
        self.glint_x.target = x;
        self.glint_y.target = y;
        self.glint.target = 1.0;
        self.grab.target = 1.0;
        let held = self.held;
        match held {
            Hit::None => {
                let h = self.hit(x, y);
                self.hover(h);
                None
            }
            Hit::Master | Hit::App(_) | Hit::Density => {
                let r = self.row(held)?;
                let v = r.value_at(x);
                r.drive(v);
                (held == Hit::Density).then_some(Action::Settings)
            }
            _ => None,
        }
    }

    pub fn mouse_leave(&mut self) {
        self.glint.target = 0.0;
        self.grab.target = 0.0;
        self.hover(Hit::None);
    }

    pub fn mouse_down(&mut self, x: f32, y: f32) -> Option<Action> {
        let h = self.hit(x, y);
        self.held = h;
        match h {
            Hit::None => Some(Action::Drag),
            Hit::Master | Hit::App(_) | Hit::Density => {
                let r = self.row(h)?;
                r.press.target = 1.0;
                let v = r.value_at(x);
                r.drive(v);
                // 靜音時去拉音量，表示想聽到聲音，順便解除靜音
                if r.muted {
                    r.set_mute(false);
                    return Some(Action::Audio(if h == Hit::Master { Cmd::MasterMute(false) } else { Cmd::AppMute(r.app, false) }));
                }
                (h == Hit::Density).then_some(Action::Settings)
            }
            _ => {
                if let Some(r) = self.row(h) {
                    r.press.target = 1.0;
                }
                None
            }
        }
    }

    pub fn mouse_up(&mut self, x: f32, y: f32, s: &mut Settings) -> Option<Action> {
        let held = std::mem::replace(&mut self.held, Hit::None);
        for r in self.rows.iter_mut().chain([&mut self.master, &mut self.density]) {
            r.press.target = 0.0;
        }
        let over = self.hit(x, y);
        self.hover(over);
        if held != over {
            return None; // 按下後移開再放開 = 取消
        }
        match held {
            Hit::MasterIcon | Hit::AppIcon(_) => {
                let r = self.row(held)?;
                let on = !r.muted;
                r.set_mute(on);
                Some(Action::Audio(if held == Hit::MasterIcon { Cmd::MasterMute(on) } else { Cmd::AppMute(r.app, on) }))
            }
            Hit::Tune => {
                self.toggle_settings();
                None
            }
            Hit::Pin => {
                s.topmost = !s.topmost;
                Some(Action::Settings)
            }
            Hit::Toggle(i) => {
                let v = [&mut s.blur, &mut s.topmost, &mut s.light, &mut s.autostart];
                let v = v.into_iter().nth(i)?;
                *v = !*v;
                Some(Action::Settings)
            }
            Hit::Quit => Some(Action::Quit),
            _ => None,
        }
    }

    /// 拖曳中途被系統打斷（例如跳出其他視窗）
    pub fn cancel(&mut self) {
        self.held = Hit::None;
        for r in self.rows.iter_mut().chain([&mut self.master, &mut self.density]) {
            r.press.target = 0.0;
        }
    }

    pub fn toggle_settings(&mut self) {
        self.open.target = if self.open.target > 0.5 { 0.0 } else { 1.0 };
    }

    /// 滾輪：一格 2%
    pub fn wheel(&mut self, x: f32, y: f32, notches: f32) -> Option<Action> {
        let h = self.hit(x, y);
        let r = self.row(h)?;
        let v = r.volume.target + notches * 0.02;
        r.drive(v);
        (h == Hit::Density).then_some(Action::Settings)
    }

    // ---- 繪製 ----

    fn prepare(&mut self, g: &Gfx) {
        if self.paint.is_none() {
            let white = |a: f32| [1.0, 1.0, 1.0, a];
            let stops = (|| {
                Some((
                    g.stops(&[(0.0, white(0.95)), (0.22, white(0.38)), (0.5, white(0.10)), (0.78, white(0.22)), (1.0, white(0.70))])?,
                    g.stops(&[(0.0, white(0.20)), (0.30, white(0.05)), (0.55, white(0.0)), (1.0, white(0.07))])?,
                    g.stops(&[(0.0, white(0.20)), (0.35, white(0.08)), (1.0, white(0.0))])?,
                ))
            })();
            if let Some((rim, gloss, sheen)) = stops {
                self.paint = Some(Paint {
                    rim,
                    gloss,
                    sheen,
                    device: None,
                    title_w: 0.0,
                    title: g.layout(t("音量", "Volume"), &g.fonts.title, 60.0, 28.0),
                    empty: g.layout(t("目前沒有程式在使用聲音", "No apps are playing sound"), &g.fonts.center, WIDTH - PAD * 2.0, 34.0),
                    quit: g.layout(t("結束程式", "Quit"), &g.fonts.center, WIDTH - PAD * 2.0, 34.0),
                    toggles: toggle_labels().iter().map(|label| g.layout(label, &g.fonts.body, 180.0, TOGGLE_H)).collect(),
                });
            }
        }
        if let Some(p) = &mut self.paint {
            if p.device.is_none() {
                let name = if self.has_master { self.device.as_str() } else { t("找不到播放裝置", "No playback device") };
                p.title_w = p.title.as_ref().map_or(26.0, |l| g.text_width(l));
                p.device = g.layout(name, &g.fonts.small, WIDTH - PAD * 2.0 - 8.0 - p.title_w - 72.0, 28.0);
            }
        }
        for r in self.rows.iter_mut().chain([&mut self.master, &mut self.density]) {
            if r.ready {
                continue;
            }
            r.ready = true;
            let mut tint = [0.66, 0.85, 1.0];
            if let Art::App { meta, bitmap, letter } = &mut r.art {
                if let Some(m) = meta.get() {
                    r.name = m.name.clone();
                    tint = m.tint;
                    *bitmap = m.icon.as_ref().and_then(|i| g.bitmap(i.w, i.h, &i.bgra));
                    let c = if m.icon.is_none() && m.name == lang::system_sounds() { "♪".into() } else { m.name.chars().take(1).collect::<String>() };
                    *letter = g.layout(&c, &g.fonts.center, 24.0, 24.0);
                }
            }
            r.label = g.layout(&r.name, &g.fonts.body, WIDTH - PAD * 2.0 - ICON_W - 62.0, r.rect.h.max(ROW_H));
            r.label_w = r.label.as_ref().map_or(0.0, |l| g.text_width(l));
            let t = |a: f32| [tint[0], tint[1], tint[2], a];
            r.glow = g.stops(&[(0.0, t(0.12)), (0.50, t(0.34)), (0.84, t(0.74)), (0.93, t(0.42)), (1.0, t(0.0))]);
        }
    }

    pub fn draw(&mut self, g: &Gfx, density: f32) {
        self.prepare(g);
        let Some(p) = &self.paint else { return };
        let light = self.light.x;
        let body = Rect::new(0.0, 0.0, WIDTH, self.height());
        #[cfg(feature = "demo")]
        g.draw_wall(body, RADIUS, self.blur.x > 0.5);

        // 字的顏色：深色玻璃用白字，淺色玻璃用深字，切換時漸變
        let ink: Color = [mix(1.0, 0.07, light), mix(1.0, 0.09, light), mix(1.0, 0.13, light), 1.0];
        let shadow = 0.32 * (1.0 - light);
        let write = |t: &Option<IDWriteTextLayout>, x: f32, y: f32, a: f32| {
            if let Some(t) = t {
                g.text(t, x, y + 0.75, [0.0, 0.0, 0.0, shadow * a]);
                g.text(t, x, y, fade(ink, a));
            }
        };

        self.draw_glass(g, p, body, density);

        // 標題列
        let grab = 0.26 + 0.24 * self.grab.x;
        g.fill(Rect::new(WIDTH / 2.0 - 17.0, 6.0, 34.0, 4.0), 2.0, fade(ink, grab));
        write(&p.title, PAD + 5.0, 10.0, 0.96);
        write(&p.device, PAD + 12.0 + p.title_w, 10.5, 0.62);
        for (r, h) in [(self.pin_rect(), self.pin_hover.x), (self.tune_rect(), self.tune_hover.x)] {
            g.fill(r, 9.0, fade(ink, 0.12 * h));
        }
        g.icon_pin(self.pin_rect().inset(5.5), fade(ink, mix(0.55, 0.95, self.pin_on.x.max(self.pin_hover.x))), self.pin_on.x);
        g.icon_tune(self.tune_rect().inset(4.5), fade(ink, mix(0.62, 0.95, self.open.x.max(self.tune_hover.x))), self.open.x);

        // 滑桿
        let alpha = if self.has_master { 1.0 } else { 0.4 };
        self.draw_row(g, &self.master, ink, shadow, alpha);
        for r in &self.rows {
            if r.show.x > 0.01 {
                self.draw_row(g, r, ink, shadow, r.show.x * r.show.x);
            }
        }
        if self.empty.x > 0.01 {
            write(&p.empty, PAD, self.density.rect.y - 14.0 + GAP - 34.0 * self.empty.x - 2.0, 0.6 * self.empty.x);
        }

        // 設定面板，展開時從下面露出來
        let open = self.open.x;
        if open > 0.01 {
            let a = ((open - 0.25) / 0.75).clamp(0.0, 1.0);
            g.clip(Rect::new(0.0, 0.0, WIDTH, body.h - 4.0), || {
                let d = self.density.rect;
                g.fill(Rect::new(PAD + 6.0, d.y - 8.0, d.w - 12.0, 1.0), 0.0, fade(ink, 0.14 * a));
                self.draw_row(g, &self.density, ink, shadow, a);
                for i in 0..4 {
                    let r = self.toggle_rect(i);
                    g.fill(r.inset(1.0), 10.0, fade(ink, 0.07 * self.toggle_hover[i].x * a));
                    write(&p.toggles[i], r.x + 10.0, r.y, 0.92 * a);
                    self.draw_switch(g, r, self.toggle_on[i].x, ink, a);
                }
                let q = self.quit_rect();
                g.fill(q, 12.0, fade(ink, (0.09 + 0.08 * self.quit_hover.x) * a));
                write(&p.quit, q.x, q.y, 0.92 * a);
            });
        }
    }

    /// 玻璃本體：底色、斜向光澤、跟著滑鼠的光點、邊緣厚度、外框高光。
    fn draw_glass(&self, g: &Gfx, p: &Paint, r: Rect, density: f32) {
        let light = self.light.x;
        let tint = [mix(0.05, 0.96, light), mix(0.07, 0.97, light), mix(0.11, 1.0, light), density * mix(0.92, 0.86, light)];
        g.fill(r, RADIUS, tint);

        let k = mix(1.0, 1.7, light);
        g.fill_linear(r, RADIUS, &p.gloss, (0.0, 0.0), (r.w * 0.75, r.h.min(420.0)), 0.75 * k.min(1.3));
        g.fill_radial(r, RADIUS, &p.sheen, (self.glint_x.x, self.glint_y.x), 170.0, (self.glint.x * 0.75 * k).min(1.0));

        // 光線角度隨視窗位置改變：拖動時邊緣的反光會跟著流動
        let ang = (-128.0 + 70.0 * self.tilt.x).to_radians();
        let (cx, cy) = r.center();
        let (dx, dy) = (ang.cos() * r.w * 0.62, ang.sin() * r.h * 0.56);
        let (a, b) = ((cx + dx, cy + dy), (cx - dx, cy - dy));
        let beat = self.master.peak * (1.0 - self.master.mute.x) * 0.25;
        // 由外往內三圈越來越淡，做出玻璃邊緣的厚度
        for (w, o) in [(9.0, 0.055), (5.0, 0.085), (2.4, 0.13)] {
            g.stroke_linear(r.inset(1.0 + w / 2.0), RADIUS - 1.0 - w / 2.0, w, &p.rim, a, b, o * k + beat * 0.12);
        }
        g.stroke(r.inset(0.5), RADIUS - 0.5, 1.0, [0.0, 0.0, 0.0, mix(0.28, 0.10, light)]);
        g.stroke_linear(r.inset(1.5), RADIUS - 1.5, 1.0, &p.rim, a, b, (0.62 + beat) * k.min(1.4));
    }

    fn draw_row(&self, g: &Gfx, row: &Row, ink: Color, shadow: f32, alpha: f32) {
        let light = self.light.x;
        let r = row.rect;
        let big = 1.0 + 0.012 * row.press.x;
        let h = row.hover.x.max(row.press.x);
        let mute = row.mute.x;
        let live = 1.0 - 0.6 * mute;
        let v = row.volume.x.clamp(0.0, 1.0);

        g.scaled(big, r.center(), || {
            // 凹槽
            let groove = mix(0.085, 0.065, light) + 0.03 * h;
            g.fill(r, ROW_R, fade(ink, groove * alpha));

            // 填滿的部分
            let w = ICON_W + (r.w - ICON_W) * v;
            let white = mix(0.20 + 0.05 * h, 0.62 + 0.1 * h, light) * live * alpha;
            g.clip(Rect::new(r.x, r.y, w, r.h), || g.fill(r, ROW_R, [1.0, 1.0, 1.0, white]));

            // 即時音量計：用程式圖示的代表色發光
            if row.peak > 0.0 {
                if let Some(glow) = &row.glow {
                    let m = w * row.peak.clamp(0.0, 1.0).powf(0.62);
                    g.clip(Rect::new(r.x, r.y, m.min(w), r.h), || {
                        g.fill_linear(r, ROW_R, glow, (r.x, 0.0), (r.x + m, 0.0), 0.78 * alpha * live);
                    });
                }
            }

            // 填滿部分的右緣把手
            let grip = mix(0.62, 0.55, light) + 0.38 * h;
            let gc = [mix(1.0, 0.25, light), mix(1.0, 0.30, light), mix(1.0, 0.38, light), grip * live * alpha];
            let gh = r.h * (0.42 + 0.08 * h);
            // 把手剛好壓在字上時淡掉，字比較好讀
            let gx = r.x + w - 6.0;
            let over = |a: f32, b: f32| ((gx - a + 6.0) / 6.0).min((b + 6.0 - gx) / 6.0).clamp(0.0, 1.0);
            let name = over(r.x + ICON_W + 2.0, r.x + ICON_W + 2.0 + row.label_w);
            let number = over(r.x + r.w - 52.0, r.x + r.w - 15.0);
            let gc = fade(gc, 1.0 - 0.78 * name.max(number));
            g.fill(Rect::new(r.x + w - 7.5, r.y + (r.h - gh) / 2.0, 3.0, gh), 1.5, gc);

            // 上緣高光
            if let Some(p) = &self.paint {
                g.stroke_linear(r.inset(0.5), ROW_R - 0.5, 1.0, &p.rim, (r.x, r.y - 4.0), (r.x + r.w * 0.25, r.y + r.h + 8.0), mix(0.30, 0.55, light) * alpha);
            }

            // 圖示
            let s = 23.0;
            let ic = Rect::new(r.x + (ICON_W - 6.0 - s) / 2.0, r.y + (r.h - s) / 2.0, s, s);
            match &row.art {
                Art::Speaker => g.icon_speaker(ic, fade(ink, 0.95 * alpha), v, mute),
                Art::Half => g.icon_half(ic, fade(ink, 0.9 * alpha)),
                Art::App { bitmap, letter, .. } => {
                    let a = (1.0 - 0.62 * mute) * alpha;
                    match bitmap {
                        Some(b) => g.image(b, ic, a),
                        None => {
                            g.fill(ic, 7.0, fade(ink, 0.16 * a));
                            if let Some(l) = letter {
                                g.text(l, ic.x - 0.5, ic.y - 0.5, fade(ink, 0.95 * a));
                            }
                        }
                    }
                    g.icon_slash(ic, fade(ink, 0.95 * alpha), mute);
                }
            }

        });

        // 文字不跟著縮放，按下時字才不會抖
        {
            if let Some(l) = &row.label {
                let (x, y, a) = (r.x + ICON_W + 2.0, r.y + (r.h - ROW_H.max(r.h)) / 2.0, mix(0.97, 0.6, mute) * alpha);
                g.text(l, x, y + 0.75, [0.0, 0.0, 0.0, shadow * a]);
                g.text(l, x, y, fade(ink, a));
            }
            let text = if row.muted { t("靜音", "Muted").to_string() } else { format!("{}%", (row.volume.target * 100.0).round() as i32) };
            if let Some(l) = g.layout(&text, &g.fonts.number, 48.0, r.h) {
                let (x, a) = (r.x + r.w - 48.0 - 15.0, mix(0.90, 0.6, mute) * alpha);
                g.text(&l, x, r.y + 0.75, [0.0, 0.0, 0.0, shadow * a]);
                g.text(&l, x, r.y, fade(ink, a));
            }
        }
    }

    fn draw_switch(&self, g: &Gfx, row: Rect, on: f32, ink: Color, a: f32) {
        let r = Rect::new(row.x + row.w - 46.0, row.y + (row.h - 20.0) / 2.0, 36.0, 20.0);
        g.fill(r, 10.0, fade(ink, 0.18 * (1.0 - on) * a));
        g.fill(r, 10.0, [0.30, 0.66, 1.0, 0.92 * on * a]);
        g.stroke(r.inset(0.5), 9.5, 1.0, [1.0, 1.0, 1.0, 0.18 * a]);
        g.circle(r.x + 10.0 + 16.0 * on, r.y + 10.0, 7.4, [1.0, 1.0, 1.0, 0.98 * a]);
    }
}
