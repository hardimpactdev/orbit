// Native Code handoff (`openPullRequestCode`, 6F-6).
//
// Code review happens in Conn's native Code/Diff view, not in this page. The panel only names the
// pull request, the exact `(baseSha, headSha)` comparison it showed, and the file, line and scroll
// position to open. Each host has its own strict parser that refuses unknown keys, so each gets
// its own serializer here and never a superset object:
//
// - Mac: `POST /conn/host-action` with `HostPanelAction::OpenPullRequestCode`
//   (`conn-panel-browser/src/web_host_bridge.rs`, `PullRequestCodeTarget`).
// - iPhone: `window.webkit.messageHandlers.connPanel.postMessage(...)` with
//   `PullRequestCodeHandoff` (`apps/ios/Conn/PullRequestCodeHandoff.swift`), answered
//   `{ opened: true }` by `PanelBridge.handoff`.
//
// A host that does not declare support gets no action: no button, no message.

import {
  dispatchHostAction,
  normalizeTrustedBridgeConfig,
  WEBKIT_HANDLER_NAME,
} from "@/bridge";
import type {
  ConnPanelBridgeConfig,
  ConnPanelContext,
  PullRequestDiffSide,
  ReviewDiffChangeType,
  WebKitMessageHandler,
} from "@/types";

export const OPEN_PULL_REQUEST_CODE = "openPullRequestCode";

/** `PanelBridge.Refusal.unsupported`: this iPhone panel cannot open native code. */
export const IPHONE_UNSUPPORTED_MESSAGE = "This Conn panel cannot open native code.";

/** The pull request and comparison the panel shows. Nothing here is guessed. */
export interface PullRequestCodeIdentity {
  /** The Conn Server project that owns the repository (`PullRequestRef.projectId`). */
  projectId: string;
  /** Provider host, such as `github.com`. */
  host: string | null;
  /** The provider account the panel saw the pull request as. */
  expectedAccountId: string | null;
  /** `owner/name`. */
  repository: string;
  number: number;
  baseSha: string | null;
  headSha: string | null;
}

/** One changed file, as the provider's diff reported it. */
export interface PullRequestCodeFileRef {
  changeType: ReviewDiffChangeType;
  /** Path at `baseSha` (the same as `path` unless the file was renamed). */
  oldPath: string;
  /** Path at `headSha`, or the old path for a deletion. */
  path: string;
  binary: boolean;
}

/** Where to open, and where the panel was so Back can return there. */
export interface PullRequestCodePosition {
  file: PullRequestCodeFileRef;
  /** 1-based line the panel pointed at. */
  line?: number | null;
  /** Which side of the diff `line` is on. */
  side?: PullRequestDiffSide | null;
  /** The panel's scroll offset in pixels. */
  scrollTop?: number | null;
}

/** `HostPanelAction::OpenPullRequestCode`, field for field and in `PullRequestCodeTarget` order. */
export interface MacOpenPullRequestCode {
  action: "openPullRequestCode";
  environmentId: string;
  projectId: string;
  host: string;
  expectedAccountId?: string;
  repository: string;
  number: number;
  baseSha: string;
  headSha: string;
  file: {
    changeType: ReviewDiffChangeType;
    oldPath: string;
    newPath: string;
    binary: boolean;
  };
  line?: number;
  scrollTop?: number;
}

/** `PullRequestCodeHandoff`, field for field and in its `keys` order. */
export interface IPhoneOpenPullRequestCode {
  action: "openPullRequestCode";
  repository: string;
  number: number;
  baseSha: string;
  headSha: string;
  environmentId?: string;
  host?: string;
  expectedAccountId?: string;
  path?: string;
  oldPath?: string;
  line?: number;
  side?: PullRequestDiffSide;
  scrollTop?: number;
}

/** A host that declared it opens pull request code natively. */
export type CodeHandoffHost =
  | { kind: "mac"; bridge: ConnPanelBridgeConfig; environmentId: string }
  | { kind: "iphone"; handler: WebKitMessageHandler };

/** What the page can see about where it runs. Injected in tests. */
export interface PageEnvironment {
  /** `window.location.origin`. */
  origin: string | null;
  /** `window.location.protocol`. */
  protocol: string | null;
  /** Whether this is the top-level document, not a frame. */
  topLevel: boolean;
  /** The iPhone `connPanel` handler, when present. */
  webkitHandler: WebKitMessageHandler | null;
}

export function currentPageEnvironment(): PageEnvironment {
  if (typeof window === "undefined") {
    return { origin: null, protocol: null, topLevel: false, webkitHandler: null };
  }
  let topLevel = false;
  try {
    topLevel = window.top === window.self || window.top === undefined;
  } catch {
    // A cross-origin parent throws on access: this is a frame.
    topLevel = false;
  }
  const handler = window.webkit?.messageHandlers?.[WEBKIT_HANDLER_NAME];
  return {
    origin: window.location?.origin ?? null,
    protocol: window.location?.protocol ?? null,
    topLevel,
    webkitHandler: handler && typeof handler.postMessage === "function" ? handler : null,
  };
}

// ─── Field checks (mirroring the native parsers) ────────────────────────────

const MAX_INT32 = 2_147_483_647;

/** `is_clean_token`: non-empty, at most `max` bytes, no whitespace or control characters. */
function isCleanToken(value: unknown, max: number): value is string {
  return (
    typeof value === "string" &&
    value.length > 0 &&
    new TextEncoder().encode(value).length <= max &&
    !/[\s\p{Cc}]/u.test(value)
  );
}

/** A full 40- or 64-character lowercase hex commit id (`PullRequestRevision.isFull`). */
export function isFullLowercaseSha(value: unknown): value is string {
  return typeof value === "string" && /^(?:[0-9a-f]{40}|[0-9a-f]{64})$/.test(value);
}

/** `owner/name` with the characters both parsers accept. */
function isRepository(value: string): boolean {
  const parts = value.split("/");
  return (
    parts.length === 2 &&
    parts.every((part) => part !== "" && part !== "." && part !== ".." && /^[A-Za-z0-9._-]+$/.test(part))
  );
}

/** `is_repository_path`: relative, no control characters, no empty, `.` or `..` segments. */
function isRepositoryPath(value: string): boolean {
  return (
    value.length > 0 &&
    new TextEncoder().encode(value).length <= 4096 &&
    !/\p{Cc}/u.test(value) &&
    !value.startsWith("/") &&
    value.split("/").every((segment) => segment !== "" && segment !== "." && segment !== "..")
  );
}

function positiveInt(value: unknown): number | null {
  return typeof value === "number" && Number.isInteger(value) && value >= 1 && value <= MAX_INT32
    ? value
    : null;
}

function scrollOffset(value: unknown): number | null {
  if (typeof value !== "number" || !Number.isFinite(value) || value < 0) return null;
  return Math.min(Math.round(value), MAX_INT32);
}

function optionalToken(value: string | null | undefined): string | null {
  const trimmed = value?.trim();
  return trimmed ? trimmed : null;
}

/** The pair both hosts need, or `null` when the panel has no exact comparison to name. */
function revisionOf(identity: PullRequestCodeIdentity): { baseSha: string; headSha: string } | null {
  return isFullLowercaseSha(identity.baseSha) && isFullLowercaseSha(identity.headSha)
    ? { baseSha: identity.baseSha, headSha: identity.headSha }
    : null;
}

/** The Mac file paths for a change type, or `null` when they do not match it. */
function macFile(file: PullRequestCodeFileRef): MacOpenPullRequestCode["file"] | null {
  const { changeType, oldPath, path } = file;
  let out: { oldPath: string; newPath: string };
  switch (changeType) {
    case "change":
      out = { oldPath: path, newPath: path };
      if (oldPath !== path) return null;
      break;
    case "rename-pure":
    case "rename-changed":
      out = { oldPath, newPath: path };
      if (oldPath === path || !isRepositoryPath(oldPath)) return null;
      break;
    case "new":
      out = { oldPath: "", newPath: path };
      break;
    case "deleted":
      out = { oldPath: path, newPath: "" };
      break;
    default:
      return null;
  }
  if (!isRepositoryPath(path)) return null;
  return { changeType, oldPath: out.oldPath, newPath: out.newPath, binary: file.binary === true };
}

// ─── Serializers ────────────────────────────────────────────────────────────

/**
 * The Mac `openPullRequestCode` host action, or `null` when a field the strict
 * `PullRequestCodeTarget` parser needs is missing or invalid. `line` is a line in the new file
 * (the old file for a deletion), so a line on the old side of any other change is not sent.
 */
export function macOpenPullRequestCode(
  environmentId: string,
  identity: PullRequestCodeIdentity,
  position: PullRequestCodePosition,
): MacOpenPullRequestCode | null {
  const revision = revisionOf(identity);
  const projectId = identity.projectId.trim();
  const host = optionalToken(identity.host);
  const account = optionalToken(identity.expectedAccountId);
  const number = positiveInt(identity.number);
  const file = macFile(position.file);
  if (
    !revision ||
    !isCleanToken(environmentId, 256) ||
    !isCleanToken(projectId, 256) ||
    !isCleanToken(host, 253) ||
    (account !== null && !isCleanToken(account, 256)) ||
    !isRepository(identity.repository) ||
    number === null ||
    !file
  ) {
    return null;
  }
  const lineSide = position.file.changeType === "deleted" ? "left" : "right";
  const line =
    positiveInt(position.line) !== null && (position.side ?? "right") === lineSide
      ? (position.line as number)
      : null;
  const scrollTop = scrollOffset(position.scrollTop);

  const action: MacOpenPullRequestCode = {
    action: OPEN_PULL_REQUEST_CODE,
    environmentId,
    projectId,
    host,
    ...(account !== null ? { expectedAccountId: account } : {}),
    repository: identity.repository,
    number,
    baseSha: revision.baseSha,
    headSha: revision.headSha,
    file,
    ...(line !== null ? { line } : {}),
    ...(scrollTop !== null ? { scrollTop } : {}),
  };
  return action;
}

/**
 * The iPhone `openPullRequestCode` message, or `null` when a field the strict
 * `PullRequestCodeHandoff` parser needs is missing or invalid. `oldPath` is sent only for a
 * rename. The iPhone panel has no Conn Server environment in its context, so none is named.
 */
export function iphoneOpenPullRequestCode(
  identity: PullRequestCodeIdentity,
  position: PullRequestCodePosition,
): IPhoneOpenPullRequestCode | null {
  const revision = revisionOf(identity);
  const number = positiveInt(identity.number);
  const host = optionalToken(identity.host);
  const account = optionalToken(identity.expectedAccountId);
  const path = position.file.path;
  if (!revision || number === null || !isRepository(identity.repository) || !isRepositoryPath(path)) {
    return null;
  }
  const renamed =
    (position.file.changeType === "rename-pure" || position.file.changeType === "rename-changed") &&
    position.file.oldPath !== path;
  if (renamed && !isRepositoryPath(position.file.oldPath)) return null;
  const line = positiveInt(position.line);
  const side = position.side === "left" || position.side === "right" ? position.side : null;
  const scrollTop = scrollOffset(position.scrollTop);

  const message: IPhoneOpenPullRequestCode = {
    action: OPEN_PULL_REQUEST_CODE,
    repository: identity.repository,
    number,
    baseSha: revision.baseSha,
    headSha: revision.headSha,
    ...(host !== null ? { host } : {}),
    ...(account !== null ? { expectedAccountId: account } : {}),
    path,
    ...(renamed ? { oldPath: position.file.oldPath } : {}),
    ...(line !== null ? { line } : {}),
    ...(line !== null && side !== null ? { side } : {}),
    ...(scrollTop !== null ? { scrollTop } : {}),
  };
  return message;
}

// ─── Host capability ────────────────────────────────────────────────────────

/**
 * The host that declared native Code support, or `null`.
 *
 * - Mac declares it by giving the page an explicit `environmentId` in `setContext` (the
 *   environment `RightPanel::open_pull_request_code` checks the request against) over a trusted
 *   loopback or same-origin bridge. The opaque `ownerKey` is never parsed for one.
 * - iPhone declares it with its `connPanel` message handler, to the top-level HTTPS document it
 *   granted. A page at any other origin, in a frame, or with an opaque origin gets nothing.
 */
export function codeHandoffHost(
  bridge: ConnPanelBridgeConfig | null,
  context: ConnPanelContext | null,
  page: PageEnvironment = currentPageEnvironment(),
): CodeHandoffHost | null {
  if (!bridge) return null;
  if (bridge.transport === "webkit") {
    if (!page.webkitHandler || !page.topLevel) return null;
    if (page.protocol !== "https:" || !page.origin || page.origin === "null") return null;
    return { kind: "iphone", handler: page.webkitHandler };
  }
  const trusted = normalizeTrustedBridgeConfig(bridge);
  if (!trusted || trusted.url !== bridge.url.replace(/\/+$/, "")) return null;
  const environmentId = context?.environmentId;
  if (!isCleanToken(environmentId, 256)) return null;
  return { kind: "mac", bridge: trusted, environmentId };
}

/** Whether `host` can open `identity`: the exact comparison is known. */
export function canHandOff(host: CodeHandoffHost | null, identity: PullRequestCodeIdentity | null): boolean {
  return host !== null && identity !== null && revisionOf(identity) !== null;
}

/** A handoff the host refused; `unsupported` when the host cannot open native code at all. */
export class CodeHandoffError extends Error {
  readonly unsupported: boolean;

  constructor(message: string, unsupported = false) {
    super(message);
    this.name = "CodeHandoffError";
    this.unsupported = unsupported;
  }
}

/** The payload `host` receives for this position, or `null` when it cannot be expressed. */
export function handoffPayload(
  host: CodeHandoffHost,
  identity: PullRequestCodeIdentity,
  position: PullRequestCodePosition,
): MacOpenPullRequestCode | IPhoneOpenPullRequestCode | null {
  return host.kind === "mac"
    ? macOpenPullRequestCode(host.environmentId, identity, position)
    : iphoneOpenPullRequestCode(identity, position);
}

/** Asks `host` to open the position natively. Resolves once the host accepted it. */
export async function openPullRequestCode(
  host: CodeHandoffHost,
  identity: PullRequestCodeIdentity,
  position: PullRequestCodePosition,
): Promise<void> {
  if (host.kind === "mac") {
    const action = macOpenPullRequestCode(host.environmentId, identity, position);
    if (!action) throw new CodeHandoffError("Conn cannot open this file natively.");
    await dispatchHostAction(host.bridge, { ...action });
    return;
  }
  const message = iphoneOpenPullRequestCode(identity, position);
  if (!message) throw new CodeHandoffError("Conn cannot open this file natively.");
  let raw: unknown;
  try {
    raw = await host.handler.postMessage(message);
  } catch (err) {
    const text =
      typeof err === "string" && err.trim()
        ? err.trim()
        : err instanceof Error && err.message.trim()
          ? err.message.trim()
          : "Conn could not open the code.";
    throw new CodeHandoffError(text, text === IPHONE_UNSUPPORTED_MESSAGE);
  }
  if (!raw || typeof raw !== "object" || (raw as { opened?: unknown }).opened !== true) {
    throw new CodeHandoffError("The Conn host sent an unreadable reply.");
  }
}
