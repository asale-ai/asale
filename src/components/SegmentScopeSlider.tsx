// Keep in sync with the other Asale frontend's SegmentScopeSlider.
import { useRef, useState, type CSSProperties, type PointerEvent } from "react";
import styles from "./segment-scope-slider.module.css";

export function SegmentScopeSlider<T extends string>({
  tiers, value, onChange, label, name, disabled = false,
}: {
  tiers: readonly T[];
  value: readonly T[];
  onChange: (next: T[]) => void;
  label: string;
  name: (tier: T) => string;
  disabled?: boolean;
}) {
  const track = useRef<HTMLDivElement>(null);
  const [preview, setPreview] = useState<number | null>(null);
  const last = tiers.length - 1;
  const minimum = preview ?? Math.max(0, tiers.findIndex((tier) => value.includes(tier)));
  const range = tiers.slice(minimum);
  const included = preview === null ? value : range;
  // Existing custom scopes can have gaps. Show their actual included tiers until edited.
  const contiguous = range.length === included.length && range.every((tier) => included.includes(tier));
  const inactive = disabled || last < 1;

  function select(index: number) {
    const next = tiers.slice(index);
    if (next.length && (next.length !== value.length || next.some((tier) => !value.includes(tier)))) {
      onChange(next);
    }
  }

  function position(event: PointerEvent<HTMLInputElement>) {
    const rect = track.current?.getBoundingClientRect();
    if (!rect?.width) return minimum;
    const fraction = (event.clientX - rect.left) / rect.width;
    return Math.round(Math.max(0, Math.min(1, fraction)) * last);
  }

  return (
    <div className={styles.scope} style={{ "--tier-count": tiers.length } as CSSProperties}>
      <div className={styles.rail}>
        <input
          className={styles.input}
          type="range"
          min={0}
          max={Math.max(0, last)}
          step={1}
          value={minimum}
          aria-label={label}
          aria-valuetext={included.map(name).join(" · ")}
          disabled={inactive}
          onChange={(event) => select(event.currentTarget.valueAsNumber)}
          onPointerDown={(event) => {
            if (event.button !== 0 || !event.isPrimary) return;
            event.preventDefault();
            event.currentTarget.focus({ preventScroll: true });
            event.currentTarget.setPointerCapture(event.pointerId);
            setPreview(position(event));
          }}
          onPointerMove={(event) => {
            if (event.currentTarget.hasPointerCapture(event.pointerId)) setPreview(position(event));
          }}
          onPointerUp={(event) => {
            if (!event.currentTarget.hasPointerCapture(event.pointerId)) return;
            setPreview(null);
            select(position(event));
          }}
          onLostPointerCapture={() => setPreview(null)}
        />
        <div ref={track} className={styles.track} aria-hidden="true">
          {contiguous && <div className={styles.fill} style={{ left: last > 0 ? (minimum / last * 100) + "%" : 0 }} />}
          {tiers.map((tier, index) => (
            <span
              key={tier}
              className={styles.tick}
              data-included={included.includes(tier)}
              data-thumb={index === minimum}
              style={{ left: last > 0 ? (index / last * 100) + "%" : 0 }}
            />
          ))}
        </div>
      </div>
      <div className={styles.labels}>
        {tiers.map((tier, index) => (
          <button
            key={tier}
            type="button"
            className={styles.label}
            data-included={included.includes(tier)}
            disabled={inactive}
            onClick={() => select(index)}
          >
            {name(tier)}
          </button>
        ))}
      </div>
    </div>
  );
}
