import { MOCK_ACTIVITY, type ActivityItem } from "../../data";
import type { HeroIconName } from "../HeroIcon";
import { EmptyLine, Row, Rows, SectionLabel, Tile } from "./kit";

// Activity: what the agent did on this Mac, grouped by day like Operator's transcriptions.

const ICON: Record<ActivityItem["kind"], HeroIconName> = {
  scan: "magnifying-glass",
  update: "arrow-down-circle",
  restart: "arrow-path",
  reconnect: "computer-desktop",
  enroll: "check-circle",
};

const DAYS: ActivityItem["day"][] = ["Today", "Yesterday", "Earlier"];

export function ActivityTab({ query = "" }: { query?: string }) {
  const q = query.trim().toLowerCase();
  const items = MOCK_ACTIVITY.filter(
    (a) => !q || a.title.toLowerCase().includes(q) || a.detail?.toLowerCase().includes(q),
  );
  const days = DAYS.filter((d) => items.some((a) => a.day === d));

  if (items.length === 0) return <EmptyLine>No activity matches “{query.trim()}”.</EmptyLine>;

  return (
    <>
      {days.map((day, i) => (
        <div key={day}>
          <SectionLabel title={day} first={i === 0} />
          <Rows>
            {items
              .filter((a) => a.day === day)
              .map((item) => (
                <Row
                  key={item.id}
                  leading={
                    item.status === "error" ? (
                      <Tile icon="x-circle" className="text-kit-error" />
                    ) : (
                      <Tile icon={ICON[item.kind]} />
                    )
                  }
                  title={item.title}
                  detail={item.detail ? `${item.detail} · ${item.time}` : item.time}
                />
              ))}
          </Rows>
        </div>
      ))}
    </>
  );
}
