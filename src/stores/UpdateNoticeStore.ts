import { create } from "zustand";
import { persist } from "zustand/middleware";

export type UpdateNoticeChannel = "stable" | "nightly" | "legacy" | "launcher";
type UpdateNotice = { id: string; channel: UpdateNoticeChannel; title: string; body: string; };

interface UpdateNoticeState {
    seen: Partial<Record<UpdateNoticeChannel, string[]>>;
    notices: UpdateNotice[];
    announce: (notice: UpdateNotice) => boolean;
    dismiss: (channel: UpdateNoticeChannel, id: string) => void;
}

export const useUpdateNoticeStore = create<UpdateNoticeState>()(
    persist((set, get) => ({
        seen: {},
        notices: [],
        announce: notice => {
            const state = get();
            const versions = state.seen[notice.channel] ?? [];
            if (versions.includes(notice.id)) return false;
            set({
                // Keep a small per-channel history across launcher restarts.
                // Beta may publish a new signed snapshot with the same game version.
                seen: { ...state.seen, [notice.channel]: [...versions, notice.id].slice(-8) },
                notices: [...state.notices.filter(n => n.channel !== notice.channel), notice],
            });
            return true;
        },
        dismiss: (channel, id) => set(state => ({
            notices: state.notices.filter(n => n.channel !== channel || n.id !== id),
        })),
    }), {
        name: "release-update-notices",
        partialize: state => ({ seen: state.seen }),
    })
);
