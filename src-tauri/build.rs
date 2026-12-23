fn main() {
    // 前端资源由 tauri-codegen 在编译期嵌入 exe。tauri-build 不会自动监听 ../src 的改动，
    // 不显式声明的话修改 app.js / index.html / style.css 后 cargo 可能跳过重编，exe 里仍是旧前端。
    if let Ok(entries) = std::fs::read_dir("../src") {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
    let windows = tauri_build::WindowsAttributes::new()
        .app_manifest(include_str!("windows-app-manifest.xml"));
    tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows))
        .expect("failed to run tauri-build");
}