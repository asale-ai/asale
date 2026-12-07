// Small reusable UI primitives shared across pages.
import { useState, type ReactNode, type CSSProperties } from "react";
import { useTranslation } from "react-i18next";
import { IconCopy, IconCheck, IconAlert, IconChevronDown, IconShield } from "./icons";
import { brandGlyph } from "./brand-marks";
import { SEGMENTS, type Segment } from "./lib";

/* Copy-to-clipboard hook: returns [copied, copy]. */
export function useCopy(resetMs = 1600): [boolean, (text: string) => void] {
  const [copied, setCopied] = useState(false);
  const copy = (text: string) => {
    navigator.clipboard?.writeText(text).then(
      () => {
        setCopied(true);
        setTimeout(() => setCopied(false), resetMs);
      },
      () => {},
    );
  };
  return [copied, copy];
}

/* Inline value with a copy button. */
export function CopyChip({ value, wrap = false }: { value: string; wrap?: boolean }) {
  const { t } = useTranslation();
  const [copied, copy] = useCopy();
  return (
    <span className={`copychip${wrap ? " wrap" : ""}`}>
      <span className="cc-val">{value}</span>
      <button className={`cc-btn${copied ? " ok" : ""}`} onClick={() => copy(value)} type="button">
        {copied ? <IconCheck /> : <IconCopy />}
        {copied ? t("common.copied") : t("common.copy")}
      </button>
    </span>
  );
}

/* Multi-line code block with a copy button. */
export function CodeBlock({ text }: { text: string }) {
  const { t } = useTranslation();
  const [copied, copy] = useCopy();
  return (
    <pre className="codeblock">
      <button className="code-copy" onClick={() => copy(text)} type="button" title={t("common.copy")}>
        {copied ? <IconCheck /> : <IconCopy />}
        {copied ? t("common.copied") : t("common.copy")}
      </button>
      {text}
    </pre>
  );
}

/* Shimmering placeholder block shown while data is loading. */
export function Skeleton({
  w = "100%", h = 14, r = 8, style,
}: { w?: number | string; h?: number | string; r?: number; style?: CSSProperties }) {
  return <span className="skel" style={{ display: "block", width: w, height: h, borderRadius: r, ...style }} />;
}

/* A vertical stack of skeleton list rows (avatar + two text lines). */
export function SkeletonRows({ rows = 2 }: { rows?: number }) {
  return (
    <div className="list">
      {Array.from({ length: rows }, (_, i) => (
        <div key={i} className="list-row">
          <div className="lr-main">
            <Skeleton w={36} h={36} r={10} />
            <div style={{ flex: 1 }}>
              <Skeleton w="40%" h={13} style={{ marginBottom: "var(--s6)" }} />
              <Skeleton w="60%" h={11} />
            </div>
          </div>
        </div>
      ))}
    </div>
  );
}

/* The whole content column as placeholders, shown while the app is still
   reaching its daemon and no page has been mounted yet.
   Deliberately shaped like the page that follows (heading, a row of stat
   tiles, two cards) so the swap to real content shifts nothing. */
export function PageSkeleton() {
  return (
    <div className="page-skeleton" aria-busy="true">
      <div className="page-head">
        <div className="ph-text" style={{ flex: 1 }}>
          <Skeleton w={168} h={26} r={9} style={{ marginBottom: "var(--s10)" }} />
          <Skeleton w={260} h={13} />
        </div>
      </div>
      <div className="stat-grid">
        {[0, 1, 2].map((i) => (
          <div key={i} className="stat-tile">
            <Skeleton w={86} h={12} style={{ marginBottom: "var(--s14)" }} />
            <Skeleton w={120} h={26} r={9} style={{ marginBottom: "var(--s10)" }} />
            <Skeleton w={70} h={11} />
          </div>
        ))}
      </div>
      {[0, 1].map((i) => (
        <div key={i} className="card">
          <div className="card-head">
            <Skeleton w={132} h={15} />
          </div>
          <SkeletonRows rows={2} />
        </div>
      ))}
    </div>
  );
}

/* Identity mark for a provider / CLI (Claude, Codex, Gemini …) — the vendor's
   own logo, so a row is recognisable before its label is read. Shared by every
   page; see brand-marks.tsx for the artwork and why colour lives in the glyph
   but never encodes state. Anything we have no mark for falls back to its
   initial, which is what the whole app used to do. The tile carries the state. */
export function Mark({ id, size = "md" }: { id: string; size?: "md" | "sm" }) {
  return (
    <span className={`mark ${size}`} aria-hidden>
      {brandGlyph(id) ?? id.charAt(0).toUpperCase()}
    </span>
  );
}

/* A card with an optional icon + title header. */
export function Card({
  icon,
  title,
  desc,
  right,
  children,
  style,
  className = "",
}: {
  icon?: ReactNode;
  title?: string;
  desc?: string;
  right?: ReactNode;
  children: ReactNode;
  style?: CSSProperties;
  className?: string;
}) {
  return (
    <div className={`card ${className}`.trim()} style={style}>
      {(title || icon) && (
        <div className="card-head">
          {icon && <div className="card-ico">{icon}</div>}
          {title && <h3>{title}</h3>}
          {right}
        </div>
      )}
      {desc && <p className="card-desc">{desc}</p>}
      {children}
    </div>
  );
}

/* Every page opens the same way: title, one line of context, and — on the
   right — whatever acts on the whole page (refresh, rescan, sign out). Pages
   used to hand-roll this with inline flex styles and drifted apart; this is the
   one place that decides the rhythm. */
export function PageHead({
  title, sub, actions,
}: { title: string; sub?: string; actions?: ReactNode }) {
  return (
    <div className="page-head">
      <div className="ph-text">
        <h1>{title}</h1>
        {sub && <p className="sub">{sub}</p>}
      </div>
      {actions && <div className="ph-actions">{actions}</div>}
    </div>
  );
}

/* An icon-only header action (refresh and friends), with its label as tooltip
   so a row of them stays quiet. `spinning` drives the loading affordance. */
export function IconAction({
  icon, label, onClick, disabled, spinning,
}: { icon: ReactNode; label: string; onClick: () => void; disabled?: boolean; spinning?: boolean }) {
  return (
    <button
      className={`icon-btn${spinning ? " busy" : ""}`}
      onClick={onClick}
      disabled={disabled}
      title={label}
      aria-label={label}
      type="button"
    >
      {icon}
    </button>
  );
}

/* A headline number. `primary` gets the brand wash — one per row at most,
   otherwise nothing stands out.

   Three rows, always in the same places, so a row of tiles reads as one object:
   the label and — opposite it — `state`, whether the thing is on; then the
   headline itself; then `sub` with `foot` (the page that manages it) at the far
   end. The last row is pinned to the bottom, so tiles of unequal content still
   line their links up. */
export function StatTile({
  icon, label, state, value, sub, foot, primary = false, loading = false,
}: {
  icon?: ReactNode; label: string; state?: ReactNode; value: ReactNode;
  sub?: ReactNode; foot?: ReactNode; primary?: boolean; loading?: boolean;
}) {
  return (
    <div className={`stat-tile${primary ? " primary" : ""}`}>
      <div className="st-label">
        {icon}<span>{label}</span>
        {state !== undefined && <span className="st-state">{loading ? <Skeleton w={52} h={13} /> : state}</span>}
      </div>
      <div className="st-value">{loading ? <Skeleton w={96} h={26} r={9} /> : value}</div>
      {(sub !== undefined || foot !== undefined) && (
        <div className="st-bottom">
          {sub !== undefined && <div className="st-sub">{loading ? <Skeleton w={64} h={12} /> : sub}</div>}
          {foot}
        </div>
      )}
    </div>
  );
}

/* Key/value strip stating the rules or facts of whatever sits below it. */
export function FactGrid({ facts }: { facts: { k: string; v: ReactNode }[] }) {
  return (
    <div className="fact-grid">
      {facts.map((f) => (
        <div key={f.k} className="fact">
          <span className="fact-k">{f.k}</span>
          <span className="fact-v">{f.v}</span>
        </div>
      ))}
    </div>
  );
}

/* Nothing here — say what would be here, and offer the way to get it. */
export function Empty({
  icon, title, desc, action,
}: { icon: ReactNode; title: string; desc?: string; action?: ReactNode }) {
  return (
    <div className="empty">
      <div className="empty-ico">{icon}</div>
      <div className="empty-title">{title}</div>
      {desc && <div className="empty-desc">{desc}</div>}
      {action && <div className="empty-action">{action}</div>}
    </div>
  );
}

/* A labelled block inside a card — the level between "card" and "field". */
export function Section({
  title, desc, right, children, first = false,
}: { title: string; desc?: string; right?: ReactNode; children: ReactNode; first?: boolean }) {
  return (
    <div className={`section${first ? " first" : ""}`}>
      <div className="section-head">
        <h4>{title}</h4>
        {right}
      </div>
      {desc && <p className="section-desc">{desc}</p>}
      {children}
    </div>
  );
}

/**
 * The control that folds a model family's older versions away, and the only
 * thing that marks a row as having any.
 *
 * It sits inline after the model's name rather than on a line of its own: every
 * list that groups by family is a list of models, and a whole row spent on "3
 * older versions" reads as a fourth model in a list of three. All it needs to
 * carry is how many are behind it and which way the fold currently is, so it
 * shows a count and a chevron and puts the words in the tooltip.
 *
 * Used by the model picker and by the sell page's per-model price list, so the
 * same fold looks and behaves the same on both sides of the market.
 */
export function FoldToggle({
  n, open, onToggle,
}: { n: number; open: boolean; onToggle: () => void }) {
  const { t } = useTranslation();
  const label = open ? t("modelPicker.hideOlder") : t("modelPicker.showOlder", { n });
  return (
    <button
      type="button"
      className={`fold-toggle${open ? " on" : ""}`}
      aria-expanded={open}
      aria-label={label}
      title={label}
      // Every list that uses this has a clickable row under it; the fold is a
      // control on that row, not a way of activating it.
      onClick={(e) => { e.stopPropagation(); onToggle(); }}
    >
      {n}
      <IconChevronDown />
    </button>
  );
}

/* Inline error / success feedback with an icon. */
export function Err({ children }: { children: ReactNode }) {
  return children ? (
    <p className="feedback err">
      <IconAlert />
      <span>{children}</span>
    </p>
  ) : null;
}
export function Ok({ children }: { children: ReactNode }) {
  return children ? (
    <p className="feedback ok">
      <IconCheck />
      <span>{children}</span>
    </p>
  ) : null;
}

/* ── Market tiers ───────────────────────────────────────────────────────────
   The open market is the default and wears nothing: a badge on every ordinary
   row would make the two that mean something impossible to find. Certified is
   a neutral pill whose shield alone carries the accent; the official API is
   the existing accent pill. Neither uses a status colour — a tier is a kind of
   lane, not a verdict on one. */
export function SegmentBadge({ segment, tiny = false }: { segment?: string | null; tiny?: boolean }) {
  const { t } = useTranslation();
  if (segment !== "certified" && segment !== "official") return null;
  const size = tiny ? " tiny" : "";
  return segment === "certified" ? (
    <span className={`pill plain seg-certified${size}`} title={t("segment.certifiedTip")}>
      <IconShield />
      {t("segment.certified")}
    </span>
  ) : (
    <span className={`pill plain accent${size}`} title={t("segment.officialTip")}>
      {t("segment.official")}
    </span>
  );
}

/* Which tiers a buyer will take, as three chips. `value` is always the explicit
   selection — all three when nothing narrows it — and the last chip standing
   cannot be switched off: a scope with no tier in it is not a narrower market,
   it is no market. */
export function SegmentScope({
  value, onChange, disabled = false, labelledBy,
}: {
  value: Segment[];
  onChange: (next: Segment[]) => void;
  disabled?: boolean;
  labelledBy?: string;
}) {
  const { t } = useTranslation();
  return (
    <div className="band-presets" role="group" aria-labelledby={labelledBy}>
      {SEGMENTS.map((s) => {
        const on = value.includes(s);
        const last = on && value.length === 1;
        return (
          <button
            key={s}
            type="button"
            role="checkbox"
            aria-checked={on}
            className={`chip${on ? " on" : ""}`}
            disabled={disabled}
            title={last ? t("segment.keepOne") : t(`segment.${s}Tip`)}
            onClick={() => {
              if (last) return;
              onChange(SEGMENTS.filter((x) => (x === s ? !on : value.includes(x))));
            }}
          >
            {on && <IconCheck />}
            {t(`segment.${s}`)}
          </button>
        );
      })}
      <button type="button" className="chip" disabled={disabled} onClick={() => onChange(["certified", "official"])}>
        {t("segment.certifiedAndAbove")}
      </button>
    </div>
  );
}

/* A scope in words: "all" when nothing narrows it, the tier names otherwise. */
export function segmentScopeText(t: (k: string) => string, value?: readonly string[] | null): string {
  const picked = SEGMENTS.filter((s) => (value ?? []).includes(s));
  if (picked.length === 0 || picked.length === SEGMENTS.length) return t("segment.all");
  return picked.map((s) => t(`segment.${s}`)).join(" · ");
}
