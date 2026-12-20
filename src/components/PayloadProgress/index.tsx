import { calculatePayloadPercentage, isStaged, QUIET_THRESHOLD_MS, TaskPayload } from "@app/tasks/payload";
import Spinner from "@app/components/Spinner";
import styles from "./progress.module.css";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";

interface Props {
    payload?: TaskPayload;
    defaultText?: string;
    fullMode?: boolean;
    sidebar?: boolean;
}

/** Format bytes into a human-readable string (e.g. "1.23 GB", "456 MB"). */
function formatBytes(bytes: number): string {
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(0)} KB`;
    if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
    return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

/** Format a speed in bytes/sec into a readable string (e.g. "12.5 MB/s"). */
function formatSpeed(bytesPerSec: number): string {
    if (bytesPerSec <= 0) return "—";
    if (bytesPerSec < 1024) return `${bytesPerSec.toFixed(0)} B/s`;
    if (bytesPerSec < 1024 * 1024) return `${(bytesPerSec / 1024).toFixed(1)} KB/s`;
    if (bytesPerSec < 1024 * 1024 * 1024) return `${(bytesPerSec / (1024 * 1024)).toFixed(1)} MB/s`;
    return `${(bytesPerSec / (1024 * 1024 * 1024)).toFixed(2)} GB/s`;
}

function formatDuration(seconds: number): string {
    const pad = (n: number) => String(n).padStart(2, "0");
    const hours = Math.floor(seconds / 3600);
    const minutes = Math.floor(seconds / 60) % 60;
    return (hours ? hours + ":" + pad(minutes) : minutes) + ":" + pad(seconds % 60);
}

const PayloadProgress: React.FC<Props> = ({ payload, defaultText, fullMode, sidebar }: Props) => {
    const { t } = useTranslation("launch");
    const activityAt = payload?.activityAt;
    const [quiet, setQuiet] = useState(false);
    useEffect(() => {
        if (activityAt == null) {
            setQuiet(false);
            return;
        }
        const remaining = QUIET_THRESHOLD_MS - (Date.now() - activityAt);
        setQuiet(remaining <= 0);
        if (remaining > 0) {
            const timer = setTimeout(() => setQuiet(true), remaining);
            return () => clearTimeout(timer);
        }
    }, [activityAt]);

    if (!payload) return <span>{defaultText || t("loading", { ns: "common" })}</span>;

    const staged = isStaged(payload);
    if (payload.state === "downloading" || staged) {
        const percent = calculatePayloadPercentage(payload);
        const state = staged
            ? percent == null
                ? t(quiet ? "setup_staged_quiet" : "setup_staged", { size: formatBytes(payload.current) })
                : t(quiet ? "game_files_waiting" : "game_files_progress")
            : quiet ? t("download_waiting_data") : t(payload.setupDownload ? "downloading_setup" : "downloading");
        const metric = percent != null ? formatBytes(payload.current) + " / " + formatBytes(payload.total)
            : !staged && payload.current > 0 ? formatBytes(payload.current) : null;
        const showRate = !quiet && payload.speed > 0 && Number.isFinite(payload.speed) && percent !== 100;
        const eta = showRate && percent != null
            ? formatDuration(Math.ceil((payload.total - payload.current) / payload.speed)) : null;
        const detail = showRate && <span className={fullMode ? styles.download_speed : styles.rate}>
            {staged && "≈ "}{formatSpeed(payload.speed)}{eta && " · " + t("transfer_eta", { time: eta })}
        </span>;
        const label = <>
            <span aria-live="polite">{state}</span>
            {percent != null && <span> {staged && "≈"}{sidebar ? Math.floor(percent) : Math.floor(percent * 10) / 10}%</span>}
            {!fullMode && percent == null && metric && <span> · {metric}</span>}
        </>;
        if (sidebar) return <span className={styles.download_compact}>{label}</span>;
        if (!fullMode) return <span className={styles.transfer}>
            <span>{label}</span>
            {detail}
        </span>;
        return <span className={styles.download_info}>
            <span className={styles.download_left}>
                <Spinner size={12} color={"#2ED9FF"} className={styles.spinner} />
                {label}
            </span>
            <span className={styles.download_right}>
                {metric && <span className={styles.download_size}>{metric}</span>}
                {detail}
            </span>
        </span>;
    }

    if (payload.state === "setup") {
        if (payload.setupStep === "running") {
            return <span aria-live="polite">{t(quiet ? "setup_no_metrics" : "setup_running")}</span>;
        }
        const key = payload.setupStep === "final_status" ? "setup_finishing_error"
            : quiet ? "setup_waiting_long" : "setup_waiting";
        return <span aria-live="polite">{t(key)}</span>;
    }
    if (payload.state === "installing" && payload.setupStep && payload.setupStep !== "files") {
        const installed = {
            running: "setup_running",
            staged: "setup_running",
            runtime: "installing_runtime",
            directx: "installing_directx",
            shortcuts: "installing_shortcuts",
            windows: "installing_windows_setup",
            finishing: "installing_finishing",
            final_status: "installing",
        } as const;
        return <span aria-live="polite">
            {t(installed[payload.setupStep])}{quiet ? "…" : ""}
        </span>;
    }

    const phases = {
        waiting: ["queued_status", "queued_status"],
        pending: ["preparing_progress", "preparing_waiting"],
        checking: ["checking_files", "checking_waiting"],
        verifying: ["verifying", "verifying_waiting"],
        installing: ["installing", "installing_waiting"],
        restarting: ["restarting", "restarting"],
    } as const;
    return <span aria-live="polite">{t(phases[payload.state][quiet ? 1 : 0])}</span>;
};

export default PayloadProgress;