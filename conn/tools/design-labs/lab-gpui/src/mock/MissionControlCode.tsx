// The Code tab of Mission Control's pull request page: the changed files, and the review of one of
// them. The lab draws no patch; the file opens in Conn's own Code view.
import { useState } from "react";
import { Button, IconButton } from "./Button";
import { Glyph } from "./Glyph";
import { LineDiff } from "./MissionControlProperties";
import { Nothing, Row, Rows, TabToolbar } from "./MissionControlRows";
import { ThreadRow } from "./MissionControlThreads";
import type { PullRequestRecord } from "./pullRequestFixture";
import { StateIcon } from "./StateIcon";
import "./MissionControlCode.css";

/** A path whose folders shorten when it is too long, before the file's name does. */
function Path({ children }: { children: string }) {
  const name = children.lastIndexOf("/") + 1;
  return (
    <span className="mc-path" data-tip={children}>
      <span>{children.slice(0, name)}</span>
      <span>{children.slice(name)}</span>
    </span>
  );
}

export function Code({
  pr,
  file,
  onFile,
}: {
  pr: PullRequestRecord;
  file: string;
  onFile: (path: string) => void;
}) {
  const [listed, setListed] = useState(true);
  const [viewed, setViewed] = useState<readonly string[]>([]);
  const files = pr.files ?? [];
  const open = files.find((entry) => entry.path === file) ?? files[0];
  if (!open) return <Nothing>No changed files.</Nothing>;
  const threadsOn = (path: string) => (pr.threads ?? []).filter((thread) => thread.path === path);
  const isViewed = viewed.includes(open.path);
  const threads = threadsOn(open.path);
  return (
    <section aria-label="Code">
      <TabToolbar
        summary={`${files.length} changed ${files.length === 1 ? "file" : "files"} · ${viewed.length} of ${files.length} viewed`}
      >
        <IconButton icon="files" label="Show changed file list" aria-pressed={listed} onClick={() => setListed(!listed)} />
      </TabToolbar>
      <div className="mc-code" data-listed={listed || undefined}>
        {listed && (
          <nav aria-label="Changed files">
            <Rows>
              {files.map((entry) => {
                const waiting = threadsOn(entry.path).filter((thread) => !thread.resolved).length;
                return (
                  <Row
                    key={entry.path}
                    icon={
                      viewed.includes(entry.path) ? <StateIcon state="passed" label="Viewed" /> : <Glyph name="file-diff" />
                    }
                    title={<Path>{entry.path}</Path>}
                    end={
                      <>
                        {waiting > 0 && <span className="mc-warn">{waiting} unresolved</span>}
                        <LineDiff added={entry.added} removed={entry.removed} />
                      </>
                    }
                    current={entry === open}
                    onOpen={() => onFile(entry.path)}
                  />
                );
              })}
            </Rows>
          </nav>
        )}
        <section aria-label={open.path}>
          <header>
            <Path>{open.path}</Path>
            <span className="mc-row-detail">{open.change}</span>
            <Button
              {...(isViewed ? { icon: "check", active: true } : {})}
              onClick={() => setViewed(isViewed ? viewed.filter((path) => path !== open.path) : [...viewed, open.path])}
            >
              {isViewed ? "Viewed" : "Mark as viewed"}
            </Button>
            <Button icon="file-code">Open in Code</Button>
          </header>
          {threads.length ? (
            <Rows label="Review threads on this file">
              {threads.map((thread) => (
                <ThreadRow key={thread.id} thread={thread} title={`Line ${thread.line}`} onOpen={() => {}} />
              ))}
            </Rows>
          ) : (
            <Nothing>No review threads on this file.</Nothing>
          )}
        </section>
      </div>
    </section>
  );
}
