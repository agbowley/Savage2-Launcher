# WebView2 STATUS_STACK_BUFFER_OVERRUN at Launch (Windows)

## Symptom

On launch, the launcher window shows a WebView2 error page with the error code
`STATUS_STACK_BUFFER_OVERRUN` (0xC0000409) instead of the normal UI. Only some
users are affected; the same build works fine on other machines.

## Cause

This is a crash of the WebView2 **renderer** process, not of the launcher
binary. It is machine-dependent. Known triggers, most common first:

1. **Corrupted WebView2 user-data folder** (`EBWebView`) — stale or damaged
   renderer/GPU caches crash the renderer as soon as the page loads.
2. **Broken or outdated WebView2 Runtime installation.**
3. **Third-party DLL injection** into the renderer — antivirus, screen
   recorders, FPS overlays (MSI Afterburner / RivaTuner), Discord overlay,
   font renderers such as MacType.
4. Buggy GPU drivers (less common for this specific error code).

## Automatic mitigation (built into the launcher)

Since 1.2.3 the launcher arms a small watchdog on startup
(`webview2_watchdog` in `src-tauri/src/main.rs`):

- While starting, the launcher writes an "unhealthy" marker. The frontend
  removes it via the `webview_healthy` command once it has loaded
  successfully (see `src/components/LoadingScreen/index.tsx`).
- If the marker is still present at the **next** launch, the previous run
  crashed before the UI loaded, so the launcher deletes the WebView2
  renderer caches under `%LOCALAPPDATA%\net.savage2.launcher\EBWebView`
  (no user data is lost at this stage).
- If that did not help and the run crashes again, the launcher deletes the
  entire `EBWebView` profile. **This signs the user out and clears web
  storage** (favourites, cached preferences, dismissed tips).

The WebView2 runtime version is also written to the launcher log at startup
to help support correlate crash reports with specific runtime versions.

## Manual steps for affected users

Try in order:

1. Restart the launcher once or twice — the watchdog above may repair it
   automatically.
2. Delete the folder `%LOCALAPPDATA%\net.savage2.launcher\EBWebView`
   (signs you out; favourites stored in the launcher are cleared).
3. Repair the WebView2 Runtime: Windows Settings → Apps →
   "Microsoft Edge WebView2 Runtime" → Modify → Repair. If it is missing or
   repair fails, reinstall the Evergreen Bootstrapper from
   <https://developer.microsoft.com/microsoft-edge/webview2/>.
4. Temporarily disable overlays (MSI Afterburner/RivaTuner, Discord),
   MacType, or add the launcher to the antivirus exclusion list, then retry.
5. Update the GPU driver.

## Collecting diagnostics

When a user reports this crash, ask for:

- The launcher log (contains the detected WebView2 runtime version).
- Windows Event Viewer → Windows Logs → Application, entries with source
  "Application Error" / "Windows Error Reporting" at the time of the crash.
  If the faulting module is `msedgewebview2.exe`, it is the renderer crash
  described here; if it is `Savage 2 Launcher.exe`, it is a different issue
  in the launcher process itself.
- The WebView2 runtime version (registry value `pv` under
  `HKLM\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}`).
