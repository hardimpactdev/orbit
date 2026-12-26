import { api, Events, get, observe } from "./api";
import { script, settle, type World } from "./incus";
import { appNodes, rolesOf } from "./topology";

// Admit an Operation and read it until it ends.
async function finish(w: World, path: string, method: string, body: object) {
  const reply = api(w, path, method, body);
  if (reply.status !== 202) throw Error(`${method} ${path}: ${reply.status} ${reply.code}`);
  const { id } = reply.data;
  const { op } = await observe(id, new Events(), () => get(w, "/operations/" + id), 1_200_000);
  if (op.status !== "succeeded") throw Error(`${method} ${path}: ${op.error_code} ${op.error ?? ""}`);
}

// Every Node gets its roles. A bare one gets an app role once and loses it again, since
// the packages that leaves behind are what a proof would otherwise wait for. Docker
// and Varnish stay off until a role wants them.
export async function warmNodes(w: World) {
  await settle(
    appNodes(w).map(async (node) => {
      script(w, node, "systemctl disable --now docker.service docker.socket containerd.service varnish.service varnishncsa.service", 60);
      const roles = rolesOf(w, node);
      for (const role of roles.length ? roles : ["app-prod"]) await finish(w, `/nodes/${node}/roles`, "POST", { role });
      if (!roles.length) await finish(w, `/nodes/${node}/roles/app-prod`, "DELETE", { force: true });
    }),
  );
}
