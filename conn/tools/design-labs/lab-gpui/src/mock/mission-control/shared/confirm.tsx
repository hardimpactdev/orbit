// Asks before something that cannot be undone, over the page.
import { useEffect, useRef, useState, type ReactNode } from "react";
import { Button } from "../../Button";
import "./shared.css";

export interface Question {
  readonly title: string;
  readonly body: ReactNode;
  /** The button that does it, named after what it does. */
  readonly confirm: string;
  readonly destructive?: boolean;
  readonly run: () => void;
}

export function useConfirm() {
  const [question, setQuestion] = useState<Question | null>(null);
  const dialog = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    if (question && !dialog.current!.open) dialog.current!.showModal();
  }, [question]);
  const close = () => setQuestion(null);
  return {
    ask: setQuestion,
    view: question && (
      <dialog ref={dialog} className="mcx-dialog" aria-label={question.title} onClose={close}>
        <h3>{question.title}</h3>
        <div>{question.body}</div>
        <div className="mcx-dialog-actions">
          <Button onClick={close}>Cancel</Button>
          <Button
            variant={question.destructive ? "destructive" : "primary"}
            onClick={() => {
              close();
              question.run();
            }}
          >
            {question.confirm}
          </Button>
        </div>
      </dialog>
    ),
  };
}
