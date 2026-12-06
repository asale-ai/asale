// Applying for the certified segment, as four steps in one sheet.
//
// Certification is a standing of *this device*, not of an account: a device the
// platform has reviewed, and keeps spot-checking, sells its subscription lanes
// in the certified segment. So the dialog is opened from an account row but
// never asks which account — there is nothing to pick.
//
// What the steps are, and what they are not:
//
//   1. The bar. Read from the server, not computed here; a seller under it
//      cannot continue, and is told which line is short.
//   2. What is sent. The daemon collects the report and hands it back without
//      sending it; this step shows every key and its actual value, and takes
//      the one checkbox that is the consent the server requires.
//   3. Build verification. There is none yet — the client can describe this
//      machine but cannot prove what it is — and the step says so instead of
//      acting out a check. It stays a step because that is where one will go.
//   4. File it, and afterwards the standing: the status, the reviewer's note,
//      and the way back out.
//
// A device with an application already in review (or approved) opens straight
// at the standing — there is nothing left to walk through.
import { useCallback, useEffect, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import {
  invoke, inTauri,
  type Certification, type CertificationDevice, type CertificationState,
  type CertificationUnmet, type EnvReportResp,
} from "../lib";
import { errText } from "../errors";
import { Err, Skeleton } from "../ui";
import { IconAlert, IconCheck, IconInfo, IconX } from "../icons";

type Step = 1 | 2 | 3 | 4;
const STEPS: Step[] = [1, 2, 3, 4];
const REQUIREMENTS: CertificationUnmet[] = ["device_age", "sold", "reputation"];

/** An application the server will not accept a second one on top of. */
const standing = (c: Certification | null | undefined) =>
  c?.status === "pending" || c?.status === "approved";

const pillOf = (status: Certification["status"]) =>
  status === "approved" ? "on" : status === "rejected" || status === "revoked" ? "err" : status === "withdrawn" ? "off" : "plain";

const fmtWhen = (iso: string | null | undefined) => {
  if (!iso) return "—";
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleString();
};

/** One collected value, as lines of text.
 *
 *  Verbatim on purpose: this is the consent screen, so what is drawn is what is
 *  sent. Objects are unfolded one entry per line rather than summarised — "3
 *  proxies set" would be asking for consent to something the reader cannot see. */
function valueLines(v: unknown): string[] {
  if (v == null) return [];
  if (typeof v === "string") return v ? [v] : [];
  if (typeof v === "number" || typeof v === "boolean") return [String(v)];
  if (Array.isArray(v)) return v.flatMap(valueLines);
  if (typeof v === "object") {
    return Object.entries(v as Record<string, unknown>).map(([k, inner]) => {
      const shown = Array.isArray(inner) ? inner.map(String).join(", ") : typeof inner === "string" ? inner : JSON.stringify(inner);
      return `${k} = ${shown}`;
    });
  }
  return [String(v)];
}

export function CertificationDialog({ onClose, onChanged }: {
  onClose: () => void;
  /** The device's standing moved — whoever drew the badge should look again. */
  onChanged: () => void;
}) {
  const { t } = useTranslation();
  const [state, setState] = useState<CertificationState | null>(null);
  const [loadErr, setLoadErr] = useState("");
  const [step, setStep] = useState<Step>(1);
  const [env, setEnv] = useState<EnvReportResp | null>(null);
  const [envErr, setEnvErr] = useState("");
  const [consent, setConsent] = useState(false);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  /** The withdraw button has been pressed once and is asking to be sure. */
  const [confirming, setConfirming] = useState(false);

  const load = useCallback(() => {
    if (!inTauri) return Promise.resolve();
    return invoke<CertificationState>("certification_status")
      .then((s) => { setState(s); setLoadErr(""); })
      .catch((e) => setLoadErr(errText(e)));
  }, []);
  useEffect(() => { void load(); }, [load]);

  // Escape closes; the page behind must not scroll while the dialog is up.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => { if (e.key === "Escape") onClose(); };
    window.addEventListener("keydown", onKey);
    const prev = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    return () => {
      window.removeEventListener("keydown", onKey);
      document.body.style.overflow = prev;
    };
  }, [onClose]);

  const device: CertificationDevice | null = state?.devices.find((d) => d.this_device) ?? null;
  const current = device?.certification ?? null;
  const filed = standing(current);

  // The report is collected when the reader reaches the step that shows it,
  // and again each time they come back to it: it is a reading of the machine as
  // it is now, and a consent given over a stale one would be over the wrong
  // values. Nothing is sent here — the daemon only returns it.
  useEffect(() => {
    if (step !== 2 || !inTauri) return;
    let alive = true;
    setEnv(null);
    setEnvErr("");
    setConsent(false);
    invoke<EnvReportResp>("certification_env_report")
      .then((r) => { if (alive) setEnv(r); })
      .catch((e) => { if (alive) setEnvErr(errText(e)); });
    return () => { alive = false; };
  }, [step]);

  async function submit() {
    if (!env || !consent) return;
    setBusy(true);
    setErr("");
    try {
      await invoke("certification_apply", { envReport: env.report, consent: true });
      await load();
      onChanged();
    } catch (e) {
      setErr(errText(e));
    } finally {
      setBusy(false);
    }
  }

  async function withdraw() {
    if (!device) return;
    setBusy(true);
    setErr("");
    try {
      await invoke("certification_withdraw", { deviceId: device.device_id });
      setConfirming(false);
      setStep(1);
      setEnv(null);
      setConsent(false);
      await load();
      onChanged();
    } catch (e) {
      setErr(errText(e));
    } finally {
      setBusy(false);
    }
  }

  /** What the seller has against one line of the bar. `sold` stops counting at
   *  the bar on the server, so past it the honest reading is "at least". */
  const have = (r: CertificationUnmet): string => {
    if (!state || !device) return "—";
    if (r === "device_age") return t("cert.have.device_age", { n: device.age_days });
    if (r === "reputation") return t("cert.have.reputation", { n: state.reputation });
    return device.sold >= state.thresholds.min_sold
      ? t("cert.have.soldCapped", { n: state.thresholds.min_sold })
      : t("cert.have.sold", { n: device.sold });
  };
  const need = (r: CertificationUnmet): string => {
    if (!state) return "";
    const n = r === "device_age" ? state.thresholds.min_device_days : r === "sold" ? state.thresholds.min_sold : state.thresholds.min_reputation;
    return t(`cert.need.${r}`, { n });
  };

  // Every key that will leave this machine: the server's published list first,
  // in its order, then anything else the daemon put in the report — which the
  // server drops, but which is still sent and so is still shown.
  const keys = state
    ? [...state.collects, ...Object.keys(env?.report ?? {}).filter((k) => !state.collects.includes(k))]
    : [];

  const stepBody = (n: Step): ReactNode => {
    if (!state || !device) return null;
    if (n === 1) {
      return (
        <>
          <div className="cert-items">
            {REQUIREMENTS.map((r) => {
              const short = device.unmet.includes(r);
              return (
                <div key={r} className="cert-item row">
                  <div className="cert-k">
                    <span className="cert-name">{t(`cert.req.${r}`)}</span>
                    <span className="cert-desc">{need(r)}</span>
                  </div>
                  <span className="cert-v mono tabular">{have(r)}</span>
                  <span className={`pill ${short ? "warn" : "on"}`}>{t(short ? "cert.unmet" : "cert.met")}</span>
                </div>
              );
            })}
          </div>
          {!device.eligible && (
            <div className="callout warn compact">
              <IconAlert /><span>{t("cert.notEligible")}</span>
            </div>
          )}
          <div className="btn-row">
            <button className="btn sm" onClick={() => setStep(2)} disabled={!device.eligible}>
              {t("cert.next")}
            </button>
          </div>
        </>
      );
    }
    if (n === 2) {
      return (
        <>
          {envErr && <Err>{envErr}</Err>}
          {!env && !envErr && <Skeleton h={120} />}
          {env && (
            <>
              <div className="cert-items">
                {keys.map((k) => {
                  const lines = valueLines(env.report[k]);
                  return (
                    <div key={k} className="cert-item">
                      <div className="cert-k">
                        <span className="cert-name">{t(`cert.collect.${k}.name`, { defaultValue: k })}</span>
                        <span className="cert-desc">{t(`cert.collect.${k}.desc`, { defaultValue: "" })}</span>
                      </div>
                      <div className="cert-v mono">
                        {lines.length === 0
                          ? <span className="faint">{t("cert.valueEmpty")}</span>
                          : lines.map((line, i) => <div key={i}>{line}</div>)}
                      </div>
                    </div>
                  );
                })}
              </div>
              <p className="cert-fine">{t("cert.onlyThese", { n: keys.length })}</p>
              <label className="cert-consent">
                <input type="checkbox" checked={consent} onChange={(e) => setConsent(e.target.checked)} />
                <span>{t("cert.consent")}</span>
              </label>
            </>
          )}
          <div className="btn-row">
            <button className="btn sm ghost" onClick={() => setStep(1)}>{t("cert.back")}</button>
            <button className="btn sm" onClick={() => setStep(3)} disabled={!env || !consent}>
              {t("cert.next")}
            </button>
          </div>
        </>
      );
    }
    if (n === 3) {
      // No proof is the case every build is in today, and the step says so in
      // full: the report is this client's own description, and review decides.
      // Should a build ever return one, it is still not sent — the contract has
      // no field for it — and the other branch says exactly that.
      const noProof = env?.attestation == null;
      return (
        <>
          <div className="callout info compact">
            <IconInfo />
            <div className="callout-body">
              {noProof ? (
                <>
                  <span>{t("cert.componentNone")}</span>
                  <span>{t("cert.componentNoProof")}</span>
                  <span>{t("cert.componentReview")}</span>
                </>
              ) : (
                <span>{t("cert.componentAttested")}</span>
              )}
            </div>
          </div>
          <div className="btn-row">
            <button className="btn sm ghost" onClick={() => setStep(2)}>{t("cert.back")}</button>
            <button className="btn sm" onClick={() => setStep(4)}>{t("cert.next")}</button>
          </div>
        </>
      );
    }
    return (
      <>
        <p className="cert-fine">{t("cert.submitNote")}</p>
        <div className="btn-row">
          <button className="btn sm ghost" onClick={() => setStep(3)} disabled={busy}>{t("cert.back")}</button>
          <button className="btn sm" onClick={submit} disabled={busy || !env || !consent}>
            {busy ? t("cert.submitting") : t("cert.submit")}
          </button>
        </div>
      </>
    );
  };

  /** The application's standing, once there is one the server is holding. */
  const standingView = (c: Certification): ReactNode => (
    <>
      <div className="value-row">
        <span className={`pill ${pillOf(c.status)}`}>{t(`cert.status.${c.status}`)}</span>
      </div>
      <p className="cert-fine">{t(`cert.statusLine.${c.status}`)}</p>
      <div className="fact-grid tight">
        <div className="fact">
          <span className="fact-k">{t("cert.submittedAt")}</span>
          <span className="fact-v tabular">{fmtWhen(c.created_at)}</span>
        </div>
        <div className="fact">
          <span className="fact-k">{t("cert.reviewedAt")}</span>
          <span className="fact-v tabular">{fmtWhen(c.reviewed_at)}</span>
        </div>
      </div>
      {c.note && (
        <div className="callout compact">
          <IconInfo />
          <div className="callout-body">
            <span className="cert-name">{t("cert.note")}</span>
            <span>{c.note}</span>
          </div>
        </div>
      )}
    </>
  );

  return createPortal(
    <div className="modal-backdrop" onMouseDown={(e) => { if (e.target === e.currentTarget) onClose(); }}>
      <div className="modal cert-modal" role="dialog" aria-modal="true" aria-labelledby="cert-title">
        <div className="modal-head">
          <h3 id="cert-title">{t("cert.title")}</h3>
          <button type="button" className="modal-x" onClick={onClose} aria-label={t("common.close")} title={t("common.close")}>
            <IconX />
          </button>
        </div>

        <div className="cert-body">
          <p className="cert-fine">{t("cert.intro")}</p>

          {loadErr && <Err>{loadErr}</Err>}
          {!state && !loadErr && <Skeleton h={160} />}

          {state && !device && (
            <div className="callout warn compact">
              <IconAlert /><span>{t("cert.noDevice")}</span>
            </div>
          )}

          {state && device && filed && current && standingView(current)}

          {state && device && !filed && (
            <>
              {/* What happened last time, when there was a last time: a refusal
                  with a reviewer's note is the reason to read step 1 again. */}
              {current && (
                <div className="callout compact">
                  <IconInfo />
                  <div className="callout-body">
                    <span>{t("cert.previous", { status: t(`cert.status.${current.status}`) })}</span>
                    {current.note && <span>{t("cert.previousNote", { note: current.note })}</span>}
                  </div>
                </div>
              )}
              <div className="steps">
                {STEPS.map((n) => (
                  <div key={n} className={`step${n === step ? " active" : n < step ? " done" : ""}`}>
                    <span className="step-num">{n < step ? <IconCheck /> : n}</span>
                    <div className="step-body">
                      <div className="step-title">{t(`cert.step${n}Title`)}</div>
                      <div className="step-desc">{t(`cert.step${n}Desc`)}</div>
                      {n === step && <div className="cert-step">{stepBody(n)}</div>}
                    </div>
                  </div>
                ))}
              </div>
            </>
          )}

          {err && <Err>{err}</Err>}
        </div>

        <div className="modal-foot">
          {device && filed && current && (confirming ? (
            <>
              <span className="modal-count">{t(current.status === "approved" ? "cert.giveUpAsk" : "cert.withdrawAsk")}</span>
              <span className="modal-spacer" />
              <button className="btn sm ghost" onClick={() => setConfirming(false)} disabled={busy}>{t("common.cancel")}</button>
              <button className="btn sm danger" onClick={withdraw} disabled={busy}>
                {t(current.status === "approved" ? "cert.giveUp" : "cert.withdraw")}
              </button>
            </>
          ) : (
            <>
              <button className="btn sm danger ghost" onClick={() => setConfirming(true)} disabled={busy}>
                {t(current.status === "approved" ? "cert.giveUp" : "cert.withdraw")}
              </button>
              <span className="modal-spacer" />
              <button className="btn sm ghost" onClick={onClose}>{t("common.close")}</button>
            </>
          ))}
          {!(device && filed && current) && (
            <>
              <span className="modal-spacer" />
              <button className="btn sm ghost" onClick={onClose}>{t("common.close")}</button>
            </>
          )}
        </div>
      </div>
    </div>,
    document.body,
  );
}
