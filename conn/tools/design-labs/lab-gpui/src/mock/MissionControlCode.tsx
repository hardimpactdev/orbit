// The Code tab of Mission Control's pull request page: the changed files, and the review of one of
// them. The lab draws no patch; the file opens in Conn's own Code view.
import { useState } from "react";
import { Glyph } from "./Glyph";
import { LineDiff } from "./MissionControlProperties";
import { Nothing, Row, Rows } from "./MissionControlRows";
import { ThreadRow } from "./MissionControlThreads";
import { PanelBar, PanelBarButton, PanelBarGroup, PanelBarSpacer, PanelBarText } from "./PanelBar";
import type { PullRequestRecord } from "./pullRequestFixture";
import { StateIcon } from "./StateIcon";
import "./MissionControlCode.css";

/** A path whose folders shorten when it is too long, before the file's name does. */
export function Path({ children }: { children: string }) {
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
      <PanelBar line label="Code toolbar" className="mc-tab-bar">
        <PanelBarText>
          {listed ? (
            `${files.length} changed ${files.length === 1 ? "file" : "files"} · ${viewed.length} of ${files.length} viewed`
          ) : (
            // Without the list nothing else says which file this is.
            <span className="mc-open-file">
              <Path>{open.path}</Path>
              <span>{open.change}</span>
            </span>
          )}
        </PanelBarText>
        <PanelBarSpacer />
        <PanelBarGroup>
          <PanelBarButton
            icon={isViewed ? "check" : "show"}
            label={isViewed ? "Viewed" : "Mark as viewed"}
            data-tip={isViewed ? "Viewed" : "Mark as viewed"}
            data-on={isViewed}
            onClick={() => setViewed(isViewed ? viewed.filter((path) => path !== open.path) : [...viewed, open.path])}
          >
            <span className="lab-if-wide">{isViewed ? "Viewed" : "Mark as viewed"}</span>
          </PanelBarButton>
          <PanelBarButton icon="file-code" label="Open in Code" data-tip="Open in Code">
            <span className="lab-if-wide">Open in Code</span>
          </PanelBarButton>
          <PanelBarButton
            icon="files"
            label="Show changed file list"
            aria-pressed={listed}
            onClick={() => setListed(!listed)}
          />
        </PanelBarGroup>
      </PanelBar>
      <div className="mc-code" data-listed={listed || undefined}>
        {listed && (
          <nav className="side-list" aria-label="Changed files">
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
          {listed && (
            <div className="mc-file-head">
              <Glyph name="file-diff" />
              <strong>
                <Path>{open.path}</Path>
              </strong>
              <LineDiff added={open.added} removed={open.removed} />
            </div>
          )}
          <h3>Review threads</h3>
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
