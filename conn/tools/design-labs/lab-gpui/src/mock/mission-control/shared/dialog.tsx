// A form, or a question, over the page. The page opens it by rendering it and closes it by no longer doing so.
import { useEffect, useRef, type ReactNode } from "react";
import { Button } from "../../Button";
import { Icon } from "../../Icon";
import "./shared.css";

/** The foot: a confirm that submits beside Cancel, or buttons of your own. */
type Foot =
  | {
      /** The button that does it, named after what it does. */
      confirm: string;
      /** By the button, or Enter in a field. */
      onSubmit: () => void;
      actions?: undefined;
    }
  | { /** In place of Cancel and the confirm: a dialog that only shows. */ actions: ReactNode; confirm?: undefined; onSubmit?: undefined };

export function Dialog({
  title,
  confirm,
  actions,
  cancel = "Cancel",
  disabled = false,
  busy = false,
  destructive = false,
  wide = false,
  error,
  onSubmit,
  onClose,
  children,
}: Foot & {
  title: string;
  cancel?: string;
  /** While the form cannot be sent. */
  disabled?: boolean;
  /** While it is being done: nothing can be pressed. */
  busy?: boolean;
  destructive?: boolean;
  wide?: boolean;
  /** Why it did not work. The dialog stays. */
  error?: string | undefined;
  /** Asks to close, by Cancel or Escape. Ask first, or stop rendering the dialog. */
  onClose: () => void;
  children?: ReactNode;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  // Modal while it is rendered; closing gives the focus back
  useEffect(() => {
    const element = dialog.current!;
    element.showModal();
    // A form starts in its first text field; `autoFocus` would run before the dialog is open
    element.querySelector<HTMLElement>("input:not([type=checkbox], [type=radio], :disabled), textarea:enabled")?.focus();
    return () => element.close();
  }, []);
  const ask = () => !busy && onClose();
  return (
    <dialog
      ref={dialog}
      className="mcx-dialog"
      data-wide={wide || undefined}
      aria-label={title}
      // Escape is taken here: the browser closes on a second one even when the first was refused.
      onKeyDown={(event) => {
        if (event.key !== "Escape" || event.defaultPrevented) return;
        if (event.currentTarget.querySelector(":popover-open")) return;
        event.preventDefault();
        event.stopPropagation();
        ask();
      }}
      onCancel={(event) => {
        if (event.target !== event.currentTarget) return;
        event.preventDefault();
        ask();
      }}
    >
      <form
        onSubmit={(event) => {
          event.preventDefault();
          // A dialog opened over this one sends only itself
          event.stopPropagation();
          if (!disabled && !busy) onSubmit?.();
        }}
      >
        <h3>{title}</h3>
        <div className="mcx-dialog-body">{children}</div>
        {error && (
          <p className="mcx-dialog-error" role="alert">
            {error}
          </p>
        )}
        <div className="mcx-dialog-actions">
          {actions ?? (
            <>
              <Button onClick={ask} disabled={busy}>
                {cancel}
              </Button>
              <Button type="submit" variant={destructive ? "destructive" : "primary"} disabled={disabled || busy} aria-busy={busy || undefined}>
                {busy && (
                  <span className="mcx-dialog-busy">
                    <Icon name="spinner" />
                  </span>
                )}
                {confirm}
              </Button>
            </>
          )}
        </div>
      </form>
    </dialog>
  );
}
