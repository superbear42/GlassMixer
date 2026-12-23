//! 從 PID 找出「這是哪個程式」：名稱、圖示、代表色。

use std::sync::{Arc, OnceLock};

use windows::core::{w, Interface, BOOL, HSTRING, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, SIZE};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::{IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY, SIIGBF_ICONONLY};
use windows::Win32::UI::WindowsAndMessaging::*;

pub const SYSTEM_KEY: &str = "@system";

/// 圖示像素，格式 BGRA（顏色已乘上透明度），Direct2D 可以直接吃。
pub struct Icon {
    pub w: u32,
    pub h: u32,
    pub bgra: Vec<u8>,
}

pub struct Meta {
    pub name: String,
    pub icon: Option<Icon>,
    /// 從圖示算出來的代表色，用在音量計的光暈
    pub tint: [f32; 3],
}

const DEFAULT_TINT: [f32; 3] = [0.62, 0.82, 1.0];

/// 程式的識別字串：完整路徑（拿不到就用 exe 名稱）。程式不存在回傳 None。
pub fn process_key(pid: u32) -> Option<String> {
    if let Some(path) = full_path(pid) {
        // 很多程式用 WebView2 播聲音，顯示「WebView2」沒意義，改抓它的主程式
        if path.to_lowercase().ends_with("msedgewebview2.exe") {
            if let Some(p) = webview_host(pid) {
                return Some(p);
            }
        }
        return Some(path);
    }
    process_entry(pid).map(|(name, _)| name)
}

/// 在另一條執行緒慢慢讀名稱和圖示，不擋住音量控制。
pub fn resolve(key: &str, pid: u32) -> Arc<OnceLock<Meta>> {
    let slot = Arc::new(OnceLock::new());
    if key == SYSTEM_KEY {
        let _ = slot.set(Meta { name: crate::lang::system_sounds().into(), icon: None, tint: DEFAULT_TINT });
        return slot;
    }
    let (out, key) = (slot.clone(), key.to_string());
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let meta = load(&key, pid);
        let _ = out.set(meta);
        CoUninitialize();
    });
    slot
}

unsafe fn load(key: &str, pid: u32) -> Meta {
    let stem = key.rsplit(['\\', '/']).next().unwrap_or(key);
    let stem = stem.strip_suffix(".exe").or(stem.strip_suffix(".EXE")).unwrap_or(stem).to_string();

    let mut name = None;
    let mut icon = None;

    // Microsoft Store 的程式：名稱與圖示要跟系統的「應用程式」清單拿
    if let Some(aumid) = app_model_id(pid) {
        let path = HSTRING::from(format!("shell:AppsFolder\\{aumid}"));
        if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&path, None) {
            if let Ok(p) = item.GetDisplayName(SIGDN_NORMALDISPLAY) {
                name = p.to_string().ok().filter(|s| !s.is_empty());
                CoTaskMemFree(Some(p.0 as _));
            }
            icon = shell_icon(&item);
        }
    }
    // Java 遊戲（例如 Minecraft）全都叫 OpenJDK，用視窗標題比較看得懂
    if name.is_none() && matches!(stem.to_lowercase().as_str(), "java" | "javaw") {
        name = window_title(pid);
    }
    if name.is_none() {
        name = file_description(key);
    }
    if icon.is_none() {
        icon = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(key), None)
            .ok()
            .and_then(|i| shell_icon(&i))
            .or_else(|| exe_icon(key));
    }
    let tint = icon.as_ref().map(dominant_color).unwrap_or(DEFAULT_TINT);
    Meta { name: name.unwrap_or(stem), icon, tint }
}

fn full_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// 從系統的程序清單查 (exe 名稱, 上層程序 PID)。
fn process_entry(pid: u32) -> Option<(String, u32)> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = None;
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            if e.th32ProcessID == pid {
                let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
                found = Some((String::from_utf16_lossy(&e.szExeFile[..n]), e.th32ParentProcessID));
                break;
            }
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
        found
    }
}

fn webview_host(mut pid: u32) -> Option<String> {
    for _ in 0..4 {
        let (_, parent) = process_entry(pid)?;
        let path = full_path(parent)?;
        if !path.to_lowercase().ends_with("msedgewebview2.exe") {
            return Some(path);
        }
        pid = parent;
    }
    None
}

unsafe fn app_model_id(pid: u32) -> Option<String> {
    if cfg!(feature = "demo") {
        return None; // Wine 沒有這個函式
    }
    let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    let r = GetApplicationUserModelId(h, &mut len, Some(PWSTR(buf.as_mut_ptr())));
    let _ = CloseHandle(h);
    (r.is_ok() && len > 1).then(|| String::from_utf16_lossy(&buf[..len as usize - 1]))
}

/// exe 內容 → 詳細資料裡的「檔案描述」，例如 chrome.exe → Google Chrome。
unsafe fn file_description(path: &str) -> Option<String> {
    let path = HSTRING::from(path);
    let size = GetFileVersionInfoSizeW(&path, None);
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    GetFileVersionInfoW(&path, None, size, data.as_mut_ptr() as _).ok()?;
    let mut p = std::ptr::null_mut();
    let mut len = 0u32;
    if !VerQueryValueW(data.as_ptr() as _, w!("\\VarFileInfo\\Translation"), &mut p, &mut len).as_bool() || len < 4 {
        return None;
    }
    let (lang, cp) = (*(p as *const u16), *(p as *const u16).add(1));
    let q = HSTRING::from(format!("\\StringFileInfo\\{lang:04x}{cp:04x}\\FileDescription"));
    if !VerQueryValueW(data.as_ptr() as _, &q, &mut p, &mut len).as_bool() || len == 0 {
        return None;
    }
    let s = String::from_utf16_lossy(std::slice::from_raw_parts(p as *const u16, len as usize));
    let s = s.trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string();
    (!s.is_empty()).then_some(s)
}

/// 找某個程序的主視窗標題。
fn window_title(pid: u32) -> Option<String> {
    struct Find {
        pid: u32,
        title: Option<String>,
    }
    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> BOOL {
        let f = &mut *(lp.0 as *mut Find);
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == f.pid && IsWindowVisible(hwnd).as_bool() {
            let mut buf = [0u16; 128];
            let n = GetWindowTextW(hwnd, &mut buf);
            if n > 0 {
                f.title = Some(String::from_utf16_lossy(&buf[..n as usize]));
                return false.into();
            }
        }
        true.into()
    }
    let mut f = Find { pid, title: None };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut f as *mut _ as isize));
    }
    f.title
}

unsafe fn shell_icon(item: &IShellItem) -> Option<Icon> {
    let f: IShellItemImageFactory = item.cast().ok()?;
    let bmp = f.GetImage(SIZE { cx: 64, cy: 64 }, SIIGBF_ICONONLY).ok()?;
    let icon = bitmap_pixels(bmp);
    let _ = DeleteObject(bmp.into());
    icon
}

unsafe fn exe_icon(path: &str) -> Option<Icon> {
    let mut file = [0u16; 260];
    let w: Vec<u16> = path.encode_utf16().collect();
    if w.len() >= file.len() {
        return None;
    }
    file[..w.len()].copy_from_slice(&w);
    let mut icons = [HICON::default()];
    if PrivateExtractIconsW(&file, 0, 64, 64, Some(&mut icons), None, 0) == 0 || icons[0].is_invalid() {
        return None;
    }
    let mut info = ICONINFO::default();
    let got = GetIconInfo(icons[0], &mut info).is_ok();
    let _ = DestroyIcon(icons[0]);
    if !got {
        return None;
    }
    let icon = bitmap_pixels(info.hbmColor);
    let _ = DeleteObject(info.hbmColor.into());
    let _ = DeleteObject(info.hbmMask.into());
    icon
}

/// 把 Windows 點陣圖轉成 BGRA 像素。
unsafe fn bitmap_pixels(bmp: HBITMAP) -> Option<Icon> {
    let mut bm = BITMAP::default();
    if GetObjectW(bmp.into(), size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as _)) == 0 {
        return None;
    }
    let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
    if w <= 0 || h <= 0 || w > 512 || h > 512 {
        return None;
    }
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // 負數 = 由上往下排
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut px = vec![0u8; (w * h * 4) as usize];
    let dc = GetDC(None);
    let lines = GetDIBits(dc, bmp, 0, h as u32, Some(px.as_mut_ptr() as _), &mut info, DIB_RGB_COLORS);
    ReleaseDC(None, dc);
    if lines == 0 {
        return None;
    }
    // 整張全黑全透明 = 沒真的拿到圖，讓呼叫的人改用別的方法
    if px.iter().all(|&b| b == 0) {
        return None;
    }
    let mut any_alpha = false;
    let mut straight = false;
    for p in px.chunks_exact(4) {
        any_alpha |= p[3] != 0;
        straight |= p[0] > p[3] || p[1] > p[3] || p[2] > p[3];
    }
    for p in px.chunks_exact_mut(4) {
        if !any_alpha {
            p[3] = 255;
        } else if straight {
            for c in 0..3 {
                p[c] = (p[c] as u32 * p[3] as u32 / 255) as u8;
            }
        }
    }
    Some(Icon { w: w as u32, h: h as u32, bgra: px })
}

/// 取圖示裡「最鮮豔」的顏色當代表色，再調成適合發光的亮度。
fn dominant_color(icon: &Icon) -> [f32; 3] {
    let mut sum = [0.0f32; 3];
    let mut total = 0.0;
    for p in icon.bgra.chunks_exact(4) {
        let (b, g, r) = (p[0] as f32, p[1] as f32, p[2] as f32);
        let max = r.max(g).max(b);
        let sat = max - r.min(g).min(b);
        let weight = sat * sat;
        sum[0] += r * weight;
        sum[1] += g * weight;
        sum[2] += b * weight;
        total += weight * max;
    }
    if total < 1.0e6 {
        return DEFAULT_TINT; // 黑白圖示沒有代表色
    }
    // 正規化到最亮 = 1，並混一點白讓光暈不會太髒
    let m = sum[0].max(sum[1]).max(sum[2]);
    sum.map(|c| 0.22 + 0.78 * c / m)
}

#[cfg(feature = "demo")]
impl Meta {
    pub fn demo(name: &str, color: Option<(u8, u8, u8)>) -> Meta {
        let icon = color.map(|(r, g, b)| {
            let mut bgra = Vec::new();
            for y in 0..64i32 {
                for x in 0..64i32 {
                    let d = (((x - 32).pow(2) + (y - 32).pow(2)) as f32).sqrt();
                    let a = (30.0 - d).clamp(0.0, 1.0);
                    let ring = if (d - 14.0).abs() < 4.0 { 1.0 } else { 0.0 };
                    for c in [b, g, r] {
                        bgra.push(((c as f32 * (1.0 - ring) + 255.0 * ring) * a) as u8);
                    }
                    bgra.push((a * 255.0) as u8);
                }
            }
            Icon { w: 64, h: 64, bgra }
        });
        let tint = icon.as_ref().map(dominant_color).unwrap_or(DEFAULT_TINT);
        Meta { name: name.into(), icon, tint }
    }
}
