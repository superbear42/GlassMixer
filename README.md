# 玻璃音量 GlassMixer

**繁體中文** | [English](README.en.md)

放在桌面上的透明玻璃小工具，即時調整每個程式的音量。單一執行檔，不用安裝。

<p align="center"><img src="docs/screenshot.png" width="296" alt="玻璃音量的畫面：主音量、系統音效、Steam、Google Chrome 各有一條滑桿"></p>

適用 Windows 11，用 Rust 寫成，畫面由 Direct2D 和 Windows 內建的合成器繪製。

介面有中文和英文，跟著 Windows 的顯示語言自動切換。

## 操作

| 動作 | 效果 |
| --- | --- |
| 拖動標題列或空白處 | 移動視窗，放手有慣性，靠近螢幕邊緣會吸附 |
| 在滑桿上拖動或點一下 | 調音量 |
| 滑鼠滾輪 | 微調，一格 2% |
| 點左邊圖示 | 靜音／取消靜音 |
| 圖釘 | 切換要不要浮在一般視窗上面 |
| 右上角拉桿圖示，或按右鍵 | 打開設定 |

設定裡有玻璃濃度、背景模糊、淺色玻璃、開機自動啟動、結束程式。

程式要「正在使用聲音」才會出現在清單裡，這和 Windows 內建的音量混音程式一樣。

## 會不會擋到其他視窗

- 平常貼在桌面上，任何視窗都可以蓋過它；按 Win+D 顯示桌面就看得到
- 按下圖釘後會浮在一般視窗上面，但有全螢幕程式（遊戲、全螢幕影片）時會自動讓開
- 剛打開時會先浮在最上面 4 秒，讓你看到它在哪裡
- 被蓋住找不到時，再開一次 `GlassMixer.exe`，它會浮上來

## 它會動到電腦的哪些地方

- 設定存在 `%APPDATA%\GlassMixer\settings.ini`
- 打開「開機自動啟動」時，才會在登錄檔 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 加一筆 `GlassMixer`；關掉開關就刪除
- 不連網路、不需要系統管理員權限

要移除：先關掉「開機自動啟動」、結束程式，再刪掉資料夾和上面的設定檔即可。

## 自己編譯

安裝 [Rust](https://rustup.rs) 後，在這個資料夾執行：

```
cargo build --release
```

成品在 `target\release\GlassMixer.exe`。

## 程式碼導覽

| 檔案 | 內容 |
| --- | --- |
| `src/main.rs` | 視窗、滑鼠訊息、拖曳慣性、畫面迴圈 |
| `src/ui.rs` | 版面、彈簧動畫、滑桿繪製 |
| `src/gfx.rs` | Direct2D 繪圖、Windows 合成器的玻璃模糊 |
| `src/audio.rs` | Core Audio：找出正在用聲音的程式、讀寫音量 |
| `src/procinfo.rs` | 程式名稱、圖示、代表色 |
| `src/settings.rs` | 設定檔、開機自動啟動 |
| `src/lang.rs` | 中英文介面文字 |
