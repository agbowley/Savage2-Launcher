import { appWindow } from "@tauri-apps/api/window";

// Cheap release metadata checks only: never schedule a game download or repair.
export const UPDATE_CHECK_INTERVAL_MS = 60 * 1000;
export const LEGACY_CHECK_INTERVAL_MS = 15 * 60 * 1000;

export function startUpdateChecks(check: () => void, interval = UPDATE_CHECK_INTERVAL_MS, wake = true) {
    let lastCheck = Date.now();
    let active = true;
    const run = () => {
        if (!active) return;
        lastCheck = Date.now();
        check();
    };
    const onWake = () => {
        // Restoring the window commonly emits focus and visibility together.
        if (Date.now() - lastCheck >= 1000) run();
    };
    const onVisibility = () => {
        if (document.visibilityState === "visible") onWake();
    };
    run();
    const timer = setInterval(run, interval);
    // The native event also covers bringing a hidden WebView back from the tray.
    const stopNative = wake ? appWindow.onFocusChanged(({ payload }) => {
        if (payload) onWake();
    }).catch(() => undefined) : undefined;
    if (wake) {
        window.addEventListener("focus", onWake);
        window.addEventListener("online", onWake);
        document.addEventListener("visibilitychange", onVisibility);
    }
    return () => {
        active = false;
        void stopNative?.then(stop => stop?.());
        clearInterval(timer);
        if (wake) {
            window.removeEventListener("focus", onWake);
            window.removeEventListener("online", onWake);
            document.removeEventListener("visibilitychange", onVisibility);
        }
    };
}
