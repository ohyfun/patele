// Admin-only user management table (rendered in 设置 → 管理员).
// Backend SoT: `crates/patele-web/src/routes/users.rs`; client `lib/usersApi.ts`.

import { useCallback, useEffect, useState } from "react";
import { Link2, Users } from "lucide-react";
import {
  createUser,
  deleteUser,
  resetUserPassword,
  listUsers,
  type TenantView,
} from "../lib/usersApi";
import { toastBus } from "../lib/toastBus";
import { makeT, type Lang } from "../lib/i18n";
import {
  Badge,
  Button,
  Skeleton,
  Card,
  Input,
  Label,
} from "../components/ui";

export function UserManagementSection({ lang = "zh" }: { lang?: Lang }) {
  const t = makeT(lang);
  const [users, setUsers] = useState<TenantView[] | null>(null);
  const [forbidden, setForbidden] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // Create form: username + handover password + role.
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [role, setRole] = useState<"member" | "admin">("member");
  const [creating, setCreating] = useState(false);
  // Reset: which row is open, and the new handover password typed for it.
  const [resetFor, setResetFor] = useState<string | null>(null);
  const [resetPassword, setResetPassword] = useState("");
  const [resetting, setResetting] = useState(false);
  const [confirmDelete, setConfirmDelete] = useState<string | null>(null);

  const load = useCallback(() => {
    listUsers()
      .then((list) => {
        setUsers(list);
        setForbidden(false);
        setError(null);
      })
      .catch((err) => {
        const msg = err instanceof Error ? err.message : String(err);
        if (msg === "UNAUTHENTICATED") return;
        if (msg === "FORBIDDEN") {
          setForbidden(true);
          setUsers([]);
          return;
        }
        setError(msg);
      });
  }, []);

  useEffect(() => {
    load();
  }, [load]);

  async function onCreate(e: React.FormEvent) {
    e.preventDefault();
    const name = username.trim();
    if (creating || name.length === 0 || password.length === 0) return;
    setCreating(true);
    try {
      await createUser(name, password, role);
      toastBus.handler?.info(t("adminCreated").replace("{name}", name));
      setUsername("");
      setPassword("");
      setRole("member");
      load();
    } catch (err) {
      if (err instanceof Error && err.message === "UNAUTHENTICATED") return;
      toastBus.handler?.error(err instanceof Error ? err.message : t("adminCreateFailed"));
    } finally {
      setCreating(false);
    }
  }

  function onDelete(id: string) {
    deleteUser(id)
      .then(() => {
        setConfirmDelete(null);
        load();
      })
      .catch((err) => {
        if (err instanceof Error && err.message === "UNAUTHENTICATED") return;
        toastBus.handler?.error(err instanceof Error ? err.message : t("adminDeleteFailed"));
      });
  }

  async function onReset(id: string) {
    if (resetting || resetPassword.length === 0) return;
    setResetting(true);
    try {
      await resetUserPassword(id, resetPassword);
      toastBus.handler?.info(t("adminResetDone"));
      setResetFor(null);
      setResetPassword("");
      load();
    } catch (err) {
      if (err instanceof Error && err.message === "UNAUTHENTICATED") return;
      toastBus.handler?.error(err instanceof Error ? err.message : t("adminResetFailed"));
    } finally {
      setResetting(false);
    }
  }

  return (
    <section data-testid="settings-users" className="flex flex-col gap-4">
      <div className="flex flex-col gap-1">
        <div className="flex items-center gap-2">
          <Users className="size-4 text-text-secondary" />
          <h2 className="text-sm font-semibold text-text-primary text-balance">{t("adminUsersTitle")}</h2>
          <Badge variant="idle">{t("adminBadge")}</Badge>
        </div>
        <p className="text-[11px] text-text-muted text-pretty">{t("adminUsersDesc")}</p>
      </div>

      {forbidden ? (
        <p
          data-testid="settings-users-forbidden"
          className="text-[11px] font-mono text-text-dim leading-relaxed"
        >
          {t("adminForbidden")}
        </p>
      ) : (
        <div className="flex flex-col gap-3">
          <Card className="p-0">
            <div className="users-table-wrap">
            <table className="w-full border-collapse text-[12px]">
              <thead>
                <tr className="border-b border-surface-700">
                  <th className="px-3 py-2 text-left text-[10px] font-semibold uppercase text-text-dim">
                    {t("adminColUser")}
                  </th>
                  <th className="px-3 py-2 text-left text-[10px] font-semibold uppercase text-text-dim">
                    {t("adminColRole")}
                  </th>
                  <th className="px-3 py-2 text-left text-[10px] font-semibold uppercase text-text-dim">
                    {t("adminColCreated")}
                  </th>
                  <th className="px-3 py-2 text-right text-[10px] font-semibold uppercase text-text-dim">
                    {t("adminColActions")}
                  </th>
                </tr>
              </thead>
              <tbody>
                {error ? (
                  <tr data-testid="settings-users-error">
                    <td colSpan={4} className="px-3 py-3 text-[11px] font-mono text-status-error">
                      <span className="inline-flex flex-wrap items-center gap-2">
                        {t("adminLoadFailed")}: {error}
                        <Button variant="ghost" size="sm" onClick={load}>
                          {t("retry")}
                        </Button>
                      </span>
                    </td>
                  </tr>
                ) : users === null ? (
                  <tr data-testid="settings-users-loading">
                    <td colSpan={4} className="px-3 py-3">
                      <Skeleton className="h-5 w-full max-w-xs" />
                    </td>
                  </tr>
                ) : users.length === 0 ? (
                  <tr>
                    <td colSpan={4} className="px-3 py-3 text-[11px] font-mono text-text-dim">
                      {t("adminEmpty")}
                    </td>
                  </tr>
                ) : (
                  users.map((u) => (
                    <tr
                      key={u.id}
                      className="border-b border-surface-800 last:border-b-0 hover:bg-surface-800/40"
                    >
                      <td className="px-3 py-2.5">
                        <div className="flex items-center gap-2 whitespace-nowrap">
                          <span className="font-medium text-text-primary">{u.username}</span>
                          {u.must_change_password ? <Badge variant="idle">{t("adminMustChange")}</Badge> : null}
                        </div>
                      </td>
                      <td className="px-3 py-2.5">
                        <Badge variant={u.role === "admin" ? "accent" : "idle"}>
                          {u.role === "admin" ? t("adminRoleAdmin") : t("adminRoleMember")}
                        </Badge>
                      </td>
                      <td className="px-3 py-2.5 font-mono text-[11px] text-text-dim">
                        {u.created_at ? u.created_at.slice(0, 10) : "—"}
                      </td>
                      <td className="px-3 py-2.5 text-right">
                        {confirmDelete === u.id ? (
                          <span className="inline-flex items-center gap-1.5">
                            <span className="text-[11px] font-mono text-status-error">{t("adminDeletePrompt")}</span>
                            <Button variant="destructive" size="sm" onClick={() => onDelete(u.id)}>
                              {t("adminConfirm")}
                            </Button>
                            <Button variant="ghost" size="sm" onClick={() => setConfirmDelete(null)}>
                              {t("cancel")}
                            </Button>
                          </span>
                        ) : resetFor === u.id ? (
                          <span className="inline-flex items-center gap-1.5">
                            <Input
                              type="password"
                              data-testid={`settings-user-reset-input-${u.id}`}
                              value={resetPassword}
                              placeholder={t("adminNewPassword")}
                              autoComplete="new-password"
                              onChange={(e) => setResetPassword(e.target.value)}
                              disabled={resetting}
                              className="w-40 font-mono"
                            />
                            <Button
                              size="sm"
                              data-testid={`settings-user-reset-go-${u.id}`}
                              disabled={resetting || resetPassword.length === 0}
                              onClick={() => void onReset(u.id)}
                            >
                              {t("adminConfirmReset")}
                            </Button>
                            <Button
                              variant="ghost"
                              size="sm"
                              onClick={() => {
                                setResetFor(null);
                                setResetPassword("");
                              }}
                            >
                              {t("cancel")}
                            </Button>
                          </span>
                        ) : (
                          <span className="inline-flex items-center gap-1.5">
                            <Button
                              variant="ghost"
                              size="sm"
                              data-testid={`settings-user-reset-${u.id}`}
                              onClick={() => {
                                setResetFor(u.id);
                                setResetPassword("");
                                setConfirmDelete(null);
                              }}
                            >
                              {t("adminResetPassword")}
                            </Button>
                            <Button
                              variant="ghost"
                              size="sm"
                              data-testid={`settings-user-delete-${u.id}`}
                              onClick={() => setConfirmDelete(u.id)}
                            >
                              {t("adminDelete")}
                            </Button>
                          </span>
                        )}
                      </td>
                    </tr>
                  ))
                )}
              </tbody>
            </table>
            </div>

            <div className="border-t border-surface-800 px-3 py-2.5">
              <form onSubmit={onCreate} className="users-create-form flex flex-wrap items-end gap-2">
                <div className="flex flex-1 flex-col gap-1.5 min-w-40">
                  <Label htmlFor="settings-user-username">{t("adminUsername")}</Label>
                  <Input
                    id="settings-user-username"
                    type="text"
                    autoComplete="off"
                    value={username}
                    onChange={(e) => setUsername(e.target.value)}
                    disabled={creating}
                    spellCheck={false}
                    placeholder="alice"
                    pattern="[A-Za-z][A-Za-z0-9]*"
                    title={t("adminUsernameHint")}
                    className="font-mono"
                  />
                </div>
                <div className="flex flex-1 flex-col gap-1.5 min-w-40">
                  <Label htmlFor="settings-user-password">{t("adminPassword")}</Label>
                  <Input
                    id="settings-user-password"
                    type="password"
                    autoComplete="new-password"
                    value={password}
                    onChange={(e) => setPassword(e.target.value)}
                    disabled={creating}
                    placeholder={t("adminPasswordPlaceholder")}
                    className="font-mono"
                  />
                </div>
                <div className="flex flex-col gap-1.5">
                  <Label htmlFor="settings-user-role">{t("adminRole")}</Label>
                  <select
                    id="settings-user-role"
                    data-testid="settings-user-role"
                    value={role}
                    disabled={creating}
                    onChange={(e) => setRole(e.target.value === "admin" ? "admin" : "member")}
                    className="h-9 rounded-md border border-surface-700 bg-surface-900 px-2 text-[12px] text-text-primary"
                  >
                    <option value="member">{t("adminRoleMember")}</option>
                    <option value="admin">{t("adminRoleAdmin")}</option>
                  </select>
                </div>
                <Button
                  type="submit"
                  size="default"
                  data-testid="settings-user-create"
                  disabled={creating || username.trim().length === 0 || password.length === 0}
                >
                  {creating ? "…" : t("adminAddUser")}
                </Button>
              </form>
            </div>
          </Card>

          <p className="flex items-start gap-1.5 text-[10px] font-mono text-text-dim leading-relaxed text-pretty">
            <Link2 className="size-3.5 shrink-0 translate-y-0.5" />
            <span>{t("adminFootnote")}</span>
          </p>
        </div>
      )}
    </section>
  );
}
