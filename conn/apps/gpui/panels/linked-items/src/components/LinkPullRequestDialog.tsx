import { type FormEvent, type KeyboardEvent, useId, useRef } from "react";
import type { LinkInputResolution } from "@/types";
import { IconButton, PillButton } from "./chrome";

/**
 * The Link pull request dialog: a 12px-radius popover card over a scrim, an 8px-radius field and
 * pill buttons. Tab stays inside the card; Escape and the scrim close it unless a link is pending.
 */
export function LinkPullRequestDialog({
  input,
  dirty,
  pending,
  error,
  resolution,
  repository,
  onInputChange,
  onAttempt,
  onCancel,
  onSubmit,
}: {
  input: string;
  dirty: boolean;
  pending: boolean;
  error: string | null;
  resolution: LinkInputResolution;
  repository: string | null;
  onInputChange: (value: string) => void;
  /** Enter was pressed: show why the input cannot be linked yet, as the disabled Link button
   *  blocks the form's own submit. */
  onAttempt: () => void;
  onCancel: () => void;
  onSubmit: (event: FormEvent) => void;
}) {
  const titleId = useId();
  const descriptionId = useId();
  const statusId = useId();
  const cardRef = useRef<HTMLFormElement | null>(null);
  const invalid = (dirty && resolution.kind === "error") || Boolean(error);

  const trapTab = (event: KeyboardEvent<HTMLFormElement>) => {
    if (event.key !== "Tab") return;
    const focusable = Array.from(
      cardRef.current?.querySelectorAll<HTMLElement>("button:not([disabled]), input:not([disabled])") ?? [],
    );
    if (focusable.length === 0) return;
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last?.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first?.focus();
    }
  };

  return (
    <div
      onClick={() => {
        if (!pending) onCancel();
      }}
      className="absolute inset-0 z-30 flex items-center justify-center p-4"
      style={{ background: "var(--scrim)" }}
    >
      <form
        ref={cardRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        aria-describedby={descriptionId}
        onClick={(event) => event.stopPropagation()}
        onKeyDown={trapTab}
        onSubmit={onSubmit}
        className="w-full max-w-[380px] rounded-xl border border-foreground/8 bg-popover p-4 text-popover-foreground"
        style={{ boxShadow: "var(--dialog-shadow)" }}
      >
        <div className="mb-1.5 flex items-center justify-between gap-2">
          <h2 id={titleId} className="m-0 text-sm font-medium">
            Link pull request
          </h2>
          <IconButton icon="close" label="Close" disabled={pending} onClick={onCancel} className="-me-1" />
        </div>
        <p id={descriptionId} className="m-0 mb-3 text-ui leading-[19px] text-muted-foreground">
          Paste a GitHub, GitLab, Bitbucket, Forgejo, or Azure DevOps pull request URL
          {repository ? `, or enter #number for ${repository}.` : "."}
        </p>
        <input
          autoFocus
          type="text"
          value={input}
          disabled={pending}
          spellCheck={false}
          autoComplete="off"
          aria-label="Pull request URL or number"
          aria-invalid={invalid || undefined}
          aria-describedby={statusId}
          onChange={(event) => onInputChange(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === "Enter") onAttempt();
          }}
          placeholder={repository ? "https://… or #123" : "https://github.com/owner/repo/pull/123"}
          className="h-8 w-full rounded-lg border border-shell-divider-header bg-shell-field px-2.5 text-ui text-foreground outline-none placeholder:text-muted-foreground focus:border-ring focus-visible:outline-none disabled:opacity-60 aria-invalid:border-destructive"
          style={{ boxShadow: "none" }}
        />
        <div id={statusId} aria-live="polite" className="min-h-4 pt-2 text-xs leading-4">
          {resolution.kind === "resolved" && !error ? (
            <span className="block truncate" style={{ color: "var(--success-foreground)" }}>
              Will link {resolution.parsed.repository}#{resolution.parsed.number}
            </span>
          ) : null}
          {dirty && resolution.kind === "error" && !error ? (
            <span style={{ color: "var(--destructive-foreground)" }}>{resolution.message}</span>
          ) : null}
          {error ? <span style={{ color: "var(--destructive-foreground)" }}>{error}</span> : null}
        </div>
        <div className="mt-3 flex justify-end gap-2">
          <PillButton disabled={pending} onClick={onCancel}>
            Cancel
          </PillButton>
          <PillButton
            type="submit"
            variant="primary"
            disabled={pending || resolution.kind !== "resolved"}
          >
            {pending ? "Linking…" : "Link"}
          </PillButton>
        </div>
      </form>
    </div>
  );
}
