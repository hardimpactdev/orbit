// Copies the value before it, and says so with a check until the pointer leaves.
import { useState } from "react";
import { copyFeedText } from "../../../../../lab-ios/src/components/copyFeedText";
import { InlineIconButton } from "../../Button";

export function Copy({ value, label }: { value: string; label: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <InlineIconButton
      icon={copied ? "check" : "copy"}
      label={label}
      data-tip={copied ? "Copied" : label}
      onClick={async () => setCopied(await copyFeedText(value))}
      onPointerLeave={() => setCopied(false)}
      onBlur={() => setCopied(false)}
    />
  );
}
