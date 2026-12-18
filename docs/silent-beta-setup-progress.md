# Silent Windows Beta game setup

This is **the game installer** started by the installed launcher, not Tauri's MSI that replaces the launcher process itself.

The pinned Beta installer is invoked with `/S /S2Progress=<32 lowercase hexadecimal digits> /D=<destination>`. The NSIS destination stays last and unquoted. The launcher monitors the real process handle. Its button and Downloads page own visible Downloading / Installing progress; the game installer's wizard is hidden. Windows can still display its own elevation request. Stable, legacy, and already-installed Beta repair keep their separate paths.

The producer in the game repository opens a short-lived pagefile-backed map `Local\Savage2.Setup.<nonce>` created by the launcher. No arbitrary file path crosses elevation. The map is display-only: it never grants permission, writes installation paths, controls the process, or signals a verified install. The launcher uses a real exit code and verifies the on-disk Beta snapshot/manifest/game files. Old installers or alternate-credential installs that cannot report into the map display an indeterminate "Waiting for setup progress", not fake percentages or a guessed Installing state. The game setup is not cancelled after handoff; the launcher can cancel its earlier outer transfer without force-terminating NSIS.

### Before releasing the paired launcher and game installer

- Disposable Windows VM: new session, clean Beta folder; use the actual built signed installer + updated launcher, local fixture/release feed, and capture both launch page and Downloads log. Ensure the game installer shows no wizard, and reports real progress in the launcher during delayed payload downloads (including a known total, unknown size, and stalled connection).
- Check loaded source version: an older launcher may invoke the hidden setup without the progress token even when pointed to the new package. The new launcher with the old installer must stay responsive but indeterminate; don't expect reconstructed bytes.
- Watch Downloading turn to Installing only during local file application/prerequisites/shortcuts, then verify selected snapshot and launchable game. Check missing/prior-runtime paths, declined elevation, interrupted setup/retry, and Windows restart-required behavior. No fabricated duration cap.
- The built-in Tauri MSI replaces the old launcher executable and is a different operation. The previous launcher can show its own transfer/signature check; a requirement for uninterrupted custom UI across its replacement would need a separate surviving updater process. This change does not switch that workflow or enable the optional offline MSI.
