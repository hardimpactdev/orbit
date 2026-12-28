// Text that is edited where it stands: a pull request's title and its description.
import { useRef, useState, type KeyboardEvent, type MouseEvent } from "react";
import { TextArea } from "./Field";
import { useLabChoice } from "./labState";
import { DetailNotice, FormActions } from "./MissionControlPage";
import { Prose } from "./MissionControlProse";
import "./MissionControlEditable.css";

/** A text that is saved in the background: the new one shows at once, and stays when saving fails. */
export interface SavedText {
  readonly value: string;
  readonly failed: boolean;
  /** Resolves to whether it was saved. */
  readonly save: (text: string) => Promise<boolean>;
  /** Back to what was saved last. */
  readonly restore: () => void;
}
export function useSavedText(initial: string): SavedText {
  const outcome = useLabChoice("Mission Control", "saving", "Saving an edit", ["works", "slow", "fails"]);
  const [saved, setSaved] = useState(initial);
  const [value, setValue] = useState(initial);
  const [failed, setFailed] = useState(false);
  return {
    value,
    failed,
    async save(text) {
      setValue(text);
      setFailed(false);
      if (text === saved) return true;
      await new Promise((done) => setTimeout(done, outcome === "slow" ? 3000 : 150));
      if (outcome === "fails") setFailed(true);
      else setSaved(text);
      return outcome !== "fails";
    },
    restore() {
      setValue(saved);
      setFailed(false);
    },
  };
}

/** The page's title. A click edits it with the letters where they are: Enter or a click outside
 *  saves, Escape goes back. */
export function EditableTitle({ text }: { text: SavedText }) {
  const leaving = useRef(false);
  function leave(field: HTMLElement, save: boolean) {
    const next = field.textContent!.replace(/\s+/g, " ").trim();
    if (save && next) void text.save(next);
    else text.restore();
    // React knows the text it wrote, not what was typed since.
    if (!save || !next) field.textContent = text.value;
  }
  return (
    <h2>
      <span
        role="textbox"
        aria-label="Title"
        aria-invalid={text.failed || undefined}
        className="mc-editable-title"
        contentEditable="plaintext-only"
        suppressContentEditableWarning
        spellCheck={false}
        onKeyDown={(event) => {
          if (event.key !== "Enter" && event.key !== "Escape") return;
          event.preventDefault();
          leaving.current = true;
          leave(event.currentTarget, event.key === "Enter");
          event.currentTarget.blur();
          getSelection()?.removeAllRanges();
        }}
        onBlur={(event) => {
          if (!leaving.current) leave(event.currentTarget, true);
          leaving.current = false;
        }}
      >
        {text.value}
      </span>
    </h2>
  );
}

const NotSaved = () => (
  <DetailNotice tone="error" lead="Not saved.">
    Orbit did not answer. Your text is still here; save it again, or press Escape to go back.
  </DetailNotice>
);
/** Under a title that could not be saved. */
export const titleProblem = (text: SavedText) => text.failed && <NotSaved />;

/** Written text that a click turns into its source, in the same place. Links, checkboxes and a
 *  selection keep their own clicks. The draft stays until it is saved or cancelled. */
export function EditableProse({
  label,
  text,
  draft,
  onDraft,
  empty,
}: {
  label: string;
  text: SavedText;
  draft: string | null;
  onDraft: (draft: string | null) => void;
  empty: string;
}) {
  const edit = () => onDraft(text.value);
  if (draft === null)
    return (
      <>
        <div
          className="mc-editable-prose"
          role="group"
          tabIndex={0}
          aria-label={`${label}. Press Enter to edit.`}
          onClick={(event: MouseEvent<HTMLElement>) => {
            if ((event.target as Element).closest("a, button") || getSelection()?.isCollapsed === false) return;
            edit();
          }}
          onKeyDown={(event: KeyboardEvent<HTMLElement>) => {
            if (event.key !== "Enter" || event.target !== event.currentTarget) return;
            event.preventDefault();
            edit();
          }}
        >
          {text.value.trim() ? (
            <Prose source={text.value} onChange={(source) => void text.save(source)} />
          ) : (
            <p className="mc-quiet">{empty}</p>
          )}
        </div>
        {text.failed && <NotSaved />}
      </>
    );
  const cancel = () => {
    text.restore();
    onDraft(null);
  };
  async function save() {
    onDraft(null);
    // What could not be saved is a draft again.
    if (!(await text.save(draft!))) onDraft(draft);
  }
  return (
    <form
      className="mc-editable-form"
      onSubmit={(event) => {
        event.preventDefault();
        void save();
      }}
      onKeyDown={(event) => {
        if (event.key === "Escape") cancel();
        if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) void save();
      }}
    >
      <TextArea label={label} value={draft} autoFocus onChange={(event) => onDraft(event.target.value)} />
      {text.failed && <NotSaved />}
      <FormActions confirm="Save" onCancel={cancel} />
    </form>
  );
}
