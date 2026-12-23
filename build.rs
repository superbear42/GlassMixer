// 編譯時把圖示、版本資訊和 DPI 設定塞進 exe
fn main() {
    println!("cargo:rerun-if-changed=assets");
    embed_resource::compile("assets/app.rc", embed_resource::NONE).manifest_optional().unwrap();
}
