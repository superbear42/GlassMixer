//! 設定檔（%APPDATA%\GlassMixer\settings.ini）與開機自動啟動。

use std::path::PathBuf;

use windows::core::{w, HSTRING};
use windows::Win32::System::Registry::*;

#[derive(Clone, PartialEq, Debug)]
pub struct Settings {
    /// 視窗位置；None = 還沒放過，用預設位置
    pub pos: Option<(i32, i32)>,
    /// 玻璃底色的濃度，0 = 全透明
    pub density: f32,
    pub blur: bool,
    pub topmost: bool,
    pub light: bool,
    /// 不存在設定檔裡，直接以登錄檔的實際狀態為準
    pub autostart: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { pos: None, density: 0.34, blur: true, topmost: false, light: false, autostart: false }
    }
}

fn file() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("GlassMixer").join("settings.ini"))
}

impl Settings {
    pub fn load() -> Self {
        let mut s = Self::default();
        let text = file().and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_default();
        let (mut x, mut y) = (None, None);
        // 第 1 版預設「永遠在最上層」，現在改成預設待在其他視窗後面；舊設定檔的這一項不沿用
        let old = !text.lines().any(|l| l.trim() == "version=2");
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "x" => x = v.parse().ok(),
                "y" => y = v.parse().ok(),
                "density" => s.density = v.parse::<f32>().ok().filter(|d| d.is_finite()).unwrap_or(s.density).clamp(0.0, 1.0),
                "blur" => s.blur = v == "1",
                "topmost" if !old => s.topmost = v == "1",
                "light" => s.light = v == "1",
                _ => {}
            }
        }
        s.pos = x.zip(y);
        s.autostart = autostart_enabled();
        s
    }

    pub fn save(&self) {
        let Some(f) = file() else { return };
        let b = |v: bool| v as u8;
        let mut t = format!("version=2\ndensity={:.3}\nblur={}\ntopmost={}\nlight={}\n", self.density, b(self.blur), b(self.topmost), b(self.light));
        if let Some((x, y)) = self.pos {
            t += &format!("x={x}\ny={y}\n");
        }
        if let Some(dir) = f.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(f, t);
    }
}

const RUN: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const NAME: windows::core::PCWSTR = w!("GlassMixer");

fn autostart_enabled() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN, NAME, RRF_RT_REG_SZ, None, None, None).is_ok() }
}

/// 只有使用者自己打開開關時才會寫入；關掉就刪除。
pub fn set_autostart(on: bool) {
    unsafe {
        if on {
            let Ok(exe) = std::env::current_exe() else { return };
            let cmd = HSTRING::from(format!("\"{}\"", exe.display()));
            let bytes = (cmd.len() as u32 + 1) * 2; // 含結尾的 0
            let _ = RegSetKeyValueW(HKEY_CURRENT_USER, RUN, NAME, REG_SZ.0, Some(cmd.as_ptr() as _), bytes);
        } else {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, NAME);
        }
    }
}

/// Windows 設定 → 個人化 → 色彩 →「透明效果」有沒有開。關掉時系統不提供模糊。
pub fn system_transparency() -> bool {
    let mut v = 1u32;
    let mut n = 4u32;
    unsafe {
        let _ = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("EnableTransparency"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut _ as _),
            Some(&mut n),
        );
    }
    v != 0
}
