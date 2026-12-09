// What this device's certification standing means right now — on the overview.
//
// The top bar names the standing in two words; this says what happens next:
// while pending, that the review runs about a week and samples the seller's
// trades; once decided, the outcome (and, if refused, the reviewer's note).
// A decided notice can be dismissed — per application, so a later decision on
// a new application shows again. A pending one cannot: it is the explanation
// for why nothing seems to happen for a week.
//
// The help link goes to the public page about the process. That page says how
// long, what roughly is looked at and what to keep doing — never the rules
// themselves, which are not published.

import { useState } from "react";
import { useTranslation } from "react-i18next";
import { IconAlert, IconCheck, IconHelp, IconInfo, IconX } from "../icons";
import { useThisCertification } from "../lib/certification";
import { sitePage } from "../links";
import { openExternal } from "../shell";

const DISMISS_KEY = "asale.certNotice.dismissed";

const fmtDay = (iso: string | null | undefined) => {
  if (!iso) return "";
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleDateString();
};

export function CertificationNotice() {
  const { t, i18n } = useTranslation();
  const cert = useThisCertification();
  const [dismissed, setDismissed] = useState(() => {
    try { return localStorage.getItem(DISMISS_KEY) ?? ""; } catch { return ""; }
  });
  if (!cert) return null;

  const status = cert.status;
  const shown = status === "pending" || status === "approved" || status === "rejected" || status === "revoked";
  if (!shown) return null;
  const key = `${cert.id}:${status}`;
  if (status !== "pending" && dismissed === key) return null;

  const dismiss = () => {
    try { localStorage.setItem(DISMISS_KEY, key); } catch { /* private mode: dismiss for this session */ }
    setDismissed(key);
  };
  const help = (
    <button
      type="button"
      className="icon-btn sm callout-act"
      onClick={() => void openExternal(sitePage("docs/certification", i18n.language)).catch(() => {})}
      title={t("cert.notice.help")}
      aria-label={t("cert.notice.help")}
    >
      <IconHelp />
    </button>
  );

  const tone = status === "pending" || status === "approved" ? "info" : "danger";
  const icon = status === "approved" ? <IconCheck /> : status === "pending" ? <IconInfo /> : <IconAlert />;
  const body =
    status === "pending"
      ? t("cert.notice.pending", { date: fmtDay(cert.created_at) })
      : status === "approved"
        ? t("cert.notice.approved", { date: fmtDay(cert.reviewed_at) })
        : t(`cert.notice.${status}`, { date: fmtDay(cert.reviewed_at) });

  return (
    <div className={`callout ${tone} card-lead`}>
      {icon}
      <div className="callout-body">
        <strong>{t(`cert.notice.${status}Title`)}</strong>
        <span>{body}</span>
        {(status === "rejected" || status === "revoked") && cert.note && (
          <span className="muted">{t("cert.notice.note", { note: cert.note })}</span>
        )}
      </div>
      {help}
      {status !== "pending" && (
        <button type="button" className="callout-x" onClick={dismiss} title={t("cert.notice.dismiss")} aria-label={t("cert.notice.dismiss")}>
          <IconX />
        </button>
      )}
    </div>
  );
}
