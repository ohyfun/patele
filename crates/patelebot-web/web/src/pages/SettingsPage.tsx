// Admin-only user management table (rendered in 设置 → 管理员).
// Backend SoT: `crates/patelebot-web/src/routes/users.rs`; client `lib/usersApi.ts`.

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
import {
  Badge,
  Button,
  Card,
  Input,
  Label,
} from "../components/ui";

export function UserManagementSection() {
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
      toastBus.handler?.info(
        `已创建 ${name} —— 首次登录会被要求改密码 / Created ${name}; a password change is required at first login.`,
      );
      setUsername("");
      setPassword("");
      setRole("member");
      load();
    } catch (err) {
      if (err instanceof Error && err.message === "UNAUTHENTICATED") return;
      toastBus.handler?.error(err instanceof Error ? err.message : "create failed");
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
        toastBus.handler?.error(err instanceof Error ? err.message : "delete failed");
      });
  }

  async function onReset(id: string) {
    if (resetting || resetPassword.length === 0) return;
    setResetting(true);
    try {
      await resetUserPassword(id, resetPassword);
      toastBus.handler?.info(
        "密码已重置 —— 该用户下次登录必须修改 / Reset; the user must change it at next login.",
      );
      setResetFor(null);
      setResetPassword("");
      load();
    } catch (err) {
      if (err instanceof Error && err.message === "UNAUTHENTICATED") return;
      toastBus.handler?.error(err instanceof Error ? err.message : "reset failed");
    } finally {
      setResetting(false);
    }
  }

  return (
    <section data-testid="settings-users" className="flex flex-col gap-4">
      <div className="flex flex-col gap-1">
        <div className="flex items-center gap-2">
          <Users className="size-4 text-text-secondary" />
          <h2 className="text-sm font-semibold text-text-primary">用户管理 · Users</h2>
          <Badge variant="idle">管理员</Badge>
        </div>
        <p className="text-[11px] text-text-muted">
          每个账号用自己的用户名 + 密码登录;首次登录(或管理员重置后)必须先改密码。
          admin 能管理用户与全部项目,member 只看自己创建的项目与会话。
        </p>
      </div>

      {forbidden ? (
        <p
          data-testid="settings-users-forbidden"
          className="text-[11px] font-mono text-text-dim leading-relaxed"
        >
          仅 <b className="text-text-primary">管理员</b> 可管理用户;你当前是普通用户。
        </p>
      ) : (
        <div className="flex flex-col gap-3">
          <Card className="p-0">
            <table className="w-full border-collapse text-[12px]">
              <thead>
                <tr className="border-b border-surface-700">
                  <th className="px-3 py-2 text-left text-[10px] font-semibold uppercase tracking-wider text-text-dim">
                    用户
                  </th>
                  <th className="px-3 py-2 text-left text-[10px] font-semibold uppercase tracking-wider text-text-dim">
                    角色
                  </th>
                  <th className="px-3 py-2 text-left text-[10px] font-semibold uppercase tracking-wider text-text-dim">
                    创建
                  </th>
                  <th className="px-3 py-2 text-right text-[10px] font-semibold uppercase tracking-wider text-text-dim">
                    操作
                  </th>
                </tr>
              </thead>
              <tbody>
                {error ? (
                  <tr>
                    <td colSpan={4} className="px-3 py-3 text-[11px] font-mono text-status-error">
                      加载失败: {error}
                    </td>
                  </tr>
                ) : users === null ? (
                  <tr>
                    <td colSpan={4} className="px-3 py-3 text-[11px] font-mono text-text-dim">
                      loading…
                    </td>
                  </tr>
                ) : users.length === 0 ? (
                  <tr>
                    <td colSpan={4} className="px-3 py-3 text-[11px] font-mono text-text-dim">
                      还没有用户。添加一个吧。
                    </td>
                  </tr>
                ) : (
                  users.map((u) => (
                    <tr
                      key={u.id}
                      className="border-b border-surface-800 last:border-b-0 hover:bg-surface-800/40"
                    >
                      <td className="px-3 py-2.5">
                        <div className="flex flex-col">
                          <span className="font-medium text-text-primary">{u.username}</span>
                          <span className="font-mono text-[10px] text-text-dim">
                            {u.linked_chat ? `IM: ${u.linked_chat}` : "未绑定 IM"}
                            {u.must_change_password ? " · 待改密" : ""}
                          </span>
                        </div>
                      </td>
                      <td className="px-3 py-2.5">
                        <Badge variant={u.role === "admin" ? "accent" : "idle"}>
                          {u.role}
                        </Badge>
                      </td>
                      <td className="px-3 py-2.5 font-mono text-[11px] text-text-dim">
                        {u.created_at ? u.created_at.slice(0, 10) : "—"}
                      </td>
                      <td className="px-3 py-2.5 text-right">
                        {confirmDelete === u.id ? (
                          <span className="inline-flex items-center gap-1.5">
                            <span className="text-[11px] font-mono text-status-error">删除?</span>
                            <Button variant="destructive" size="sm" onClick={() => onDelete(u.id)}>
                              确认
                            </Button>
                            <Button variant="ghost" size="sm" onClick={() => setConfirmDelete(null)}>
                              取消
                            </Button>
                          </span>
                        ) : resetFor === u.id ? (
                          <span className="inline-flex items-center gap-1.5">
                            <Input
                              type="password"
                              data-testid={`settings-user-reset-input-${u.id}`}
                              value={resetPassword}
                              placeholder="新临时密码"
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
                              确认重置
                            </Button>
                            <Button
                              variant="ghost"
                              size="sm"
                              onClick={() => {
                                setResetFor(null);
                                setResetPassword("");
                              }}
                            >
                              取消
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
                              重置密码
                            </Button>
                            <Button
                              variant="ghost"
                              size="sm"
                              data-testid={`settings-user-delete-${u.id}`}
                              onClick={() => setConfirmDelete(u.id)}
                            >
                              删除
                            </Button>
                          </span>
                        )}
                      </td>
                    </tr>
                  ))
                )}
              </tbody>
            </table>

            <div className="border-t border-surface-800 px-3 py-2.5">
              <form onSubmit={onCreate} className="flex flex-wrap items-end gap-2">
                <div className="flex flex-1 flex-col gap-1.5 min-w-40">
                  <Label htmlFor="settings-user-username">用户名 / Username</Label>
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
                    title="字母开头，只能包含字母和数字，不能为 default / Letters and digits only, starting with a letter; not `default`"
                    className="font-mono"
                  />
                </div>
                <div className="flex flex-1 flex-col gap-1.5 min-w-40">
                  <Label htmlFor="settings-user-password">初始密码 / Password</Label>
                  <Input
                    id="settings-user-password"
                    type="password"
                    autoComplete="new-password"
                    value={password}
                    onChange={(e) => setPassword(e.target.value)}
                    disabled={creating}
                    placeholder="≥ 8 位"
                    className="font-mono"
                  />
                </div>
                <div className="flex flex-col gap-1.5">
                  <Label htmlFor="settings-user-role">角色 / Role</Label>
                  <select
                    id="settings-user-role"
                    data-testid="settings-user-role"
                    value={role}
                    disabled={creating}
                    onChange={(e) => setRole(e.target.value === "admin" ? "admin" : "member")}
                    className="h-9 rounded-md border border-surface-700 bg-surface-900 px-2 text-[12px] text-text-primary"
                  >
                    <option value="member">member</option>
                    <option value="admin">admin</option>
                  </select>
                </div>
                <Button
                  type="submit"
                  size="default"
                  data-testid="settings-user-create"
                  disabled={creating || username.trim().length === 0 || password.length === 0}
                >
                  {creating ? "…" : "添加用户"}
                </Button>
              </form>
            </div>
          </Card>

          <p className="flex items-start gap-1.5 text-[10px] font-mono text-text-dim leading-relaxed">
            <Link2 className="size-3.5 shrink-0 translate-y-0.5" />
            <span>
              用户名只能包含字母和数字、必须以字母开头，且不能为 default；新用户会自动创建个人默认工作区 default。
              初始密码只用于交接:对方首次登录后必须先改密码(管理员重置同理,并且会立刻踢掉该账号所有登录)。
              脚本/CLI 用各自账号的 <span className="text-text-secondary">API 令牌</span>(设置 →
              账号里生成),不共享密码。
            </span>
          </p>
        </div>
      )}
    </section>
  );
}
