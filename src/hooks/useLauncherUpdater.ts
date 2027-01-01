import { useCallback, useEffect, useRef, useState } from "react";
import { listen, TauriEvent } from "@tauri-apps/api/event";
import { type as osType } from "@tauri-apps/api/os";
import { invoke } from "@tauri-apps/api/tauri";
import type { TaskPayload } from "@app/tasks/payload";
import i18n from "@app/i18n";
import { notifyReleaseUpdate } from "@app/utils/updateNotice";
import { startUpdateChecks } from "@app/utils/updateChecks";

type NativeUpdaterStatus = { status: string };

type UpdateChunk = { chunkLength: number; contentLength?: number | null };

export function useLauncherUpdater() {
    const [updateVersion, setUpdateVersion] = useState<string | null>(null);
    const [progress, setProgress] = useState<TaskPayload>();
    const [error, setError] = useState<string | null>(null);
    const checking = useRef(false);
    const updating = useRef(false);
    const updateGeneration = useRef(0);

    useEffect(() => {
        let disposed = false;
        const check = async () => {
            if (checking.current || updating.current) return;
            checking.current = true;
            const generation = updateGeneration.current;
            try {
                const version = await invoke<string | null>("check_launcher_update");
                if (disposed || updating.current || generation !== updateGeneration.current) return;
                setUpdateVersion(version);
                if (version) void notifyReleaseUpdate("launcher", version, i18n.t("update_available_toast"), "Savage 2 Launcher " + version);
            } catch (e) {
                console.warn("Launcher update check failed:", e);
            } finally {
                checking.current = false;
            }
        };

        const stop = startUpdateChecks(() => { void check(); });
        return () => { disposed = true; stop(); };
    }, []);

    const startUpdate = useCallback(async (mock = false) => {
        if (updating.current) return;
        // Installation is an explicit click; a background metadata check must
        // not swallow it or publish stale availability during the install.
        updateGeneration.current++;
        updating.current = true;
        setError(null);
        const stage = (state: TaskPayload["state"]) =>
            setProgress({ state, current: 0, total: 0, speed: 0, activityAt: Date.now() });
        stage("checking");

        let stopProgress: (() => void) | undefined;
        let stopStatus: (() => void) | undefined;
        try {
            if (mock) {
                stage("downloading");
                await new Promise(resolve => setTimeout(resolve, 2000));
                stage("verifying");
                await new Promise(resolve => setTimeout(resolve, 1500));
                return;
            }

            const platform = await osType();
            let downloadEnded = false;
            let received = 0;
            let total = 0;
            const started = performance.now();
            stopProgress = await listen<UpdateChunk>(TauriEvent.DOWNLOAD_PROGRESS, ({ payload }) => {
                if (downloadEnded || !Number.isFinite(payload?.chunkLength) || payload.chunkLength <= 0) return;
                received += payload.chunkLength;
                if (payload.contentLength && Number.isFinite(payload.contentLength) && payload.contentLength > 0) {
                    total = payload.contentLength;
                }
                // Don't pretend that a % is known if the server's length is missing or inconsistent.
                if (received > total) total = 0;
                setProgress({ state: "downloading", current: received, total, activityAt: Date.now(),
                    speed: received * 1000 / Math.max(1, performance.now() - started) });
            });
            stopStatus = await listen<NativeUpdaterStatus>(TauriEvent.STATUS_UPDATE, ({ payload: { status } }) => {
                if (status === "PENDING") stage("downloading");
                if (status === "DOWNLOADED") {
                    downloadEnded = true;
                    // Tauri emits this after EOF, *before* checking the archive signature.
                    stage("verifying");
                }
            });
            // The Rust command checks the configured feed afresh, then invokes
            // Tauri's signed installer. It doesn't arm any one-shot JS callback.
            await invoke("install_launcher_update");

            // Windows exits here in Tauri's Rust code and hands off to the native
            // passive MSI, which owns the local installation progress. Don't race
            // it or claim DONE proves the new MSI was installed.
            if (platform !== "Windows_NT") {
                stage("restarting");
                // Native updater restarts while holding the exclusive operation lease.
            }
        } catch (e) {
            console.warn("Launcher update failed:", e);
            setError(String(e));
        } finally {
            stopStatus?.();
            stopProgress?.();
            updating.current = false;
            setProgress(undefined);
        }
    }, []);

    return { updateVersion, progress, error, isUpdating: !!progress, startUpdate };
}
