import type { CSSProperties } from "react";
import circleDashedDot from "@/assets/superhero/circle-dashed-dot.svg?raw";
import errorCircle from "@/assets/superhero/error-circle.svg?raw";
import fileDiff from "@/assets/superhero/file-diff.svg?raw";
import merge from "@/assets/superhero/merge.svg?raw";
import pullRequestClosed from "@/assets/superhero/pull-request-closed.svg?raw";
import pullRequestDraft from "@/assets/superhero/pull-request-draft.svg?raw";
import pullRequest from "@/assets/superhero/pull-request.svg?raw";
import {
  deriveProjectIdentity,
  type InboxStatusBadge,
  type SuperheroIconName,
} from "@/lib/prStatus";

const ICONS: Record<SuperheroIconName, string> = {
  "circle-dashed-dot": circleDashedDot,
  "error-circle": errorCircle,
  "file-diff": fileDiff,
  merge,
  "pull-request": pullRequest,
  "pull-request-closed": pullRequestClosed,
  "pull-request-draft": pullRequestDraft,
};

export function SuperheroIcon({
  name,
  size = 16,
  className,
  style,
}: {
  name: SuperheroIconName;
  size?: number;
  className?: string;
  style?: CSSProperties;
}) {
  return (
    <span
      aria-hidden="true"
      className={`inline-flex shrink-0 items-center justify-center [&>svg]:size-full ${className ?? ""}`}
      style={{ width: size, height: size, ...style }}
      // Trusted, bundled superhero/16/solid SVG markup.
      dangerouslySetInnerHTML={{ __html: ICONS[name] }}
    />
  );
}

/** Native thread-list badge geometry (`sidebar/thread_list.rs:85-88,1840-1841` & `panels/tasks`):
 *  `16x16px` (`4px` radius) project tile + `13x13px` circular disc at `top: -5.5px; right: -5.5px`
 *  hosting a `10x10px` superhero/16/solid glyph on an opaque hover-aware cutout background. */
const PROJECT_TILE_PX = 16;
const PROJECT_TILE_RADIUS_PX = 4;
const BADGE_DISC_PX = 13;
const BADGE_GLYPH_PX = 10;
const BADGE_OFFSET_PX = -5.5;

export function ProjectStatusMark({
  repository,
  projectTitle,
  badge,
}: {
  repository: string;
  projectTitle?: string | null;
  badge: InboxStatusBadge;
}) {
  const { text, cssColor } = deriveProjectIdentity(repository, projectTitle);
  return (
    <span
      className="relative mt-[1.5px] inline-flex shrink-0 items-center justify-center overflow-visible"
      style={{ width: PROJECT_TILE_PX, height: PROJECT_TILE_PX }}
    >
      <span
        aria-hidden="true"
        className="flex size-full items-center justify-center font-mono font-bold select-none"
        style={{
          borderRadius: PROJECT_TILE_RADIUS_PX,
          background: `color-mix(in srgb, ${cssColor} 14%, transparent)`,
          color: cssColor,
          fontSize: 8.32,
          lineHeight: `${PROJECT_TILE_PX}px`,
        }}
      >
        {text}
      </span>
      <span
        role="img"
        aria-label={badge.label}
        title={badge.label}
        data-pr-status={badge.key}
        className="pr-status-disc pointer-events-none absolute flex items-center justify-center rounded-full"
        style={{
          top: BADGE_OFFSET_PX,
          right: BADGE_OFFSET_PX,
          width: BADGE_DISC_PX,
          height: BADGE_DISC_PX,
        }}
      >
        <SuperheroIcon
          name={badge.icon}
          size={BADGE_GLYPH_PX}
          className={badge.turns ? "pr-badge-turn" : undefined}
          style={{ color: badge.color }}
        />
      </span>
    </span>
  );
}
