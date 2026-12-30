// Stops a browser started with `detached: true` (its own process group) for the overlay browser tests.
// Chrome's helpers (renderer, GPU, crash handler) can outlive its main process and still write to the
// profile, so the profile is removed only after the whole group is gone.

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** Signals the child's process group; false once no process in it is left. */
export function signalGroup(child, signal) {
  try {
    process.kill(-child.pid, signal);
    return true;
  } catch (error) {
    if (error.code === "ESRCH") return false;
    // macOS says this of a group of our own whose last processes have exited but are not reaped yet.
    if (error.code === "EPERM" && process.platform === "darwin") return false;
    throw error;
  }
}

/**
 * SIGTERM to the group, SIGKILL after `term` ms; resolves when the main process has exited and no
 * process of the group is left, or `grace` ms after the SIGKILL. Returns at once when it is already gone.
 */
export async function stopGroup(child, { term = 3_000, grace = 2_000 } = {}) {
  if (!child?.pid) return;
  const running = child.exitCode === null && child.signalCode === null;
  const exited = running ? new Promise((resolve) => child.once("exit", resolve)) : Promise.resolve();
  if (!signalGroup(child, "SIGTERM")) {
    await exited;
    return;
  }
  const deadline = Date.now() + term;
  let killed = false;
  const force = setTimeout(() => {
    killed = true;
    signalGroup(child, "SIGKILL");
  }, term);
  await exited;
  while (signalGroup(child, 0)) {
    if (!killed && Date.now() >= deadline) {
      killed = true;
      signalGroup(child, "SIGKILL");
    }
    if (killed && Date.now() >= deadline + grace) break;
    await sleep(10);
  }
  clearTimeout(force);
}

/**
 * A detached group does not get the terminal's Ctrl-C, and Node's "exit" handlers do not run on a
 * signal. So on SIGINT or SIGTERM this kills the child's group, then lets the signal end the process
 * as it would have (re-raised once no other listener handles it). Returns a function that removes it.
 */
export function forwardSignals(child) {
  const signals = ["SIGINT", "SIGTERM"];
  const remove = () => signals.forEach((signal) => process.removeListener(signal, handlers[signal]));
  const handlers = Object.fromEntries(signals.map((signal) => [signal, () => {
    remove();
    if (child?.pid) signalGroup(child, "SIGKILL");
    if (process.listenerCount(signal) === 0) process.kill(process.pid, signal);
  }]));
  signals.forEach((signal) => process.on(signal, handlers[signal]));
  return remove;
}
