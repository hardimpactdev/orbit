// How the Runners page writes numbers.

/** The two largest units: "45s", "7m 30s", "2h 5m". A dash when there is nothing to say. */
export function duration(seconds: number | undefined) {
  if (seconds === undefined) return "—";
  const whole = Math.round(seconds);
  if (whole < 60) return `${whole}s`;
  const minutes = Math.floor(whole / 60);
  if (minutes < 60) return whole % 60 ? `${minutes}m ${whole % 60}s` : `${minutes}m`;
  return minutes % 60 ? `${Math.floor(minutes / 60)}h ${minutes % 60}m` : `${Math.floor(minutes / 60)}h`;
}

/** How long ago something ended, in its largest unit. */
export function ago(seconds: number) {
  const minutes = Math.floor(seconds / 60);
  if (minutes < 1) return "just now";
  if (minutes < 60) return `${minutes}m ago`;
  return minutes < 1440 ? `${Math.floor(minutes / 60)}h ago` : `${Math.floor(minutes / 1440)}d ago`;
}

export const percent = (share: number) => `${Math.round(share * 100)}%`;
