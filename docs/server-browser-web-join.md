# Joining a public server from the website

The website shows responding, public, non-reserved game servers, not the historical server table. An authenticated selection creates one request for that account, valid for 75 seconds. The URL is only `savage2-launcher://join/<32 lowercase hex digits>`. A request ID by itself cannot authorize a join. No game password, website/launcher token, release channel, host, port, or executable is supplied in the URL.

Cold starts enqueue the URL. A second instance forwards it to the existing window. The launcher restores its own account and uses its own bearer token to claim the intent. Changing accounts, using it twice, an expired selection or a changed server requires a fresh click on the website. No website auth state is imported.

The launcher resolves the master ID again, validates an actual K2 response from the pinned public endpoint, requires exactly one release channel with the complete matching wire version, and rechecks the installation, latest descriptor, manifest and current user. An unavailable, full, passworded, incompatible, updating, absent or ambiguous client never falls back to a different client. Download/update/repair is a separate explicit action.

Windows: MSI registers the scheme and removes its registry entries on uninstall. Linux: first normal launch of the AppImage installs a user-level desktop entry with a quoted executable and a single URL argument (no shell); open a moved AppImage once to update its path. macOS: the packaged Info.plist and Apple-event receiver handle both cold and warm URL opens. Ordinary game launches remain independent. Browsers may require permission to open the external application or an explicit click on **Try again**. The download link is available after any Join attempt; there is no launcher-installation detection or timeout redirect.

Release order: deploy the additive API/migration, distribute the new launcher, then enable the website UI. A device with 1.2.9 or earlier cannot handle the URL. Roll back the website first if needed. Do not install or exercise OS associations automatically on a developer workstation.

Acceptance on a clean device: sign in to the same synthetic account on the website and launcher; test cold/warm clicks on a responding Stable and Beta fixture, logged-out/account mismatch, expired or repeated intent, missing or outdated channel, full/nonresponding server, no handler, and online refresh. Confirm one matching process and actual arrival in the selected match. Component and installer-table checks alone do not prove a real packaged client joined a match.

Packaging verification: build the real Tauri MSI with normal WiX validation. The launcher protocol component must reference the actual installed executable using its fully quoted installation path, not another component's MSI file reference. Run the read-only audit against that installer:
```text
powershell -File tools/verify-windows-join-package.ps1 -Msi <candidate.msi> -NativeExe <compiled-launcher.exe> -Evidence <empty-directory>
```

The audit compares the decompiled native payload hash and file location, protocol ownership, command, feature and upgrade/removal action tables. It installs and starts nothing. Do not distribute unsigned staging output.
