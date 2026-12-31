import { useEffect } from "react";
import { useTranslation } from "react-i18next";
import { useToastStore } from "@app/stores/ToastStore";
import { type UpdateNoticeChannel, useUpdateNoticeStore } from "@app/stores/UpdateNoticeStore";
import styles from "./UpdateNotices.module.css";

interface NoticeProps {
    channel: UpdateNoticeChannel;
    id: string;
    title: string;
    body: string;
}

const Notice: React.FC<NoticeProps> = ({ channel, id, title, body }: NoticeProps) => {
    const { t } = useTranslation("common");
    const dismiss = useUpdateNoticeStore(s => s.dismiss);
    useEffect(() => {
        const timer = setTimeout(() => dismiss(channel, id), 10000);
        return () => clearTimeout(timer);
    }, [channel, id, dismiss]);
    return <div className={styles.notice} role="status" data-update-channel={channel}>
        <div><strong>{title}</strong><div className={styles.body}>{body}</div></div>
        <button type="button" aria-label={t("close")} onClick={() => dismiss(channel, id)}>×</button>
    </div>;
};

export default function UpdateNotices() {
    const notices = useUpdateNoticeStore(s => s.notices);
    const enabled = useToastStore(s => s.toastsEnabled);
    return <div className={styles.notices} aria-live="polite">
        {enabled && notices.map(notice => <Notice key={notice.channel + ":" + notice.id} {...notice} />)}
    </div>;
}
