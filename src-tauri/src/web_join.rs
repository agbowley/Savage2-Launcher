use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::Manager;
static APP: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();
pub fn set_app(app: tauri::AppHandle) { let _ = APP.set(app); }

const PREFIX: &str = "savage2-launcher://join/";
const TTL: Duration = Duration::from_secs(75);
static REQUEST: Mutex<Option<(String, Instant)>> = Mutex::new(None);

pub fn parse(url: &str) -> Option<&str> {
    let id = url.strip_prefix(PREFIX)?;
    (id.len() == 32 && id.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))).then_some(id)
}

pub fn enqueue(url: &str) -> bool {
    let Some(id) = parse(url) else { return false };
    let Ok(mut request) = REQUEST.lock() else { return false };
    *request = Some((id.to_owned(), Instant::now()));
    drop(request);
    if let Some(app) = APP.get() { let _ = app.emit_all("web-join-pending", ()); }
    true
}

pub fn argv(args: &[String]) -> bool {
    matches!(args, [_, url] if enqueue(url))
}

#[tauri::command]
pub fn take_web_join() -> Option<String> {
    REQUEST.lock().ok()?.take().and_then(|(id, at)| (at.elapsed() < TTL).then_some(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID: &str = "0123456789abcdef0123456789abcdef";
    #[test] fn contract_only() {
        assert_eq!(parse(&format!("savage2-launcher://join/{ID}")), Some(ID));
        for url in ["savage2-launcher://join/", "savage2-launcher://other/42", "savage2-launcher://join/42", "https://savage2.net", "savage2-launcher://join/0123456789abcdef0123456789abcdef?x=1"] { assert!(parse(url).is_none()); }
    }
    #[test] fn startup_coalesces_and_consumes() {
        let args = vec!["launcher".into(), format!("savage2-launcher://join/{ID}")];
        assert!(argv(&args)); assert!(argv(&args)); assert_eq!(take_web_join().as_deref(), Some(ID)); assert_eq!(take_web_join(), None);
        assert!(!argv(&[args[0].clone(), args[1].clone(), String::new()]));
    }
}
