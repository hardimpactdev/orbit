// How full something is: a thin track with its reading, for a table's cell or a card's line.
import "./shared.css";

export function Meter({
  ratio,
  reading = `${Math.round(ratio * 100)}%`,
  label,
  warn = 0.6,
  bad = 0.85,
}: {
  /** From 0 to 1. */
  ratio: number;
  reading?: string;
  /** A muted word before the track. */
  label?: string;
  /** From here amber, and from `bad` red. The real panel gives a disk 0.8 and 0.9. */
  warn?: number;
  bad?: number;
}) {
  const used = Math.min(1, Math.max(0, ratio));
  return (
    <span
      className="mcx-meter"
      data-tone={used >= bad ? "bad" : used >= warn ? "warning" : undefined}
      role="meter"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={Math.round(used * 100)}
      aria-valuetext={reading}
    >
      {label && <span>{label}</span>}
      <i>
        <b style={{ width: `${used * 100}%` }} />
      </i>
      <span>{reading}</span>
    </span>
  );
}
