//! Runs the production launch method against locally compiled inert executables.
//! Never reads an installed profile, starts the real game, or makes a connection.
#![cfg(all(test, windows))]
use crate::app_profile::{s2::S2AppProfile, AppProfile, LaunchOptions};
use std::{fs, process::Command, sync::mpsc, time::Duration};

#[test]
fn web_join_reaches_only_the_selected_native_profile_and_scrubs_the_handoff() {
    let disk = tempfile::Builder::new().prefix("s2-webjoin-child-fixture-").tempdir().unwrap();
    let code = disk.path().join("dummy.rs");
    // Deliberately no interpreter or network client. The child only inspects
    // its fixture's handoff and writes a receipt alongside the local marker.
    fs::write(&code, r#"
use std::{env,fs,path::Path};
fn main() {
    assert!(Path::new("fixture-only.marker").is_file());
    assert_eq!(env::args_os().count(), 1);
    let target=fs::read_to_string("game/autoexec.cfg").unwrap();
    let lines=target.lines().collect::<Vec<_>>();
    assert!(lines.windows(4).any(|l| l==["SetUsername fixture", "SetPassword fake-only", "Login", "Sleep 500"]));
    let connect=lines.iter().filter_map(|l|l.strip_prefix("Connect ")).collect::<Vec<_>>();
    assert_eq!(connect.len(),1);
    let peer=connect[0].parse::<std::net::SocketAddr>().unwrap();
    assert!(peer.ip().is_loopback());
    let own=env::current_exe().unwrap().canonicalize().unwrap();
    assert_eq!(env::current_dir().unwrap().canonicalize().unwrap(), own.parent().unwrap());
    fs::write("receipt.txt", format!("{}\n{}\n0",own.display(),peer)).unwrap();
}
"#).unwrap();
    let child = disk.path().join("child.exe");
    assert!(Command::new("rustc").args(["--edition=2021","--crate-name","fixture","-C","debuginfo=0"])
        .arg(&code).arg("-o").arg(&child).status().unwrap().success());
    let mut exits = Vec::new();
    for (profile, port, nested) in [("beta", 31811, false), ("latest", 31812, true), ("legacy", 31813, false)] {
        let root = disk.path().join(profile);
        let folder = if nested { root.join(crate::destination::NESTED) } else { root.clone() };
        fs::create_dir_all(folder.join("game")).unwrap();
        fs::write(folder.join("fixture-only.marker"), "").unwrap();
        let executable = folder.join("savage2.exe");
        fs::copy(&child,&executable).unwrap();
        let game = S2AppProfile { beta: profile == "beta", root_folder: root, temp_folder: disk.path().join("tmp") };
        let destination = format!("127.0.0.1:{port}");
        let (tx, rx) = mpsc::channel();
        game.launch(profile.to_string(), Box::new(move || { let _ = tx.send(()); }), LaunchOptions{
            connect_address: Some(destination.clone()), ms_username: Some("fixture".into()),
            ms_password: Some("fake-only".into()), replay_path: None,
        }).unwrap();
        exits.push((profile, rx, folder, executable, destination));
    }
    for (profile, rx, folder, exe, address) in exits {
        rx.recv_timeout(Duration::from_secs(35)).unwrap();
        let receipt=fs::read_to_string(folder.join("receipt.txt")).unwrap();
        let expected=format!("{}\n{}\n0",exe.canonicalize().unwrap().display(),address);
        assert_eq!(receipt,expected,"wrong target or arguments for {profile}");
        let restored = fs::read_to_string(folder.join("game/autoexec.cfg")).unwrap();
        for transient in ["fake-only","SetUsername","Login","Connect "] {assert!(!restored.contains(transient));}
        println!("{profile}: expected child executable and directory, 0 process arguments, synthetic login + Connect {address}, transient handoff removed");
    }
}
