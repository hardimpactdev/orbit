// Loading, failing and having nothing. For a page without anything, `EmptyState`; for an empty list in a page,
// `Nothing`.
import { EmptyState } from "../../EmptyState";
import { StateIcon } from "../../StateIcon";
import "./shared.css";

export const Loading = ({ label = "Loading…" }: { label?: string }) => (
  <p className="mcx-loading" role="status">
    <StateIcon state="running" />
    {label}
  </p>
);

export const Failed = ({ title, message, retry }: { title: string; message: string; retry?: () => void }) => (
  <div role="alert">
    <EmptyState icon="warning" title={title} {...(retry && { action: { label: "Try again", icon: "refresh", onClick: retry } })}>
      {message}
    </EmptyState>
  </div>
);
