fn main() {
    tauri_build::build();

    // `tauri-build` only links `libresource.a` (Common-Controls v6 manifest) into
    // `--bins` and copies `WebView2Loader.dll` into `<target>/<profile>/`, while
    // `cargo test` runs `<target>/<profile>/deps/biliup_desktop_lib-*.exe` which
    // imports `TaskDialogIndirect` (`comctl32.dll` v6) and `WebView2Loader.dll`.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu")
    {
        if let Some(out_dir) = std::env::var_os("OUT_DIR").map(std::path::PathBuf::from) {
            let resource = out_dir.join("libresource.a");
            if resource.is_file() {
                println!("cargo:rustc-link-arg={}", resource.display());
            }
            if let Some(profile_dir) = out_dir.ancestors().nth(3) {
                let loader = profile_dir.join("WebView2Loader.dll");
                let deps_loader = profile_dir.join("deps").join("WebView2Loader.dll");
                if loader.is_file() {
                    let _ = std::fs::create_dir_all(profile_dir.join("deps"));
                    let _ = std::fs::copy(&loader, &deps_loader);
                }
            }
        }
    }
}
