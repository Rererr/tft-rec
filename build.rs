//! exe にアイコンを埋め込む。番号は `src/main.rs` と `src/player/main.rs` で使う。

fn main() {
    println!("cargo:rerun-if-changed=assets");
    if let Err(e) = embed() {
        panic!("アイコンを埋め込めません: {e}");
    }
}

fn embed() -> std::io::Result<()> {
    for (bin, description) in [("tft-recorder", "TFT 自動録画"), ("tft-player", "TFT 録画")] {
        let mut resource = winresource::WindowsResource::new();
        resource
            .set("FileDescription", description)
            .set("ProductName", "TFT 録画")
            .set_language(0x0411)
            .set_icon_with_id("assets/app.ico", "1");
        if bin == "tft-recorder" {
            resource
                .set_icon_with_id("assets/tray-waiting.ico", "2")
                .set_icon_with_id("assets/tray-recording.ico", "3")
                .set_icon_with_id("assets/tray-error.ico", "4");
        }
        resource.compile_for(bin)?;
    }
    Ok(())
}
