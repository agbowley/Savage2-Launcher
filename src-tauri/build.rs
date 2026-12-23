fn main() {
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rerun-if-changed=src/web_join_macos.m");
        cc::Build::new().file("src/web_join_macos.m").flag("-fobjc-arc").compile("web_join_apple_events");
        println!("cargo:rustc-link-lib=framework=AppKit");
    }
    tauri_build::build()
}
