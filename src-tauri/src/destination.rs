use crate::{
    app_profile::{beta, Manifest},
    default_profile_folder, Settings, S2_PROFILES,
};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub const NESTED: &str = "Savage 2 - A Tortured Soul";

pub fn local_manifest(dir: &Path) -> Option<Manifest> {
    let path = dir.join("manifest.json");
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_file() || metadata.len() > 8 << 20 {
        return None;
    }
    let manifest: Manifest = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    manifest
        .files
        .keys()
        .any(|name| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "savage2.exe" | "savage2" | "savage2.x86_64" | "savage2.app/contents/macos/savage2"
            )
        })
        .then_some(manifest)
}

fn recognized(dir: &Path) -> bool {
    [
        "savage2.exe",
        "savage2",
        "savage2.x86_64",
        "savage2.app/Contents/MacOS/Savage2",
    ]
    .iter()
    .any(|name| dir.join(name).is_file())
        || beta::managed_install(dir)
        || local_manifest(dir).is_some()
}

// Retain ownership across interrupted installs and uninstall with preserved mods.
// Only create a new marker after validating a dedicated folder. Never overwrite one.
const OWNER: &str = ".s2-launcher-profile";

pub fn remember(dir: &Path, profile: &str) -> Result<(), String> {
    use std::io::Write;
    let marker = dir.join(OWNER);
    if marker.try_exists().map_err(|e| e.to_string())? {
        return check_owner(dir, profile).map(|_| ());
    }
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    temp.write_all(profile.as_bytes())
        .map_err(|e| e.to_string())?;
    temp.persist_noclobber(marker)
        .map_err(|e| format!("Cannot record installation folder: {e}"))?;
    Ok(())
}

fn check_owner(dir: &Path, profile: &str) -> Result<bool, String> {
    let marker = dir.join(OWNER);
    match marker.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Ok(m) if m.is_file() && m.len() <= 32 && fs::read(&marker).is_ok_and(|s| s == profile.as_bytes()) => Ok(true),
        _ => Err(format!("{} belongs to a different edition or has an unreadable launcher marker. Choose another folder.", dir.display())),
    }
}

fn available(dir: &Path, profile: &str) -> Result<bool, String> {
    let mut entries = match dir.read_dir() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => {
            return Err(format!(
                "Cannot open {}. Reconnect the drive or choose a writable folder. {e}",
                dir.display()
            ))
        }
        Ok(entries) => entries,
    };
    if entries.next().is_none() {
        return Ok(true);
    }
    let owned = check_owner(dir, profile)?;
    let nested = dir.join(NESTED);
    let game = if recognized(dir) {
        dir
    } else if recognized(&nested) {
        check_owner(&nested, profile)?;
        &nested
    } else {
        // A cancelled signed install can have checkpoints but no receipt yet.
        return Ok(owned || (profile == "beta" && dir.join(".s2-update/writer.lock").is_file()));
    };
    if profile != "beta" && beta::managed_install(game) {
        return Err(
            "This is a Beta installation. Choose a separate folder for this edition.".into(),
        );
    }
    Ok(true)
}

// Resolve existing ancestors as well as the final directory. This catches aliases
// even before a new child folder has been created. Never pass this path to NSIS.
fn identity(path: &Path) -> PathBuf {
    let mut resolved = path.to_path_buf();
    for parent in path.ancestors() {
        if let Ok(real) = parent.canonicalize() {
            resolved = real.join(path.strip_prefix(parent).unwrap());
            break;
        }
    }
    #[cfg(windows)]
    {
        resolved = PathBuf::from(resolved.to_string_lossy().to_lowercase());
    }
    resolved
}

pub fn check_shape(path: &Path) -> Result<(), String> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("Choose an absolute installation folder.".into());
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        {
            return Err("Choose a folder with a local or removable drive letter. The game cannot use UNC paths.".into());
        }
        use std::os::windows::ffi::OsStrExt;
        if path
            .join("game/core/shaders/ps_glsl/mesh_shadowed_occlusion_lightmap.psh")
            .as_os_str()
            .encode_wide()
            .count()
            >= 260
        {
            return Err(
                "This path is too long for the Windows game client. Choose a shorter folder."
                    .into(),
            );
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn check_drive(path: &Path) -> Result<(), String> {
    check_shape(path)?;
    let drive = path.ancestors().last().ok_or("No drive selected.")?;
    if !drive.is_dir() {
        return Err(format!(
            "{} is unavailable. Reconnect the drive or choose another installation folder.",
            drive.display()
        ));
    }
    Ok(())
}

pub fn resolve(
    settings: &Settings,
    base: &Path,
    profile: &str,
    selected: &Path,
) -> Result<PathBuf, String> {
    if !S2_PROFILES.contains(&profile) {
        return Err("Unknown game edition.".into());
    }
    check_shape(selected)?;
    #[cfg(windows)]
    check_drive(selected)?;
    let selected: PathBuf = selected.components().collect();
    let parent = selected.parent().is_none()
        || identity(base).starts_with(identity(&selected))
        || !available(&selected, profile)?;
    let target = if parent {
        default_profile_folder(&selected, profile)
    } else {
        selected
    };
    check_shape(&target)?;
    if parent && !available(&target, profile)? {
        return Err(format!(
            "{} contains other files. Choose an empty folder or an existing Savage 2 installation.",
            target.display()
        ));
    }
    let actual = identity(&target);
    if actual.starts_with(identity(&base.join("Savage 2/Launcher"))) {
        return Err(
            "The launcher stores its own files here. Choose a separate game folder.".into(),
        );
    }
    for &other in S2_PROFILES {
        if other == profile {
            continue;
        }
        let reserved = identity(&settings.destination(base, other));
        if actual.starts_with(&reserved) || reserved.starts_with(&actual) {
            return Err(format!("This folder overlaps the {other} installation. Choose a separate folder for each edition."));
        }
    }
    Ok(target)
}

pub fn validate_saved(settings: &Settings, base: &Path, profile: &str) -> Result<PathBuf, String> {
    let saved = settings.destination(base, profile);
    let target = resolve(settings, base, profile, &saved)?;
    if target != saved {
        return Err(format!("The saved folder is shared or no longer available. Use Change Install Location and select {}.", target.display()));
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn unavailable_drive_does_not_fall_back_to_the_default() {
        if let Some(missing) = ('D'..='Z')
            .map(|c| PathBuf::from(format!("{c}:/")))
            .find(|p| !p.exists())
        {
            let target = missing.join("Games");
            assert!(check_drive(&target).is_err());
            let base = tempfile::tempdir().unwrap();
            assert!(resolve(&Settings::default(), base.path(), "beta", &target).is_err());
            assert_eq!(fs::read_dir(base.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn existing_profile_conflicts_and_reinstallation_with_mods() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Local");
        let game = tmp.path().join("Games");
        fs::create_dir_all(game.join("game/mods")).unwrap();
        let mut settings = Settings::default();
        for profile in ["latest", "legacy"] {
            settings
                .profile_locations
                .insert(profile.into(), game.display().to_string());
        }
        fs::write(game.join("savage2.exe"), b"game").unwrap();
        assert!(validate_saved(&settings, &base, "latest").is_err());
        settings.profile_locations.remove("legacy");
        assert_eq!(validate_saved(&settings, &base, "latest").unwrap(), game);
        remember(&game, "latest").unwrap();
        fs::remove_file(game.join("savage2.exe")).unwrap();
        assert!(game.join("game/mods").is_dir());
        assert_eq!(validate_saved(&settings, &base, "latest").unwrap(), game);
        assert!(remember(&game, "legacy").is_err());
        assert!(resolve(
            &settings,
            &base,
            "beta",
            &base.join("Savage 2/Launcher/Temp")
        )
        .is_err());
    }

    #[test]
    fn shared_parent_empty_custom_and_existing_game() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Local");
        fs::create_dir(&base).unwrap();
        let parent = tmp.path().join("Games é");
        fs::create_dir(&parent).unwrap();
        let settings = Settings::default();
        let choose = |p: &Path| resolve(&settings, &base, "beta", p);
        assert_eq!(choose(&base).unwrap(), base.join("Savage 2 CE - Beta"));
        assert_eq!(choose(&parent).unwrap(), parent);
        fs::write(parent.join("manifest.json"), b"unrelated").unwrap();
        let child = choose(&parent).unwrap();
        assert_eq!(child, parent.join("Savage 2 CE - Beta"));
        assert!(!child.exists());
        fs::create_dir(&child).unwrap();
        fs::write(child.join("other.txt"), b"keep").unwrap();
        assert!(choose(&parent).is_err());
        fs::create_dir(child.join(NESTED)).unwrap();
        fs::write(child.join(NESTED).join("savage2.exe"), b"game").unwrap();
        assert_eq!(choose(&parent).unwrap(), child);
        assert_eq!(fs::read(child.join("other.txt")).unwrap(), b"keep");
    }

    #[test]
    fn channels_cannot_overlap_and_interrupted_beta_can_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Local");
        let game = tmp.path().join("Custom");
        fs::create_dir_all(game.join(".s2-update")).unwrap();
        fs::write(game.join(".s2-update/writer.lock"), b"").unwrap();
        let mut settings = Settings::default();
        settings
            .profile_locations
            .insert("beta".into(), game.display().to_string());
        assert_eq!(resolve(&settings, &base, "beta", &game).unwrap(), game);
        assert!(resolve(&settings, &base, "latest", &game.join("data")).is_err());
        assert!(resolve(&settings, &base, "beta", &base.join("Savage 2 CE")).is_err());
        assert!(resolve(&settings, &base, "legacy", &game.join("..")).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_roots_and_unsupported_locations() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().ancestors().last().unwrap();
        assert_eq!(
            resolve(&Settings::default(), tmp.path(), "latest", root).unwrap(),
            root.join("Savage 2 CE")
        );
        assert!(check_shape(Path::new(r"\\server\share\Games")).is_err());
        assert!(check_shape(&root.join("é".repeat(250))).is_err());
    }
}
