// The last row looks the other way: the week ahead. A line for each AI provider, as long as what is left of its limit
// lasts at the rate of now, and what is missing until it starts again.
import type { CSSProperties } from "react";
import { StatisticText } from "../../Statistic";
import { Status, type PageProps, type Place } from "../shared";
import { AHEAD_DAYS, NOW, worstLimit, type Limit, type Outlook } from "./outlook";
import { useSize } from "./Chart";
import { keysOf, linkTo, Names } from "./Recording";
import type { Entry, Pointed } from "./tracks";
import { ahead, percent, seconds, shortDay, weekday } from "./words";

const DAY = 86_400_000;
const SPAN = AHEAD_DAYS * DAY;
/** How far along the week a time is, as a length in the cell. */
const along = (time: number) => `calc(var(--control-inset) + ${Math.min(1, Math.max(0, (time - NOW) / SPAN))} * (100% - 2 * var(--control-inset)))`;
/** How long until then: "2h 50m", "3d 14h". */
export const until = (time: number) => {
  const all = (time - NOW) / 1000;
  return all >= 86_400 ? `${Math.floor(all / 86_400)}d ${Math.round((all % 86_400) / 3600)}h` : seconds(all);
};

/** `providers` has at least one. On the page of one of them they are its accounts, and nothing leads on. */
export function Ahead({
  providers,
  open,
  label = "Fullest AI limit",
  kind = "provider",
  to = { view: "ai-router" },
  pointed,
  onPoint,
  waiting,
}: {
  providers: readonly Outlook[];
  open: PageProps["open"];
  label?: string;
  /** What each is: `provider:claude` is its key. */
  kind?: "provider" | "account";
  /** Where the number leads. */
  to?: Place | null;
  pointed?: Pointed;
  onPoint?: (keys: Pointed) => void;
  /** Nothing is loaded yet: it has its name, its days and its place. */
  waiting?: boolean;
}) {
  const point = onPoint && ((entry: Entry | undefined) => onPoint(keysOf(entry) ?? []));
  const own = (id: string) => pointed?.includes(`${kind}:${id}`) || undefined;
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
      .map(({ label, resets, out }) => [`${label} limit`, out && `used up in ${until(out)}`, resets && `starts again in ${until(resets)}`].filter(Boolean).join(", "))
      .join(". ");
  const what = (
    <>
      <StatisticText label={label} value={waiting ? "–" : percent(fullest.used)}>
        {!waiting && <span>{first.name}</span>}
      </StatisticText>
      <span className="mcx-recording-words">
        {waiting ? (
          "\u00a0"
        ) : worst ? (
          <Status state="attention">
            {worst.provider === first ? "Runs" : `${worst.provider.name} runs`} out {ahead(worst.limit!.out!, NOW)}
          </Status>
        ) : (
          "Lasts until it resets"
        )}
      </span>
    </>
  );
  return (
    <section className="mcx-recording-track mcx-recording-ahead" aria-label="AI limits">
      {to ? (
        <a className="statistic-cell mcx-recording-what" {...linkTo(to, open)}>
          {what}
          <span className="mcx-sr">Opens AI router</span>
        </a>
      ) : (
        <div className="mcx-recording-what">{what}</div>
      )}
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
        <ul className="mcx-recording-lanes" aria-label="When each limit starts again" data-part={providers.some(({ id }) => own(id)) || undefined}>
          {providers.map((provider) => {
            const limit = worstLimit(provider) ?? provider.limits.at(-1)!;
            if (waiting || !limit.resets) return <li key={provider.id} />;
            return (
              <li key={provider.id} data-own={own(provider.id)} data-tip={against(limit)} data-full={(1 - (limit.resets - NOW) / SPAN) * width < 104 || undefined} style={{ "--resets": along(limit.resets), "--out": along(limit.out ?? limit.resets) } as CSSProperties}>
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
        label={`Limits used, by ${kind}`}
        open={open}
        pointed={pointed}
        {...(point && { onPoint: point })}
        {...(waiting && { room: providers.length })}
        entries={(waiting ? [] : providers).map((provider) => {
          const [long, ...short] = [...provider.limits].reverse();
          return {
            key: `${kind}:${provider.id}`,
            name: provider.name,
            ...(short.length > 0 && { note: short.map(({ label, used }) => `${label} ${percent(used)}`).join(" · ") }),
            value: `${long!.label === "Daily" ? "1d" : long!.label} ${percent(long!.used)}`,
            ...(kind === "provider" && { to: { view: "ai-router", item: provider.id } }),
            ...(short.length > 0 && { tip: shorter(provider) }),
          };
        })}
      />
    </section>
  );
}
