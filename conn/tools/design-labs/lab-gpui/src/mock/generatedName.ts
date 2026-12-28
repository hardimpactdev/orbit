/** Made-up hexadecimal digits that stay the same for the same seed. */
export function hexOf(seed: number, length: number) {
  let state = seed;
  let hex = "";
  while (hex.length < length) {
    state = (state * 1_103_515_245 + 12_345) % 2_147_483_648;
    hex += Math.floor(state / 65_536).toString(16).padStart(4, "0").slice(-4);
  }
  return hex.slice(0, length);
}

/** The name Orbit gives a task's instance and its branch: `task-1325-<32 hexadecimal digits>`. */
export const generatedName = (task: number) => `task-${task}-${hexOf(task * 31_337 + 17, 32)}`;

/** A generated name with its middle left out; any other name as it is. */
export const shortName = (name: string) =>
  name.replace(/^(task-\d+-[0-9a-f]{4})[0-9a-f]{24}([0-9a-f]{4})$/, "$1…$2");
