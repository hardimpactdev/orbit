#!/usr/bin/env node
// Command line for the release checks in release-lib.mjs (README.md beside this file).
//
//   gate            --event E --ref-type T --ref-name N --sha S --cargo-toml F --on-main true|false
//                   prints mode=, version=, tag= lines for $GITHUB_OUTPUT; exits 1 when refused
//   names           --version V                     prints the release file names
//   check-archive   FILE --kind linux|macos-unsigned|macos-signed --version V
//                   [--sha256-file F] [--commit C]  (--commit checks the bundle's Info.plist too)
//   check-station   DIR --sha S --version V [--sha256 H]
//                   DIR holds exactly orbit-station-<S>-linux-x86_64.tar.gz and its .sha256: the
//                   strict sidecar, the digest, the linux layout, a static x86-64 conn-server
//   manifest        --zip F --version V --tag T --commit C --repository R --run-id I --run-attempt A --out F
//   check-manifest  --manifest F --zip F --version V --tag T --commit C --repository R
//   check-tree      DIR --manifest F               an extracted bundle equals the manifest exactly
//   compare-signed  --manifest F --signed-zip F --unsigned-exe F --signed-exe F
//                   --stripped-unsigned F --stripped-signed F
//   check-signature --details F --identifier ID (--team T | --adhoc)
//   requirement                                     prints the release's designated requirement
//   check-requirement --file F                      `codesign -d -r-` output embeds exactly it
//   check-entitlements --file F                     `codesign -d --entitlements - --xml`: none
//   preflight-record --rulesets F --environment F --policies F --review-mode single-maintainer|two-person
//                   --approvers L1,L2 --checked-by L --token-expires-at ISO --token-permissions P
//                   --token-repositories R --out F
//                   the admin's preflight record; reads the signing token from stdin (hashes it,
//                   never writes it); exits 1 and writes nothing when a control is wrong
//   check-preflight --record F --rulesets F --environment F --policies F --headers F
//                   the signer's read-only view against the record; reads GH_TOKEN from the
//                   environment (prefix and sha256 only, never printed)
//   check-run       --run F --jobs F --approvals F --record F --run-id I --tag T --commit C
//                   [--manifest F --attestations F1,F2]
//                   the run, its draft job's approval in the current attempt, and the artifact's
//                   binding to that run (JSON lines for jobs and approvals)
//   check-draft     --release F --release-id I --tag T --version V --dir D
//                   the hosted intake's check of the actual draft; D holds the downloaded assets
//   check-release   --json F --repository R --tag T --version V --server URL
//                   a published release holds exactly the four files at their download paths;
//                   prints one "name url size" line each
//
// Every command reads files only. None runs, extracts or loads what it checks.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as Release from "./release-lib.mjs";

const [command, ...rest] = process.argv.slice(2);
const readJson = (file) => JSON.parse(NodeFS.readFileSync(file, "utf8"));
const readLines = (file) => NodeFS.readFileSync(file, "utf8").split("\n").filter((line) => line.trim() !== "").map((line) => JSON.parse(line));
const positional = [];
const options = {};
for (let i = 0; i < rest.length; i++) {
  if (rest[i] === "--adhoc") { options.adhoc = true; continue; }
  if (rest[i].startsWith("--")) {
    const value = rest[i + 1];
    if (value === undefined || value.startsWith("--")) fail(`${rest[i]} needs a value`);
    options[rest[i].slice(2)] = value;
    i++;
  } else positional.push(rest[i]);
}

function fail(message) {
  console.error(`release: ${message}`);
  process.exit(1);
}

function need(name) {
  const value = options[name];
  if (value === undefined || value === "") fail(`--${name} is required`);
  return value;
}

function report(problems, ok) {
  if (problems.length) {
    for (const problem of problems) console.error(`release: ${problem}`);
    process.exit(1);
  }
  console.log(ok);
}

try {
  switch (command) {
    case "gate": {
      const onMain = need("on-main");
      if (onMain !== "true" && onMain !== "false") fail("--on-main must be true or false");
      const decision = Release.gate({
        event: need("event"),
        refType: need("ref-type"),
        refName: need("ref-name"),
        sha: need("sha"),
        crateVersion: Release.workspaceVersion(NodeFS.readFileSync(need("cargo-toml"), "utf8")),
        onMain: onMain === "true",
      });
      console.log(`mode=${decision.mode}`);
      console.log(`version=${decision.version}`);
      console.log(`tag=${decision.tag ?? ""}`);
      console.error(`release: ${decision.reason}`);
      break;
    }
    case "names": {
      for (const [key, value] of Object.entries(Release.names(need("version")))) console.log(`${key}=${value}`);
      break;
    }
    case "check-archive": {
      const file = positional[0] ?? fail("check-archive needs an archive");
      const kind = need("kind");
      const version = need("version");
      const members = Release.archiveMembers(file);
      const problems = Release.archiveProblems(members, Release.layout(kind, version));
      if (options["sha256-file"]) {
        const expected = Release.checksumLine(NodeFS.readFileSync(options["sha256-file"], "utf8"), NodePath.basename(file));
        if (expected !== Release.sha256(NodeFS.readFileSync(file))) problems.push(`${NodePath.basename(file)}: sha256 does not match ${options["sha256-file"]}`);
      }
      if (kind !== "linux" && options.commit !== undefined) problems.push(...Release.bundleProblems(members, { version, commit: options.commit }));
      if (kind !== "linux" && options.commit === undefined) problems.push("--commit is required for a macOS archive");
      report(problems, `ok ${NodePath.basename(file)}: ${members.length} members`);
      break;
    }
    case "check-station": {
      const dir = positional[0] ?? fail("check-station needs a folder");
      const files = new Map();
      for (const entry of NodeFS.readdirSync(dir, { withFileTypes: true })) {
        if (!entry.isFile()) fail(`${entry.name}: not a regular file in ${dir}`);
        files.set(entry.name, NodeFS.readFileSync(NodePath.join(dir, entry.name)));
      }
      const problems = Release.stationProblems(files, { sha: need("sha"), version: need("version"), expectSha256: options.sha256 });
      const { archive } = Release.stationNames(need("sha"));
      report(problems, problems.length ? "" : `ok ${archive}: sha256 ${Release.sha256(files.get(archive))}`);
      break;
    }
    case "manifest": {
      const zip = need("zip");
      const manifest = Release.unsignedManifest({
        zipName: NodePath.basename(zip),
        zipBytes: NodeFS.readFileSync(zip),
        version: need("version"),
        tag: options.tag || null,
        commit: need("commit"),
        repository: need("repository"),
        runId: need("run-id"),
        runAttempt: need("run-attempt"),
      });
      NodeFS.writeFileSync(need("out"), `${JSON.stringify(manifest, null, 2)}\n`);
      console.log(`manifest ${need("out")}: ${manifest.entries.length} entries, zip sha256 ${manifest.zip.sha256}`);
      break;
    }
    case "check-manifest": {
      const manifest = JSON.parse(NodeFS.readFileSync(need("manifest"), "utf8"));
      const problems = Release.manifestProblems(manifest, {
        version: need("version"),
        tag: options.tag || null,
        commit: need("commit"),
        repository: need("repository"),
        zipBytes: NodeFS.readFileSync(need("zip")),
      });
      report(problems, `ok manifest for ${manifest.zip?.name}`);
      break;
    }
    case "check-tree": {
      const dir = positional[0] ?? fail("check-tree needs a folder");
      const manifest = JSON.parse(NodeFS.readFileSync(need("manifest"), "utf8"));
      const actual = Release.entries(Release.treeMembers(NodePath.resolve(dir)));
      const want = new Map(manifest.entries.map((e) => [e.path, JSON.stringify(e)]));
      const problems = [];
      for (const e of actual) {
        if (!want.has(e.path)) problems.push(`${e.path}: not in the manifest`);
        else if (want.get(e.path) !== JSON.stringify(e)) problems.push(`${e.path}: differs from the manifest`);
        want.delete(e.path);
      }
      for (const path of want.keys()) problems.push(`${path}: missing`);
      report(problems, `ok ${dir}: ${actual.length} entries equal the manifest`);
      break;
    }
    case "compare-signed": {
      const manifest = JSON.parse(NodeFS.readFileSync(need("manifest"), "utf8"));
      const signed = Release.entries(Release.zipMembers(NodeFS.readFileSync(need("signed-zip"))));
      const executable = (side) => ({
        original: NodeFS.readFileSync(need(`${side}-exe`)),
        stripped: NodeFS.readFileSync(need(`stripped-${side}`)),
      });
      const pair = { unsigned: executable("unsigned"), signed: executable("signed") };
      if (options["unsigned-helper-exe"] || options["signed-helper-exe"]) {
        pair.helper = {
          unsigned: {
            original: NodeFS.readFileSync(need("unsigned-helper-exe")),
            stripped: NodeFS.readFileSync(need("stripped-unsigned-helper")),
          },
          signed: {
            original: NodeFS.readFileSync(need("signed-helper-exe")),
            stripped: NodeFS.readFileSync(need("stripped-signed-helper")),
          },
        };
      }
      const problems = Release.signedProblems(manifest.entries, signed, pair);
      report(problems, "ok the signed bundle is the unsigned one plus its signature");
      if (!pair.unsigned.stripped.equals(pair.signed.stripped) || (pair.helper && !pair.helper.unsigned.stripped.equals(pair.helper.signed.stripped))) {
        console.log("ok verified __LINKEDIT.vmsize rounding");
      }
      break;
    }
    case "check-signature": {
      const details = NodeFS.readFileSync(need("details"), "utf8");
      const problems = Release.signatureProblems(details, {
        identifier: need("identifier"),
        team: options.adhoc ? undefined : need("team"),
        adhoc: options.adhoc === true,
      });
      report(problems, `ok signature`);
      break;
    }
    case "requirement": {
      console.log(Release.designatedRequirement(options.identifier));
      break;
    }
    case "check-requirement": {
      report(Release.requirementProblems(NodeFS.readFileSync(need("file"), "utf8"), options.identifier), "ok designated requirement");
      break;
    }
    case "check-entitlements": {
      report(Release.entitlementProblems(NodeFS.readFileSync(need("file"), "utf8")), "ok no entitlements");
      break;
    }
    case "preflight-record": {
      const token = NodeFS.readFileSync(0, "utf8").split("\n")[0].trim();
      const tokenIssues = Release.tokenProblems(token);
      const permissions = Object.fromEntries(need("token-permissions").split(",").map((p) => p.split(":").map((x) => x.trim())));
      const { record, problems } = Release.preflightRecord({
        repository: Release.REPOSITORY,
        rulesets: readLines(need("rulesets")),
        environment: readJson(need("environment")),
        policies: readJson(need("policies")),
        approvers: need("approvers").split(",").map((l) => l.trim()).filter(Boolean),
        reviewMode: need("review-mode"),
        token: { sha256: Release.sha256(Buffer.from(token)), permissions, repositories: need("token-repositories").split(","), expires_at: need("token-expires-at") },
        checkedBy: need("checked-by"),
        now: new Date(),
      });
      report([...tokenIssues, ...problems], `ok preflight: ${record.review_mode}, approvers ${record.approvers.join(", ")}`);
      NodeFS.writeFileSync(need("out"), `${JSON.stringify(record, null, 2)}\n`, { flag: "wx" });
      break;
    }
    case "check-preflight": {
      const token = process.env.GH_TOKEN ?? "";
      const headers = Release.responseHeaders(NodeFS.readFileSync(need("headers"), "utf8"));
      const problems = Release.tokenProblems(token, headers);
      problems.push(...Release.signerControlsProblems({
        record: readJson(need("record")),
        live: { rulesets: readLines(need("rulesets")), environment: readJson(need("environment")), policies: readJson(need("policies")) },
        tokenSha256: Release.sha256(Buffer.from(token)),
        tokenExpiration: headers["github-authentication-token-expiration"],
        now: new Date(),
      }));
      report(problems, "ok release controls and signing token match the preflight");
      break;
    }
    case "check-run": {
      const attestations = options.attestations === undefined ? undefined : options.attestations.split(",").map((file) => ({ file: NodePath.basename(file), results: readJson(file) }));
      const { problems, attempt } = Release.runProblems({
        run: readJson(need("run")),
        jobs: readLines(need("jobs")),
        approvals: readLines(need("approvals")),
        record: readJson(need("record")),
        runId: need("run-id"),
        tag: need("tag"),
        commit: need("commit"),
        manifest: options.manifest === undefined ? undefined : readJson(options.manifest),
        attestations,
      });
      report(problems, `ok run ${need("run-id")} attempt ${attempt}: draft approved in this attempt${attestations ? ", artifact bound to it" : ""}`);
      break;
    }
    case "check-draft": {
      const dir = need("dir");
      const digests = Object.fromEntries(NodeFS.readdirSync(dir).map((name) => [name, Release.sha256(NodeFS.readFileSync(NodePath.join(dir, name)))]));
      const { problems, notes } = Release.draftProblems(readJson(need("release")), { releaseId: need("release-id"), tag: need("tag"), version: need("version"), digests });
      for (const note of notes) console.log(`note: ${note}`);
      report(problems, `ok draft ${need("release-id")}: exactly the four files`);
      break;
    }
    case "check-release": {
      const { problems, assets } = Release.publishedProblems(JSON.parse(NodeFS.readFileSync(need("json"), "utf8")), {
        repository: need("repository"),
        tag: need("tag"),
        version: need("version"),
        server: need("server"),
      });
      if (problems.length) report(problems, "");
      for (const a of assets) console.log(`${a.name} ${a.url} ${a.size}`);
      break;
    }
    default:
      fail(`unknown command ${JSON.stringify(command)}`);
  }
} catch (error) {
  if (error instanceof Release.ReleaseError) fail(error.message);
  throw error;
}
