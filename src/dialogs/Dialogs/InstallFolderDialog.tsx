import Button, { ButtonColor } from "@app/components/Button";
import { BaseDialog } from "./BaseDialog";
import { open } from "@tauri-apps/api/dialog";
import styles from "./InstallFolderDialog.module.css";
import { DriveIcon, WarningIcon } from "@app/assets/Icons";
import { invoke } from "@tauri-apps/api";
import { closeDialog } from "..";
import i18n from "@app/i18n";

interface State {
    path?: string;
    busy: boolean;
    error?: string;
}

export class InstallFolderDialog extends BaseDialog<State> {
    constructor(props: Record<string, unknown>) {
        super(props);
        this.state = {
            path: props.path as string,
            busy: false
        };
    }

    getInnerContents() {
        return <>
            <p>
                {i18n.t("install_folder_body", { ns: "dialogs" })}
            </p>
            <button type="button" disabled={this.state.busy} className={styles.folder_container} onClick={() => this.askForFolder()}>
                <div className={styles.folder_info}>
                    <DriveIcon />
                    {typeof this.state.path === "string" ? this.state.path : i18n.t("loading")}
                </div>
            </button>
            {this.state.error && <div role="alert" className={styles.warning_box}>
                <WarningIcon /> {this.state.error}
            </div>}
        </>;
    }

    private async askForFolder() {
        this.setState({ busy: true });
        try {
            const selected = await open({ directory: true, multiple: false });
            if (typeof selected !== "string") return;
            const path = await invoke<string>("resolve_install_folder", {
                profile: this.props.profile, path: selected
            });
            this.setState({ path, error: undefined });
        } catch (e) {
            this.setState({ error: String(e) });
        } finally {
            this.setState({ busy: false });
        }
    }

    getTitle() {
        return <>{i18n.t("install_folder_title", { ns: "dialogs" })}</>;
    }

    getIcon() {
        return <DriveIcon />;
    }

    getIconClass() {
        return "";
    }

    getButtons() {
        return <>
            <Button color={ButtonColor.GRAY} onClick={() => closeDialog("cancel")}>{i18n.t("cancel", { ns: "common" })}</Button>
            <Button color={ButtonColor.GREEN} disabled={this.state.busy || !!this.state.error}
                onClick={() => closeDialog(this.state.path)}>{i18n.t("okay", { ns: "dialogs" })}</Button>
        </>;
    }
}