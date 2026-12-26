import { expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { request, tool } from "../lib/api";
import { superuser } from "../lib/databases";
import { protect } from "../lib/diagnostics";
import { record, section } from "../lib/evidence";
import { ask, daemon } from "../lib/fixture";
import { exec, script, until } from "../lib/incus";
import { instances, records } from "../lib/instances";
import { restartHub } from "../lib/lifecycle";
import { dir, keys, outside, storage } from "../lib/outside";
import { bw } from "../lib/world";

const sha256 = (data: string | Buffer) => createHash("sha256").update(data).digest("hex");
const missing = "00000000-0000-4000-8000-0000000000ff";

test(
  "Project Documents live in a private bucket and database credentials in a vault, and neither leaves anything behind",
  () =>
    record("app", "document/entries", async (w, observations) => {
      const { facts, outcomes } = observations;
      const { ok, call, run, refuse, quiet, project } = instances(w, observations);
      protect(keys.secret_access_key);
      await outside(w, []);
      // A Gateway reads its trusted authorities when it starts.
      facts.push({ hub: await restartHub(w) });
      // ---- documents ----
      const slug = "proof-documents";
      const root = `/projects/${slug}/documents`;
      const config = "/project-document-storage";
      const show = (id: number) => ok("GET", `${root}/${id}`).data;
      const objects = () => exec(w, "gateway", ["bash", "-c", `cd ${dir}/documents && find . -type f | sort`]).split("\n").filter(Boolean);
      const refusing = (methods: string) =>
        methods ? exec(w, "gateway", ["tee", dir + "/refuse"], methods) : exec(w, "gateway", ["rm", "-f", dir + "/refuse"]);
      const file = (name: string, text: string, more: object = {}) =>
        ok("POST", root, { kind: "file", name, content_text: text, media_type: "text/markdown", ...more }, { status: 201 }).data;

      await section(observations, "storage", async () => {
        ok("POST", "/extensions/documents/enable");
        project(slug, { type: "generic" });
        const bare = ok("GET", config).data;
        expect(bare).toMatchObject({ configured: false, credentials_configured: false, pending_cleanup_count: 0, cleanup_state: "paused" });
        expect(tool(w, "project-document-storage-show").data).toEqual(bare);
        const settings = { endpoint: storage, region: "nl-ams1", bucket: "proof-documents", ...keys };
        const large = Buffer.alloc(1600 * 1024).toString("base64");
        refuse(
          [
            [409, "project_documents.storage_not_configured", "POST", root, { kind: "file", name: "notes.md", content_text: "# Notes", media_type: "text/markdown" }],
            // Base64 takes this body over 2 MiB, which is still a body the Gateway reads.
            [409, "project_documents.storage_not_configured", "POST", root, { kind: "file", name: "large.bin", content_base64: large }],
            [422, "validation.failed", "PUT", config, { ...settings, endpoint: "http://not-https.example.test" }],
            [422, "validation.failed", "PUT", config, { ...settings, bucket: "BAD_BUCKET_NAME" }],
            [422, "validation.failed", "PUT", config, { ...settings, secret_access_key: undefined }],
            [422, "validation.failed", "PUT", config, { ...settings, unknown: true }],
            // The probe writes, reads and deletes an object, so a wrong key or bucket shows at once.
            [503, "project_documents.storage_unavailable", "PUT", config, { ...settings, secret_access_key: "another-value" }],
            [503, "project_documents.storage_unavailable", "PUT", config, { ...settings, bucket: "proof-elsewhere" }],
          ].map(([status, code, method, path, body]) => [status, code, method, path, body, { seconds: 30 }]) as any,
          () => ok("GET", config).data,
        );
        // Both wrong ones got as far as the bucket, which turned them away.
        const probes = () => exec(w, "gateway", ["cat", dir + "/requests"]).split("\n").filter((line) => line.startsWith("s3 PUT"));
        expect(probes().map((line) => line.split("/")[1])).toEqual(["proof-documents", "proof-elsewhere"]);
        const saved = quiet(() => ok("PUT", config, settings, { seconds: 30 }));
        expect(saved.data).toMatchObject({ configured: true, credentials_configured: true, endpoint: storage, bucket: "proof-documents" });
        for (const text of [JSON.stringify(saved), request(w, config).text])
          for (const value of Object.values(keys)) expect(text).not.toContain(value);
        const [row] = records(w, "SELECT access_key_id || secret_access_key AS stored FROM project_document_storages");
        for (const value of Object.values(keys)) expect(row.stored).not.toContain(value);
        expect(objects()).toEqual([]);
        // Later updates may leave the credentials out.
        quiet(() => expect(ok("PUT", config, { region: "nl-ams1" }, { seconds: 30 }).data.configured).toBe(true));
      });

      const { folder, notes, versions } = await section(observations, "folders and files", async () =>
        quiet(() => {
          const folder = ok("POST", root, { kind: "folder", name: "Architecture" }, { status: 201 }).data;
          expect(folder).toMatchObject({ kind: "folder", revision: 1, is_archived: false, parent_id: null });
          const renamed = ok("PATCH", `${root}/${folder.id}`, { expected_revision: 1, name: "Design" }).data;
          expect(renamed).toMatchObject({ name: "Design", revision: 2 });
          const one = "# Notes\n\nThe marmot sleeps.\n", two = "# Notes\n\nThe marmot wakes.\n";
          const notes = file("notes.md", one, { parent_id: folder.id });
          expect(notes).toMatchObject({ kind: "file", path: "Design/notes.md", revision: 1, link: `[notes.md](orbit://document/${slug}/${notes.id})` });
          expect(notes.current_version).toMatchObject({ number: 1, media_type: "text/markdown", size_bytes: one.length, sha256: sha256(one) });
          expect(objects()).toHaveLength(1);
          const content = `${root}/${notes.id}/content`;
          const read = request(w, content);
          expect([JSON.parse(read.text).data.content_text, read.headers.etag]).toEqual([one, `"${notes.current_version.id}"`]);
          // The same bytes again are no new version. Others are, whichever way their precondition is given.
          expect(ok("PUT", content, { expected_version: notes.current_version.id, content_text: one }).data.revision).toBe(1);
          const second = ok("PUT", content, { content_text: two }, { headers: [`If-Match: "${notes.current_version.id}"`] }).data;
          expect(second).toMatchObject({ revision: 2, current_version: { number: 2, sha256: sha256(two) } });
          const versions = ok("GET", `${root}/${notes.id}/versions`).data;
          expect(versions.map((v: any) => v.number).toSorted()).toEqual([1, 2]);
          expect(ok("GET", `${content}?version=${notes.current_version.id}`).data.content_text).toBe(one);
          return { folder: renamed, notes: second, versions };
        }),
      );

      await section(observations, "guards and conflicts", async () => {
        const content = `${root}/${notes.id}/content`;
        const at = `${root}/${folder.id}`;
        const stale = versions.find((v: any) => v.number === 1).id;
        const over = "A".repeat(Math.ceil((10 * 1024 * 1024 + 1) / 3) * 4);
        refuse(
          [
            [422, "project_documents.not_file", "GET", at + "/content"],
            [422, "project_documents.not_file", "PUT", at + "/content", { expected_version: 1, content_text: "hello" }],
            [422, "project_documents.not_file", "GET", at + "/download"],
            [422, "project_documents.not_file", "GET", at + "/versions"],
            [422, "project_documents.not_file", "POST", at + "/restore-version", { version_id: 1, expected_revision: folder.revision }],
            [422, "validation.failed", "PATCH", at, { expected_revision: folder.revision, parent_id: folder.id }],
            [409, "project_documents.folder_not_empty", "DELETE", at, { expected_revision: folder.revision }],
            [409, "project_documents.revision_conflict", "PATCH", at, { expected_revision: 1, name: "Late" }],
            [409, "project_documents.name_conflict", "POST", root, { kind: "file", name: "notes.md", content_text: "x", parent_id: folder.id }],
            [409, "project_documents.version_conflict", "PUT", content, { expected_version: stale, content_text: "late" }],
            [422, "validation.failed", "PUT", content, { content_text: "no precondition" }],
            [413, "project_documents.content_too_large", "PUT", content, { expected_version: notes.current_version.id, content_base64: over }, { seconds: 30 }],
            [413, "project_documents.content_too_large", "POST", root, { kind: "file", name: "over.bin", content_base64: over }, { seconds: 30 }],
            [404, "project_documents.not_found", "GET", root + "/999999"],
            [409, "project_documents.storage_in_use", "PUT", config, { bucket: "proof-elsewhere" }],
          ],
          () => [show(folder.id), show(notes.id), objects()],
        );
        const conflict = request(w, content, "PUT", { expected_version: stale, content_text: "late" });
        expect(JSON.parse(conflict.text).error.details).toEqual({ entry_id: notes.id, current_version: notes.current_version.id });
      });

      await section(observations, "search, download and versions", async () => {
        const found = (query: string) => ok("GET", `${root}/search?${query}`).data.map((entry: any) => entry.id);
        quiet(() => {
          expect(found("q=Design")).toContain(folder.id);
          // The body is indexed, and only as it is now.
          expect(found("q=wakes")).toEqual([notes.id]);
          expect(found("q=sleeps")).toEqual([]);
          const binary = Buffer.from(Uint8Array.from({ length: 70_000 }, (_, i) => (i * 31) % 256));
          const blob = ok("POST", root, { kind: "file", name: "blob [1].bin", content_base64: binary.toString("base64") }, { status: 201 }).data;
          expect(blob.link).toBe(`[blob \\[1\\].bin](orbit://document/${slug}/${blob.id})`);
          const base = ok("GET", `${root}/${blob.id}/download`, undefined, { headers: ["Accept: application/json"] }).data;
          expect(sha256(Buffer.from(base.content_base64, "base64"))).toBe(sha256(binary));
          // As a browser takes it: the bytes themselves, never shown as a page.
          const plain = exec(w, "gateway", ["bash", "-c", `curl -qfsS --noproxy '*' --interface ${w.ips.gateway} -D /dev/stderr '${w.WORLD_API_URL}${root}/${blob.id}/download' 2>/run/proof-headers | sha256sum; tr -d '\\r' </run/proof-headers`]).toLowerCase();
          expect(plain).toStartWith(sha256(binary));
          for (const header of ["content-type: application/octet-stream", "x-content-type-options: nosniff", "content-disposition: attachment; filename*=utf-8''blob%20%5b1%5d%2ebin"])
            expect(plain).toContain(header);
          expect(call("GET", `${root}/${blob.id}/content`)).toMatchObject({ code: "project_documents.not_editable" });
          const old = versions.find((v: any) => v.number === 1);
          const restored = ok("POST", `${root}/${notes.id}/restore-version`, { version_id: old.id, expected_revision: 2 }).data;
          expect(restored).toMatchObject({ revision: 3, current_version: { number: 3, sha256: old.sha256 } });
          expect(objects()).toHaveLength(4);
          ok("DELETE", `${root}/${blob.id}`, { expected_revision: 1 });
        });
      });

      await section(observations, "a bucket that changes or fails", async () => {
        const content = `${root}/${notes.id}/content`;
        const { storage_key: key } = records(w, `SELECT storage_key FROM project_document_versions WHERE entry_id = ${notes.id} ORDER BY number DESC LIMIT 1`)[0];
        const object = `${dir}/documents/${key}`;
        // Other bytes of the same length: the Gateway checks what it reads against the digest it kept.
        script(w, "gateway", `cp ${object} /run/proof-object; tr 'a-z' 'b-za' </run/proof-object >${object}`);
        expect(call("GET", content)).toMatchObject({ code: "project_documents.body_unavailable" });
        script(w, "gateway", `cp /run/proof-object ${object}`);
        expect(ok("GET", content).data.content_text).toContain("sleeps");
        const before = objects();
        refusing("PUT");
        const failed = call("PUT", content, { expected_version: show(notes.id).current_version.id, content_text: "lost" });
        expect([failed.status, failed.code]).toEqual([503, "project_documents.storage_unavailable"]);
        refusing("");
        expect([show(notes.id).revision, objects()]).toEqual([3, before]);
        expect(ok("GET", config).data.pending_cleanup_count).toBe(0);
      });

      await section(observations, "archive, destroy and cleanup", async () => {
        const at = `${root}/${folder.id}`;
        const archived = ok("POST", at + "/archive", { expected_revision: 2 }).data;
        expect(archived).toMatchObject({ is_archived: true, revision: 3 });
        expect(show(notes.id).is_archived).toBe(true);
        refuse([
          [409, "project_documents.archived", "PUT", `${root}/${notes.id}/content`, { expected_version: show(notes.id).current_version.id, content_text: "x" }],
          [409, "project_documents.archived", "PATCH", at, { expected_revision: 3, name: "x" }],
        ]);
        expect(ok("GET", root).data).toEqual([]);
        expect(ok("POST", at + "/restore", { expected_revision: 3 }).data).toMatchObject({ is_archived: false, revision: 4 });
        // A bucket that will not delete keeps nobody from deleting. What is left waits for it.
        const held = objects().length;
        refusing("DELETE");
        expect(ok("DELETE", at, { expected_revision: 4, recursive: true }).data).toEqual({ id: folder.id, removed: true, cleanup_pending: true });
        refuse([[404, "project_documents.not_found", "GET", at], [404, "project_documents.not_found", "GET", `${root}/${notes.id}`]]);
        expect([objects().length, ok("GET", config).data.pending_cleanup_count]).toEqual([held, held]);
        refusing("");
        ok("PUT", config, {}, { seconds: 30 });
        expect([objects(), ok("GET", config).data.pending_cleanup_count]).toEqual([[], 0]);
        // A Project takes its documents along.
        file("last.md", "# Last\n");
        expect(objects()).toHaveLength(1);
        ok("DELETE", "/projects/" + slug);
        await until("the Project's documents to go", 20, () => objects().length === 0, true);
        const requests = exec(w, "gateway", ["cat", dir + "/requests"]);
        for (const value of Object.values(keys)) expect(requests).not.toContain(value);
        outcomes.push({ id: "documents", lane: "GW", status: "200", code: "bucket empty" });
      });

      // ---- vault ----
      const vault = "/vault";
      const collection = "0fba39ac-6402-4eca-95bd-026efa0ec8d4";
      const secrets = { client_secret: crypto.randomUUID(), master_password: crypto.randomUUID() };
      for (const value of Object.values(secrets)) protect(value);
      const setup = { url: `https://${w.ips.gateway}:8447`, account: "vault@example.test", client_id: "user.proof", ...secrets, collection_id: collection };
      const serves = (more: object = {}) => {
        const text = { account: setup.account, client_id: setup.client_id, ...secrets, organization: "d919624e-16e6-41fc-89f2-459b1e3bd853", collections: [collection], ...more };
        exec(w, "gateway", ["tee", dir + "/vault.next"], JSON.stringify(text));
        exec(w, "gateway", ["mv", dir + "/vault.next", dir + "/vault.json"]);
      };
      const state = () => ask(w, "gateway", `https://${w.ips.gateway}:8447/__stub/state`);
      const seed = (item: object) =>
        JSON.parse(exec(w, "gateway", ["curl", "-qfsS", "--noproxy", "*", "--data-binary", "@-", `https://${w.ips.gateway}:8447/__stub/item`], JSON.stringify(item)));
      const status = () => ok("GET", vault).data;
      const configure = (body: object, more: object = {}) => run("PUT", vault, body, { kind: "vault.setup", seconds: 60, ...more });
      const sync = (more: object = {}) => run("POST", vault + "/sync", undefined, { kind: "vault.sync", seconds: 60, ...more });
      const teardown = (body?: object, more: object = {}) => run("DELETE", vault, body, { kind: "vault.teardown", seconds: 60, ...more });
      // The CLI's private folder must be gone after every run, failed ones too.
      const clean = () => expect([exec(w, "gateway", ["bash", "-c", "ls -d /dev/shm/orbit-bw-* 2>/dev/null || true"]), state().open]).toEqual(["", 0]);

      await section(observations, "vault setup", async () => {
        serves();
        const script_ = readFileSync("proofs/fixtures/vault.py", "utf8");
        exec(w, "gateway", ["tee", dir + "/vault.py"], script_);
        daemon(w, "gateway", "proof-vault", 8447, `python3 -I ${dir}/vault.py serve 8447 ${dir}`);
        ok("POST", "/extensions/vault/enable");
        expect(status()).toEqual({ configured: false, items: 0, last_synced_at: null, last_error: null });
        refuse(
          [
            [409, "vault.not_configured", "POST", vault + "/sync"],
            [422, "validation.failed", "PUT", vault, { ...setup, url: "ftp://invalid.example.test" }],
            [422, "validation.failed", "PUT", vault, { ...setup, url: "https://user:pw@vault.example.test" }],
            [422, "validation.failed", "PUT", vault, { ...setup, collection_id: "00000000-0000-0000-0000-000000000000" }],
            [422, "validation.failed", "PUT", vault, { ...setup, master_password: "" }],
            [422, "validation.failed", "DELETE", vault, { force: "yes" }],
          ],
          status,
        );
        await teardown();
        // No CLI, then another than the one this host pins.
        await configure(setup, { status: "failed", code: "vault.bw_unavailable" });
        script(w, "gateway", `install -d -m755 ${bw.replace(/\/bw$/, "")}; (cat ${dir}/vault.py; echo '# changed') >${bw}; chmod 755 ${bw}`);
        await configure(setup, { status: "failed", code: "vault.bw_unavailable" });
        expect(state().served).toEqual([]);
        script(w, "gateway", `install -m755 ${dir}/vault.py ${bw}`);
        // Each wrong value is found out by the step that uses it, and none after that runs.
        const wrong = async (more: object, code: string, reached: string[]) => {
          const before = state().served.length;
          await configure({ ...setup, ...more }, { status: "failed", code });
          expect(state().served.slice(before)).toEqual(reached);
        };
        await wrong({ client_secret: "wrong-client-secret" }, "vault.bw_failed", ["login", "logout"]);
        await wrong({ master_password: "wrong-master-password" }, "vault.bw_failed", ["login", "unlock", "logout"]);
        await wrong({ account: "someone-else@example.test" }, "vault.account_mismatch", ["login", "unlock", "status", "logout"]);
        await wrong({ collection_id: missing }, "vault.collection_missing", ["login", "unlock", "status", "sync", "list", "logout"]);
        clean();
        expect(status().configured).toBe(false);
        const op = await configure(setup);
        for (const text of [JSON.stringify(op), JSON.stringify(status())])
          for (const value of Object.values(secrets)) expect(text).not.toContain(value);
        const [row] = records(w, "SELECT client_secret || master_password AS stored FROM vault_setups");
        for (const value of Object.values(secrets)) expect(row.stored).not.toContain(value);
        refuse([[409, "vault.target_changed", "PUT", vault, { ...setup, collection_id: missing }]], status);
        expect(status()).toMatchObject({ configured: true, items: 0, last_error: null });
        clean();
      });

      const server = "proof-vault", connection = "proof-vault-db";
      await section(observations, "credentials follow their database", async () => {
        await run("POST", "/database-servers", { slug: server, node: "dev", port: 15460, driver: "pgsql" }, { kind: "database_server.create", node: "dev", seconds: 180 });
        const made = await run("POST", "/database-connections", { slug: connection, server }, { kind: "database.create", node: "dev", seconds: 120 });
        const id = ok("GET", "/database-connections/" + connection).data.id;
        const items = () => Object.fromEntries(state().items.map((item: any) => [item.fields["orbit.source"], item]));
        const owner = `database-connection:${id}`, reader = `database-user:${id}:proof_reader`;
        // Nobody asked for a sync: the new credentials reach the vault by themselves.
        await until("the owner's item", 30, () => !!items()[owner], true);
        const item = items()[owner];
        expect(item).toMatchObject({ name: connection, trash: false, fields: { "vault.schema": "1", type: "database", driver: "postgresql", host: w.ips.dev, port: "15460", tls: "disabled" } });
        // The stand-in shows a secret by its digest only.
        expect(item.fields.password).toMatch(/^[0-9a-f]{64}$/);
        const password = crypto.randomUUID();
        protect(password);
        const user = await run("POST", `/database-connections/${connection}/users`, { username: "proof_reader", password }, { kind: "database_user.create", node: "dev", seconds: 60 });
        await until("the user's item", 30, () => !!items()[reader], true);
        expect(items()[reader].name).toBe(`${connection} (proof_reader)`);
        expect(items()[reader].fields.password).toBe(sha256(password));
        for (const op of [made, user]) facts.push({ kind: op.kind, items: Object.keys(items()).length });
        // A sync with nothing to do writes nothing. An edit by hand and an item that lost its database are put right.
        const writes = () => state().served.filter((command: string) => ["create", "edit", "delete"].includes(command)).length;
        const before = writes();
        await sync();
        expect([writes(), status().items]).toEqual([before, 2]);
        seed({ id: item.id, name: "renamed by hand" });
        const stray = seed({ type: 2, name: "stray", notes: "", organizationId: "d919624e-16e6-41fc-89f2-459b1e3bd853", collectionIds: [collection], fields: [{ type: 0, name: "orbit.source", value: "database-connection:999" }] });
        const foreign = seed({ type: 2, name: "somebody's own", notes: "", organizationId: "d919624e-16e6-41fc-89f2-459b1e3bd853", collectionIds: [collection], fields: [] });
        await sync();
        const after = state().items;
        expect(after.map((each: any) => each.id)).not.toContain(stray);
        expect(after.find((each: any) => each.id === item.id).name).toBe(connection);
        expect(after.find((each: any) => each.id === foreign).name).toBe("somebody's own");
        expect(status()).toMatchObject({ configured: true, items: 2, last_error: null, last_synced_at: expect.any(String) });
        clean();
      });

      await section(observations, "a failed repair and the way out", async () => {
        const kept = state().items.length;
        serves({ refuse: ["list"] });
        await sync({ status: "failed", code: "vault.bw_failed" });
        expect(status()).toMatchObject({ configured: true, items: 2, last_error: "vault.bw_failed" });
        clean();
        // A server that cannot be reached keeps the setup, unless the caller says to leave the items there.
        await teardown(undefined, { status: "failed", code: "vault.bw_failed" });
        expect([status().configured, state().items.length]).toEqual([true, kept]);
        serves();
        await sync();
        expect(status()).toMatchObject({ items: 2, last_error: null });
        await run("DELETE", "/database-connections/" + connection, undefined, { kind: "database.destroy", node: "dev", seconds: 60 });
        await until("the items to go with their database", 30, () => state().items.length === 1, true);
        expect(superuser(w, server, "SELECT rolname FROM pg_roles WHERE rolname = 'proof_reader';")).toBe("");
        await teardown();
        expect(status()).toEqual({ configured: false, items: 0, last_synced_at: null, last_error: null });
        expect(state().items.map((item: any) => item.name)).toEqual(["somebody's own"]);
        await configure(setup);
        serves({ collections: [] });
        await teardown(undefined, { status: "failed", code: "vault.collection_missing" });
        await teardown({ force: true });
        expect(status().configured).toBe(false);
        clean();
        // Not one command the Gateway ran put a secret where it does not belong: the CLI refuses that.
        const log = exec(w, "gateway", ["bash", "-c", "journalctl -u orbit-hub -o cat --no-pager"]);
        for (const value of [...Object.values(secrets), keys.secret_access_key]) expect(log).not.toContain(value);
      });
    }, { restarts: true }),
  900_000,
);
