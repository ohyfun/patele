// The per-chat settings dialog — the ONE place a chat's title, public share and
// deletion live. Opened from the conversation header's gear button
// (`data-testid="conv-settings"`).
//
// Visual language: the same primitives + tokens as the rest of the console
// (`Dialog` centered card, `Button`/`Input`/`Badge`, `surface-*` / `text-*` /
// `status-error` Tailwind tokens) so it reads as part of the app in light and
// dark themes alike.
//
// Share: a chat can be published as `/share/<id>` (public, read-only, article
// body only). The dialog reads the current state on open (`GET
// /sessions/{sid}/share`), can create a link, copy it, set a custom id, or
// revoke it. Delete is a two-step in-app confirm (`useArmedConfirm`): first
// press arms, second press deletes; the shell owns the API call + toast and
// resolves `true` when the chat is gone, which closes the dialog.

import { useEffect, useState, type FormEvent } from "react";
import {
  AlertCircle,
  Link2,
  Loader2,
  Pencil,
  Share2,
  Trash2,
  Unlink,
} from "lucide-react";
import { Badge, Button, Dialog, Input, Label } from "./ui";
import { copyText } from "../lib/clipboard";
import { makeT, type Lang } from "../lib/i18n";
import {
  deleteSessionShare,
  getSessionShare,
  setSessionShare,
  type SessionShare,
} from "../lib/sessionsApi";
import { toastBus } from "../lib/toastBus";
import { confirmLabel, useArmedConfirm } from "../hooks/useArmedConfirm";

export interface ChatSettingsDialogProps {
  open: boolean;
  onClose: () => void;
  sid: string;
  title: string;
  lang?: Lang;
  /** Rename the chat (the shell owns the request + toast). Omitted ⇒ the
   *  title field is read-only. */
  onRename?: (sid: string, title: string) => void | Promise<void>;
  /** Delete the chat (records + context + session record). Resolves `true`
   *  when it is gone; the dialog then closes. Omitted ⇒ no delete button. */
  onDelete?: (sid: string) => Promise<boolean>;
}

function errorText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

/** Small uppercase section caption with an inline icon. */
function SectionLabel({
  icon,
  children,
  tone = "muted",
}: {
  icon: React.ReactNode;
  children: React.ReactNode;
  tone?: "muted" | "danger";
}) {
  return (
    <div
      className={`flex items-center gap-1.5 text-[11px] font-semibold uppercase tracking-wider ${
        tone === "danger" ? "text-status-error" : "text-text-secondary"
      }`}
    >
      {icon}
      <span>{children}</span>
    </div>
  );
}

export function ChatSettingsDialog({
  open,
  onClose,
  sid,
  title,
  lang = "zh",
  onRename,
  onDelete,
}: ChatSettingsDialogProps) {
  const t = makeT(lang);
  const [titleDraft, setTitleDraft] = useState(title);
  const [savingTitle, setSavingTitle] = useState(false);

  // `share === null` while the initial GET is in flight (SSR never runs the
  // effect, so the server render shows the loading line).
  const [share, setShare] = useState<SessionShare | null>(null);
  const [shareError, setShareError] = useState<string | null>(null);
  const [customId, setCustomId] = useState("");
  const [shareBusy, setShareBusy] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const del = useArmedConfirm();

  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    getSessionShare(sid)
      .then((res) => {
        if (cancelled) return;
        setShare(res);
        setCustomId(res.share_id ?? "");
        setShareError(null);
      })
      .catch((e) => {
        if (!cancelled) setShareError(errorText(e));
      });
    return () => {
      cancelled = true;
    };
  }, [open, sid]);

  const shareUrl =
    share?.path
      ? typeof window !== "undefined"
        ? `${window.location.origin}${share.path}`
        : share.path
      : "";

  const runShareAction = async (
    action: () => Promise<SessionShare>,
    okKey: string,
    after?: (res: SessionShare) => void,
  ) => {
    if (shareBusy) return;
    setShareBusy(true);
    setShareError(null);
    try {
      const res = await action();
      setShare(res);
      after?.(res);
      toastBus.handler?.info(t(okKey));
    } catch (e) {
      const msg = errorText(e);
      setShareError(msg);
      toastBus.handler?.error(`${t("shareActionFailed")}: ${msg}`);
    } finally {
      setShareBusy(false);
    }
  };

  const copyShareLink = async () => {
    if (!shareUrl) return;
    const ok = await copyText(shareUrl);
    if (ok) toastBus.handler?.info(t("shareCopied"));
    else toastBus.handler?.error(t("shareCopyFailed"));
  };

  const saveTitle = async (e: FormEvent) => {
    e.preventDefault();
    const next = titleDraft.trim();
    if (!onRename || !next || savingTitle) return;
    setSavingTitle(true);
    try {
      await onRename(sid, next);
    } finally {
      setSavingTitle(false);
    }
  };

  const deleteOnce = () => {
    if (!onDelete || deleting) return;
    setDeleting(true);
    void onDelete(sid).then((ok) => {
      setDeleting(false);
      if (ok) onClose();
    });
  };

  const stopSharing = () =>
    runShareAction(
      async () => {
        await deleteSessionShare(sid);
        return { sid, shared: false, share_id: null, path: null };
      },
      "shareDisabled",
    );

  const applyCustomId = (e: FormEvent) => {
    e.preventDefault();
    const next = customId.trim();
    if (!next || shareBusy) return;
    void runShareAction(
      () => setSessionShare(sid, next),
      "shareIdUpdated",
      (res) => setCustomId(res.share_id ?? ""),
    );
  };

  const titleDirty = titleDraft.trim() !== "" && titleDraft.trim() !== title;

  return (
    <Dialog
      open={open}
      onClose={onClose}
      title={t("chatSettings")}
      className="max-w-lg"
    >
      <div
        className="flex flex-col overflow-y-auto p-5 text-text-primary"
        data-testid="chat-settings-dialog"
      >
        {/* ── title ─────────────────────────────────────────────────────── */}
        <section className="flex flex-col gap-2.5" data-testid="chat-settings-title">
          <SectionLabel icon={<Pencil className="size-3" />}>
            {t("chatSettingsEditTitle")}
          </SectionLabel>
          <form className="flex items-center gap-2" onSubmit={(e) => void saveTitle(e)}>
            <Label htmlFor={`chat-title-input-${sid}`} className="sr-only">
              {t("chatSettingsEditTitle")}
            </Label>
            <Input
              id={`chat-title-input-${sid}`}
              data-testid="chat-title-input"
              value={titleDraft}
              onChange={(e) => setTitleDraft(e.target.value)}
              placeholder={t("chatSettingsTitlePlaceholder")}
              disabled={!onRename}
              autoComplete="off"
              className="min-w-0 flex-1 text-[13px] disabled:text-text-muted"
            />
            <Button
              type="submit"
              variant="outline"
              size="default"
              className="shrink-0"
              data-testid="chat-title-save"
              disabled={!onRename || savingTitle || !titleDirty}
            >
              {savingTitle ? t("saving") : t("save")}
            </Button>
          </form>
        </section>

        {/* ── share ─────────────────────────────────────────────────────── */}
        <section
          className="mt-5 flex flex-col gap-2.5 border-t border-surface-800 pt-4"
          data-testid="share-section"
        >
          <div className="flex items-center gap-2">
            <SectionLabel icon={<Share2 className="size-3" />}>
              {t("shareSection")}
            </SectionLabel>
            {share ? (
              <Badge
                variant={share.shared ? "running" : "outline"}
                className="ml-auto normal-case tracking-normal"
                data-testid="share-badge"
              >
                {share.shared ? t("shareShared") : t("shareNotShared")}
              </Badge>
            ) : null}
          </div>
          <p className="m-0 text-[11.5px] leading-relaxed text-text-muted">
            {t("shareHint")}
          </p>
          {shareError ? (
            <div
              className="flex items-start gap-1.5 rounded-md border border-status-error/30 bg-status-error/10 px-2.5 py-2 text-[11.5px] leading-relaxed text-status-error"
              role="alert"
              data-testid="share-error"
            >
              <AlertCircle className="mt-0.5 size-3.5 shrink-0" />
              <span className="break-words">{shareError}</span>
            </div>
          ) : null}

          {share === null ? (
            <div
              className="flex items-center gap-2 rounded-lg border border-surface-800 bg-surface-950/50 px-3 py-2.5 text-xs text-text-dim"
              data-testid="share-loading"
            >
              {shareError ? null : <Loader2 className="size-3.5 animate-spin" />}
              <span>{shareError ? t("shareLoadFailed") : t("shareLoading")}</span>
            </div>
          ) : share.shared && share.share_id ? (
            <>
              <div className="flex flex-wrap items-center gap-2 rounded-lg border border-surface-700 bg-surface-950/50 p-2.5">
                <Link2 className="size-3.5 shrink-0 text-text-dim" />
                <input
                  className="min-w-[140px] flex-1 bg-transparent font-mono text-[11.5px] text-text-primary outline-none"
                  data-testid="share-url"
                  readOnly
                  value={shareUrl}
                  aria-label={t("shareCopy")}
                  onFocus={(e) => e.currentTarget.select()}
                />
                <div className="flex shrink-0 items-center gap-1.5">
                  <Button
                    variant="outline"
                    size="sm"
                    data-testid="share-copy"
                    onClick={() => void copyShareLink()}
                  >
                    {t("shareCopy")}
                  </Button>
                  <Button
                    variant="outline"
                    size="sm"
                    data-testid="share-stop"
                    className="border-status-error/30 text-status-error hover:bg-status-error/10 hover:text-status-error"
                    disabled={shareBusy}
                    onClick={() => void stopSharing()}
                  >
                    <Unlink />
                    {t("shareStop")}
                  </Button>
                </div>
              </div>

              <form className="flex flex-col gap-1.5" onSubmit={applyCustomId}>
                <Label htmlFor={`share-custom-${sid}`} className="text-text-muted">
                  {t("shareCustomLabel")}
                </Label>
                <div className="flex items-center gap-2">
                  <Input
                    id={`share-custom-${sid}`}
                    data-testid="share-custom-input"
                    value={customId}
                    onChange={(e) => setCustomId(e.target.value)}
                    placeholder={t("shareCustomPlaceholder")}
                    spellCheck={false}
                    autoComplete="off"
                    maxLength={32}
                    className="w-48 font-mono text-xs"
                  />
                  <Button
                    type="submit"
                    variant="outline"
                    size="default"
                    data-testid="share-custom-apply"
                    disabled={
                      shareBusy ||
                      customId.trim() === "" ||
                      customId.trim().toLowerCase() === share.share_id
                    }
                  >
                    {t("shareCustomApply")}
                  </Button>
                </div>
                <p className="m-0 text-[10.5px] leading-relaxed text-text-dim">
                  {t("shareCustomHint")}
                </p>
              </form>
            </>
          ) : (
            <div className="flex items-center justify-between gap-3 rounded-lg border border-surface-700 bg-surface-950/50 px-3.5 py-3">
              <span className="text-xs text-text-secondary">{t("shareNotShared")}</span>
              <Button
                variant="default"
                size="sm"
                data-testid="share-create"
                disabled={shareBusy}
                onClick={() =>
                  void runShareAction(() => setSessionShare(sid), "shareEnabled")
                }
              >
                {shareBusy ? t("saving") : t("shareCreate")}
              </Button>
            </div>
          )}
        </section>

        {/* ── delete ────────────────────────────────────────────────────── */}
        <section
          className="mt-5 flex items-start justify-between gap-4 rounded-lg border border-status-error/35 bg-status-error/10 p-3.5"
          data-testid="chat-settings-delete"
        >
          <div className="flex min-w-0 flex-col gap-1.5">
            <SectionLabel tone="danger" icon={<Trash2 className="size-3" />}>
              {t("deleteChat")}
            </SectionLabel>
            <p className="m-0 text-[11px] leading-relaxed text-text-secondary">
              {t("deleteChatHint")}
            </p>
          </div>
          {onDelete ? (
            <Button
              variant="destructive"
              size="sm"
              className="shrink-0"
              data-testid="chat-delete-btn"
              aria-pressed={del.armed}
              disabled={deleting}
              onClick={() => del.press(deleteOnce)}
            >
              {deleting
                ? t("deleteChatBusy")
                : confirmLabel(del.armed, t("deleteChat"), t("deleteChatConfirm"))}
            </Button>
          ) : null}
        </section>
      </div>
    </Dialog>
  );
}
