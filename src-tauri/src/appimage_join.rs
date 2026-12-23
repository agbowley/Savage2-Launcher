// The AppImage has no installation script. Only write the entry for this launcher;
// leave the game's existing savage2:// association and other defaults alone.
use std::{fs, io, path::Path, process::Command};

const MIME: &str = "x-scheme-handler/savage2-launcher";
const ENTRY: &str = "net.savage2.launcher.join.desktop";

pub fn desktop_entry(path: &Path) -> io::Result<String> {
    let path = path.to_str().ok_or_else(||io::Error::other("Invalid AppImage path"))?;
    if !path.starts_with('/') || path.chars().any(|c| c.is_control()) { return Err(io::Error::other("Invalid AppImage path")); }
    let quoted = path.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$").replace('`', "\\`")
        .replace('%', "%%").replace('\\', "\\\\");
    Ok(format!("[Desktop Entry]\nType=Application\nName=Savage 2 Launcher\nNoDisplay=true\nExec=\"{quoted}\" %u\nMimeType={MIME};\n"))
}

pub fn register(path: &Path, data: &Path) -> io::Result<()> {
    use std::io::Write;
    let entry = desktop_entry(&path.canonicalize()?)?;
    let dir = data.join("applications");
    fs::create_dir_all(&dir)?;
    let file = dir.join(ENTRY);
    if fs::read_to_string(&file).ok().as_ref() != Some(&entry) {
        // Same-directory rename is atomic. No user-supplied commands/shell.
        let tmp = dir.join(format!(".s2-webjoin-{}.tmp", std::process::id()));
        let mut out = fs::File::create_new(&tmp)?;
        out.write_all(entry.as_bytes())?; drop(out); fs::rename(tmp, file)?;
        let _ = Command::new("update-desktop-database").arg(&dir).output();
    }
    let selected=Command::new("xdg-mime").args(["query","default",MIME]).output()?;
    if selected.status.success() && !String::from_utf8_lossy(&selected.stdout).trim().is_empty() {
        return Ok(()); // Never replace someone's explicit existing default.
    }
    if !Command::new("xdg-mime").args(["default",ENTRY,MIME]).status()?.success() {
        return Err(io::Error::other("Could not set desktop protocol association"));
    }
    Ok(())
}
