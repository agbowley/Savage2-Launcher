const snapshotId = /^[1-9][0-9]*-[1-9][0-9]*$/;

// Run and retry numbers increase independently of the four-part game version.
export function newerSnapshot(installed: string | null, remote: string | null): boolean {
    if (!installed || !remote || !snapshotId.test(installed) || !snapshotId.test(remote)) return false;
    const [run, attempt] = installed.split("-").map(BigInt);
    const [nextRun, nextAttempt] = remote.split("-").map(BigInt);
    return nextRun > run || (nextRun === run && nextAttempt > attempt);
}

type DescriptorResponse = { ok: boolean; status: number; data: string };

/** Select the manifest and installer once, before a task enters the queue. */
export async function launcherTarget(manifestUrl: string, downloadUrl: string,
    readDescriptor?: () => Promise<DescriptorResponse>) {
    const channelTarget = { manifestUrl, downloadUrl, version: null, snapshot: null };
    const channel = new URL(".", manifestUrl).pathname.split("/").slice(-2)[0];
    if (!readDescriptor && channel !== "beta") return channelTarget;
    if (!readDescriptor) throw new Error("Beta requires a release descriptor.");
    const response = await readDescriptor();
    // The current stable file server serves an HTML landing page with status 200
    // for missing paths. Keep the original installer and manifest together there.
    // Never downgrade beta or interpret broken publication JSON as a missing file.
    if (channel === "latest" && (response.status === 404 ||
        (response.status === 200 && /^\s*(?:<!doctype\s+html\b[^>]*>\s*)?<html\b/i.test(response.data)))) {
        return channelTarget;
    }
    if (!response.ok) throw new Error(`Failed to select game release (HTTP ${response.status}).`);

    const record = JSON.parse(response.data);
    if (typeof record?.snapshot !== "string" || !snapshotId.test(record.snapshot)
        || typeof record.version !== "string" || !/^[0-9]+(?:\.[0-9]+){3}$/.test(record.version)) {
        throw new Error("Invalid launcher release descriptor.");
    }
    if (channel !== "latest" && channel !== "beta") throw new Error("Unknown release channel.");
    const base = new URL(`../releases/${channel}/${record.snapshot}/`, manifestUrl);
    const installer = new URL(downloadUrl).pathname.split("/").pop();
    if (!installer) throw new Error("Missing installer filename.");
    return {
        version: record.version as string,
        snapshot: record.snapshot as string,
        manifestUrl: new URL("manifest.json", base).href,
        downloadUrl: new URL(installer, base).href,
    };
}
