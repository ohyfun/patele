// The per-chat settings dialog — the ONE place a chat's title, public share and
// deletion live. Opened from the conversation header's gear button
// (`data-testid="conv-settings"`).
//
// Share: a chat can be published as `/share/<id>` (public, read-only, article
// body only). The dialog reads the current state on open (`GET
// /sessions/{sid}/share`), can create a link, copy it, set a custom id, or
// revoke it. Delete is a two-step in-app confirm (`useArmedConfirm`): first
// press arms, second press deletes; the shell owns the API call + toast and
// resolves `true` when the chat is gone, which closes the dialog.

import { useEffect, useState, type FormEvent } from "react";
import { Dialog } from "./ui";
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

  return (
    <Dialog
      open={open}
      onClose={onClose}
      title={`${t("chatSettings")} · ${sid}`}
      className="max-w-lg"
    >
      <div className="chat-settings" data-testid="chat-settings-dialog">
        <section className="chat-settings-sec" data-testid="chat-settings-title">
          <h3>{t("chatSettingsEditTitle")}</h3>
          <form className="chat-settings-row" onSubmit={(e) => void saveTitle(e)}>
            <label htmlFor={`chat-title-input-${sid}`} className="sr-only">
              {t("chatSettingsEditTitle")}
            </label>
            <input
              id={`chat-title-input-${sid}`}
              data-testid="chat-title-input"
              className="chat-settings-input"
              value={titleDraft}
              onChange={(e) => setTitleDraft(e.target.value)}
              placeholder={t("chatSettingsTitlePlaceholder")}
              disabled={!onRename}
              autoComplete="off"
            />
            <button
              type="submit"
              className="btn ghost mini"
              data-testid="chat-title-save"
              disabled={
                !onRename ||
                savingTitle ||
                titleDraft.trim() === "" ||
                titleDraft.trim() === title
              }
            >
              {savingTitle ? t("saving") : t("save")}
            </button>
          </form>
        </section>

        <section className="chat-settings-sec" data-testid="share-section">
          <h3>{t("shareSection")}</h3>
          <p className="chat-settings-hint">{t("shareHint")}</p>
          {shareError ? (
            <div className="chat-settings-error" role="alert" data-testid="share-error">
              {shareError}
            </div>
          ) : null}
          {share === null ? (
            <div className="chat-settings-hint" data-testid="share-loading">
              {shareError ? t("shareLoadFailed") : t("shareLoading")}
            </div>
          ) : share.shared && share.share_id ? (
            <>
              <div className="share-link-row">
                <input
                  className="chat-settings-input share-url"
                  data-testid="share-url"
                  readOnly
                  value={shareUrl}
                  aria-label={t("shareCopy")}
                  onFocus={(e) => e.currentTarget.select()}
                />
                <button
                  type="button"
                  className="btn ghost mini"
                  data-testid="share-copy"
                  onClick={() => void copyShareLink()}
                >
                  {t("shareCopy")}
                </button>
                <button
                  type="button"
                  className="btn ghost mini"
                  data-testid="share-stop"
                  disabled={shareBusy}
                  onClick={() => void stopSharing()}
                >
                  {t("shareStop")}
                </button>
              </div>
              <form className="share-custom" onSubmit={applyCustomId}>
                <label htmlFor={`share-custom-${sid}`}>{t("shareCustomLabel")}</label>
                <div className="share-link-row">
                  <input
                    id={`share-custom-${sid}`}
                    data-testid="share-custom-input"
                    className="chat-settings-input share-custom-input"
                    value={customId}
                    onChange={(e) => setCustomId(e.target.value)}
                    placeholder={t("shareCustomPlaceholder")}
                    spellCheck={false}
                    autoComplete="off"
                    maxLength={32}
                  />
                  <button
                    type="submit"
                    className="btn ghost mini"
                    data-testid="share-custom-apply"
                    disabled={
                      shareBusy ||
                      customId.trim() === "" ||
                      customId.trim().toLowerCase() === share.share_id
                    }
                  >
                    {t("shareCustomApply")}
                  </button>
                </div>
                <p className="chat-settings-hint">{t("shareCustomHint")}</p>
              </form>
            </>
          ) : (
            <button
              type="button"
              className="btn primary mini"
              data-testid="share-create"
              disabled={shareBusy}
              onClick={() =>
                void runShareAction(() => setSessionShare(sid), "shareEnabled")
              }
            >
              {shareBusy ? t("saving") : t("shareCreate")}
            </button>
          )}
        </section>

        <section
          className="chat-settings-sec chat-settings-danger"
          data-testid="chat-settings-delete"
        >
          <h3>{t("deleteSection")}</h3>
          <p className="chat-settings-hint">{t("deleteChatHint")}</p>
          {onDelete ? (
            <button
              type="button"
              className="btn danger mini"
              data-testid="chat-delete-btn"
              aria-pressed={del.armed}
              disabled={deleting}
              onClick={() => del.press(deleteOnce)}
            >
              {deleting
                ? t("deleteChatBusy")
                : confirmLabel(del.armed, t("deleteChat"), t("deleteChatConfirm"))}
            </button>
          ) : null}
        </section>
      </div>
    </Dialog>
  );
}
