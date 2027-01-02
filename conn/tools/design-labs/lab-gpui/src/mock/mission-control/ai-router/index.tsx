// The AI router page: what the models took and when a limit runs out, then the providers whose accounts Orbit pools and
// how much of their limits is used.
import { Fragment, useEffect, useState } from "react";
import {
  EmptyState,
  Failed,
  Icon,
  Loading,
  Missing,
  Page,
  PanelBarButton,
  Status,
  Table,
  useLabChoice,
  type PageProps,
} from "../shared";
import { Ahead } from "../recording/Ahead";
import { PeriodFilter, useFleet, useLinks, useRowState } from "../recording/fleet";
import { limitsOf, NOW, outlooks, providersIn } from "../recording/outlook";
import { Recording } from "../recording/Recording";
import { tokensOf } from "../recording/provider";
import { rowsOn } from "../recording/Rows";
import type { Pointed } from "../recording/tracks";
import { moment } from "../recording/words";
import { COLLECTED_AT, type Provider } from "./fixture";
import { ProviderDetail } from "./ProviderDetail";
import { limitColumns, limitWords } from "./limits";
import "./ai-router.css";

const STATES = ["ready", "loading", "error", "empty", "extension loading", "extension off", "not set up", "switch fails"];

/** How many accounts a provider has, and what is not as it was meant: those that could not be read, or are off. */
function accountsOf({ accounts }: Provider) {
  const unread = accounts.filter((account) => !account.disabled && account.error).length;
  const on = accounts.filter((account) => !account.disabled).length;
  if (unread) return { words: `${unread} of ${accounts.length} not read`, wrong: true };
  return { words: on < accounts.length ? `${on} of ${accounts.length} on` : String(accounts.length), wrong: false };
}
function Accounts({ provider }: { provider: Provider }) {
  const { words, wrong } = accountsOf(provider);
  return wrong ? <Status state="attention">{words}</Status> : words;
}

export default function AiRouterPage({ item, open }: PageProps) {
  const state = useLabChoice("Mission Control", "aiRouterState", "AI router", STATES);
  const [search, setSearch] = useState("");
  const [retried, setRetried] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [refreshed, setRefreshed] = useState(false);
  /** The accounts that were switched, by whether they are off now. */
  const [switched, setSwitched] = useState<Readonly<Record<string, boolean>>>({});
  const fleet = useFleet();
  const opening = useRowState(fleet, "tokens", "Tokens");
  const links = useLinks((provider: Provider) => `provider:${provider.id}`);
  /** What is pointed at in the week ahead. */
  const [later, setLater] = useState<Pointed>([]);
  // Reading every account takes a moment
  useEffect(() => {
    if (!refreshing) return;
    const timer = setTimeout(() => {
      setRefreshing(false);
      setRefreshed(true);
    }, 900);
    return () => clearTimeout(timer);
  }, [refreshing]);

  if (state === "extension loading") {
    return (
      <Page label="AI router">
        <Loading label="Loading Hub extension state…" />
      </Page>
    );
  }
  if (state === "extension off" || state === "not set up") {
    return (
      <Page label="AI router">
        {state === "extension off" ? (
          <EmptyState icon="ai" title="AI router is off">
            The ai-router extension is disabled. Enable it with{" "}
            <code className="mcx-ai-router-code">orbit extension:enable ai-router</code>.
          </EmptyState>
        ) : (
          <EmptyState icon="ai" title="AI router is not set up">
            The CLIProxyAPI collector is not configured. Run{" "}
            <code className="mcx-ai-router-code">orbit ai-router:setup</code> to configure it.
          </EmptyState>
        )}
      </Page>
    );
  }

  const providers: readonly Provider[] = providersIn(!!fleet.scene.calm).map((provider) => ({
    ...provider,
    accounts: provider.accounts.map((account) => ({ ...account, disabled: switched[account.id] ?? account.disabled })),
  }));
  const updated = moment(refreshed ? NOW : COLLECTED_AT, NOW);
  const refresh = (
    <PanelBarButton
      icon={refreshing ? "spinner" : "refresh"}
      label={refreshing ? "Refreshing…" : "Refresh"}
      aria-busy={refreshing || undefined}
      disabled={refreshing}
      onClick={() => setRefreshing(true)}
    />
  );
  if (item) {
    const provider = providers.find((entry) => entry.id === item);
    return provider && state !== "loading" ? (
      <ProviderDetail
        key={provider.id}
        provider={provider}
        updated={updated}
        refresh={refresh}
        fails={state === "switch fails"}
        onSwitch={(id, disabled) => setSwitched((before) => ({ ...before, [id]: disabled }))}
        fleet={fleet}
        open={open}
        onBack={() => open({})}
      />
    ) : (
      <Missing list="AI router" current={provider?.name ?? item} onBack={() => open({})}>
        {provider ? "Loading…" : "The snapshot has no such provider."}
      </Missing>
    );
  }

  const words = search.trim().toLowerCase();
  const shown = providers.filter(
    (provider) =>
      !words ||
      [provider.name, provider.id, ...provider.accounts.flatMap((account) => [account.id, account.label])].some((value) =>
        value.toLowerCase().includes(words),
      ),
  );
  if (fleet.state === "error" || state === "empty")
    return (
      <Page label="AI router" title={<span aria-hidden="true">AI router</span>} actions={refresh}>
        {state === "empty" ? (
          <EmptyState icon="ai" title="No providers">
            There are no provider pools in the snapshot.
          </EmptyState>
        ) : (
          <Failed title="AI router not loaded" message="The Hub did not answer in time." retry={() => {}} />
        )}
      </Page>
    );
  const loading = opening.waiting || state === "loading";
  const ahead = fleet.state === "new" ? [] : outlooks(providers);
  const [tokens] = rowsOn(fleet, { view: "ai-router" }, ["tokens"]);
  /** A model stands for its provider, whose part is all of its models'. */
  const row = {
    ...tokens!,
    parts: [
      ...tokens!.parts,
      ...providers.flatMap(({ id, name }) => {
        const track = tokensOf(fleet.history, id);
        return track ? [{ key: `provider:${id}`, name, values: track.values }] : [];
      }),
    ],
    entries: (at?: number, pointed?: Pointed) =>
      tokens!.entries!(at, pointed).map((entry) => {
        const provider = fleet.history.models.find(({ id }) => entry.key === `model:${id}`)?.provider;
        return { ...entry, ...(provider && { of: [`provider:${provider}`] }) };
      }),
  };
  return (
    <Page
      label="AI router"
      period={<PeriodFilter />}
      rows={
        <>
          <Recording history={fleet.history} tracks={[row]} open={open} waiting={loading} notes={opening.notes} marked={links.rows.marked ?? later} onPoint={links.rows.onPoint} />
          {ahead.length > 0 && (
            <Ahead
              waiting={loading}
              providers={ahead}
              open={open}
              to={null}
              pointed={links.pointed}
              onPoint={(keys) => {
                setLater(keys);
                links.rows.onPoint(keys);
              }}
            />
          )}
        </>
      }
      line={false}
      search={search}
      onSearch={setSearch}
      searchLabel="Search providers and accounts"
      actions={refresh}
    >
      {loading ? (
        <Loading />
      ) : state === "error" && !retried ? (
        <Failed title="Limits not loaded" message="The Hub did not answer in time." retry={() => setRetried(true)} />
      ) : (
        <>
          <Table
            label="AI router"
            {...links.list}
            rows={shown}
            rowId={(provider) => provider.id}
            onOpen={(provider) => open({ item: provider.id })}
            // As the names over it: the fullest first
            sortedBy={{ key: "long", descending: true }}
            detail={(provider, out) => {
              const { words, wrong } = accountsOf(provider);
              const accounts = out.includes("accounts") && (wrong ? <Status state="attention">{words}</Status> : `${words} ${provider.accounts.length === 1 ? "account" : "accounts"}`);
              return [...limitWords(provider.accounts, out), accounts].filter(Boolean).flatMap((part, index) => (index ? [" · ", <Fragment key={index}>{part}</Fragment>] : [<Fragment key={index}>{part}</Fragment>]));
            }}
            empty="No providers match the search."
            columns={[
              {
                key: "provider",
                label: "Provider",
                width: "168px",
                cell: ({ icon, name }) => (
                  <span className="mcx-ai-router-provider">
                    <Icon name={icon} />
                    {name}
                  </span>
                ),
                sort: ({ name }) => name,
              },
              ...limitColumns<Provider>(({ accounts }) => accounts),
              { key: "accounts", label: "Accounts", width: "152px", from: 720, cell: (provider) => <Accounts provider={provider} />, sort: (provider) => provider.accounts.length },
            ]}
          />
          <p className="mcx-ai-router-foot">Limits read {updated[0]!.toLowerCase() + updated.slice(1)}. {shown.some(({ accounts }) => limitsOf(accounts).some(({ out }) => out)) && "Amber: used up before it resets."}</p>
        </>
      )}
    </Page>
  );
}
