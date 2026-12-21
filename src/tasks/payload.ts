import { createStore } from "zustand/vanilla";
import { IBaseTask } from "./Processors/base";
import QueueStore from "./queue";
import { listen } from "@tauri-apps/api/event";
import { useStore } from "zustand";

export type TaskState = "setup" | "downloading" | "installing" | "verifying" | "checking" | "waiting" | "pending" | "restarting";

/** Update counters are stage-local. Only the three file operations use bytes. */
export type UpdateStep = "starting" | "release" | "checking" | "staging" | "reading" | "rebuilding" |
    "saving" | "verifying" | "preparing" | "applying" | "recovering" | "finishing" | "cleanup";

export interface TaskPayload {
    updateStep?: UpdateStep;
    fileName?: string;
    fileIndex?: number;
    fileCount?: number;
    stagedBytes?: number;
    readBytes?: number;
    downloadedBytes?: number;
    state: TaskState;
    setupDownload?: boolean;
    canCancel?: boolean;
    setupStep?: "running" | "staged" | "files" | "runtime" | "directx" | "shortcuts" | "windows" | "finishing" | "final_status";
    /** Clock time of the last real change. Repeated native heartbeats do not reset it. */
    activityAt?: number;
    current: number;
    total: number;
    /** Bytes per second (smoothed). Estimated from file growth for older setup versions. */
    speed: number;
}

interface TaskPayloadStore {
    [key: string]: TaskPayload,
}

const store = createStore<TaskPayloadStore>(() => ({}));

/** Per-task speed tracking state (not stored in zustand — internal bookkeeping). */
interface SpeedSample {
    bytes: number;
    time: number; // performance.now()
}
const speedState = new Map<string, SpeedSample[]>();
export const QUIET_THRESHOLD_MS = 6000;

function computeSpeed(uuid: string, currentBytes: number): number {
    const now = performance.now();
    const samples = (speedState.get(uuid) ?? []).filter(sample => now - sample.time <= 8000);
    samples.push({ bytes: currentBytes, time: now });
    speedState.set(uuid, samples);
    const elapsed = now - samples[0].time;
    return elapsed >= 750 ? (currentBytes - samples[0].bytes) * 1000 / elapsed : 0;
}

export const isStaged = (payload: TaskPayload) =>
    payload.state === "setup" && payload.setupStep === "staged";

const isTransfer = (payload: TaskPayload) =>
    !payload.updateStep && (payload.state === "downloading" || isStaged(payload));

const createPayload = (task: IBaseTask) => {
    const initialPayload: TaskPayload = {
        state: "pending",
        current: 0,
        total: 0,
        speed: 0,
        activityAt: Date.now(),
    };

    // Reset speed tracking for this task
    speedState.delete(task.taskUUID);

    setPayload(task, initialPayload);
};

const setPayload = (task: IBaseTask, payload: TaskPayload) => {
    const uuid = task.taskUUID;
    return store.setState({ [uuid]: { ...payload } });
};

const removePayload = (task: IBaseTask) => {
    const uuid = task.taskUUID;
    speedState.delete(uuid);
    return store.setState({ [uuid]: undefined });
};

const usePayload = (uuid?: string) => {
    return useStore(
        store,
        store => uuid ? store[uuid] : undefined
    );
};

const calculatePayloadPercentage = (payload?: TaskPayload): number | undefined => {
    if (!payload) return undefined;

    return (payload.updateStep != null || isTransfer(payload)) && Number.isFinite(payload.total) && payload.total > 0 &&
        payload.current >= 0 && payload.current <= payload.total
        ? (payload.current / payload.total) * 100 : undefined;
};

export { store, createPayload, setPayload, updatePayload, removePayload, usePayload, calculatePayloadPercentage };


listen("progress_info",
    ({ payload }: { payload: TaskPayload | (Omit<TaskPayload, "state"> & { state: "downloading_setup" }) }) => {
        updatePayload(payload.state === "downloading_setup"
            ? { ...payload, state: "downloading", setupDownload: true }
            : payload);
    }
);

const updatePayload = (payload: TaskPayload) => {
    const current = QueueStore.firstTask();
    if(!current) return console.warn("Received a payload but no current task is loaded.");

    const previous = store.getState()[current.taskUUID];
    if (!previous) return;
    const changed = previous.state !== payload.state || previous.current !== payload.current ||
        previous.total !== payload.total || previous.setupDownload !== payload.setupDownload ||
        previous.canCancel !== payload.canCancel || previous.setupStep !== payload.setupStep ||
        previous.updateStep !== payload.updateStep || previous.fileName !== payload.fileName ||
        previous.fileIndex !== payload.fileIndex || previous.fileCount !== payload.fileCount ||
        previous.stagedBytes !== payload.stagedBytes || previous.readBytes !== payload.readBytes ||
        previous.downloadedBytes !== payload.downloadedBytes;
    if (!changed) return;
    const sameTransfer = isTransfer(previous) && isTransfer(payload) && previous.state === payload.state && previous.setupStep === payload.setupStep &&
        previous.setupDownload === payload.setupDownload && previous.total === payload.total &&
        payload.current >= previous.current && Date.now() - (previous.activityAt ?? 0) < QUIET_THRESHOLD_MS;
    if (!sameTransfer) speedState.delete(current.taskUUID);
    const speed = isTransfer(payload)
        ? computeSpeed(current.taskUUID, payload.current)
        : 0;

    return setPayload(current, { ...payload, speed, activityAt: Date.now() });
};
// Download and check can be interrupted, but not a local commit or external installer.
export const canCancelPayload = (payload?: TaskPayload): boolean =>
    payload?.canCancel !== false && payload?.state !== "setup" && payload?.state !== "installing";
