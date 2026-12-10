import { useState, type ReactNode } from "react";
import { HeroIcon } from "./HeroIcon";
import { OrbitIcon } from "./OrbitIcon";
import { FactRow, GlassSegmented, Row, Rows, Tile, Working } from "./flyout/kit";

// First-run setup, in the same language as the menu-bar panel: kitContent, a 54 pt bar with the
// steps as plain words (a glass pill on the current one), full-width rows, and a 54 pt footer
// with the status on the left and the actions on the right, as in KitSheet.

type Step = "join" | "identify" | "daemon" | "done";

const LABELS: Record<Step, string> = { join: "Join", identify: "Check", daemon: "Allow", done: "Done" };

export function OnboardingWindow({
  mode,
  appearance,
  onComplete,
}: {
  mode: "on-net" | "unknown-ip" | "off-net";
  appearance: "dark" | "light";
  onComplete: () => void;
}) {
  const steps: Step[] = mode === "off-net" ? ["join", "identify", "daemon", "done"] : ["identify", "daemon", "done"];
  const [step, setStep] = useState<Step>(steps[0]);
  const [unrecognized, setUnrecognized] = useState(mode === "unknown-ip");
  const [retrying, setRetrying] = useState(false);
  const [importing, setImporting] = useState(false);
  const [connectionName, setConnectionName] = useState("Home Orbit");
  const current = steps.indexOf(step);

  const retry = () => {
    setRetrying(true);
    setTimeout(() => {
      setRetrying(false);
      setUnrecognized(false);
    }, 900);
  };

  let body: ReactNode;
  let status: ReactNode = null;
  let actions: ReactNode;

  if (step === "join") {
    body = (
      <>
        {importing ? (
          <Rows>
            <FactRow icon={<Tile icon="document-duplicate" />} title="File" value="orbit-home.conf" copy={false} />
            <Row
              leading={<Tile icon="globe-alt" />}
              title="Name"
              trailing={
                <input
                  value={connectionName}
                  onChange={(e) => setConnectionName(e.target.value)}
                  placeholder="Home Orbit"
                  autoFocus
                  className="h-[26px] w-[150px] rounded-[7px] bg-kit-tile px-2 text-right text-[13px] text-kit-primary outline-none placeholder:text-kit-tertiary focus:ring-[3px] focus:ring-kit-accent/40"
                />
              }
            />
          </Rows>
        ) : (
          <Hero mark={WARNING} title="Can't reach gateway.orbit">
            Import a WireGuard configuration to join your Orbit network. Orbit runs the tunnel itself.
          </Hero>
        )}
      </>
    );
    status = importing ? null : (
      <>
        <Working size={13} />
        Waiting for gateway.orbit…
      </>
    );
    actions = importing ? (
      <>
        <SecondaryButton onClick={() => setImporting(false)}>Cancel</SecondaryButton>
        <PrimaryButton onClick={() => setStep("identify")} disabled={!connectionName.trim()}>
          Save and Connect
        </PrimaryButton>
      </>
    ) : (
      <PrimaryButton onClick={() => setImporting(true)}>Import Config…</PrimaryButton>
    );
  } else if (step === "identify" && unrecognized) {
    body = (
      <Hero mark={WARNING} title="No node matches 10.20.0.42">
        Add this Mac's IP address to a node on the Gateway, then try again.
      </Hero>
    );
    status = "Connected to gateway.orbit";
    actions = (
      <SecondaryButton onClick={retry} disabled={retrying}>
        {retrying ? <Working size={12} /> : null}
        Try Again
      </SecondaryButton>
    );
  } else if (step === "identify") {
    body = (
      <>
        <Rows>
          <FactRow icon={<Tile icon="computer-desktop" />} title="Node" value="nicks-macbook" />
          <FactRow icon={<Tile icon="globe-alt" />} title="IP address" value="10.20.0.42" />
          <FactRow icon={<Tile icon="information-circle" />} title="macOS" value="15.4 (24E248)" />
          <FactRow icon={<Tile icon="lock-closed" />} title="User" value="nckrtl" />
        </Rows>
      </>
    );
    status = "Connected to gateway.orbit";
    actions = <PrimaryButton onClick={() => setStep("daemon")}>Continue</PrimaryButton>;
  } else if (step === "daemon") {
    body = (
      <Hero
        mark={
          <span className="grid size-[44px] place-items-center rounded-[10px] bg-kit-tile text-kit-secondary">
            <HeroIcon name="lock-closed" size={20} />
          </span>
        }
        title="Allow Orbit to run in the background"
      >
        The Orbit agent runs before you log in, so Orbit can keep this Mac up to date. macOS asks you to allow it in
        System Settings.
      </Hero>
    );
    actions = (
      <>
        <SecondaryButton onClick={() => setStep("identify")}>Back</SecondaryButton>
        <PrimaryButton onClick={() => setStep("done")}>Allow</PrimaryButton>
      </>
    );
  } else {
    body = (
      <Hero
        mark={
          <svg viewBox="0 0 24 24" className="size-[44px]" aria-hidden="true">
            <circle cx="12" cy="12" r="10" fill="none" stroke="var(--kit-success)" strokeOpacity="0.3" strokeWidth="2.5" />
            <circle cx="12" cy="12" r="8.75" fill="var(--kit-success)" />
            {/* A white check in the light. */}
            <path
              d="M8.4 12.2l2.5 2.5 4.7-5.2"
              fill="none"
              stroke="white"
              strokeWidth="1.8"
              strokeLinecap="round"
              strokeLinejoin="round"
            />
          </svg>
        }
        title="nicks-macbook is enrolled"
      >
        Orbit now lives in your menu bar.
      </Hero>
    );
    actions = <PrimaryButton onClick={onComplete}>Done</PrimaryButton>;
  }

  return (
    <div
      className={`${appearance === "dark" ? "kit-dark" : "kit-light"} w-[340px] overflow-hidden rounded-[16px] border-[0.5px] border-kit-separator bg-kit-content text-kit-primary shadow-[0_18px_50px_rgba(0,0,0,0.4)] select-none`}
    >
      {/* The Orbit mark, the steps as plain words in the middle, and Done as a check light at
          the end. Only finished steps can be revisited. */}
      <header className="flex h-[54px] items-center gap-3 border-b-[0.5px] border-kit-separator px-3">
        <span className="grid size-[30px] shrink-0 place-items-center text-kit-primary">
          <OrbitIcon className="h-[9px] w-[17px]" />
        </span>
        <div className="flex h-[30px] min-w-0 flex-1 justify-center">
          <GlassSegmented
            value={step}
            onChange={(next) => {
              if (steps.indexOf(next) < current && step !== "done") setStep(next);
            }}
            options={steps.filter((s) => s !== "done").map((s, i) => ({
              value: s,
              label: (
                <>
                  <span className="mr-1.5 text-kit-tertiary tabular-nums">{i + 1}</span>
                  {LABELS[s]}
                </>
              ),
            }))}
            bare
            fit
          />
        </div>
        <DoneMark done={step === "done"} />
      </header>

      {/* One height for every step (the Check step's node facts, the tallest), content centred in it. */}
      <div key={`${step}-${unrecognized}-${importing}`} className="kit-settle flex h-[202px] flex-col justify-center overflow-hidden">
        {body}
      </div>

      <footer className="flex h-[54px] items-center gap-2 border-t-[0.5px] border-kit-separator px-3">
        <span className="flex min-w-0 flex-1 items-center gap-2 pl-[3px] text-[12px] text-kit-secondary">{status}</span>
        {actions}
      </footer>
    </div>
  );
}

const WARNING = (
  <span className="grid size-[44px] place-items-center rounded-[10px] bg-kit-tile">
    <HeroIcon name="exclamation-triangle" size={20} className="text-kit-warning" />
  </span>
);

function Hero({ mark, title, children }: { mark: ReactNode; title: string; children: ReactNode }) {
  return (
    <div className="flex flex-col items-center px-8 py-6 text-center">
      {mark}
      <h2 className="mt-4 text-[13px] leading-[16px] font-semibold">{title}</h2>
      <p className="mt-1.5 text-[12px] leading-[17px] text-kit-secondary">{children}</p>
    </div>
  );
}

/** `.buttonStyle(.kitPrimary)`: neutral ink, 30 pt, 16 pt sides. */
function PrimaryButton({
  children,
  onClick,
  disabled = false,
}: {
  children: ReactNode;
  onClick: () => void;
  disabled?: boolean;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      disabled={disabled}
      className="flex h-[30px] shrink-0 items-center gap-1.5 rounded-full bg-kit-ink px-4 text-[12px] font-medium text-kit-on-ink hover:opacity-90 disabled:bg-kit-tile disabled:text-kit-tertiary"
    >
      {children}
    </button>
  );
}

/** `.buttonStyle(.kitSecondary)`: a raised capsule with a hairline. */
function SecondaryButton({
  children,
  onClick,
  disabled = false,
}: {
  children: ReactNode;
  onClick: () => void;
  disabled?: boolean;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      disabled={disabled}
      className="flex h-[30px] shrink-0 items-center gap-1.5 rounded-full border-[0.5px] border-kit-border bg-kit-raised px-4 text-[12px] font-medium shadow-[0_0.5px_1.5px_var(--kit-raised-shadow)] hover:brightness-[1.06] disabled:opacity-60"
    >
      {children}
    </button>
  );
}

/** The last step: a solid circle with the check cut out until enrolled, then the green light. */
function DoneMark({ done }: { done: boolean }) {
  return (
    <span className="grid size-[30px] shrink-0 place-items-center" title={done ? "Enrolled" : "Not enrolled yet"}>
      {done ? (
        <svg viewBox="0 0 24 24" className="size-[22px]" aria-label="Enrolled">
          <circle cx="12" cy="12" r="10" fill="none" stroke="var(--kit-success)" strokeOpacity="0.3" strokeWidth="2.5" />
          <circle cx="12" cy="12" r="8.75" fill="var(--kit-success)" />
          <path d="M8.4 12.2l2.5 2.5 4.7-5.2" fill="none" stroke="white" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
      ) : (
        <span aria-label="Not enrolled yet" className="text-kit-tertiary">
          <HeroIcon name="check-circle" size={18} />
        </span>
      )}
    </span>
  );
}
