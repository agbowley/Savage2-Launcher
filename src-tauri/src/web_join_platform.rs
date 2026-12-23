// Windows MSI owns its protocol registration. AppImages integrate on first run;
// macOS Launch Services uses the bundled Info.plist and delivers Apple events.
pub fn setup() {
    #[cfg(target_os = "linux")]
    std::thread::spawn(|| { if let Err(e) = register_appimage() { log::warn!("Could not register web join: {}", e); } });
    #[cfg(target_os = "macos")]
    unsafe { extern "C" { fn s2_register_join_url(); } s2_register_join_url(); }
}

#[cfg(target_os = "macos")]
#[no_mangle]
pub unsafe extern "C" fn s2_receive_join_url(raw: *const std::os::raw::c_char) {
    if !raw.is_null() {
        if let Ok(url) = std::ffi::CStr::from_ptr(raw).to_str() { super::web_join::enqueue(url); }
    }
}

#[cfg(target_os = "linux")]
fn register_appimage() -> std::io::Result<()> {
    let Some(image) = std::env::var_os("APPIMAGE") else { return Ok(()) };
    let Some(dirs) = directories::BaseDirs::new() else { return Ok(()) };
    crate::appimage_join::register(std::path::Path::new(&image), dirs.data_dir())
}
