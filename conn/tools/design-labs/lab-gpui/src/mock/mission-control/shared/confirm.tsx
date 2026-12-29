// Asks before something that cannot be undone, over the page.
import { useState, type ReactNode } from "react";
import { Dialog } from "./dialog";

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
  const close = () => setQuestion(null);
  return {
    ask: setQuestion,
    view: question && (
      <Dialog
        title={question.title}
        confirm={question.confirm}
        destructive={question.destructive ?? false}
        onClose={close}
        onSubmit={() => {
          close();
          question.run();
        }}
      >
        {question.body}
      </Dialog>
    ),
  };
}
