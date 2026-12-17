import { useCallback, useRef, useState } from "react";
import { Tool } from "@/components/Icon";
import { REACTION_OPTIONS, reactionEmoji } from "@/lib/prLogic";
import { useDismiss } from "@/lib/useDismiss";
import type { IssueReaction, IssueReactionContent } from "@/types";

interface ReactionsBarProps {
  reactions?: IssueReaction[];
  enabled: boolean;
  onToggle: (content: IssueReactionContent, reacted: boolean) => void;
}

export function ReactionsBar({ reactions = [], enabled, onToggle }: ReactionsBarProps) {
  const [pickerOpen, setPickerOpen] = useState(false);
  const pickerRef = useRef<HTMLDivElement>(null);
  const closePicker = useCallback(() => setPickerOpen(false), []);
  useDismiss(pickerOpen, pickerRef, closePicker);

  const visible = reactions.filter((r) => r.count > 0);
  if (!enabled && visible.length === 0) return null;

  return (
    <div className="pr-reactions">
      {visible.map((reaction) => (
        <button
          key={reaction.content}
          type="button"
          className="pr-reaction"
          disabled={!enabled}
          aria-pressed={reaction.viewerHasReacted}
          title={reaction.actors.length > 0 ? reaction.actors.join(", ") : reaction.content}
          onClick={() => onToggle(reaction.content, !reaction.viewerHasReacted)}
        >
          <span>{reactionEmoji(reaction.content)}</span>
          <span>{reaction.count}</span>
        </button>
      ))}
      {enabled && (
        <div className="pr-anchor" ref={pickerRef}>
          <Tool
            icon="react"
            label="Add reaction"
            aria-expanded={pickerOpen}
            onClick={() => setPickerOpen((open) => !open)}
          />
          {pickerOpen && (
            <div className="pr-menu pr-reaction-picker" data-align="start" role="menu">
              {REACTION_OPTIONS.map((opt) => {
                const existing = reactions.find((r) => r.content === opt.content);
                const next = !(existing?.viewerHasReacted ?? false);
                return (
                  <button
                    key={opt.content}
                    type="button"
                    role="menuitemcheckbox"
                    aria-checked={existing?.viewerHasReacted ?? false}
                    aria-pressed={existing?.viewerHasReacted ?? false}
                    title={opt.label}
                    onClick={() => {
                      setPickerOpen(false);
                      onToggle(opt.content, next);
                    }}
                  >
                    {opt.emoji}
                  </button>
                );
              })}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
