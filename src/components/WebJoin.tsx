import { useEffect, useRef } from "react";
import { useNavigate } from "react-router-dom";
import { invoke } from "@tauri-apps/api/tauri";
import { listen } from "@tauri-apps/api/event";
import { useChannelVersion } from "@app/hooks/S2VersionsProvider";
import { S2States } from "@app/hooks/useS2Version";
import { useAuthStore } from "@app/stores/AuthStore";
import { showErrorDialog } from "@app/dialogs/dialogUtil";
import { tauriFetchPost } from "@app/utils/tauriFetch";
import { repositoryBaseURL } from "@app/utils/consts";
import { chooseChannel, validIntent, type JoinClaim } from "@app/utils/webJoin";
import { authRestored } from "@app/utils/webJoinAuth";

const wait = (ms: number) => new Promise<void>(r => setTimeout(r, ms));

export default function WebJoin() {
    const nav = useNavigate(); const navRef = useRef(nav); navRef.current = nav;
    const stable = useChannelVersion("stable"), nightly = useChannelVersion("nightly"), legacy = useChannelVersion("legacy");
    const latest = useRef({ stable, nightly, legacy });
    latest.current = { stable, nightly, legacy };

    useEffect(() => {
        let mounted = true, again = false, busy = false;
        const drain = async () => {
            if (!mounted) return;
            if (busy) { again = true; return; }
            busy = true;
            try {
                await authRestored;
                if (!mounted) return;
                const request = await invoke<string | null>("take_web_join");
                if (!validIntent(request) || !mounted) return;
                const { authToken, msPassword, user } = useAuthStore.getState();
                if (!authToken || !msPassword || !user) {
                    navRef.current("/account"); throw new Error("Sign in to the launcher with your website account, then choose Join on the website again.");
                }
                const claim = await tauriFetchPost<JoinClaim>(repositoryBaseURL + "/api/server-browser/join/" + request + "/claim", {}, { Authorization: "Bearer " + authToken })
                    .catch(() => { throw new Error("This join is no longer available. Check that both accounts match, then choose Join on the website again."); });
                const start = Date.now();
                while (mounted && Object.values(latest.current).some(v => !v.latestVersion || v.state === S2States.CHECKING) && Date.now() - start < 12_000) await wait(200);
                if (!mounted) return;
                const all = latest.current;
                const channel = chooseChannel(claim.version, { stable: all.stable.latestVersion, nightly: all.nightly.latestVersion, legacy: all.legacy.latestVersion });
                if (!channel) throw new Error("No single supported client matches this server version. Refresh the server list and try again.");
                navRef.current("/s2/" + channel);
                const dest = all[channel];
                if (dest.state !== S2States.AVAILABLE || dest.installedVersion !== dest.latestVersion || !dest.installedVersion) {
                    throw new Error("Install or update the selected client, or finish the current game or update. Then choose Join again.");
                }
                if (useAuthStore.getState().user?.accountId !== user.accountId) throw new Error("Your account changed. Choose Join again.");
                await dest.connectToServer(claim.address, { claim, accountId: user.accountId });
            } catch (e) { if (mounted) await showErrorDialog(e instanceof Error ? e.message : "Could not open this join. Choose Join again."); }
            finally { busy = false; if (again && mounted) { again = false; void drain(); } }
        };
        const handle = listen("web-join-pending", () => { void drain(); });
        void handle.then(() => { if (mounted) void drain(); }).catch(() => {});
        return () => { mounted = false; void handle.then(off => off()).catch(() => {}); };
    }, []);
    return null;
}
