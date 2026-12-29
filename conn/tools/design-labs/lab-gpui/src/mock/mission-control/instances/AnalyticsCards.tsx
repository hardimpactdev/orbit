// An instance's visitors: its figures and its most visited pages. In production for a period, with what the
// cache and sleeping did to each page.
import { useState } from "react";
import { Card, Nothing, PanelBarButton, PanelBarGroup, Property, PropertyList, Table, type Column } from "../shared";
import type { AnalyticsPage, InstanceRecord, Period } from "./fixture";

const PERIODS: Readonly<Record<Period, string>> = { "24h": "Today", "7d": "7d", "30d": "30d" };
const all = Object.keys(PERIODS) as Period[];
const number = new Intl.NumberFormat("en-US");
const percent = new Intl.NumberFormat("en-US", { style: "percent", maximumFractionDigits: 1 });
const zone = Intl.DateTimeFormat().resolvedOptions().timeZone;
const days = (period: Period) => (period === "7d" ? 7 : 30);

export function AnalyticsCards({ record, unavailable }: { record: InstanceRecord; unavailable: boolean }) {
  const [period, setPeriod] = useState<Period>("24h");
  const { analytics } = record;
  if (!analytics?.enabled) return null;
  const error = unavailable ? "Stats cannot be read." : analytics.error;
  if (error)
    return (
      <Card title="Analytics" wide>
        <div className="mcx-instances-warning">
          <Nothing>{error}</Nothing>
        </div>
      </Card>
    );
  const production = record.kind === "production";
  const pages = analytics.pages.filter((page) => page.visitors[period] > 0);
  const columns: Column<AnalyticsPage>[] = [
    { key: "page", label: "Page", flex: true, cell: (page) => page.path, sort: (page) => page.path },
    {
      key: "visitors",
      label: "Visitors",
      align: "end",
      cell: (page) => number.format(page.visitors[period]),
      sort: (page) => page.visitors[period],
    },
    ...(production
      ? ([
          {
            key: "hits",
            label: "Cache hit rate",
            align: "end",
            from: 380,
            cell: (page) => (page.hitRate === null ? "—" : percent.format(page.hitRate)),
            sort: (page) => page.hitRate ?? -1,
          },
          {
            key: "wakes",
            label: "Wakes",
            align: "end",
            from: 380,
            cell: (page) => number.format(page.wakes[period]),
            sort: (page) => page.wakes[period],
          },
        ] satisfies Column<AnalyticsPage>[])
      : []),
  ];
  return (
    <>
      <Card title="Analytics">
        <PropertyList>
          <Property icon="globe" label="Site">
            <span className="mc-cut">{record.domain}</span>
          </Property>
          <Property icon="activity" label="Live visitors">
            {number.format(analytics.live)}
          </Property>
          {production ? (
            <>
              <Property icon="users" label={`Visitors · ${PERIODS[period]}`}>
                {number.format(analytics.visitors[period])}
              </Property>
              <Property icon="show" label={`Pageviews · ${PERIODS[period]}`}>
                {number.format(analytics.pageviews[period])}
              </Property>
            </>
          ) : (
            all.map((range) => (
              <Property key={range} icon="users" label={`Past ${range}`}>
                {number.format(analytics.visitors[range])}
              </Property>
            ))
          )}
        </PropertyList>
      </Card>
      <Card
        title="Top pages"
        {...(pages.length > 0 && { count: pages.length })}
        actions={
          production && (
            <PanelBarGroup role="group" aria-label="Analytics period">
              {all.map((choice) => (
                <PanelBarButton key={choice} label={PERIODS[choice]} aria-pressed={choice === period} onClick={() => setPeriod(choice)}>
                  {PERIODS[choice]}
                </PanelBarButton>
              ))}
            </PanelBarGroup>
          )
        }
      >
        <Table
          label="Top pages"
          columns={columns}
          rows={pages}
          rowId={(page) => page.path}
          sortedBy={{ key: "visitors", descending: true }}
          detail={(page) => (page.hitRate === null ? "Not cached" : `${percent.format(page.hitRate)} from cache · ${number.format(page.wakes[period])} wakes`)}
          empty={
            !production
              ? "Plausible recorded no pages for this period."
              : period === "24h"
                ? "No pageviews yet today."
                : `No pages in the previous ${days(period)} full days. Select Today to see today's visits.`
          }
        />
        {production && pages.length > 0 && (
          <p className="mcx-instances-note">
            {period === "24h" ? `Cache hits and wakes since midnight (${zone}).` : `Previous ${days(period)} full days through yesterday (${zone}).`}
          </p>
        )}
      </Card>
    </>
  );
}
