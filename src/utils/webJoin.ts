export type JoinClaim = { id: string; address: string; version: string }
export type JoinChannel = "stable" | "nightly" | "legacy"
const exactBuild = /^\d{1,5}(?:\.\d{1,5}){2,3}(?:-beta(?:\.\d{1,5})?)?$/;
export function chooseChannel(version: string, releases: Record<JoinChannel, string | null>): JoinChannel | null {
    // Match the entire wire build, not the prefix used to group browser tabs.
    // No guessing from the server name or choosing the first ambiguous match.
    if (!exactBuild.test(version) || Object.values(releases).some(v => !v)) return null;
    const channels = (Object.keys(releases) as JoinChannel[]).filter(c => releases[c] === version);
    return channels.length === 1 ? channels[0] : null;
}
export const validIntent = (value: unknown): value is string =>
    typeof value === "string" && /^[0-9a-f]{32}$/.test(value);

// Both the HTTP claim and the game login must name the same account.
export function sameGameAccount(apiAccount: string, masterAccount: number): boolean {
    return Number.isSafeInteger(masterAccount) && masterAccount > 0 && String(masterAccount) === apiAccount;
}
