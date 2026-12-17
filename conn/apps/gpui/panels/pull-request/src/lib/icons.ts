// Bundled superheroicons 16/solid glyphs, copied verbatim from
// `apps/gpui/crates/conn-assets/assets/icons/superhero/16/solid` (see `assets/superhero/PROVENANCE.md`).
import add from "@/assets/superhero/add.svg?raw";
import agent from "@/assets/superhero/agent.svg?raw";
import ai from "@/assets/superhero/ai.svg?raw";
import branch from "@/assets/superhero/branch.svg?raw";
import check from "@/assets/superhero/check.svg?raw";
import checkCircle from "@/assets/superhero/check-circle.svg?raw";
import chevronDown from "@/assets/superhero/chevron-down.svg?raw";
import chevronLeft from "@/assets/superhero/chevron-left.svg?raw";
import chevronUp from "@/assets/superhero/chevron-up.svg?raw";
import circle from "@/assets/superhero/circle.svg?raw";
import circleDashed from "@/assets/superhero/circle-dashed.svg?raw";
import circleDashedDot from "@/assets/superhero/circle-dashed-dot.svg?raw";
import clearCircle from "@/assets/superhero/clear-circle.svg?raw";
import clock from "@/assets/superhero/clock.svg?raw";
import close from "@/assets/superhero/close.svg?raw";
import commentText from "@/assets/superhero/comment-text.svg?raw";
import commit from "@/assets/superhero/commit.svg?raw";
import copy from "@/assets/superhero/copy.svg?raw";
import deviceRotate from "@/assets/superhero/device-rotate.svg?raw";
import edit from "@/assets/superhero/edit.svg?raw";
import errorCircle from "@/assets/superhero/error-circle.svg?raw";
import externalLink from "@/assets/superhero/external-link.svg?raw";
import fileCode from "@/assets/superhero/file-code.svg?raw";
import fileDiff from "@/assets/superhero/file-diff.svg?raw";
import files from "@/assets/superhero/files.svg?raw";
import filter from "@/assets/superhero/filter.svg?raw";
import folderGit from "@/assets/superhero/folder-git.svg?raw";
import layers from "@/assets/superhero/layers.svg?raw";
import lock from "@/assets/superhero/lock.svg?raw";
import merge from "@/assets/superhero/merge.svg?raw";
import moreHorizontal from "@/assets/superhero/more-horizontal.svg?raw";
import pullRequest from "@/assets/superhero/pull-request.svg?raw";
import pullRequestClosed from "@/assets/superhero/pull-request-closed.svg?raw";
import pullRequestDraft from "@/assets/superhero/pull-request-draft.svg?raw";
import react from "@/assets/superhero/react.svg?raw";
import refresh from "@/assets/superhero/refresh.svg?raw";
import reply from "@/assets/superhero/reply.svg?raw";
import search from "@/assets/superhero/search.svg?raw";
import send from "@/assets/superhero/send.svg?raw";
import spinner from "@/assets/superhero/spinner.svg?raw";
import tag from "@/assets/superhero/tag.svg?raw";
import terminal from "@/assets/superhero/terminal.svg?raw";
import thread from "@/assets/superhero/thread.svg?raw";
import unplug from "@/assets/superhero/unplug.svg?raw";
import users from "@/assets/superhero/users.svg?raw";
import warning from "@/assets/superhero/warning.svg?raw";
import wrapLines from "@/assets/superhero/wrap-lines.svg?raw";

export const SUPERHERO_ICONS = {
  add,
  agent,
  ai,
  branch,
  check,
  "check-circle": checkCircle,
  "chevron-down": chevronDown,
  "chevron-left": chevronLeft,
  "chevron-up": chevronUp,
  circle,
  "circle-dashed": circleDashed,
  "circle-dashed-dot": circleDashedDot,
  "clear-circle": clearCircle,
  clock,
  close,
  "comment-text": commentText,
  commit,
  copy,
  "device-rotate": deviceRotate,
  edit,
  "error-circle": errorCircle,
  "external-link": externalLink,
  "file-code": fileCode,
  "file-diff": fileDiff,
  files,
  filter,
  "folder-git": folderGit,
  layers,
  lock,
  merge,
  "more-horizontal": moreHorizontal,
  "pull-request": pullRequest,
  "pull-request-closed": pullRequestClosed,
  "pull-request-draft": pullRequestDraft,
  react,
  refresh,
  reply,
  search,
  send,
  spinner,
  tag,
  terminal,
  thread,
  unplug,
  users,
  warning,
  "wrap-lines": wrapLines,
} as const;

export type SuperheroIconName = keyof typeof SUPERHERO_ICONS;
