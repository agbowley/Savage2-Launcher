//! Read-only reconciliation for a silent beta setup whose embedded helper
//! follows the current signed channel, rather than the selected installer URL.
use super::{inventory, Manifest, ManifestFile};
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::Read,
    path::Path,
};

const MAX_INDEX: usize = 1 << 19;
const MAX_MANIFEST: usize = 8 << 20;
const RECEIPT: &str = ".s2-update/installed.json";
const PENDING: &str = ".s2-update/pending.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SignedIndex {
    pub snapshot: String,
    pub version: String,
    serial: (u64, u64),
    version_parts: [u32; 4],
    index_sha256: String,
    manifest_sha256: String,
}

#[derive(Deserialize)]
struct WireIndex {
    schema: u32,
    channel: String,
    platform: String,
    snapshot: String,
    version: String,
    manifest: String,
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn serial(value: &str) -> Option<(u64, u64)> {
    let (a, b) = value.split_once('-')?;
    fn part(s: &str) -> Option<u64> {
        if s.is_empty() || s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    }
    Some((part(a)?, part(b)?))
}

// Match the signed helper's three/four component version comparison.
fn version(value: &str) -> Option<[u32; 4]> {
    let fields: Vec<_> = value.split('.').collect();
    if !(3..=4).contains(&fields.len()) {
        return None;
    }
    let mut result = [0; 4];
    for (i, field) in fields.iter().enumerate() {
        if field.is_empty() || !field.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        result[i] = field.parse().ok()?;
    }
    Some(result)
}

pub(super) fn public_key() -> Result<Vec<u8>, String> {
    let key = include_str!("../../recovery/pins.txt")
        .lines()
        .find_map(|s| s.strip_prefix("public_key="))
        .and_then(|s| hex::decode(s).ok())
        .filter(|v| v.len() == 32)
        .ok_or("Missing the reviewed beta public signing key.")?;
    Ok(key)
}

impl SignedIndex {
    /// Shared verification for the optional disk preflight and completion.
    pub(super) fn verify(
        expected: Option<&str>, index: &[u8], signature: &[u8], key: &[u8],
    ) -> Result<Self, String> {
        if index.is_empty() || index.len() > MAX_INDEX || signature.len() != 64 || key.len() != 32 {
            return Err("Invalid signed beta index size or key.".into());
        }
        UnparsedPublicKey::new(&ED25519, key).verify(index, signature)
            .map_err(|_| "Could not verify the beta release signature.")?;
        let wire: WireIndex = serde_json::from_slice(index).map_err(|_| "Invalid signed beta index.")?;
        if wire.schema != 1 || wire.channel != "beta" || wire.platform != "windows"
            || expected.is_some_and(|id| id != wire.snapshot)
            || !digest(&wire.manifest)
        {
            return Err("Signed beta index belongs to another release or platform.".into());
        }
        let serial = serial(&wire.snapshot).ok_or("Invalid beta snapshot in signed index.")?;
        let version_parts = version(&wire.version).ok_or("Invalid beta version in signed index.")?;
        Ok(Self { snapshot: wire.snapshot, version: wire.version, serial, version_parts,
            index_sha256: sha(index), manifest_sha256: wire.manifest })
    }

    /// Keep the index's exact signed identity paired with the manifest used
    /// for estimates and final on-disk receipt verification.
    pub(super) fn manifest(&self, raw: &[u8]) -> Result<Manifest, String> {
        if raw.is_empty() || raw.len() > MAX_MANIFEST || sha(raw) != self.manifest_sha256 {
            return Err("The beta manifest does not match the signed release.".into());
        }
        #[derive(Deserialize)]
        struct WireManifest {
            version: String,
            #[serde(deserialize_with = "unique_files")]
            files: HashMap<String, ManifestFile>,
        }
        let wire: WireManifest = serde_json::from_slice(raw)
            .map_err(|_| "Invalid beta manifest.")?;
        let manifest = Manifest { version: wire.version, files: wire.files };
        if manifest.version != self.version ||
            !["savage2.exe", "s2-update.exe", "game/resources0.s2z"]
                .iter().all(|name| manifest.files.get(*name).is_some_and(|f| f.size > 0)) ||
            manifest.files.iter().any(|(name, entry)| {
                let lower = name.to_lowercase();
                !digest(&entry.sha256) || entry.size > 8 << 30 || name.len() > 1024 ||
                    lower.starts_with(".s2-") ||
                    matches!(lower.as_str(), "manifest.json" | "game/autoexec.cfg" | "startup.cfg" | "game/startup.cfg") ||
                    (lower.starts_with("game/replays/") && !lower.starts_with("game/replays/tutorial/"))
            }) || !inventory::parallel_safe(&manifest)
        {
            return Err("Incomplete or ambiguous signed beta installation manifest.".into());
        }
        Ok(manifest)
    }

    fn accepts(&self, installed: &Self) -> Result<(), String> {
        if installed.serial < self.serial || installed.version_parts < self.version_parts {
            return Err("Setup installed an older beta release than requested. Verify the installation.".into());
        }
        if installed.serial == self.serial && installed.index_sha256 != self.index_sha256 {
            return Err("Setup produced a conflicting signed beta release. Verify the installation.".into());
        }
        Ok(())
    }
}

fn unique_files<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<HashMap<String, ManifestFile>, D::Error> {
    struct Files;
    impl<'de> serde::de::Visitor<'de> for Files {
        type Value = HashMap<String, ManifestFile>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("unique beta manifest entries")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut files = HashMap::new();
            while let Some((name, value)) = map.next_entry::<String, ManifestFile>()? {
                if files.insert(name, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate beta manifest entry"));
                }
            }
            Ok(files)
        }
    }
    deserializer.deserialize_map(Files)
}

fn read_regular(root: &Path, name: &str, limit: usize) -> Result<Vec<u8>, String> {
    let path = inventory::file(root, name)?;
    let file = File::open(&path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("Cannot inspect {}: {e}", path.display()))?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return Err(format!("Unexpected size or type of {}.", path.display()));
    }
    let mut data = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut data)
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    if data.len() > limit || data.len() as u64 != meta.len() {
        return Err(format!("{} changed while checking setup.", path.display()));
    }
    Ok(data)
}

fn no_pending(root: &Path) -> Result<(), String> {
    let path = inventory::file(root, PENDING)?;
    if path.try_exists().map_err(|e| format!("Cannot inspect beta update state: {e}"))? {
        return Err("Setup left an interrupted beta transaction. Verify the installation.".into());
    }
    Ok(())
}

fn verify_executable(root: &Path, name: &str, entry: &ManifestFile) -> Result<(), String> {
    let path = inventory::file(root, name)?;
    let mut file = File::open(&path).map_err(|e| format!("Cannot open {name}: {e}"))?;
    if file.metadata().map_err(|e| e.to_string())?.len() != entry.size {
        return Err(format!("Setup did not install the expected {name}."));
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut count = 0u64;
    loop {
        let n = file.read(&mut buffer).map_err(|e| format!("Cannot verify {name}: {e}"))?;
        if n == 0 { break; }
        count += n as u64;
        if count > entry.size { return Err(format!("{name} changed while checking setup.")); }
        hasher.update(&buffer[..n]);
    }
    if count != entry.size || hex::encode(hasher.finalize()) != entry.sha256 {
        return Err(format!("Setup did not verify the expected {name}."));
    }
    Ok(())
}

/// This function runs only after real NSIS success, never in place of it.
/// It does not mutate files, trust an unsigned receipt, or fetch the mutable
/// current channel again. The helper already verified the completed payload;
/// independently check its signed receipt, manifest, layout and code files.
fn verified_local(root: &Path, key: &[u8]) -> Result<SignedIndex, String> {
    no_pending(root)?;
    let receipt = read_regular(root, RECEIPT, 64 + MAX_INDEX)?;
    if receipt.len() <= 64 {
        return Err("Setup did not produce a complete signed beta receipt.".into());
    }
    let installed = SignedIndex::verify(None, &receipt[64..], &receipt[..64], key)?;
    let raw = read_regular(root, "manifest.json", MAX_MANIFEST)?;
    let manifest = installed.manifest(&raw)?;
    for (name, entry) in &manifest.files {
        let path = inventory::file(root, name)?;
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("Cannot inspect {name}: {e}"))?;
        if !meta.is_file() || meta.len() != entry.size {
            return Err(format!("Setup did not install the expected {name}."));
        }
    }
    for name in ["savage2.exe", "s2-update.exe"] {
        verify_executable(root, name, &manifest.files[name])?;
    }
    no_pending(root)?;
    if read_regular(root, RECEIPT, 64 + MAX_INDEX)? != receipt ||
       read_regular(root, "manifest.json", MAX_MANIFEST)? != raw {
        return Err("Beta setup state changed while verifying completion. Retry verification.".into());
    }
    Ok(installed)
}

pub(super) fn reconcile(root: &Path, requested: &SignedIndex, key: &[u8]) -> Result<SignedIndex, String> {
    let installed = verified_local(root, key)?;
    requested.accepts(&installed)?;
    Ok(installed)
}

// When optional selected-index metadata was unavailable, retain the existing
// exact-snapshot requirement. An unproven newer publication is never accepted.
pub(super) fn reconcile_exact(root: &Path, requested: &str, key: &[u8]) -> Result<SignedIndex, String> {
    let installed = verified_local(root, key)?;
    if installed.snapshot != requested {
        return Err("Setup installed a different beta publication. Reconnect and verify the installation.".into());
    }
    Ok(installed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::{rand::SystemRandom, signature::{Ed25519KeyPair, KeyPair}};

    fn key() -> Ed25519KeyPair {
        let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap()
    }
    fn fixture(version: &str, changed: &[u8]) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"version":version,"files":{
            "savage2.exe":{"sha256":sha(changed),"size":changed.len()},
            "s2-update.exe":{"sha256":sha(b"helper"),"size":6},
            "game/resources0.s2z":{"sha256":sha(b"archive"),"size":7},"game/data":{"sha256":sha(b"data"),"size":4}
        }})).unwrap()
    }
    fn signed(k: &Ed25519KeyPair, id: &str, ver: &str, raw: &[u8], platform: &str) -> (SignedIndex, Vec<u8>) {
        let idx=serde_json::to_vec(&serde_json::json!({"schema":1,"channel":"beta","platform":platform,"snapshot":id,
            "version":ver,"manifest":sha(raw),"recipes":{}})).unwrap();
        let sig=k.sign(&idx);
        let verified=SignedIndex::verify(Some(id), &idx,sig.as_ref(),k.public_key().as_ref()).unwrap();
        (verified, [sig.as_ref(), &idx].concat())
    }
    fn install(root: &Path, receipt: &[u8], raw: &[u8], code: &[u8]) {
        fs::create_dir_all(root.join(".s2-update")).unwrap();
        fs::create_dir_all(root.join("game")).unwrap();
        fs::write(root.join(RECEIPT),receipt).unwrap();
        fs::write(root.join("manifest.json"),raw).unwrap();
        fs::write(root.join("savage2.exe"),code).unwrap();
        fs::write(root.join("s2-update.exe"),b"helper").unwrap();
        fs::write(root.join("game/resources0.s2z"),b"archive").unwrap();
        fs::write(root.join("game/data"),b"data").unwrap();
    }
    #[test]
    fn same_exact_and_newer_same_version_are_verified() {
        let k=key();let folder=tempfile::tempdir().unwrap();let root=folder.path();
        let raw=fixture("2.2.7.0",b"original");
        let (expected, receipt)=signed(&k,"500-1","2.2.7.0",&raw,"windows");
        install(root,&receipt,&raw,b"original");
        assert_eq!(reconcile(root,&expected,k.public_key().as_ref()).unwrap(),expected);
        assert_eq!(reconcile_exact(root,"500-1",k.public_key().as_ref()).unwrap(),expected);
        let new=fixture("2.2.7.0",b"new");
        let (next, receipt)=signed(&k,"501-1","2.2.7.0",&new,"windows");
        install(root,&receipt,&new,b"new");
        assert_eq!(reconcile(root,&expected,k.public_key().as_ref()).unwrap(),next);
        assert!(reconcile_exact(root,"500-1",k.public_key().as_ref()).is_err());
        assert_eq!(fs::read(root.join(RECEIPT)).unwrap(),receipt); // no mutation
        let higher=fixture("2.2.8",b"new");
        let (next, receipt)=signed(&k,"501-2","2.2.8",&higher,"windows");
        install(root,&receipt,&higher,b"new");
        assert_eq!(reconcile(root,&expected,k.public_key().as_ref()).unwrap(),next);
    }
    #[test]
    fn refuses_downgrade_and_conflicting_same_snapshot() {
        let k=key();let folder=tempfile::tempdir().unwrap();let root=folder.path();
        let raw=fixture("2.2.7.0",b"original");
        let (expected,_)=signed(&k,"500-2","2.2.7.0",&raw,"windows");
        for (id,ver) in [("499-9","2.2.8.0"),("500-1","2.2.7.0"),("501-1","2.2.6.9"),("500-2","2.2.7.0")] {
            let value=fixture(ver,b"changed");let (_,receipt)=signed(&k,id,ver,&value,"windows");
            install(root,&receipt,&value,b"changed");
            assert!(reconcile(root,&expected,k.public_key().as_ref()).is_err(),"{id}/{ver}");
            assert_eq!(fs::read(root.join(RECEIPT)).unwrap(),receipt);
        }
    }
    #[test]
    fn rejects_bad_signature_manifest_or_platform() {
        let k=key();let folder=tempfile::tempdir().unwrap();let root=folder.path();
        let raw=fixture("2.2.7.0",b"original");
        let (expected,mut receipt)=signed(&k,"500-1","2.2.7.0",&raw,"windows");
        receipt[0]^=1;install(root,&receipt,&raw,b"original");
        assert!(reconcile(root,&expected,k.public_key().as_ref()).is_err());
        let (_,receipt)=signed(&k,"500-1","2.2.7.0",&raw,"windows");
        install(root,&receipt,&fixture("2.2.7.0",b"other"),b"original");
        assert!(reconcile(root,&expected,k.public_key().as_ref()).is_err());
        let idx=serde_json::to_vec(&serde_json::json!({"schema":1,"channel":"beta","platform":"linux",
            "snapshot":"501-1","version":"2.2.7.0","manifest":sha(&raw)})).unwrap();
        assert!(SignedIndex::verify(None,&idx,k.sign(&idx).as_ref(),k.public_key().as_ref()).is_err());
    }
    #[test]
    fn refuses_pending_incomplete_and_code_corruption_even_same_size() {
        let k=key();let folder=tempfile::tempdir().unwrap();let root=folder.path();
        let raw=fixture("2.2.7.0",b"original");
        let (expected,receipt)=signed(&k,"500-1","2.2.7.0",&raw,"windows");
        install(root,&receipt,&raw,b"original");
        fs::write(root.join(PENDING),b"[]").unwrap();
        assert!(reconcile(root,&expected,k.public_key().as_ref()).is_err());
        fs::remove_file(root.join(PENDING)).unwrap();
        fs::remove_file(root.join("game/data")).unwrap();
        assert!(reconcile(root,&expected,k.public_key().as_ref()).is_err());
        fs::write(root.join("game/data"),b"data").unwrap();
        fs::write(root.join("savage2.exe"),b"modified").unwrap();
        assert!(reconcile(root,&expected,k.public_key().as_ref()).is_err());
    }
    #[test]
    fn duplicate_manifest_and_reserved_names_are_refused() {
        let k=key();let folder=tempfile::tempdir().unwrap();let root=folder.path();
        let raw=fixture("2.2.7.0",b"original");
        let (expected,_)=signed(&k,"500-1","2.2.7.0",&raw,"windows");
        for key in ["game/data","GAME/DATA",".s2-update/installed.json"] {
            let original: serde_json::Value = serde_json::from_slice(&raw).unwrap();
            let files = serde_json::to_string(&original["files"]).unwrap();
            let text = format!("{{\"version\":\"2.2.7.0\",\"files\":{},\"{}\":{{\"size\":4,\"sha256\":\"{}\"}}}}}}", &files[..files.len()-1], key, sha(b"data"));
            assert!(serde_json::from_str::<serde_json::Value>(&text).is_ok());
            let (_,receipt)=signed(&k,"501-1","2.2.7.0",text.as_bytes(),"windows");
            install(root,&receipt,text.as_bytes(),b"original");
            assert!(reconcile(root,&expected,k.public_key().as_ref()).is_err(),"{key}");
        }
    }
}
