import { appWindow } from "@tauri-apps/api/window";
import { invoke } from "@tauri-apps/api/tauri";
import { useToastStore } from "@app/stores/ToastStore";
import { type UpdateNoticeChannel, useUpdateNoticeStore } from "@app/stores/UpdateNoticeStore";

// Release notices have an in-app surface when the launcher is open and the
// existing native notification when it is in the tray. Other toasts retain
// their current tray-only behavior.
export async function notifyReleaseUpdate(channel: UpdateNoticeChannel, id: string, title: string, body: string) {
    if (!useToastStore.getState().toastsEnabled ||
        !useUpdateNoticeStore.getState().announce({ channel, id, title, body })) return;
    try {
        const background = !await appWindow.isVisible() || await appWindow.isMinimized();
        if (background && useToastStore.getState().toastsEnabled) {
            await invoke("show_notification", { title, body });
        }
    } catch (e) {
        console.warn("Update notification unavailable:", e);
    }
}
