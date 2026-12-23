//! 介面文字：Windows 顯示語言是中文就用中文，其他一律用英文。
use std::sync::OnceLock;
use windows::Win32::Globalization::GetUserDefaultUILanguage;

fn chinese() -> bool {
    static CHINESE: OnceLock<bool> = OnceLock::new();
    const LANG_CHINESE: u16 = 0x04;
    // 語言代碼的低 10 位元是主要語言，繁體、簡體都算中文
    *CHINESE.get_or_init(|| unsafe { GetUserDefaultUILanguage() } & 0x3FF == LANG_CHINESE)
}

/// 依 Windows 語言選一種。
pub fn t(zh: &'static str, en: &'static str) -> &'static str {
    if chinese() {
        zh
    } else {
        en
    }
}

/// Windows 自己的提示音，名稱在兩個地方會用到，所以集中在這裡。
pub fn system_sounds() -> &'static str {
    t("系統音效", "System sounds")
}

pub fn app_name() -> &'static str {
    t("玻璃音量", "GlassMixer")
}
