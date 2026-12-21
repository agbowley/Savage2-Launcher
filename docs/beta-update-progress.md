# Beta game updates in the launcher

The Update button and Downloads page use the same [progress events](../src-tauri/src/app_profile/update_progress.rs). This path runs the installed game helper. [Windows setup](silent-beta-setup-progress.md) and the launcher's own application update have separate protocols.

| Helper output | Player view |
| --- | --- |
| `checking N TOTAL`, `staging N TOTAL` | Completed files and a file-count bar. `file NAME` confirms one staged file. |
| `downloading BYTES TOTAL` | Actual network bytes. A zero total means unknown, with no percentage or ETA. |
| `work STEP CURRENT TOTAL INDEX COUNT [BASENAME]` | Local reading, rebuilding and verification use per-file bytes. Applying, cleanup and recovery use file counts. Release checks and finishing have no known total. |
| `preparing`, `committing`, `done` | Stage transitions. Wait for successful exit and the selected snapshot receipt before completing the task. |

During a rebuild, range responses update the downloaded amount alongside the archive bar. Copying local data does not contribute to network speed or ETA. A changed file or stage resets the local meter. Saving a file displays elapsed time immediately while the operating system flushes it to disk. Other local steps show elapsed time after six seconds without a change.

## Older installations

A player starting from an older Beta uses that older helper until the next successful update. The launcher reads its file counters immediately. During long silences it samples growth of regular staging files relative to the initial contents of `.s2-update`. This hint is optional, even for an active update. A cached file can be verified or overwritten in place without growing. If the output size stops changing, Windows and Linux can report bytes read by the updater during that quiet period. This includes cached reads. It never changes the file counter or estimates the total. On systems that restrict access to these counters, the launcher retains the file count and elapsed time. No special privileges or extra manifest download are needed.

Cancellation stops at helper handoff. Neither the stdout phase nor a file observation authorizes killing the helper or proves an installation succeeded. If an update fails, the helper retains its existing verification, resume and recovery behavior.

## Regression checks

- Run `cargo test --locked` in `src-tauri` and `npm run front:build` in the launcher root.
- With the Playwright Chromium runtime available, run `node --test tools/launcher-progress-ui.test.mjs`. The browser test uses simulated Tauri events.
- On Windows and Linux, exercise the installed old helper and the current helper against a disposable signed update. Change a small part of a large pack, verify that staged bytes and downloaded bytes are distinct, and check the final digest and receipt. Repeat with a stalled transfer, a resumed checkpoint and a failed update.
