// import { Container } from './styles';

import { S2VersionsProvider } from "@app/hooks/S2VersionsProvider";
import Sidebar from "@app/components/Sidebar";
import UpdateNotices from "@app/components/UpdateNotices";
import { Outlet } from "react-router-dom";
import { useAuthStore } from "@app/stores/AuthStore";

const RootLayout: React.FC = () => {
    const accountId = useAuthStore(s => s.user?.accountId ?? "");

    return (<S2VersionsProvider>

        <Sidebar />
        <div id="content">
            <Outlet key={accountId} />
        </div>
        <UpdateNotices />

    </S2VersionsProvider>);
};

export default RootLayout;