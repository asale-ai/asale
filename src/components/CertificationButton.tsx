// Platform certification — in the top bar, so it is reachable from any page.
//
// It used to live only on the sell page, one pill per certifiable account. But
// certification belongs to the device, not to an account, and a seller who
// wants to know "where is my application" should not have to remember which
// page hides it. The pill here names the standing; the overview explains it.
//
// Only for a signed-in desktop session: the application is filed by this
// machine's daemon, and a browser pointed at a remote daemon cannot file for it.

import { useState } from "react";
import { useTranslation } from "react-i18next";
import { IconShield } from "../icons";
import { inTauri } from "../lib";
import { refreshCertification, useThisCertification } from "../lib/certification";
import { CertificationDialog } from "./CertificationDialog";

export function CertificationButton() {
  const { t } = useTranslation();
  const cert = useThisCertification();
  const [open, setOpen] = useState(false);
  if (!inTauri) return null;

  const status = cert?.status ?? null;
  const [cls, label, tip] =
    status === "approved"
      ? ["pill plain seg-certified act", t("segment.certified"), t("cert.entryCertifiedTip")]
      : status === "pending"
        ? ["pill plain act", t("cert.entryPending"), t("cert.entryPendingTip")]
        : status === "rejected" || status === "revoked"
          ? ["pill warn act", t(`cert.status.${status}`), t("cert.entryTip")]
          : ["pill plain act", t("cert.apply"), t("cert.entryTip")];

  return (
    <>
      <button type="button" className={cls} onClick={() => setOpen(true)} title={tip}>
        <IconShield />
        {label}
      </button>
      {open && <CertificationDialog onClose={() => setOpen(false)} onChanged={() => void refreshCertification()} />}
    </>
  );
}
