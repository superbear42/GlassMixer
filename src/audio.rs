//! 音量引擎：在自己的執行緒上跟 Windows 音效系統（Core Audio）溝通。
//!
//! 為什麼要獨立一條執行緒？
//!   畫面要順，就不能讓「問系統現在音量多少」這種動作卡住畫面。
//!   所以分工：畫面執行緒只管畫，這裡只管音效，兩邊用 channel 傳指令。

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{Interface, Result, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::*;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::procinfo::{self, Meta};

/// 音量引擎有新資料時，用這個訊息叫醒畫面。
pub const WM_AUDIO: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;

/// 一個程式目前的狀態（給畫面看的）。
#[derive(Clone)]
pub struct AppState {
    pub id: u32,
    pub meta: Arc<OnceLock<Meta>>,
    pub volume: f32,
    pub muted: bool,
    pub peak: f32,
}

#[derive(Clone, Default)]
pub struct Snapshot {
    /// 目前預設的播放裝置名稱；沒有裝置時是空字串
    pub device: String,
    pub has_master: bool,
    pub volume: f32,
    pub muted: bool,
    pub peak: f32,
    pub apps: Vec<AppState>,
    /// 有程式的名稱還沒讀完，先別顯示「沒有程式」
    pub pending: bool,
}

/// 畫面 → 音量引擎的指令。
pub enum Cmd {
    MasterVolume(f32),
    MasterMute(bool),
    AppVolume(u32, f32),
    AppMute(u32, bool),
}

pub fn spawn(hwnd: HWND, shared: Arc<Mutex<Snapshot>>) -> Sender<Cmd> {
    let (tx, rx) = channel();
    let hwnd = hwnd.0 as isize;
    std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            // 音效服務重啟之類的狀況會讓建立失敗，等一下再試
            loop {
                match Engine::new(hwnd, shared.clone()) {
                    Ok(mut e) => {
                        e.run(&rx);
                        return;
                    }
                    Err(_) => std::thread::sleep(Duration::from_secs(2)),
                }
            }
        })
        .expect("audio thread");
    tx
}

/// 一個聲音工作階段。同一個程式可能有好幾個（例如瀏覽器）。
struct Session {
    volume: ISimpleAudioVolume,
    meter: Option<IAudioMeterInformation>,
}

/// 把同一個程式的所有工作階段合成一組。
struct Group {
    id: u32,
    meta: Arc<OnceLock<Meta>>,
    sessions: Vec<Session>,
    volume: f32,
    muted: bool,
}

struct Master {
    id: String,
    name: String,
    volume: IAudioEndpointVolume,
    meter: Option<IAudioMeterInformation>,
}

struct Engine {
    hwnd: isize,
    shared: Arc<Mutex<Snapshot>>,
    enumerator: IMMDeviceEnumerator,
    managers: HashMap<String, IAudioSessionManager2>,
    master: Option<Master>,
    groups: Vec<Group>,
    /// 程式路徑 → 固定編號與名稱圖示
    known: HashMap<String, (u32, Arc<OnceLock<Meta>>)>,
    /// PID → 程式路徑（查一次就記著）
    pids: HashMap<u32, String>,
    next_id: u32,
}

unsafe fn take_string(p: PWSTR) -> String {
    let s = p.to_string().unwrap_or_default();
    CoTaskMemFree(Some(p.0 as _));
    s
}

impl Engine {
    fn new(hwnd: isize, shared: Arc<Mutex<Snapshot>>) -> Result<Self> {
        let enumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        Ok(Self {
            hwnd,
            shared,
            enumerator,
            managers: HashMap::new(),
            master: None,
            groups: Vec::new(),
            known: HashMap::new(),
            pids: HashMap::new(),
            next_id: 1,
        })
    }

    fn run(&mut self, rx: &Receiver<Cmd>) {
        let mut last_scan: Option<Instant> = None;
        let mut last_volume = Instant::now();
        let mut quiet_since = Instant::now();
        let mut was_loud = false;

        loop {
            // 有聲音時約每 25ms 量一次；安靜超過 1 秒就放慢，省電
            let wait = if quiet_since.elapsed() > Duration::from_secs(1) { 90 } else { 25 };
            match rx.recv_timeout(Duration::from_millis(wait)) {
                Ok(cmd) => {
                    self.apply(cmd);
                    while let Ok(cmd) = rx.try_recv() {
                        self.apply(cmd);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }

            let mut changed = false;
            if last_scan.map_or(true, |t| t.elapsed() > Duration::from_millis(900)) {
                last_scan = Some(Instant::now());
                self.scan();
                changed = true;
            }
            if changed || last_volume.elapsed() > Duration::from_millis(150) {
                last_volume = Instant::now();
                self.read_volumes();
                changed = true;
            }

            let loud = self.publish();
            if loud {
                quiet_since = Instant::now();
            }
            if changed || loud || was_loud {
                unsafe {
                    let _ = PostMessageW(Some(HWND(self.hwnd as _)), WM_AUDIO, WPARAM(0), LPARAM(0));
                }
            }
            was_loud = loud;
        }
    }

    /// 執行畫面送來的指令。
    fn apply(&mut self, cmd: Cmd) {
        unsafe {
            match cmd {
                Cmd::MasterVolume(v) => {
                    if let Some(m) = &self.master {
                        let _ = m.volume.SetMasterVolumeLevelScalar(v.clamp(0.0, 1.0), std::ptr::null());
                    }
                }
                Cmd::MasterMute(on) => {
                    if let Some(m) = &self.master {
                        let _ = m.volume.SetMute(on, std::ptr::null());
                    }
                }
                Cmd::AppVolume(id, v) => {
                    if let Some(g) = self.groups.iter_mut().find(|g| g.id == id) {
                        g.volume = v.clamp(0.0, 1.0);
                        for s in &g.sessions {
                            let _ = s.volume.SetMasterVolume(g.volume, std::ptr::null());
                        }
                    }
                }
                Cmd::AppMute(id, on) => {
                    if let Some(g) = self.groups.iter_mut().find(|g| g.id == id) {
                        g.muted = on;
                        for s in &g.sessions {
                            let _ = s.volume.SetMute(on, std::ptr::null());
                        }
                    }
                }
            }
        }
    }

    /// 重新掃描：預設裝置有沒有換、有沒有新程式開始出聲或關掉。
    fn scan(&mut self) {
        unsafe {
            if self.scan_master().is_err() {
                self.master = None;
            }
            let mut groups: Vec<Group> = Vec::new();
            let mut alive: Vec<u32> = Vec::new();
            let _ = self.scan_sessions(&mut groups, &mut alive);
            self.pids.retain(|pid, _| alive.contains(pid));
            self.groups = groups;
        }
    }

    unsafe fn scan_master(&mut self) -> Result<()> {
        let dev = self.enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
        let id = take_string(dev.GetId()?);
        if self.master.as_ref().is_some_and(|m| m.id == id) {
            return Ok(());
        }
        let name = dev
            .OpenPropertyStore(STGM_READ)
            .and_then(|s| s.GetValue(&PKEY_Device_FriendlyName))
            .and_then(|v| PropVariantToStringAlloc(&v))
            .map(|p| take_string(p))
            .unwrap_or_default();
        self.master = Some(Master {
            id,
            name,
            volume: dev.Activate(CLSCTX_ALL, None)?,
            meter: dev.Activate(CLSCTX_ALL, None).ok(),
        });
        Ok(())
    }

    unsafe fn scan_sessions(&mut self, groups: &mut Vec<Group>, alive: &mut Vec<u32>) -> Result<()> {
        // 看所有播放裝置，不只預設那個：有些程式會自己指定輸出到別的喇叭或耳機
        let devices = self.enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let mut seen = Vec::new();
        for i in 0..devices.GetCount()? {
            let Ok(dev) = devices.Item(i) else { continue };
            let Ok(id) = dev.GetId() else { continue };
            let id = take_string(id);
            seen.push(id.clone());
            if !self.managers.contains_key(&id) {
                match dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) {
                    Ok(m) => {
                        self.managers.insert(id.clone(), m);
                    }
                    Err(_) => continue,
                }
            }
            let list = match self.managers[&id].GetSessionEnumerator() {
                Ok(l) => l,
                Err(_) => {
                    self.managers.remove(&id);
                    continue;
                }
            };
            for n in 0..list.GetCount().unwrap_or(0) {
                if let Ok(c) = list.GetSession(n) {
                    let _ = self.add_session(&c, groups, alive);
                }
            }
        }
        self.managers.retain(|k, _| seen.contains(k));
        Ok(())
    }

    unsafe fn add_session(&mut self, c: &IAudioSessionControl, groups: &mut Vec<Group>, alive: &mut Vec<u32>) -> Result<()> {
        let c2: IAudioSessionControl2 = c.cast()?;
        if c2.GetState()? == AudioSessionStateExpired {
            return Ok(());
        }
        let pid = c2.GetProcessId().unwrap_or(0);
        let system = pid == 0 || c2.IsSystemSoundsSession().0 == 0;
        let key = if system {
            procinfo::SYSTEM_KEY.to_string()
        } else {
            alive.push(pid);
            match self.pids.get(&pid) {
                Some(k) => k.clone(),
                None => {
                    // 程式已經關掉、只剩殘留工作階段的，就不顯示
                    let Some(k) = procinfo::process_key(pid) else { return Ok(()) };
                    self.pids.insert(pid, k.clone());
                    k
                }
            }
        };

        let session = Session { volume: c.cast()?, meter: c.cast().ok() };
        let (id, meta) = match self.known.get(&key) {
            Some(v) => v.clone(),
            None => {
                let v = (self.next_id, procinfo::resolve(&key, pid));
                self.next_id += 1;
                self.known.insert(key, v.clone());
                v
            }
        };
        match groups.iter_mut().find(|g| g.id == id) {
            Some(g) => g.sessions.push(session),
            None => groups.push(Group { id, meta, sessions: vec![session], volume: 1.0, muted: false }),
        }
        Ok(())
    }

    /// 讀目前音量。使用者也可能從 Windows 音量混音程式或鍵盤調，所以要定期同步。
    fn read_volumes(&mut self) {
        unsafe {
            for g in &mut self.groups {
                let mut vol: f32 = 0.0;
                let mut muted = true;
                for s in &g.sessions {
                    vol = vol.max(s.volume.GetMasterVolume().unwrap_or(0.0));
                    muted &= s.volume.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                }
                g.volume = vol;
                g.muted = muted;
            }
        }
    }

    /// 量音量計，把結果放到共用區。回傳現在有沒有聲音。
    fn publish(&mut self) -> bool {
        unsafe {
            let peak = |m: &Option<IAudioMeterInformation>| {
                m.as_ref().and_then(|m| m.GetPeakValue().ok()).unwrap_or(0.0)
            };
            let mut snap = Snapshot::default();
            let mut loud = false;
            if let Some(m) = &self.master {
                snap.has_master = true;
                snap.device = m.name.clone();
                snap.volume = m.volume.GetMasterVolumeLevelScalar().unwrap_or(0.0);
                snap.muted = m.volume.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                snap.peak = peak(&m.meter);
                loud |= snap.peak > 0.001;
            }
            for g in &self.groups {
                if g.meta.get().is_none() {
                    snap.pending = true;
                    continue; // 名稱和圖示還在讀，下一輪再出現
                }
                let p = g.sessions.iter().map(|s| peak(&s.meter)).fold(0.0, f32::max);
                loud |= p > 0.001;
                snap.apps.push(AppState { id: g.id, meta: g.meta.clone(), volume: g.volume, muted: g.muted, peak: p });
            }
            *self.shared.lock().unwrap() = snap;
            loud
        }
    }
}

/// 開發測試用的假資料。
#[cfg(feature = "demo")]
pub fn spawn_demo(hwnd: HWND, shared: Arc<Mutex<Snapshot>>) -> Sender<Cmd> {
    let (tx, rx) = channel();
    let hwnd = hwnd.0 as isize;
    std::thread::spawn(move || {
        let t0 = Instant::now();
        let mk = |id: u32, name: &str, c: Option<(u8, u8, u8)>, volume: f32, muted: bool| AppState {
            id,
            meta: Arc::new(OnceLock::from(Meta::demo(name, c))),
            volume,
            muted,
            peak: 0.0,
        };
        let mut s = Snapshot {
            device: "喇叭 (Realtek(R) Audio)".into(),
            has_master: true,
            volume: 0.64,
            apps: vec![
                mk(1, crate::lang::system_sounds(), None, 0.5, false),
                mk(2, "Google Chrome", Some((234, 88, 62)), 0.78, false),
                mk(3, "Spotify", Some((30, 215, 96)), 0.42, false),
                mk(4, "Discord", Some((88, 101, 242)), 1.0, false),
                mk(5, "Project Zomboid 超級無敵長的遊戲名稱測試", Some((190, 60, 50)), 0.25, true),
            ],
            ..Default::default()
        };
        // 用自己的 exe 測試讀取名稱與圖示
        let me = std::env::current_exe().unwrap().display().to_string();
        s.apps.push(AppState { id: 20, meta: procinfo::resolve(&me, std::process::id()), volume: 0.7, muted: false, peak: 0.0 });
        while s.apps.last().unwrap().meta.get().is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        loop {
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(Cmd::MasterVolume(v)) => s.volume = v,
                Ok(Cmd::MasterMute(m)) => s.muted = m,
                Ok(Cmd::AppVolume(id, v)) => s.apps.iter_mut().filter(|a| a.id == id).for_each(|a| a.volume = v),
                Ok(Cmd::AppMute(id, m)) => s.apps.iter_mut().filter(|a| a.id == id).for_each(|a| a.muted = m),
                Err(RecvTimeoutError::Disconnected) => return,
                Err(_) => {}
            }
            let t = t0.elapsed().as_secs_f32();
            for a in &mut s.apps {
                a.peak = if a.id == 2 || a.id == 3 || a.id == 20 { 0.45 + 0.4 * (t * (5.0 + a.id as f32)).sin() } else { 0.0 };
            }
            s.peak = s.apps.iter().map(|a| a.peak * a.volume).fold(0.0, f32::max);
            if std::env::args().any(|a| a == "--addremove") && t > 6.0 && s.apps.len() == 6 {
                s.apps.remove(2);
                s.apps.push(mk(9, "VLC media player", Some((255, 136, 0)), 0.9, false));
                s.apps.push(mk(10, "Steam", Some((60, 120, 180)), 0.9, false));
            }
            *shared.lock().unwrap() = s.clone();
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as _)), WM_AUDIO, WPARAM(0), LPARAM(0));
            }
        }
    });
    tx
}
