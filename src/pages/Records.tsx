import { useCallback, useEffect, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import {
  invoke, inTauri, fmtUsdt,
  type LocalRecord, type RecordsPage, type ServerRecord,
} from "../lib";
import { Err, Skeleton, PageHead, IconAction, Empty, SegmentBadge } from "../ui";
import { IconRefresh, IconRecords, IconArrowLeft, IconArrowRight, IconStore, IconChip } from "../icons";
import { errText } from "../errors";

type Role = "provider" | "consumer";
const fmtTime = (secs: number) => (secs ? new Date(secs * 1000).toLocaleString() : "—");

export function Records() {
  const { t } = useTranslation();
  const [role, setRole] = useState<Role>("provider");
  const [page, setPage] = useState(1);
  const [data, setData] = useState<RecordsPage | null>(null);
  const [loading, setLoading] = useState(inTauri);
  const [err, setErr] = useState("");
  const [refreshing, setRefreshing] = useState(false);

  const load = useCallback((r: Role, p: number, manual = false) => {
    if (!inTauri) return;
    if (manual) setRefreshing(true); else setLoading(true);
    invoke<RecordsPage>("records_query", { role: r, page: p })
      .then((d) => { setData(d); setErr(""); })
      .catch((e) => setErr(errText(e)))
      .finally(() => { setLoading(false); setRefreshing(false); });
  }, []);
  useEffect(() => load(role, page), [role, page, load]);

  // `finish_reason` outranks `status`, because status only says whether the call
  // settled: a call the buyer stopped halfway settles like any other (the tokens
  // it had already produced are billed) and calling that "done" — or, when
  // nothing was produced, "failed" — is not what happened.
  const statusBadge = (s: number, reason?: string) => {
    const byReason: Record<string, [string, string]> = {
      canceled: ["warn", "statusCanceled"],
      interrupted: ["warn", "statusInterrupted"],
    };
    const map: Record<number, [string, string]> = {
      1: ["warn", "statusRunning"], 2: ["on", "statusDone"], 3: ["err", "statusFailed"],
      4: ["warn", "statusDisputed"], 0: ["off", "statusPending"],
    };
    const [cls, key] = (reason ? byReason[reason] : undefined) ?? map[s] ?? map[0];
    return <span className={`pill ${cls}`}>{t(`records.${key}`)}</span>;
  };

  // The local mirror is a provider-side thing only. This device serves what it
  // sells, so it has a first-hand record with real settled amounts; what it
  // buys is priced after its stream closes, so there is nothing local worth
  // falling back to — an offline buyer sees `server_error` and no table.
  const useLocal = role === "provider" && !!data?.server_error;
  const serverRows: ServerRecord[] = data?.records ?? [];
  const localRows: LocalRecord[] = data?.local.records ?? [];
  const rowsShown = useLocal ? localRows.length : serverRows.length;
  const hasNext = useLocal
    ? page * (data?.per_page ?? 50) < (data?.local.total ?? 0)
    : rowsShown === (data?.per_page ?? 50);

  const roles: { id: Role; icon: ReactNode; label: string }[] = [
    { id: "provider", icon: <IconStore />, label: t("records.tabProvider") },
    { id: "consumer", icon: <IconChip />, label: t("records.tabConsumer") },
  ];

  return (
    <div>
      <PageHead
        title={t("records.title")}
        sub={t("records.sub")}
        actions={
          <>
            <div className="segmented sm">
              {roles.map((r) => (
                <button key={r.id} className={role === r.id ? "active" : ""} onClick={() => { setRole(r.id); setPage(1); }}>
                  {r.icon}{r.label}
                </button>
              ))}
            </div>
            <IconAction
              icon={<IconRefresh />}
              label={t("records.refresh")}
              onClick={() => load(role, page, true)}
              disabled={!inTauri || refreshing}
              spinning={refreshing}
            />
          </>
        }
      />

      <div className="card">

        {data?.server_error && <p className="card-desc">{t("records.serverUnavailable", { msg: data.server_error })}</p>}
        {err && <Err>{err}</Err>}

        {loading ? (
          <div className="table-wrap">
            <table className="tbl">
              <thead>
                <tr>
                  <th>{t("records.time")}</th>
                  <th>{t("records.model")}</th>
                  <th>{t("records.tokens")}</th>
                  <th>{t("records.amount")}</th>
                  <th>{t(role === "provider" ? "records.incomeRatio" : "records.discount")}</th>
                  <th>{t("records.status")}</th>
                </tr>
              </thead>
              <tbody>
                {Array.from({ length: 6 }, (_, i) => (
                  <tr key={i}>
                    <td><Skeleton w={130} h={13} /></td>
                    <td><Skeleton w={90} h={13} /></td>
                    <td><Skeleton w={70} h={13} /></td>
                    <td><Skeleton w={60} h={13} /></td>
                    <td><Skeleton w={60} h={13} /></td>
                    <td><Skeleton w={64} h={18} r={999} /></td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : rowsShown === 0 ? (
          <Empty
            icon={<IconRecords />}
            title={t("records.empty")}
            desc={t(role === "provider" ? "records.emptyProviderDesc" : "records.emptyConsumerDesc")}
          />
        ) : (
          <div className="table-wrap">
            <table className="tbl">
              <thead>
                <tr>
                  <th>{t("records.time")}</th>
                  <th>{t("records.model")}</th>
                  <th>{t("records.tokens")}</th>
                  <th>{t("records.amount")}</th>
                  <th>{t(role === "provider" ? "records.incomeRatio" : "records.discount")}</th>
                  <th>{t("records.status")}</th>
                </tr>
              </thead>
              <tbody>
                {!useLocal && serverRows.map((r) => (
                  <tr key={r.task_id}>
                    <td className="tabular">{fmtTime(r.created_ts)}</td>
                    <td>
                      <span className="rec-model">
                        <span className="mono">{r.model}</span>
                        <SegmentBadge segment={r.segment} tiny />
                      </span>
                    </td>
                    <td className="mono tabular">{r.in_tokens}<span className="faint"> / </span>{r.out_tokens}</td>
                    <td className="mono tabular">{fmtUsdt(role === "provider" ? r.provider_income : r.amount_usdt)}
                        {role !== "provider" && !!r.network_out_bytes && (
                          <div className="faint text-xs">{t("records.networkFee")} {((r.network_fee_usdt ?? 0) / 1e6).toFixed(6)} USDT · {(r.network_out_bytes / 1024).toFixed(1)} KiB</div>
                        )}</td>
                    <td className="mono tabular" title={t(role === "provider" ? "records.incomeRatioHint" : "records.discountHint")}>
                      {r.mkt_ratio == null ? <span className="faint">—</span> : `${Math.round(r.mkt_ratio * 100)}%`}
                    </td>
                    <td>{statusBadge(r.status, r.finish_reason)}</td>
                  </tr>
                ))}
                {useLocal && localRows.map((r) => (
                  <tr key={r.task_id}>
                    <td className="tabular">{fmtTime(r.ts)} <span className="pill off plain tiny">{t("records.localBadge")}</span></td>
                    <td className="mono">{r.model || "—"}</td>
                    <td className="mono tabular">{r.in_tokens}<span className="faint"> / </span>{r.out_tokens}</td>
                    <td className="mono tabular">{fmtUsdt(r.amount_usdt)}</td>
                    <td className="faint">—</td>
                    <td><span className="pill off">{r.status}</span></td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}

        {(page > 1 || hasNext) && (
          <div className="pager">
            <button className="btn sm ghost" onClick={() => setPage((p) => Math.max(1, p - 1))} disabled={page <= 1}><IconArrowLeft />{t("records.prev")}</button>
            <span className="pager-n">{t("records.pageN", { page })}</span>
            <button className="btn sm ghost" onClick={() => setPage((p) => p + 1)} disabled={!hasNext}>{t("records.next")}<IconArrowRight /></button>
          </div>
        )}
      </div>
    </div>
  );
}
