// How the Dashboard writes its numbers, times and changes.

const number = new Intl.NumberFormat("en-US");
/** When something comes, in a list: "In 13m" within the hour, then "Today 16:00", "Tonight 02:15", "Fri 16:00". */
export const coming = (time: number, now: number) => (time - now < 3_600_000 ? `In ${Math.max(1, Math.ceil((time - now) / 60_000))}m` : start(ahead(time, now)));
/** Three digits, as the Tasks page's statistics have them: "536K", "6.77M", "198M". */
export function tokens(value: number) {
  if (value < 1000) return String(Math.round(value));
  const [size, unit] = value < 999_500 ? [1e3, "K"] : [1e6, "M"];
  return `${Number((value / size).toPrecision(3))}${unit}`;
}
export const count = (value: number) => number.format(Math.round(value));
export const percent = (share: number) => `${Math.round(share * 100)}%`;
/** A part that is often under one percent: "0.14%", "2.1%", "12%". */
export const smallShare = (share: number) => (share && share < 0.0001 ? "<0.01%" : `${Number((share * 100).toFixed(share < 0.01 ? 2 : share < 0.1 ? 1 : 0))}%`);
/** "512 MiB", "2.3 GiB". */
export const bytes = (value: number) => (value < 1024 ** 3 ? `${Math.round(value / 1024 ** 2)} MiB` : `${(value / 1024 ** 3).toFixed(1)} GiB`);
/** "45s", "7m 30s", "14m", "1h 5m": seconds only below ten minutes. */
export function seconds(value: number) {
  const whole = Math.round(value);
  if (!whole) return "0";
  if (whole < 60) return `${whole}s`;
  const minutes = Math.floor(whole / 60);
  if (minutes < 10) return whole % 60 ? `${minutes}m ${whole % 60}s` : `${minutes}m`;
  if (minutes < 60) return `${Math.round(whole / 60)}m`;
  return minutes % 60 ? `${Math.floor(minutes / 60)}h ${minutes % 60}m` : `${Math.floor(minutes / 60)}h`;
}
export const plural = (value: number, one: string, more = `${one}s`) => `${count(value)} ${Math.round(value) === 1 ? one : more}`;

export const start = (words: string) => words.charAt(0).toUpperCase() + words.slice(1);

/** "+12%" against the period before. A few of something is said as how many more or fewer. */
export function changed(now: number | undefined, before: number | undefined) {
  if (now === undefined || before === undefined) return "";
  const signed = (value: number, unit: string) => (value ? `${value < 0 ? "−" : "+"}${count(Math.abs(value))}${unit}` : `±0${unit}`);
  if (before < 10 && Number.isInteger(before) && Number.isInteger(now)) return signed(now - before, "");
  return before ? signed(Math.round((now / before - 1) * 100), "%") : "";
}
/** Under this many percent a change is no news. */
const NEWS = 5;
/** Whether a change is a good one, where more is `better` or worse. */
export function toneOf(change: string, better: "more" | "less") {
  const small = change.endsWith("%") && Number(change.slice(1, -1).replace(",", "")) < NEWS;
  if (!change || small || change.startsWith("±")) return "neutral";
  return change.startsWith("+") === (better === "more") ? "good" : "bad";
}

const part = (options: Intl.DateTimeFormatOptions) => {
  const format = new Intl.DateTimeFormat("en-GB", { timeZone: "UTC", ...options });
  return (time: number) => format.format(time);
};
export const clock = part({ hour: "2-digit", minute: "2-digit" });
export const weekday = part({ weekday: "short" });
export const monthDay = part({ day: "numeric", month: "short" });
const dayOf = part({ day: "numeric" });
/** "Tue 22". */
export const shortDay = (time: number) => `${weekday(time)} ${dayOf(time)}`;
/** "Tue 22 Dec". */
export const longDay = (time: number) => `${weekday(time)} ${monthDay(time)}`;

const DAY = 86_400_000;
/** "today 14:00", "Sat 10:00", "15 Dec 04:00": a time as near as it takes to find it. */
export function when(time: number, now: number) {
  const back = Math.floor(now / DAY) - Math.floor(time / DAY);
  if (back === 0) return `today ${clock(time)}`;
  if (back === 1) return `yesterday ${clock(time)}`;
  return `${back > 0 && back < 7 ? weekday(time) : monthDay(time)} ${clock(time)}`;
}
/** When something happened, in a list of all days: "12m ago" within the hour, then its day and time as the rows over the
 *  list say it, "Today 09:14", "Yesterday 20:32", "Sat 10:02", "15 Dec 04:00". */
export function moment(time: number, now: number) {
  const seconds = Math.max(0, Math.round((now - time) / 1000));
  if (seconds < 5) return "Just now";
  if (seconds < 60) return `${seconds}s ago`;
  return seconds < 3600 ? `${Math.floor(seconds / 60)}m ago` : start(when(time, now));
}
/** "tonight 02:24", "Sat 04:32": a time ahead. */
export function ahead(time: number, now: number) {
  const days = Math.floor(time / DAY) - Math.floor(now / DAY);
  if (days === 0) return `today ${clock(time)}`;
  if (days === 1 && new Date(time).getUTCHours() < 6) return `tonight ${clock(time)}`;
  return `${days < 7 ? weekday(time) : monthDay(time)} ${clock(time)}`;
}
