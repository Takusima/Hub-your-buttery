#[cfg(windows)]
fn main() {
    use base64::Engine;
    use std::fs;
    use std::path::PathBuf;

    println!("cargo:rerun-if-changed=assets/app.ico.b64");

    let encoded = include_str!("assets/app.ico.b64");
    let icon_bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .expect("assets/app.ico.b64 must contain a valid base64 ICO file");

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"));
    let icon_path = out_dir.join("hub-your-buttery.ico");
    fs::write(&icon_path, icon_bytes).expect("Could not write generated Windows icon");
    let icon_path = icon_path.to_string_lossy().into_owned();

    let mut resource = winres::WindowsResource::new();
    resource
        .set_icon(&icon_path)
        .set("FileDescription", "Hub-your-buttery")
        .set("ProductName", "Hub-your-buttery")
        .set("OriginalFilename", "hub-your-buttery.exe")
        .set("CompanyName", "Takusima")
        .set("LegalCopyright", "MIT License");
    resource.compile().expect("Failed to embed Hub-your-buttery Windows resources");
}

#[cfg(not(windows))]
fn main() {}
