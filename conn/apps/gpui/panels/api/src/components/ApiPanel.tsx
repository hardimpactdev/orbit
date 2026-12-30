import { useEffect, useState } from "react";

import { installSendShortcut, sendActiveDraft } from "@/bridge";
import { ApiRequestEditor, type EditorTab } from "@/components/ApiRequestEditor";
import { ApiResponseView } from "@/components/ApiResponseView";
import { Bar, BarButton, BarDivider, BarGroup, PlayButton } from "@/components/chrome";
import {
  Menu,
  MenuItem,
  MenuPopup,
  MenuRadioGroup,
  MenuRadioItem,
  MenuSeparator,
  MenuTrigger,
} from "@/components/ui/menu";
import { Tooltip, TOOLTIP_DELAY_MS, TooltipProvider } from "@/components/ui/tooltip";
import { SENDING_TEXT } from "@/lib/responseView";
import { apiRequestLabel } from "@/lib/utils";
import { useApiPanelStore } from "@/store/apiStore";
import { API_METHODS, type ApiRequestDraft } from "@/types";

export function ApiPanel() {
  const [editorTab, setEditorTab] = useState<EditorTab>("headers");
  useEffect(() => installSendShortcut(window, sendActiveDraft), []);
  const bridge = useApiPanelStore((state) => state.bridge);
  const activeOwnerKey = useApiPanelStore((state) => state.activeOwnerKey);
  const bucket = useApiPanelStore((state) => state.byOwner[state.activeOwnerKey]);
  const requests = bucket?.tabs ?? [];
  const selected =
    requests.find((request) => request.id === bucket?.activeTabId) ?? requests[0] ?? null;
  const result = useApiPanelStore((state) => (selected ? state.results[selected.id] : undefined));

  const addTab = useApiPanelStore((state) => state.addTab);
  const duplicateTab = useApiPanelStore((state) => state.duplicateTab);
  const selectTab = useApiPanelStore((state) => state.selectTab);
  const closeTab = useApiPanelStore((state) => state.closeTab);
  const updateTab = useApiPanelStore((state) => state.updateTab);
  const updateUrl = useApiPanelStore((state) => state.updateUrl);
  const updateParams = useApiPanelStore((state) => state.updateParams);

  if (!selected) return null;

  const sending = result?.sending ?? false;
  const canSend = selected.url.trim() !== "";

  const patchSelected = (patch: Partial<ApiRequestDraft>) => {
    updateTab(activeOwnerKey, selected.id, patch);
  };

  const handleSend = () => {
    if (!sending && canSend) void sendActiveDraft();
  };

  return (
    <TooltipProvider delay={TOOLTIP_DELAY_MS}>
      <div className="flex h-full min-h-0 flex-col bg-background text-ui text-foreground">
        <Bar role="toolbar" aria-label="Request toolbar">
          <BarGroup>
            <Menu>
              <Tooltip
                label="Saved requests"
                render={
                  <MenuTrigger render={<BarButton icon="list" aria-label="Saved requests" />} />
                }
              />
              <MenuPopup>
                {requests.map((request) => (
                  <MenuItem
                    key={request.id}
                    checked={request.id === selected.id}
                    onClick={() => selectTab(activeOwnerKey, request.id)}
                  >
                    {apiRequestLabel(request)}
                  </MenuItem>
                ))}
                <MenuSeparator />
                <MenuItem onClick={() => addTab(activeOwnerKey)}>New request</MenuItem>
                <MenuItem onClick={() => duplicateTab(activeOwnerKey, selected.id)}>
                  Duplicate
                </MenuItem>
                <MenuItem onClick={() => closeTab(activeOwnerKey, selected.id)}>Delete</MenuItem>
                <MenuSeparator />
                <MenuItem onClick={() => setEditorTab("params")}>Query parameters</MenuItem>
                <MenuItem onClick={() => setEditorTab("auth")}>Authentication</MenuItem>
              </MenuPopup>
            </Menu>
          </BarGroup>

          <BarGroup className="flex-1">
            <Menu>
              <MenuTrigger
                render={
                  <BarButton caret aria-label="HTTP method" className="pe-0.5 text-foreground" />
                }
              >
                {selected.method}
              </MenuTrigger>
              <MenuPopup>
                <MenuRadioGroup
                  value={selected.method}
                  onValueChange={(method) => patchSelected({ method: String(method) })}
                >
                  {API_METHODS.map((method) => (
                    <MenuRadioItem key={method} value={method}>
                      {method}
                    </MenuRadioItem>
                  ))}
                </MenuRadioGroup>
              </MenuPopup>
            </Menu>
            <BarDivider />
            <label className="flex h-full min-w-0 flex-1 cursor-text items-center ps-1.5 pe-[9px]">
              <input
                value={selected.url}
                onChange={(event) => updateUrl(activeOwnerKey, selected.id, event.target.value)}
                onKeyDown={(event) => {
                  if (
                    event.key === "Enter" &&
                    !event.metaKey &&
                    !event.ctrlKey &&
                    !event.nativeEvent.isComposing
                  ) {
                    event.preventDefault();
                    handleSend();
                  }
                }}
                placeholder="https://app.test/api/users"
                aria-label="Request URL"
                spellCheck={false}
                autoComplete="off"
                className="w-full min-w-0 bg-transparent text-ellipsis text-foreground outline-none placeholder:text-muted-foreground"
              />
            </label>
          </BarGroup>

          <Tooltip
            label={
              sending ? SENDING_TEXT : bridge ? "Send (⌘↵) via Conn" : "Send (⌘↵) via browser fetch"
            }
            render={
              <PlayButton
                aria-label="Send request"
                running={sending}
                off={!canSend}
                onClick={handleSend}
              />
            }
          />
        </Bar>

        <div className="flex min-h-0 flex-1 flex-col">
          <ApiRequestEditor
            key={selected.id}
            request={selected}
            tab={editorTab}
            setTab={setEditorTab}
            onChange={patchSelected}
            onParamsChange={(params) => updateParams(activeOwnerKey, selected.id, params)}
          />
          <ApiResponseView
            key={`response:${selected.id}`}
            response={result?.response ?? null}
            sending={sending}
          />
        </div>
      </div>
    </TooltipProvider>
  );
}
