// One folder per page: `<view>/index.tsx` exports it. A new folder is a new page; nothing else is edited.
import { lazy, Suspense, type ComponentType } from "react";
import type { Trail } from "../MissionControlBreadcrumb";
import { TrailContext } from "./shared/trail";
import { Loading } from "./shared/states";
import type { PageProps } from "./types";

const pages = Object.fromEntries(
  Object.entries(import.meta.glob<{ default: ComponentType<PageProps> }>("./*/index.tsx")).map(([path, load]) => [
    path.split("/")[1]!,
    lazy(load),
  ]),
);

export const hasPage = (view: string) => view in pages;

export function RegisteredPage({
  view,
  onTrail,
  ...props
}: PageProps & { view: string; onTrail: (trail: Trail | undefined) => void }) {
  const View = pages[view]!;
  return (
    <TrailContext value={onTrail}>
      <Suspense fallback={<Loading />}>
        <View key={view} {...props} />
      </Suspense>
    </TrailContext>
  );
}
