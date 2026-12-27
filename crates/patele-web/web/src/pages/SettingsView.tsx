// Settings top-level view: the set-nav second column of sub-pages.
// Every identity sees 通用; an admin also sees 控制台 and 管理员 (user management).

import { lazy, Suspense, useEffect, useMemo, useRef, useState } from "react";
import { RefreshCw, Share2, SlidersHorizontal, Terminal, Users } from "lucide-react";
// Admin-only, rarely visited flow: keep the console (and its SSE client) out
// of the initial chunk so login → first chat paints sooner.
const ConsolePanel = lazy(() => import("./ConsolePanel"));
import { UserManagementSection } from "./SettingsPage";
import SharesPanel from "./SharesPanel";
import { makeT, tReloadDone, tReloadFailed, type Lang } from "../lib/i18n";
import { useWebSettings } from "../hooks/useWebSettings";
import { useMe } from "../hooks/useMe";
import { logout as apiLogout } from "../lib/authApi";
import { confirmLabel, useArmedConfirm } from "../hooks/useArmedConfirm";
import { toastBus } from "../lib/toastBus";
import { reloadModels } from "../lib/modelsApi";
import { Button } from "../components/ui/button";
import { vendorCatalogStore } from "../hooks/useVendorCatalog";
import { resetHomeDraftModel } from "../lib/vendors";

export type SettingsTab = "general" | "share" | "console" | "admin";

const ITEMS: { id: SettingsTab; labelKey: string; adminOnly: boolean; icon: React.ReactNode }[] = [
  { id: "general", labelKey: "setGeneral", adminOnly: false, icon: <SlidersHorizontal /> },
  // Every logged-in user manages the share links of chats they can see (the
  // server filters the list by project visibility).
  { id: "share", labelKey: "setShare", adminOnly: false, icon: <Share2 /> },
  // 控制台 = a bash shell as the daemon OS user (host RCE): admin/operator only,
  // same fail-closed gate as 管理员. Tenants never see the item and the console
  // API denies them server-side (`deny_non_admin`).
  { id: "console", labelKey: "setConsole", adminOnly: true, icon: <Terminal /> },
  { id: "admin", labelKey: "setAdmin", adminOnly: true, icon: <Users /> },
];

/** Visible nav items for the caller — fail-closed: admin-only panels are
 *  listed only once `/me` resolves is_admin (never flashed to a tenant). */
// eslint-disable-next-line react-refresh/only-export-components -- pure helper co-located for unit tests.
export function visibleSettingsItems(isAdmin: boolean): SettingsTab[] {
  return ITEMS.filter((it) => isAdmin || !it.adminOnly).map((it) => it.id);
}

/** Resolve the routed tab against the caller's visible items. Retired tabs
 *  (ops / access / status / hosts) and unknown values fall back to 通用. */
// eslint-disable-next-line react-refresh/only-export-components -- pure helper co-located for unit tests.
export function resolveSettingsTab(tab: string | undefined, isAdmin: boolean): SettingsTab {
  const visible = visibleSettingsItems(isAdmin);
  if (tab && (visible as string[]).includes(tab)) return tab as SettingsTab;
  return "general";
}

export default function SettingsView({
  tab: routeTab,
  onNav,
}: {
  tab?: string;
  onNav?: (tab: SettingsTab) => void;
}) {
  const { settings, update } = useWebSettings();
  const lang = settings.language;
  const t = makeT(lang);
  const { isAdmin } = useMe();
  const [localTab, setLocalTab] = useState<SettingsTab | null>(null);
  const active = resolveSettingsTab(routeTab ?? localTab ?? undefined, isAdmin);

  const items = useMemo(() => ITEMS.filter((it) => isAdmin || !it.adminOnly), [isAdmin]);
  const navRef = useRef<HTMLDivElement>(null);

  // On narrow screens the settings tabs scroll horizontally; keep the active
  // tab centred so a tab at the far right (管理员 / 控制台) is never stranded
  // half-clipped off-screen when the page opens.
  useEffect(() => {
    const nav = navRef.current;
    if (!nav || nav.scrollWidth <= nav.clientWidth) return;
    const item = nav.querySelector<HTMLElement>(".set-item.active");
    if (!item) return;
    const navRect = nav.getBoundingClientRect();
    const itemRect = item.getBoundingClientRect();
    const target =
      nav.scrollLeft +
      (itemRect.left - navRect.left) -
      (nav.clientWidth - itemRect.width) / 2;
    nav.scrollTo({ left: Math.max(0, target), behavior: "auto" });
  }, [active, items]);

  const pick = (id: SettingsTab) => {
    setLocalTab(id);
    onNav?.(id);
  };

  return (
    <section className="view active row" data-testid="settings-view">
      <div className="set-nav" data-testid="set-nav" ref={navRef}>
        <h2 className="text-balance">{t("settings")}</h2>
        {items.map((it) => (
          <button
            key={it.id}
            type="button"
            data-testid={`set-item-${it.id}`}
            className={`set-item ${active === it.id ? "active" : ""}`}
            onClick={() => pick(it.id)}
          >
            {it.icon}
            {t(it.labelKey)}
          </button>
        ))}
      </div>

      <div className={`set-detail${active === "console" ? " console-detail" : ""}`}>
        <div
          className={`set-detail-inner fade-in ${
            (active === "admin" && isAdmin) || active === "console" ? "wide" : ""
          } ${active === "console" ? "console" : ""}`}
          key={active}
        >
          {active === "admin" && isAdmin ? <AdminPanel lang={lang} /> : null}

          {active === "console" && isAdmin ? (
            <Suspense fallback={<div data-testid="console-loading" />}>
              <ConsolePanel lang={lang} />
            </Suspense>
          ) : null}

          {active === "general" ? (
            <GeneralPanel
              lang={lang}
              theme={settings.theme}
              onLang={(l) => update({ language: l })}
              onTheme={(th) => update({ theme: th })}
              isAdmin={isAdmin}
            />
          ) : null}

          {active === "share" ? <SharesPanel lang={lang} /> : null}

        </div>
      </div>
    </section>
  );
}

/** 管理员 · Admin — user management ONLY (「用户管理 · Users」). Rendered just
 *  for admins: the nav item is gated fail-closed, so a tenant never sees it. */
export function AdminPanel({ lang }: { lang: Lang }) {
  const t = makeT(lang);
  return (
    <div data-testid="settings-admin" className="flex flex-col gap-5">
      <header>
        <h1 className="text-balance">{t("setAdmin")}</h1>
      </header>
      <UserManagementSection lang={lang} />
    </div>
  );
}

export function GeneralPanel({
  lang,
  theme,
  onLang,
  onTheme,
  isAdmin = true,
}: {
  lang: Lang;
  theme: "light" | "dark";
  onLang: (l: Lang) => void;
  onTheme: (t: "light" | "dark") => void;
  isAdmin?: boolean;
}) {
  const t = makeT(lang);
  const logoutConfirm = useArmedConfirm();
  const [reloading, setReloading] = useState(false);
  const signOut = () => {
    void apiLogout().then(() => {
      if (typeof window !== "undefined") window.location.assign("/app/");
    });
  };
  const doReload = async () => {
    if (reloading) return;
    setReloading(true);
    try {
      const result = await reloadModels();
      // Drop the cached catalog so every composer re-fetches `GET /api/v1/models`
      // and picks up the newly configured models AND default model right away.
      vendorCatalogStore.refresh();
      // New sessions follow the config's default model again (drop any older
      // Home draft explicit model pin).
      resetHomeDraftModel();
      toastBus.handler?.info(tReloadDone(lang, result.models, result.default_model));
    } catch (err) {
      toastBus.handler?.error(
        tReloadFailed(lang, err instanceof Error ? err.message : String(err)),
      );
    } finally {
      setReloading(false);
    }
  };
  return (
    <div data-testid="settings-general" className="flex flex-col gap-5">
      <header>
        <h1 className="text-balance">{t("setGeneral")}</h1>
      </header>
      <div className="form">
        <div className="field">
          <label>{t("language")}</label>
          <div className="seg" data-testid="lang-seg">
            <button
              type="button"
              data-testid="lang-zh"
              className={lang === "zh" ? "active" : ""}
              onClick={() => onLang("zh")}
            >
              中文
            </button>
            <button
              type="button"
              data-testid="lang-en"
              className={lang === "en" ? "active" : ""}
              onClick={() => onLang("en")}
            >
              English
            </button>
          </div>
        </div>
        <div className="field">
          <label>{t("theme")}</label>
          <div className="seg" data-testid="theme-seg">
            <button
              type="button"
              data-testid="theme-light"
              className={theme === "light" ? "active" : ""}
              onClick={() => onTheme("light")}
            >
              {t("light")}
            </button>
            <button
              type="button"
              data-testid="theme-dark"
              className={theme === "dark" ? "active" : ""}
              onClick={() => onTheme("dark")}
            >
              {t("dark")}
            </button>
          </div>
        </div>
        {isAdmin ? (
          <div className="field" data-testid="reload-field">
            <label>{t("reloadTitle")}</label>
            <span className="hint text-pretty">{t("reloadHint")}</span>
            <div>
              <Button
                type="button"
                variant="outline"
                data-testid="reload-button"
                disabled={reloading}
                onClick={() => void doReload()}
              >
                <RefreshCw aria-hidden="true" />
                {reloading ? t("reloading") : t("reloadButton")}
              </Button>
            </div>
          </div>
        ) : null}
        <div className="field" data-testid="logout-field">
          <div>
            <Button
              type="button"
              variant={logoutConfirm.armed ? "destructive" : "outline"}
              data-testid="general-logout"
              aria-pressed={logoutConfirm.armed}
              onClick={() => logoutConfirm.press(signOut)}
            >
              {confirmLabel(logoutConfirm.armed, t("logout"), t("logoutConfirm"))}
            </Button>
          </div>
        </div>
      </div>
    </div>
  );
}
