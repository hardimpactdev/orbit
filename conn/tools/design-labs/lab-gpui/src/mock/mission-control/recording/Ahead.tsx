// The last row looks the other way: the week ahead. A line for each AI provider, as long as what is left of its limit
// lasts at the rate of now, and what is missing until it starts again.
import type { CSSProperties } from "react";
import { StatisticText } from "../../Statistic";
import { Status, type PageProps } from "../shared";
import { AHEAD_DAYS, NOW, worstLimit, type Limit, type Outlook } from "./outlook";
import { useSize } from "./Chart";
import { linkTo, Names } from "./Recording";
import { ahead, percent, seconds, shortDay, weekday } from "./words";

const DAY = 86_400_000;
const SPAN = AHEAD_DAYS * DAY;
/** How far along the week a time is, as a length in the cell. */
const along = (time: number) => `calc(var(--control-inset) + ${Math.min(1, Math.max(0, (time - NOW) / SPAN))} * (100% - 2 * var(--control-inset)))`;
const left = (time: number) => {
  const all = (time - NOW) / 1000;
  return all >= 86_400 ? `${Math.floor(all / 86_400)}d ${Math.round((all % 86_400) / 3600)}h` : seconds(all);
};

/** `providers` has at least one. */
export function Ahead({ providers, open }: { providers: readonly Outlook[]; open: PageProps["open"] }) {
  const [week, { width }] = useSize<HTMLDivElement>();
  const first = providers[0]!;
  const fullest = first.limits.at(-1)!;
  const worst = providers.map((provider) => ({ provider, limit: worstLimit(provider) })).find(({ limit }) => limit);
  const midnights = Array.from({ length: AHEAD_DAYS }, (_, index) => (Math.floor(NOW / DAY) + 1 + index) * DAY);
  /** What its line does not say. */
  const against = ({ label, used, even }: Limit) => [`${label}: ${percent(used)} used`, even !== undefined && `${percent(even)} with an even use`].filter(Boolean).join(", ");
  /** Its shorter limits, which have no line. */
  const shorter = ({ limits }: Outlook) =>
    limits
      .slice(0, -1)
      .map(({ label, resets, out }) => [`${label} limit`, out && `used up in ${left(out)}`, resets && `starts again in ${left(resets)}`].filter(Boolean).join(", "))
      .join(". ");
  return (
    <section className="mcx-recording-track mcx-recording-ahead" aria-label="AI limits">
      <a className="statistic-cell mcx-recording-what" {...linkTo({ view: "ai-router" }, open)}>
        <StatisticText label="Fullest AI limit" value={percent(fullest.used)}>
          <span>{first.name}</span>
        </StatisticText>
        <span className="mcx-recording-words">
          {worst ? (
            <Status state="attention">
              {worst.provider === first ? "Runs" : `${worst.provider.name} runs`} out {ahead(worst.limit!.out!, NOW)}
            </Status>
          ) : (
            "Lasts until it resets"
          )}
        </span>
        <span className="mcx-sr">Opens AI router</span>
      </a>
      <div className="mcx-recording-when" ref={week}>
        <div className="mcx-recording-days" aria-hidden="true">
          <span style={{ left: "var(--control-inset)" }}>Now</span>
          {midnights.map((time) => (
            // The first one stands on "Now" in a narrow cell, the last one would be cut
            <span key={time} data-line hidden={((time - NOW) / SPAN) * width < 36} data-quiet={(1 - (time - NOW) / SPAN) * width < 44 || undefined} style={{ left: along(time) }}>
              {width / AHEAD_DAYS < 52 ? weekday(time) : shortDay(time)}
            </span>
          ))}
        </div>
        <ul className="mcx-recording-lanes" aria-label="When each limit starts again">
          {providers.map((provider) => {
            const limit = worstLimit(provider) ?? provider.limits.at(-1)!;
            if (!limit.resets) return <li key={provider.id} />;
            return (
              <li key={provider.id} data-tip={against(limit)} data-full={(1 - (limit.resets - NOW) / SPAN) * width < 104 || undefined} style={{ "--resets": along(limit.resets), "--out": along(limit.out ?? limit.resets) } as CSSProperties}>
                <i />
                {limit.out && <b />}
                <span>
                  <span className="mcx-sr">
                    {provider.name}, {against(limit)},{" "}
                  </span>
                  {limit.out ? "back" : "resets"} {ahead(limit.resets, NOW)}
                </span>
              </li>
            );
          })}
        </ul>
      </div>
      <Names
        label="Limits used, by provider"
        open={open}
        entries={providers.map((provider) => {
          const [long, ...short] = [...provider.limits].reverse();
          return {
            key: `provider:${provider.id}`,
            name: provider.name,
            ...(short.length > 0 && { note: short.map(({ label, used }) => `${label} ${percent(used)}`).join(" · ") }),
            value: `${long!.label === "Daily" ? "1d" : long!.label} ${percent(long!.used)}`,
            to: { view: "ai-router", item: provider.id },
            ...(short.length > 0 && { tip: shorter(provider) }),
          };
        })}
      />
    </section>
  );
}
