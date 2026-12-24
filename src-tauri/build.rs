use sha2::{Digest, Sha256};
use std::{env, fs, path::PathBuf};
fn main() {
    for v in [
        "S2_BETA_PUBLIC_KEY",
        "S2_LINUX_BETA_RECOVERY_HELPER_SHA256",
        "S2_LINUX_BETA_REQUIRE_BUNDLE",
    ] {
        println!("cargo:rerun-if-env-changed={v}");
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        let input = "recovery/s2-update";
        println!("cargo:rerun-if-changed={input}");
        let key = env::var("S2_BETA_PUBLIC_KEY").unwrap_or_default();
        let digest = env::var("S2_LINUX_BETA_RECOVERY_HELPER_SHA256").unwrap_or_default();
        let required = env::var("S2_LINUX_BETA_REQUIRE_BUNDLE").as_deref() == Ok("1");
        let present = PathBuf::from(input).is_file();
        let bytes = if !present && !required {
            println!("cargo:rustc-env=S2_LINUX_BETA_RECOVERY_SNAPSHOT=");
            Vec::new()
        } else {
            let hex64 = |s: &str| {
                s.len() == 64
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            };
            assert!(
                hex64(&key) && hex64(&digest),
                "Missing approved public key or helper digest"
            );
            println!("cargo:rustc-env=S2_LINUX_BETA_RECOVERY_SNAPSHOT=51215630597-2");
            assert_eq!(
                env::var("CARGO_CFG_TARGET_ARCH").as_deref(),
                Ok("x86_64"),
                "Recovery helper is Linux x86_64 only"
            );
            let bytes = fs::read(input).expect("Missing approved, tested Linux updater binary");
            assert!(
                bytes.len() <= 32 << 20 && bytes.starts_with(b"\x7fELF"),
                "Unrecognized helper executable"
            );
            assert_eq!(
                hex::encode(Sha256::digest(&bytes)),
                digest,
                "Recovery helper differs from approved bytes"
            );
            bytes
        };
        fs::write(
            PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"))
                .join("beta-linux-recovery-helper.bin"),
            bytes,
        )
        .expect("Writing private build output");
    }
    tauri_build::build()
}
