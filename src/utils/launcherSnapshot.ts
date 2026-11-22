type DescriptorResponse = { ok: boolean; status: number; data: string };

/** Select the manifest and installer once, before a task enters the queue. */
export async function launcherTarget(manifestUrl: string, downloadUrl: string,
    readDescriptor?: () => Promise<DescriptorResponse>) {
    const channelTarget = { manifestUrl, downloadUrl, version: null };
    if (!readDescriptor) return channelTarget;
    const response = await readDescriptor();
    if (response.status === 404) return channelTarget; // Channel predates snapshot publication.
    if (!response.ok) throw new Error(`Failed to select game release (HTTP ${response.status}).`);

    const record = JSON.parse(response.data);
    if (typeof record?.snapshot !== "string" || !/^[1-9][0-9]*-[1-9][0-9]*$/.test(record.snapshot)
        || typeof record.version !== "string" || !/^[0-9]+(?:\.[0-9]+){3}$/.test(record.version)) {
        throw new Error("Invalid launcher release descriptor.");
    }
    const channel = new URL(".", manifestUrl).pathname.split("/").slice(-2)[0];
    if (channel !== "latest" && channel !== "beta") throw new Error("Unknown release channel.");
    const base = new URL(`../releases/${channel}/${record.snapshot}/`, manifestUrl);
    const installer = new URL(downloadUrl).pathname.split("/").pop();
    if (!installer) throw new Error("Missing installer filename.");
    return {
        version: record.version as string,
        manifestUrl: new URL("manifest.json", base).href,
        downloadUrl: new URL(installer, base).href,
    };
}
