// Settings → 分享: a central management table for every published share link
// (the same registry the per-chat share dialog writes). Each row can edit its
// link id (server enforces uniqueness → 409 with the reason, shown inline) or
// revoke the share entirely. Server-side ACL limits the list to shares whose
// session/project the caller can see.

import { useCallback, useEffect, useState } from "react";
import { useNavigate } from "react-router-dom";
import { Copy, ExternalLink, Share2 } from "lucide-react";
import { Input } from "../components/ui/input";
import { Button } from "../components/ui/button";
import { EmptyState } from "../components/ui/empty-state";
import { SkeletonRows } from "../components/ui/skeleton";
import {
  deleteSessionShare,
  listShares,
  setSessionShare,
  type ShareListEntry,
} from "../lib/sessionsApi";
import { copyText } from "../lib/clipboard";
import { toastBus } from "../lib/toastBus";
import { makeT, type Lang } from "../lib/i18n";

export default function SharesPanel({ lang }: { lang: Lang }) {
  const t = makeT(lang);
  const navigate = useNavigate();
  const [shares, setShares] = useState<ShareListEntry[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<{ sid: string; value: string } | null>(null);
  const [rowError, setRowError] = useState<{ sid: string; message: string } | null>(null);
  const [busySid, setBusySid] = useState<string | null>(null);
  const [armedSid, setArmedSid] = useState<string | null>(null);
  const [copiedSid, setCopiedSid] = useState<string | null>(null);

  const load = useCallback(() => {
    listShares()
      .then((res) => {
        setShares(res.shares);
        setError(null);
      })
      .catch((err: unknown) => {
        const message = err instanceof Error ? err.message : String(err);
        if (message === "UNAUTHENTICATED") return;
        setError(message);
        setShares([]);
      });
  }, []);

  useEffect(() => {
    load();
  }, [load]);

  // Disarm a pending revoke confirmation after a few seconds.
  useEffect(() => {
    if (armedSid === null) return;
    const timer = setTimeout(() => setArmedSid(null), 4000);
    return () => clearTimeout(timer);
  }, [armedSid]);

  const origin =
    typeof window !== "undefined" && window.location ? window.location.origin : "";

  const copyLink = (share: ShareListEntry) => {
    void copyText(`${origin}${share.path}`).then((ok) => {
      if (ok) {
        setCopiedSid(share.sid);
        setTimeout(() => setCopiedSid((cur) => (cur === share.sid ? null : cur)), 1500);
        toastBus.handler?.info(t("sharesLinkCopied"));
      } else {
        toastBus.handler?.error(t("copyFailed"));
      }
    });
  };

  const applyRename = (share: ShareListEntry) => {
    if (!editing || editing.sid !== share.sid || busySid) return;
    const next = editing.value.trim();
    if (!next) return;
    setBusySid(share.sid);
    setRowError(null);
    setSessionShare(share.sid, next)
      .then((res) => {
        if (!res.share_id) return;
        setShares((current) =>
          current
            ? current.map((row) =>
                row.sid === share.sid
                  ? { ...row, id: res.share_id as string, path: `/share/${res.share_id}` }
                  : row,
              )
            : current,
        );
        setEditing(null);
        toastBus.handler?.info(t("sharesLinkUpdated"));
      })
      .catch((err: unknown) => {
        const message = err instanceof Error ? err.message : String(err);
        setRowError({ sid: share.sid, message });
        toastBus.handler?.error(`${t("sharesLinkFailed")}: ${message}`);
      })
      .finally(() => setBusySid(null));
  };

  const revoke = (share: ShareListEntry) => {
    if (busySid) return;
    if (armedSid !== share.sid) {
      setArmedSid(share.sid);
      return;
    }
    setArmedSid(null);
    setBusySid(share.sid);
    setRowError(null);
    deleteSessionShare(share.sid)
      .then(() => {
        setShares((current) =>
          current ? current.filter((row) => row.sid !== share.sid) : current,
        );
        toastBus.handler?.info(t("sharesRevoked"));
      })
      .catch((err: unknown) => {
        const message = err instanceof Error ? err.message : String(err);
        toastBus.handler?.error(`${t("sharesRevokeFailed")}: ${message}`);
      })
      .finally(() => setBusySid(null));
  };

  return (
    <div data-testid="settings-shares" className="flex flex-col gap-5">
      <header>
        <h1 className="text-balance">{t("setShare")}</h1>
      </header>
      <p className="m-0 text-xs leading-relaxed text-text-secondary text-pretty">
        {t("sharesHint")}
      </p>
      {error ? (
        <div
          role="alert"
          data-testid="shares-error"
          className="flex items-center gap-3 text-xs text-status-error"
        >
          <span>{t("sharesLoadFailed")}: {error}</span>
          <button type="button" className="btn ghost mini" onClick={load}>
            {t("retry")}
          </button>
        </div>
      ) : null}
      {shares === null ? (
        <div data-testid="shares-loading">
          <SkeletonRows rows={3} rowClassName="h-12 w-full" />
        </div>
      ) : shares.length === 0 && !error ? (
        <EmptyState
          icon={Share2}
          title={t("sharesEmpty")}
          description={t("sharesEmptyHint")}
          data-testid="shares-empty"
          action={
            <Button variant="outline" size="sm" onClick={() => navigate("/")}>
              {t("sharesEmptyAction")}
            </Button>
          }
        />
      ) : shares.length > 0 ? (
        <div className="users-table-wrap shares-wrap">
          <table className="shares-table w-full border-collapse text-[12px]" data-testid="shares-table">
            <thead>
              <tr className="border-b border-surface-700">
                <th className="px-3 py-2 text-left text-[10px] font-semibold uppercase text-text-dim">
                  {t("sharesColSession")}
                </th>
                <th className="px-3 py-2 text-left text-[10px] font-semibold uppercase text-text-dim">
                  {t("sharesColLink")}
                </th>
                <th className="px-3 py-2 text-left text-[10px] font-semibold uppercase text-text-dim">
                  {t("sharesColCreated")}
                </th>
                <th className="px-3 py-2 text-right text-[10px] font-semibold uppercase text-text-dim">
                  {t("sharesColActions")}
                </th>
              </tr>
            </thead>
            <tbody>
              {shares.map((share) => {
                const isEditing = editing?.sid === share.sid;
                const busy = busySid === share.sid;
                const err = rowError?.sid === share.sid ? rowError.message : null;
                return (
                  <tr
                    key={`${share.sid}-${share.id}`}
                    data-testid={`share-row-${share.sid}`}
                    className="share-row border-b border-surface-800 align-top last:border-b-0"
                  >
                    <td className="share-cell share-cell-session px-3 py-2.5" data-label={t("sharesColSession")}>
                      <div className="flex flex-col gap-0.5">
                        <span className="font-medium text-text-primary">
                          {share.title || t("untitled")}
                        </span>
                        <span className="text-[10.5px] font-mono text-text-dim">
                          {share.project ?? t("sharesNoProject")} · {share.sid}
                        </span>
                      </div>
                    </td>
                    <td className="share-cell share-cell-link px-3 py-2.5" data-label={t("sharesColLink")}>
                      {isEditing ? (
                        <div className="share-edit flex flex-col gap-1.5">
                          <div className="share-edit-row flex flex-wrap items-center gap-1.5">
                            <Input
                              className="share-edit-input w-40 font-mono text-xs"
                              data-testid={`share-edit-input-${share.sid}`}
                              value={editing.value}
                              spellCheck={false}
                              autoComplete="off"
                              maxLength={32}
                              onChange={(e) =>
                                setEditing({ sid: share.sid, value: e.target.value })
                              }
                            />
                            <button
                              type="button"
                              className="btn mini primary"
                              data-testid={`share-edit-save-${share.sid}`}
                              disabled={busy || editing.value.trim() === ""}
                              onClick={() => applyRename(share)}
                            >
                              {t("sharesApply")}
                            </button>
                            <button
                              type="button"
                              className="btn ghost mini"
                              onClick={() => {
                                setEditing(null);
                                setRowError(null);
                              }}
                            >
                              {t("sharesCancel")}
                            </button>
                          </div>
                          {err ? (
                            <span
                              className="text-[11px] text-status-error"
                              role="alert"
                              data-testid={`share-edit-error-${share.sid}`}
                            >
                              {err}
                            </span>
                          ) : null}
                        </div>
                      ) : (
                        <div className="flex flex-col gap-0.5">
                          <a
                            className="font-mono text-xs text-text-primary underline underline-offset-2"
                            href={share.path}
                            target="_blank"
                            rel="noreferrer"
                            title={t("sharesOpenLink")}
                          >
                            /share/{share.id}
                          </a>
                          <button
                            type="button"
                            className="share-copy inline-flex w-fit items-center gap-1 bg-transparent p-0 text-[11px] text-text-dim hover:text-text-primary"
                            data-testid={`share-copy-${share.sid}`}
                            onClick={() => copyLink(share)}
                          >
                            {copiedSid === share.sid ? (
                              t("sharesLinkCopied")
                            ) : (
                              <>
                                <Copy className="size-3" />
                                {t("sharesCopyLink")}
                              </>
                            )}
                          </button>
                        </div>
                      )}
                    </td>
                    <td
                      className="share-cell share-cell-created whitespace-nowrap px-3 py-2.5 font-mono text-[11px] text-text-dim"
                      data-label={t("sharesColCreated")}
                    >
                      {share.created_at ? share.created_at.slice(0, 16).replace("T", " ") : "—"}
                    </td>
                    <td className="share-cell share-cell-actions px-3 py-2.5" data-label={t("sharesColActions")}>
                      <div className="share-actions flex flex-wrap items-center justify-end gap-1.5">
                        {!isEditing ? (
                          <button
                            type="button"
                            className="btn ghost mini"
                            data-testid={`share-rename-${share.sid}`}
                            disabled={busy}
                            onClick={() => {
                              setEditing({ sid: share.sid, value: share.id });
                              setRowError(null);
                            }}
                          >
                            {t("sharesRename")}
                          </button>
                        ) : null}
                        <button
                          type="button"
                          className={`btn mini ${armedSid === share.sid ? "danger" : "ghost"}`}
                          data-testid={`share-revoke-${share.sid}`}
                          disabled={busy}
                          aria-pressed={armedSid === share.sid}
                          onClick={() => revoke(share)}
                        >
                          {armedSid === share.sid ? t("sharesRevokeConfirm") : t("sharesRevoke")}
                        </button>
                        <a
                          className="icon-btn sm"
                          href={share.path}
                          target="_blank"
                          rel="noreferrer"
                          title={t("sharesOpenLink")}
                          aria-label={t("sharesOpenLink")}
                        >
                          <ExternalLink className="size-3.5" />
                        </a>
                      </div>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      ) : null}
    </div>
  );
}
