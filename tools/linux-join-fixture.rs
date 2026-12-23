// Standalone Linux QA driver: never target the user's real XDG directories.
#[path="../src-tauri/src/appimage_join.rs"] mod entry;
fn main() {
    let base=std::path::PathBuf::from(std::env::var_os("S2_JOIN_FIXTURE_DIR").unwrap());
    let data=std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with(&base)); assert!(base.starts_with("/tmp"));
    let image=base.join("Savage 2 fixture % \" app.AppImage");
    std::fs::write(&image, b"Inert placeholder, not executable").unwrap();
    entry::register(&image,&data).unwrap();
    entry::register(&image,&data).unwrap();
}
