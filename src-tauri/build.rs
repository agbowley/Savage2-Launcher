use sha2::{Digest, Sha256};
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=S2_LINUX_BETA_REQUIRE_BUNDLE");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        let input = "recovery/s2-update";
        let pins = "recovery/pins.txt";
        for p in [input, pins] {
            println!("cargo:rerun-if-changed={p}");
        }
        let required = env::var("S2_LINUX_BETA_REQUIRE_BUNDLE").as_deref() == Ok("1");
        let present = PathBuf::from(input).is_file() || PathBuf::from(pins).is_file();
        let bytes = if !present && !required {
            println!("cargo:rustc-env=S2_LINUX_BETA_RECOVERY_SNAPSHOT=");
            println!("cargo:rustc-env=S2_BETA_PUBLIC_KEY=");
            println!("cargo:rustc-env=S2_LINUX_BETA_RECOVERY_HELPER_SHA256=");
            Vec::new()
        } else {
            // These are PUBLIC verification data in reviewed version-controlled source,
            // not runtime discovery or mutable workflow variables.
            let cfg = fs::read_to_string(pins).expect("Missing reviewed public recovery pins");
            let fields: Vec<_> = cfg.lines().collect();
            assert_eq!(fields.len(),3,"Invalid recovery pins");
            let snapshot=fields[0].strip_prefix("snapshot=").expect("Missing exact snapshot");
            let key=fields[1].strip_prefix("public_key=").expect("Missing public signing key");
            let digest=fields[2].strip_prefix("helper_sha256=").expect("Missing exact helper SHA256");
            let hex64 = |s: &str| s.len()==64 && s.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b));
            assert_eq!(snapshot,"51215630597-2","Only the audited .29 snapshot is approved");
            assert!(hex64(key) && hex64(digest),"Invalid public key or digest");
            assert_eq!(env::var("CARGO_CFG_TARGET_ARCH").as_deref(),Ok("x86_64"),"Recovery helper is Linux x86_64 only");
            let bytes=fs::read(input).expect("Missing reviewed Linux helper");
            assert!(bytes.len()<=32<<20 && bytes.starts_with(b"\x7fELF"),"Unrecognized helper");
            assert_eq!(hex::encode(Sha256::digest(&bytes)),digest,"Recovery helper differs from reviewed bytes");
            let marker=format!("s2-beta-key:{key}");
            assert!(bytes.windows(marker.len()).any(|b|b==marker.as_bytes()),"Helper lacks reviewed release verification pin");
            println!("cargo:rustc-env=S2_LINUX_BETA_RECOVERY_SNAPSHOT={snapshot}");
            println!("cargo:rustc-env=S2_BETA_PUBLIC_KEY={key}");
            println!("cargo:rustc-env=S2_LINUX_BETA_RECOVERY_HELPER_SHA256={digest}");
            bytes
        };
        fs::write(PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("beta-linux-recovery-helper.bin"),bytes)
            .expect("Writing private build output");
    }
    tauri_build::build()
}
