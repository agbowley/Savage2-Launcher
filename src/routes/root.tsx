// import { Container } from './styles';

import { S2VersionsProvider } from "@app/hooks/S2VersionsProvider";
import WebJoin from "@app/components/WebJoin";
import Sidebar from "@app/components/Sidebar";
import { Outlet } from "react-router-dom";
import { useAuthStore } from "@app/stores/AuthStore";

const RootLayout: React.FC = () => {
    const accountId = useAuthStore(s => s.user?.accountId ?? "");

    return (<S2VersionsProvider>

        <WebJoin />
        <Sidebar />
        <div id="content">
            <Outlet key={accountId} />
        </div>

    </S2VersionsProvider>);
};

export default RootLayout;