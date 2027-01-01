import { newerSnapshot } from "../utils/launcherSnapshot";
import { useCallback, useEffect, useRef, useState } from "react";
import { ExtendedReleaseData, getS2ManifestUrl, resolveS2Release, ReleaseChannels } from "./useS2Release";
import { invoke } from "@tauri-apps/api/tauri";
import { type } from "@tauri-apps/api/os";
import { open } from "@tauri-apps/api/dialog";
import { listen } from "@tauri-apps/api/event";
import { S2Download, S2PatchUpdate, S2Uninstall } from "@app/tasks/Processors/S2";
import { showErrorDialog, showInstallFolderDialog, showOutdatedModsDialog, showUninstallDialog } from "@app/dialogs/dialogUtil";
import { addTask, cancelTask, useTask } from "@app/tasks";
import { usePayload, TaskPayload } from "@app/tasks/payload";
import { IBaseTask } from "@app/tasks/Processors/base";
import { useDownloadHistory } from "@app/stores/DownloadHistoryStore";
import { useAuthStore } from "@app/stores/AuthStore";
import { useToastStore } from "@app/stores/ToastStore";
import { useModsStore } from "@app/stores/ModsStore";
import { showToast } from "@app/utils/toast";
import { notifyReleaseUpdate } from "@app/utils/updateNotice";
import { startUpdateChecks, UPDATE_CHECK_INTERVAL_MS, LEGACY_CHECK_INTERVAL_MS } from "@app/utils/updateChecks";
import { tauriFetchJson } from "@app/utils/tauriFetch";
import { repositoryBaseURL } from "@app/utils/consts";
import i18n from "@app/i18n";
import type { MsAuthResponse } from "@app/types/auth";
import type { ModListResponse } from "@app/types/mods";
import type { OutdatedModEntry } from "@app/dialogs/Dialogs/OutdatedModsDialog";

const channelNameKeys: Record<string, string> = {
    stable: "community_edition",
    nightly: "beta_test_client",
    legacy: "legacy_client",
};

function getTranslatedChannelName(channel: string): string {
    return i18n.t(channelNameKeys[channel] ?? channel, { ns: "launch" });
}

export enum S2States {
    "AVAILABLE",
    "DOWNLOADING",
    "UPDATING",
    "REPAIRING",
    "UNINSTALLING",
    "ERROR",
    "PLAYING",
    "LOADING",
    "NEW_UPDATE",
    "UPDATE_AVAILABLE",
    "CHOOSING",
    "CHECKING"
}

export type S2Version = {
    state: S2States,
    play: (skipVerification?: boolean) => Promise<void>,
    connectToServer: (address: string) => Promise<void>,
    watchReplay: (replayFilename: string) => Promise<void>,
    stopGame: () => Promise<void>,
    download: () => Promise<void>,
    cancel: () => Promise<void>,
    uninstall: () => Promise<void>,
    revealFolder: () => Promise<void>,
    checkForUpdates: () => Promise<void>,
    changeInstallLocation: () => Promise<void>,
    verifyInstallation: () => Promise<void>,
    verificationWarning: boolean,
    installedVersion: string | null,
    latestVersion: string | null,
    installPath: string | null,
    downloadLocation: string | null,
    releaseDate: string | null,
    payload?: TaskPayload,
    task?: IBaseTask
}

const MODS_API_URL = `${repositoryBaseURL}/api/mods`;

/** Fetch latest mod versions from API and compare with installed mods. */
async function getOutdatedMods(profile: string): Promise<OutdatedModEntry[]> {
    const installedMods = useModsStore.getState().getMods(profile);
    const apiMods = installedMods.filter((m) => m.apiModId !== null);
    if (apiMods.length === 0) return [];

    try {
        const params = new URLSearchParams({
            page: "1",
            pageSize: "500",
            sortBy: "downloads",
            sortDesc: "true",
        });
        const data = await tauriFetchJson<ModListResponse>(`${MODS_API_URL}?${params.toString()}`);

        const latestByApiId = new Map<number, string>();
        for (const item of data.items) {
            latestByApiId.set(item.id, item.latestVersion);
        }

        const outdated: OutdatedModEntry[] = [];
        for (const mod of apiMods) {
            const latest = latestByApiId.get(mod.apiModId!);
            if (latest && mod.installedVersion !== latest) {
                outdated.push({ mod, latestVersion: latest, apiModId: mod.apiModId! });
            }
        }
        return outdated;
    } catch (e) {
        console.warn("Failed to check for outdated mods:", e);
        return [];
    }
}

async function readReleaseStatus(release: ExtendedReleaseData) {
    if (release.tag_name === "beta") {
        const target = await resolveS2Release(release, await type());
        if (target.version) {
            const installed = await invoke<string | null>("get_beta_snapshot");
            return { version: target.version, update: newerSnapshot(installed, target.snapshot) ? target.snapshot : null };
        }
    }
    const version = await invoke<string>("fetch_remote_version", { versionUrl: release.version_url });
    return { version, update: null };
}

const isIdleState = (value: S2States) => [S2States.CHECKING, S2States.AVAILABLE,
    S2States.UPDATE_AVAILABLE, S2States.NEW_UPDATE].includes(value);

// Mount exactly once for each channel in S2VersionsProvider. Views share this controller.
export const useChannelController = (releaseData: ExtendedReleaseData): S2Version => {
    const profile = releaseData.tag_name;
    const [state, publishState] = useState(S2States.CHECKING);
    const generation = useRef(0);
    const phaseStartedAt = useRef(Date.now());
    const phase = useRef(state);
    const statusReadFailed = useRef(false);
    const transition = (value: S2States) => {
        if (phase.current !== value) phaseStartedAt.current = Date.now();
        phase.current = value;
        publishState(value);
    };
    // Invalidate in-flight reads synchronously, before React flushes the task transition.
    const setState = (value: S2States) => {
        generation.current++;
        statusReadFailed.current = false;
        transition(value);
    };
    const task = useTask("Savage 2", profile);
    const taskPayload = usePayload(task?.taskUUID);
    const preparing = state === S2States.DOWNLOADING || state === S2States.UPDATING || state === S2States.REPAIRING;
    const payload: TaskPayload | undefined = taskPayload ?? (preparing || state === S2States.LOADING
        ? { state: preparing ? "pending" : "verifying", current: 0, total: 0,
            speed: 0, activityAt: phaseStartedAt.current }
        : undefined);
    const [installedVersion, setInstalledVersion] = useState<string | null>(null);
    const [latestVersion, setLatestVersion] = useState<string | null>(null);
    const [installPath, setInstallPath] = useState<string | null>(null);
    const [downloadLocation, setDownloadLocation] = useState<string | null>(null);
    const [releaseDate, setReleaseDate] = useState<string | null>(null);
    const [verificationWarning, setVerificationWarning] = useState(false);
    const [recoveryRequired, setRecoveryRequired] = useState(true);
    const isIdle = isIdleState(state);
    // Retry a failed status read automatically, but never clear a failed user
    // install/verification task or resume its download without consent.
    const canAutoRefresh = isIdle || (state === S2States.ERROR && statusReadFailed.current);
    const detectOnResume = useRef(false);

    // Read one coherent status. Only the newest request for this channel may publish;
    // don't use a displayed Play/Update change as a reason to start another read.
    const refresh = useCallback(async (manual = false) => {
        if (!isIdleState(phase.current) && !(phase.current === S2States.ERROR && statusReadFailed.current)) return;
        const token = ++generation.current;
        const args = { appName: "Savage 2", profile };
        let exists: boolean | undefined;
        let installed: string | null = null;
        let recovering = true;
        try {
            recovering = !!await invoke<boolean>("requires_recovery", { profile });
            if (token !== generation.current) return;
            setRecoveryRequired(recovering);
            exists = await invoke<boolean>("exists", args);
            installed = exists ? await invoke<string | null>(
                manual ? "detect_installed_version" : "get_installed_version", args) : null;
            if (token !== generation.current) return;
            if (!exists) {
                statusReadFailed.current = false;
                setInstalledVersion(null);
                transition(S2States.NEW_UPDATE);
                // Show Install immediately, but still retrieve its version for
                // the details pane, task receipt and history.
            }
            const remote = await readReleaseStatus(releaseData);
            if (token !== generation.current) return;
            statusReadFailed.current = false;
            setInstalledVersion(installed);
            setLatestVersion(remote.version);
            if (!exists) return;
            const update = recovering || (!!installed && (installed !== remote.version || !!remote.update));
            transition(update ? S2States.UPDATE_AVAILABLE : S2States.AVAILABLE);
            const id = remote.update ?? remote.version;
            if (update) {
                void notifyReleaseUpdate(releaseData.channel, id, i18n.t("update_available_toast"), i18n.t("savage2_update_body", {
                    name: getTranslatedChannelName(releaseData.channel), version: remote.version,
                }));
            }
        } catch (e) {
            if (token !== generation.current) return;
            setRecoveryRequired(recovering);
            // A temporary failure must not turn a known Update into Play. On
            // first load keep offline play available if existence was confirmed.
            if (exists === undefined) {
                // After a cancelled/failed repair, a temporary marker read
                // failure must not erase the conservative Update decision.
                if (!(recovering && phase.current === S2States.UPDATE_AVAILABLE)) {
                    statusReadFailed.current = true;
                    transition(S2States.ERROR);
                }
            } else if (recovering && exists) {
                setInstalledVersion(installed);
                transition(S2States.UPDATE_AVAILABLE);
            } else if (phase.current === S2States.CHECKING) {
                setInstalledVersion(installed);
                transition(exists ? (recovering ? S2States.UPDATE_AVAILABLE : S2States.AVAILABLE) : S2States.NEW_UPDATE);
            }
            if (manual && token === generation.current) showErrorDialog(String(e));
        }
    }, [profile, releaseData]);

    useEffect(() => {
        if (!canAutoRefresh) return;
        const legacy = releaseData.channel === "legacy";
        const stop = startUpdateChecks(() => {
            const manual = detectOnResume.current;
            detectOnResume.current = false;
            void refresh(manual);
        }, legacy ? LEGACY_CHECK_INTERVAL_MS : UPDATE_CHECK_INTERVAL_MS, !legacy);
        return () => { ++generation.current; stop(); };
    }, [canAutoRefresh, refresh, releaseData.channel]);

    useEffect(() => {
        if (!isIdle) return;
        let stale = false;
        const args = { appName: "Savage 2", profile };
        invoke<string>("get_install_path", args).then(v => { if (!stale) setInstallPath(v); }).catch(() => {});
        invoke<string>("get_profile_location", { profile }).then(v => { if (!stale) setDownloadLocation(v || null); }).catch(() => {});
        const asset = releaseData.assets[0];
        if (asset) invoke<string | null>("fetch_last_modified", { url: asset.download_url })
            .then(v => { if (!stale) setReleaseDate(v); }).catch(() => {});
        return () => { stale = true; };
    }, [profile, releaseData, isIdle]);

    // Sync the tray "Play" submenu item enabled state with install status
    useEffect(() => {
        const playable = !recoveryRequired && (state === S2States.AVAILABLE || state === S2States.UPDATE_AVAILABLE);
        invoke("set_tray_play_enabled", { profile, enabled: playable }).catch(() => {});
    }, [state, profile, recoveryRequired]);

    // Listen for the game-exited event from the backend to transition out of PLAYING
    useEffect(() => {
        const unlisten = listen<string>("game-exited", (event) => {
            if (event.payload === profile && (phase.current === S2States.PLAYING || phase.current === S2States.LOADING)) {
                setState(S2States.AVAILABLE);
            }
        });

        return () => { unlisten.then(fn => fn()); };
    }, [profile]);

    const recoveryAfterCancellation = async () => {
        // A cancelled repair can already have replaced some files. Never
        // infer Play from cancellation or a failed local recovery read.
        const recovering = await invoke<boolean>("requires_recovery", { profile }).catch(() => true);
        setRecoveryRequired(!!recovering);
        setState(recovering ? S2States.UPDATE_AVAILABLE : S2States.AVAILABLE);
    };

    const rememberInstalledVersion = async (version: string | null) => {
        if (!version) return;
        try {
            await invoke("save_installed_version", { appName: "Savage 2", profile, version });
        } catch (e) {
            if (await invoke<boolean>("requires_recovery", { profile })) throw e;
            console.error("Failed to save installed version:", e);
        }
        setRecoveryRequired(false);
        setLatestVersion(version);
        setInstalledVersion(version);
    };

    const repairFiles = async (channel: ReleaseChannels, target: Awaited<ReturnType<typeof resolveS2Release>>) => {
        setState(S2States.REPAIRING);
        const task = new S2PatchUpdate(target.manifestUrl, channel, profile, () => {}, true);
        await new Promise<void>((resolve, reject) => {
            task.onFinish = resolve;
            task.onError = reject;
            task.onCancel = () => reject("CANCELLED");
            addTask(task);
        });
        setVerificationWarning(task.skippedFiles.length > 0);
        if (task.skippedFiles.length) {
            throw i18n.t("files_not_verified", { count: task.skippedFiles.length });
        }
        await rememberInstalledVersion(target.version);
        useDownloadHistory.getState().addEntry({
            game: "Savage 2",
            channel,
            type: "repair",
            version: target.version ?? installedVersion,
            previousVersion: null,
            repairedFiles: task.repairedFiles,
        });

    };

    const verifyBeforeLaunch = async (release: ExtendedReleaseData) => {
        let target: Awaited<ReturnType<typeof resolveS2Release>>;
        try {
            target = await resolveS2Release(release, await type());
            const needsRepair = await invoke<boolean>("verify_files", {
                appName: "Savage 2", profile, manifestUrl: target.manifestUrl,
            });
            if (!needsRepair) return;
        } catch (e) {
            // A known interrupted install must never fall back to offline Play.
            // Native launch has the same guard for tray/deep-link/replay callers.
            if (await invoke<boolean>("requires_recovery", { profile })) throw e;
            console.warn("File verification failed, launching anyway:", e);
            return;
        }
        await repairFiles(release.channel, target);
        setState(S2States.LOADING);
    };

    const play = async (skipVerification?: boolean) => {
        if (!releaseData) return;

        // Check for outdated mods before launching
        const { skipOutdatedModsWarning } = useToastStore.getState();
        if (!skipOutdatedModsWarning) {
            const outdated = await getOutdatedMods(profile);
            if (outdated.length > 0) {
                const result = await showOutdatedModsDialog(outdated, profile, releaseData.channel);
                if (!result || result.action === "cancel") return;
                if (result.dontShowAgain) {
                    useToastStore.getState().setSkipOutdatedModsWarning(true);
                }
            }
        }

        setState(S2States.LOADING);

        try {
            if (!skipVerification) await verifyBeforeLaunch(releaseData);

            const { msPassword: pw, user: authUser } = useAuthStore.getState();
            const { autoLogin } = useToastStore.getState();
            await invoke("launch", {
                appName: "Savage 2",
                profile,
                ...(autoLogin && authUser && pw ? { msUsername: authUser.username, msPassword: pw } : {}),
            });

            setState(S2States.PLAYING);
        } catch (e) {
            const errMsg = e as string;
            if (errMsg === "CANCELLED") {
                await recoveryAfterCancellation();
                return;
            }
            setState(S2States.ERROR);
            showErrorDialog(errMsg);
            console.error(e);
        }
    };

    const connectToServer = async (address: string) => {
        if (!releaseData) return;

        const { msPassword, user } = useAuthStore.getState();
        if (!user || !msPassword) {
            showErrorDialog("You must be logged in to connect to a server.");
            return;
        }

        // Check for outdated mods before launching
        const { skipOutdatedModsWarning } = useToastStore.getState();
        if (!skipOutdatedModsWarning) {
            const outdated = await getOutdatedMods(profile);
            if (outdated.length > 0) {
                const result = await showOutdatedModsDialog(outdated, profile, releaseData.channel);
                if (!result || result.action === "cancel") return;
                if (result.dontShowAgain) {
                    useToastStore.getState().setSkipOutdatedModsWarning(true);
                }
            }
        }

        setState(S2States.LOADING);

        try {
            // Pre-validate master server credentials before launching.
            // This catches expired sessions or an unreachable master server
            // early, instead of failing silently inside the game.
            try {
                const msAuth = await invoke<MsAuthResponse>("ms_authenticate", {
                    username: user.username,
                    password: msPassword,
                });
                useAuthStore.setState({ msCookie: msAuth.cookie, msAccountId: msAuth.accountId });
            } catch (e) {
                console.warn("MS pre-validation failed:", e);
                showToast(i18n.t("servers_auth_warning", { ns: "launch" }), "warning");
            }
            await verifyBeforeLaunch(releaseData);

            await invoke("launch", {
                appName: "Savage 2",
                profile,
                connectAddress: address,
                msUsername: user.username,
                msPassword,
            });

            setState(S2States.PLAYING);
        } catch (e) {
            const errMsg = e as string;
            if (errMsg === "CANCELLED") {
                await recoveryAfterCancellation();
                return;
            }
            setState(S2States.ERROR);
            showErrorDialog(errMsg);
            console.error(e);
        }
    };

    const watchReplay = async (replayFilename: string) => {
        if (!releaseData) return;

        setState(S2States.LOADING);

        try {
            await invoke("launch", {
                appName: "Savage 2",
                profile,
                replayFilename,
            });

            setState(S2States.PLAYING);
        } catch (e) {
            setState(S2States.ERROR);
            showErrorDialog(e as string);
            console.error(e);
        }
    };

    const stopGame = async () => {
        try {
            await invoke("stop_game", { profile });
        } catch (e) {
            showErrorDialog(e);
        }
    };

    const download = async () => {
        if (!isIdleState(phase.current) || phase.current === S2States.CHECKING) return;
        const priorState = phase.current;
        setState(S2States.DOWNLOADING);
        try {
            const location = await showInstallFolderDialog(profile);
            if (!location) {
                setState(priorState);
                return;
            }
            setDownloadLocation(location);
            setInstallPath(location);
        } catch (e) {
            setState(priorState);
            showErrorDialog(e);
            return;
        }

        try {
            const platformType = await type();
            const target = await resolveS2Release(releaseData, platformType);
            const { downloadUrl, manifestUrl } = target;
            const downloadVersion = target.version ?? latestVersion;

            const onSuccess = async () => {
                if (task instanceof S2PatchUpdate && task.skippedFiles.length) {
                    setVerificationWarning(true);
                    setState(S2States.ERROR);
                    await showErrorDialog(i18n.t("files_not_verified", { count: task.skippedFiles.length }));
                    return;
                }
                setVerificationWarning(false);
                const completedVersion = task instanceof S2Download
                    ? task.installedRelease?.version ?? downloadVersion : downloadVersion;
                await rememberInstalledVersion(completedVersion);

                // Log to download history
                useDownloadHistory.getState().addEntry({
                    game: "Savage 2",
                    channel: releaseData.channel,
                    type: gameExists ? "update" : "install",
                    version: completedVersion,
                    previousVersion: gameExists ? previousVersion : null,
                });

                // Toast
                showToast(
                    gameExists ? i18n.t("update_complete") : i18n.t("install_complete"),
                    i18n.t("savage2_update_body", { name: getTranslatedChannelName(releaseData.channel), version: completedVersion ?? "" })
                );

                setState(S2States.AVAILABLE);
            };

            const onError = async () => {
                setRecoveryRequired(!!await invoke<boolean>("requires_recovery", { profile }).catch(() => true));
                try {
                    const stillExists = await invoke("exists", { appName: "Savage 2", profile });
                    setState(stillExists ? S2States.UPDATE_AVAILABLE : S2States.NEW_UPDATE);
                } catch {
                    setState(S2States.NEW_UPDATE);
                }
            };

            const onCancel = async () => {
                setRecoveryRequired(!!await invoke<boolean>("requires_recovery", { profile }).catch(() => true));
                try {
                    const stillExists = await invoke("exists", { appName: "Savage 2", profile });
                    setState(stillExists ? S2States.UPDATE_AVAILABLE : S2States.NEW_UPDATE);
                } catch {
                    setState(S2States.NEW_UPDATE);
                }
            };

            // Use incremental patch update when the game is already installed
            // (UPDATE_AVAILABLE state), and a manifest URL is available.
            // Falls back to full download if the manifest isn't hosted yet.
            const gameExists = await invoke("exists", { appName: "Savage 2", profile });
            const previousVersion = installedVersion;
            let task: S2Download | S2PatchUpdate;

            if (gameExists && manifestUrl) {
                setState(S2States.UPDATING);
                task = new S2PatchUpdate(
                    manifestUrl,
                    releaseData.channel,
                    profile,
                    onSuccess
                );
            } else {
                task = new S2Download(
                    downloadUrl,
                    undefined,
                    releaseData.channel,
                    profile,
                    onSuccess
                );
            }

            task.onError = onError;
            task.onCancel = onCancel;

            addTask(task);
        } catch (e) {
            setState(S2States.ERROR);
            showErrorDialog(e as string);
            console.error(e);
        }
    };

    const uninstall = async () => {
        const priorState = phase.current;
        if (priorState !== S2States.AVAILABLE && priorState !== S2States.UPDATE_AVAILABLE) return;

        const confirmed = await showUninstallDialog(`Savage 2 - ${getTranslatedChannelName(releaseData.channel)}`);
        if (!confirmed || phase.current !== priorState) return;

        setState(S2States.UNINSTALLING);

        try {
            const platformType = await type();
            const manifestUrl = getS2ManifestUrl(releaseData, platformType);

            const downloader = new S2Uninstall(
                manifestUrl,
                releaseData.channel,
                profile,
                () => {
                    useDownloadHistory.getState().addEntry({
                        game: "Savage 2",
                        channel: releaseData.channel,
                        type: "uninstall",
                        version: installedVersion,
                        previousVersion: null,
                    });

                    setState(S2States.NEW_UPDATE);
                    setInstalledVersion(null);
                    setInstallPath(null);
                }
            );

            downloader.onCancel = () => setState(priorState);
            downloader.onError = () => setState(S2States.ERROR);

            addTask(downloader);
        } catch (e) {
            setState(S2States.ERROR);
            showErrorDialog(e as string);
            console.error(e);
        }
    };

    const revealFolder = async () => {
        if (!releaseData) return;

        try {
            await invoke("reveal_folder", {
                appName: "Savage 2",
                profile
            });
        } catch (e) {
            showErrorDialog(e as string);
            console.error(e);
        }
    };

    const checkForUpdates = async () => {
        if (phase.current === S2States.ERROR && !statusReadFailed.current) {
            detectOnResume.current = true;
            setState(S2States.CHECKING);
        } else {
            await refresh(true);
        }
    };

    const verifyInstallation = async () => {
        if (!releaseData) return;
        if (state === S2States.DOWNLOADING || state === S2States.UPDATING || state === S2States.REPAIRING || state === S2States.UNINSTALLING) return;

        setState(S2States.LOADING);

        try {
            const platformType = await type();
            const target = await resolveS2Release(releaseData, platformType);
            await repairFiles(releaseData.channel, target);
            showToast(
                i18n.t("verification_complete"),
                i18n.t("all_files_verified_success")
            );

            setState(S2States.AVAILABLE);
        } catch (e) {
            const errMsg = e as string;
            if (errMsg === "CANCELLED") {
                await recoveryAfterCancellation();
                return;
            }
            setState(S2States.ERROR);
            showErrorDialog(errMsg);
            console.error(e);
        }
    };

    const changeInstallLocation = async () => {
        const priorState = phase.current;
        if (task || (!isIdleState(priorState) && priorState !== S2States.ERROR)) return;
        setState(S2States.CHOOSING);
        try {
            // A disconnected drive must not be required to open its replacement picker.
            const selected = await open({
                directory: true,
                multiple: false,
                title: i18n.t("choose_install_location", { ns: "launch" }),
            });

            if (!selected || typeof selected !== "string") {
                setState(priorState);
                return;
            }
            const path = await invoke<string>("resolve_install_folder", { profile, path: selected });
            await invoke("set_profile_location", { profile, path });
            setDownloadLocation(path);
            setInstallPath(path);
            setInstalledVersion(null);
            setVerificationWarning(false);
            // Re-detect this folder even if remote version discovery fails.
            detectOnResume.current = true;
            setState(S2States.CHECKING);
        } catch (e) {
            setState(priorState);
            showErrorDialog(e as string);
            console.error(e);
        }
    };

    const cancel = async () => {
        if (state !== S2States.DOWNLOADING && state !== S2States.UPDATING && state !== S2States.REPAIRING && state !== S2States.UNINSTALLING) return;
        if (!task) return;
        await cancelTask(task);
    };

    return {
        state,
        play,
        connectToServer,
        watchReplay,
        stopGame,
        download,
        cancel,
        uninstall,
        revealFolder,
        checkForUpdates,
        changeInstallLocation,
        verifyInstallation,
        verificationWarning,
        installedVersion,
        latestVersion,
        installPath,
        downloadLocation,
        releaseDate,
        payload,
        task
    };
};
