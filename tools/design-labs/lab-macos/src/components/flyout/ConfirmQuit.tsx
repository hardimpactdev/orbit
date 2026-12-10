import { useEffect } from "react";
import type { ManagedTool } from "../../data";
import { ToolIcon } from "./icons";

// Asks before an update quits open apps. A pop-up over the panel: the apps that will quit,
// one or two sentences, then Cancel (Escape) before the primary action (Return), as in KitSheet.

export function ConfirmQuit({
  apps,
  onCancel,
  onConfirm,
}: {
  apps: ManagedTool[];
  onCancel: () => void;
  onConfirm: () => void;
}) {
  useEffect(() => {
    const key = (e: KeyboardEvent) => {
      if (e.key === "Escape") onCancel();
      if (e.key === "Enter") onConfirm();
    };
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  }, [onCancel, onConfirm]);

  const names = apps.map((a) => a.title);
  const list = names.length === 1 ? names[0] : `${names.slice(0, -1).join(", ")} and ${names.at(-1)}`;
  const one = apps.length === 1;

  return (
    <div className="absolute inset-0 z-40 flex items-center justify-center bg-black/35 p-6" onClick={onCancel}>
      <div
        role="dialog"
        aria-modal="true"
        aria-labelledby="confirm-quit-title"
        onClick={(e) => e.stopPropagation()}
        className="kit-settle w-full rounded-[14px] border-[0.5px] border-kit-separator bg-kit-surface p-5 text-center shadow-[0_16px_40px_rgba(0,0,0,0.35)]"
      >
        <div className="flex justify-center gap-2">
          {apps.map((app) => (
            <span key={app.name} className="scale-[1.35]">
              <ToolIcon name={app.name} />
            </span>
          ))}
        </div>
        <h3 id="confirm-quit-title" className="mt-5 text-[13px] leading-[16px] font-semibold">
          Quit {list} to update?
        </h3>
        <p className="mt-1.5 text-[12px] leading-[16px] text-kit-secondary">
          {one ? `${list} is open.` : `${list} are open.`} Orbit quits {one ? "it" : "them"}, installs the update and
          opens {one ? "it" : "them"} again. Save your work first.
        </p>
        <div className="mt-5 grid grid-cols-2 gap-2">
          <button
            type="button"
            onClick={onCancel}
            className="h-[30px] rounded-full border-[0.5px] border-kit-border bg-kit-raised text-[12px] font-medium shadow-[0_0.5px_1.5px_var(--kit-raised-shadow)] hover:brightness-[1.06]"
          >
            Cancel
          </button>
          <button
            type="button"
            onClick={onConfirm}
            className="h-[30px] rounded-full bg-kit-ink text-[12px] font-medium text-kit-on-ink hover:opacity-90"
          >
            Quit and Update
          </button>
        </div>
      </div>
    </div>
  );
}
