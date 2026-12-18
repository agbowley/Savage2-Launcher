import { createContext, useContext, type PropsWithChildren } from "react";
import { type ReleaseChannels, useS2Release } from "./useS2Release";
import { type S2Version, useChannelController } from "./useS2Version";

const Context = createContext<Record<ReleaseChannels, S2Version> | null>(null);

export function S2VersionsProvider({ children }: PropsWithChildren) {
    const stable = useChannelController(useS2Release("stable").data);
    const nightly = useChannelController(useS2Release("nightly").data);
    const legacy = useChannelController(useS2Release("legacy").data);
    return <Context.Provider value={{ stable, nightly, legacy }}>{children}</Context.Provider>;
}

export function useChannelVersion(channel: ReleaseChannels) {
    const versions = useContext(Context);
    if (!versions) throw new Error("Missing S2VersionsProvider");
    return versions[channel];
}
