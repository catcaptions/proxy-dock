import { PROVIDERS } from "./data";
import { migrateCommandCodeSlug, migrateProxyHubKeys } from "./auth";
import Home from "./pages/Home";
import ProviderPage from "./pages/ProviderPage";
import Settings from "./pages/Settings";
import Sidebar from "./Sidebar";
import { useEffect, useState } from "react";
import { dismissUpdate, checkForUpdates, startupUpdateCheckEnabled, wasUpdateDismissed } from "./updates";
import type { LatestRelease } from "./updates";

export type Route = { name: "home" } | { name: "provider"; slug: string } | { name: "settings" };

export default function App() {
  const [route, setRoute] = useState<Route>({ name: "home" });
  const [updateInfo, setUpdateInfo] = useState<{ version: string; release: LatestRelease } | null>(null);
  const [focusUpdates, setFocusUpdates] = useState(0);
  useEffect(() => {
    migrateProxyHubKeys();
    migrateCommandCodeSlug();
  }, []);

  useEffect(() => {
    if (!startupUpdateCheckEnabled()) return;
    let cancelled = false;
    void checkForUpdates().then((result) => {
      if (!cancelled && result.available && !wasUpdateDismissed(result.latest.version)) {
        setUpdateInfo({ version: result.latest.version, release: result.latest });
      }
    }).catch(() => undefined);
    return () => {
      cancelled = true;
    };
  }, []);

  const dismissUpdatePill = (event: React.MouseEvent<HTMLButtonElement>) => {
    event.stopPropagation();
    if (updateInfo) dismissUpdate(updateInfo.version);
    setUpdateInfo(null);
  };

  const openUpdateSettings = () => {
    setRoute({ name: "settings" });
    setFocusUpdates((count) => count + 1);
  };

  return (
    <div className="shell">
      <Sidebar route={route} onNavigate={setRoute} updateAvailable={updateInfo !== null} onSettingsUpdate={openUpdateSettings} />
      <main className={route.name === "provider" ? "workspace workspace-provider" : "workspace"} aria-live="polite">
        <header className="topbar">
          <span className="destination" data-testid="destination">
            {route.name === "home" ? "Home" : route.name === "settings" ? "Settings" : `Provider · ${route.slug}`}
          </span>
          {updateInfo ? (
            <div className="update-pill" data-testid="update-pill">
              <button className="update-pill-open" onClick={openUpdateSettings}>
                <span className="update-dot" aria-hidden="true" />
                <span>v{updateInfo.version} available</span>
              </button>
              <button
                className="update-pill-dismiss"
                data-testid="update-pill-dismiss"
                aria-label="Dismiss update notice"
                onClick={dismissUpdatePill}
              >
                ×
              </button>
            </div>
          ) : null}
        </header>
        {route.name === "home" && <Home onOpenProvider={(slug) => setRoute({ name: "provider", slug })} />}
        {route.name === "provider" && (
          <ProviderPage
            key={route.slug}
            slug={route.slug}
            provider={PROVIDERS.find((p) => p.slug === route.slug)}
          />
        )}
        {route.name === "settings" && <Settings focusUpdates={focusUpdates} />}
      </main>
    </div>
  );
}
