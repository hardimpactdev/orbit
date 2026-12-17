import type { CSSProperties } from "react";
import add from "@/assets/superhero/add.svg?raw";
import blocked from "@/assets/superhero/blocked.svg?raw";
import check from "@/assets/superhero/check.svg?raw";
import checkCircle from "@/assets/superhero/check-circle.svg?raw";
import circleDashedDot from "@/assets/superhero/circle-dashed-dot.svg?raw";
import circleDot from "@/assets/superhero/circle-dot.svg?raw";
import close from "@/assets/superhero/close.svg?raw";
import comment from "@/assets/superhero/comment.svg?raw";
import copy from "@/assets/superhero/copy.svg?raw";
import errorCircle from "@/assets/superhero/error-circle.svg?raw";
import externalLink from "@/assets/superhero/external-link.svg?raw";
import layers from "@/assets/superhero/layers.svg?raw";
import link from "@/assets/superhero/link.svg?raw";
import merge from "@/assets/superhero/merge.svg?raw";
import moreHorizontal from "@/assets/superhero/more-horizontal.svg?raw";
import pullRequest from "@/assets/superhero/pull-request.svg?raw";
import pullRequestClosed from "@/assets/superhero/pull-request-closed.svg?raw";
import pullRequestDraft from "@/assets/superhero/pull-request-draft.svg?raw";
import refresh from "@/assets/superhero/refresh.svg?raw";
import show from "@/assets/superhero/show.svg?raw";
import spinner from "@/assets/superhero/spinner.svg?raw";
import unlink from "@/assets/superhero/unlink.svg?raw";
import unplug from "@/assets/superhero/unplug.svg?raw";
import type { IconName } from "@/lib/presentation";

// The superheroicons 16/solid glyphs Conn draws for linked pull requests and issues
// (`superhero/<name>.svg`), bundled so the panel needs no host assets. They paint in `currentColor`.
const ICONS: Record<IconName, string> = {
  add,
  blocked,
  check,
  "check-circle": checkCircle,
  "circle-dashed-dot": circleDashedDot,
  "circle-dot": circleDot,
  close,
  comment,
  copy,
  "error-circle": errorCircle,
  "external-link": externalLink,
  layers,
  link,
  merge,
  "more-horizontal": moreHorizontal,
  "pull-request": pullRequest,
  "pull-request-closed": pullRequestClosed,
  "pull-request-draft": pullRequestDraft,
  refresh,
  show,
  spinner,
  unlink,
  unplug,
};

export function Icon({
  name,
  size = 16,
  className,
  style,
}: {
  name: IconName;
  size?: number;
  className?: string;
  style?: CSSProperties;
}) {
  return (
    <span
      aria-hidden
      className={`inline-flex shrink-0 items-center justify-center [&>svg]:block [&>svg]:size-full ${className ?? ""}`}
      style={{ width: size, height: size, ...style }}
      // Trusted, bundled SVG markup.
      dangerouslySetInnerHTML={{ __html: ICONS[name] }}
    />
  );
}
