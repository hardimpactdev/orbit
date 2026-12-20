// The checks of the Conn Server release path (README.md beside this file). Pure Node, no
// dependencies, no process starts: the gate's decision, archive listings read from the bytes
// (tar.gz and zip, never extracted to decide), the unsigned app's manifest, and the comparison
// of a signed bundle with the unsigned one it came from. The signer on the Mac runs this file
// from its own reviewed install, never from a downloaded artifact.
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeZlib from "node:zlib";

export const TAG_PREFIX = "conn-server-v";
export const BUNDLE_NAME = "Conn Server.app";
export const BUNDLE_ID = "com.nckrtl.conn-server";
export const EXECUTABLE = "conn-server";
export const CODE_SIGNATURE_DIR = `${BUNDLE_NAME}/Contents/_CodeSignature`;
export const APP_EXECUTABLE = `${BUNDLE_NAME}/Contents/MacOS/${EXECUTABLE}`;
export const HELPER_NAME = "Factory Portal.app";
export const HELPER_REL = `Contents/Helpers/${HELPER_NAME}`;
export const HELPER_BUNDLE = `${BUNDLE_NAME}/${HELPER_REL}`;
export const HELPER_BUNDLE_ID = "com.nckrtl.conn-screen";
export const HELPER_EXECUTABLE_NAME = "ConnScreen";
export const HELPER_EXECUTABLE = `${HELPER_BUNDLE}/Contents/MacOS/${HELPER_EXECUTABLE_NAME}`;
export const HELPER_CODE_SIGNATURE_DIR = `${HELPER_BUNDLE}/Contents/_CodeSignature`;
export const MANIFEST_SCHEMA = 1;
export const REPOSITORY = "hardimpactdev/orbit";
export const WORKFLOW = ".github/workflows/conn-server-release.yml";
export const ENVIRONMENT = "conn-server-release";
export const TAG_PATTERN = "refs/tags/conn-server-v*";

// Developer ID trust (Apple, "Code Signing Requirement Language"). The Developer ID
// Certification Authority (intermediate) carries 1.2.840.113635.100.6.2.6; a Developer ID
// Application leaf carries 1.2.840.113635.100.6.1.13. `anchor apple generic` means Apple's root.
export const SIGN_TEAM = "9SVJ4SYB9B";
export const DEVELOPER_ID_CA_OID = "1.2.840.113635.100.6.2.6";
export const DEVELOPER_ID_APPLICATION_OID = "1.2.840.113635.100.6.1.13";

const SEMVER = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/;
const MAX_VERSION_LENGTH = 64;
const COMMIT = /^[0-9a-f]{40}$/;

function isReleaseVersion(value) {
  return typeof value === "string" && value.length <= MAX_VERSION_LENGTH && SEMVER.test(value);
}

export class ReleaseError extends Error {}

function refuse(message) {
  throw new ReleaseError(message);
}

// ---- names ----------------------------------------------------------------------------------

/** The version a release tag names, or null when the name is not `conn-server-v<semver>`. */
export function tagVersion(name) {
  if (typeof name !== "string" || !name.startsWith(TAG_PREFIX)) return null;
  const version = name.slice(TAG_PREFIX.length);
  return isReleaseVersion(version) ? version : null;
}

/** Release file names, one place for the workflow, the signer and the checks. */
export function names(version) {
  if (!isReleaseVersion(version)) refuse(`not a release version: ${JSON.stringify(version)}`);
  const linux = `conn-server-${version}-linux-x64`;
  const macos = `conn-server-${version}-macos-arm64`;
  return {
    tag: `${TAG_PREFIX}${version}`,
    linuxFolder: linux,
    linuxTarball: `${linux}.tar.gz`,
    macosFolder: macos,
    macosZip: `${macos}.zip`,
    unsignedZip: `${macos}-unsigned.zip`,
    unsignedManifest: `${macos}-unsigned.json`,
    unsignedArtifact: `${macos}-unsigned`,
    signedArtifact: `${macos}-signed`,
    linuxArtifact: linux,
    // The four public files of a release, in this order. The pin and download paths are the
    // same as before the move: /releases/download/<tag>/<one of these>.
    releaseAssets: [`${linux}.tar.gz`, `${linux}.tar.gz.sha256`, `${macos}.zip`, `${macos}.zip.sha256`],
  };
}

/** `[workspace.package] version` of a workspace Cargo.toml (as tools/release-tarball.mjs reads it). */
export function workspaceVersion(cargoToml) {
  const section = /^\[workspace\.package\]\s*$([\s\S]*?)(?=^\[|(?![\s\S]))/m.exec(cargoToml)?.[1] ?? "";
  const version = /^version\s*=\s*"([^"]+)"\s*$/m.exec(section)?.[1];
  if (!isReleaseVersion(version)) refuse("no release version in [workspace.package] of Cargo.toml");
  return version;
}

// ---- the gate -------------------------------------------------------------------------------

/**
 * What one run of the release workflow may do.
 *
 * - `publish`: a pushed `conn-server-v<version>` tag whose version is the crate's and whose
 *   commit is on the protected `main` (`onMain`, checked by the caller against origin/main).
 * - `dry-run`: workflow_dispatch on any branch or tag. Builds and checks everything; makes no
 *   attestation, no draft and no release.
 * - Anything else (pull requests of any kind, branch pushes, other tags, schedules) is refused.
 */
/**
 * Whether this repository may publish Conn Server releases. Off: the move of the release to
 * hardimpactdev/orbit is a rehearsal until its maintainers approve it, so a pushed tag that would
 * publish is refused and only dry runs build. Turn it on in a reviewed change, together with the
 * one-time settings in README.md.
 */
export const PUBLISH_APPROVED = false;

export function gate({ event, refType, refName, sha, crateVersion, onMain, publishApproved = PUBLISH_APPROVED }) {
  if (!COMMIT.test(sha ?? "")) refuse(`not a commit: ${JSON.stringify(sha)}`);
  if (!isReleaseVersion(crateVersion)) refuse(`not a crate version: ${JSON.stringify(crateVersion)}`);
  if (event === "workflow_dispatch") {
    return { mode: "dry-run", version: crateVersion, tag: null, reason: `dry run on ${refType} ${refName}` };
  }
  if (event !== "push") refuse(`the release never runs for ${event}`);
  if (refType !== "tag") refuse(`a push to ${refType} ${refName} does not release`);
  const version = tagVersion(refName);
  if (version === null) refuse(`tag ${refName} is not ${TAG_PREFIX}<semver>`);
  if (version !== crateVersion) refuse(`tag ${refName} does not match the crate version ${crateVersion} (expected ${TAG_PREFIX}${crateVersion})`);
  if (onMain !== true) refuse(`tag ${refName} points at ${sha}, which is not on main`);
  if (publishApproved !== true) refuse(`publishing ${refName} from this repository is not approved yet (PUBLISH_APPROVED); run a dry run with workflow_dispatch`);
  return { mode: "publish", version, tag: refName, reason: `release ${refName} at ${sha}` };
}

// ---- archive listings -----------------------------------------------------------------------

/** One member: `{ path, type: "file"|"dir"|"symlink"|"hardlink"|"other", mode, size, data? }`. */
function member(path, type, mode, size, data, link) {
  return { path, type, mode, size, data, link };
}

function octal(buffer, start, length) {
  const text = buffer.subarray(start, start + length).toString("latin1").replace(/\0.*$/s, "").trim();
  if (text === "") return 0;
  if (!/^[0-7]+$/.test(text)) refuse(`bad octal field ${JSON.stringify(text)} in tar header`);
  return Number.parseInt(text, 8);
}

function cString(buffer, start, length) {
  return buffer.subarray(start, start + length).toString("utf8").replace(/\0.*$/s, "");
}

function paxRecords(data) {
  const records = {};
  let at = 0;
  while (at < data.length) {
    const space = data.indexOf(0x20, at);
    if (space === -1) refuse("bad pax record");
    const length = Number.parseInt(data.subarray(at, space).toString("latin1"), 10);
    if (!Number.isInteger(length) || length <= space - at + 1 || at + length > data.length) refuse("bad pax record length");
    const body = data.subarray(space + 1, at + length).toString("utf8").replace(/\n$/, "");
    const eq = body.indexOf("=");
    if (eq === -1) refuse("bad pax record");
    records[body.slice(0, eq)] = body.slice(eq + 1);
    at += length;
  }
  return records;
}

/** Members of a gzip-compressed tar, from its bytes. */
export function tarMembers(gzipped) {
  const tar = NodeZlib.gunzipSync(gzipped);
  const members = [];
  let at = 0;
  let longName = null;
  let pax = null;
  while (at + 512 <= tar.length) {
    const header = tar.subarray(at, at + 512);
    if (header.every((byte) => byte === 0)) break;
    let sum = 0;
    for (let i = 0; i < 512; i++) sum += i >= 148 && i < 156 ? 32 : header[i];
    if (sum !== octal(header, 148, 8)) refuse(`tar header checksum mismatch at ${at}`);
    const flag = String.fromCharCode(header[156] || 48);
    const size = octal(header, 124, 12);
    const data = tar.subarray(at + 512, at + 512 + size);
    if (data.length !== size) refuse("tar is truncated");
    at += 512 + Math.ceil(size / 512) * 512;
    if (flag === "L") { longName = cString(data, 0, data.length); continue; }
    if (flag === "x") { pax = paxRecords(data); continue; }
    if (flag === "g") continue;
    const prefix = header.subarray(257, 262).toString("latin1") === "ustar" ? cString(header, 345, 155) : "";
    let path = longName ?? (prefix ? `${prefix}/${cString(header, 0, 100)}` : cString(header, 0, 100));
    if (pax?.path !== undefined) path = pax.path;
    const link = pax?.linkpath ?? cString(header, 157, 100);
    longName = null;
    pax = null;
    const type = { 0: "file", 7: "file", 5: "dir", 2: "symlink", 1: "hardlink" }[flag] ?? "other";
    const name = type === "dir" ? path.replace(/\/$/, "") : path;
    members.push(member(name, type, octal(header, 100, 8) & 0o7777, size, type === "file" ? Buffer.from(data) : undefined, link));
  }
  return members;
}

/** Members of a zip, from its central directory, with each file's inflated bytes. */
export function zipMembers(zip) {
  let end = -1;
  for (let i = zip.length - 22; i >= Math.max(0, zip.length - 22 - 65535); i--) {
    if (zip.readUInt32LE(i) === 0x06054b50) { end = i; break; }
  }
  if (end === -1) refuse("not a zip (no end of central directory)");
  const count = zip.readUInt16LE(end + 10);
  let at = zip.readUInt32LE(end + 16);
  if (count === 0xffff || at === 0xffffffff) refuse("zip64 archives are not accepted");
  const members = [];
  for (let n = 0; n < count; n++) {
    if (at + 46 > zip.length || zip.readUInt32LE(at) !== 0x02014b50) refuse("bad zip central directory");
    const madeBy = zip.readUInt16LE(at + 4);
    const flags = zip.readUInt16LE(at + 8);
    const method = zip.readUInt16LE(at + 10);
    const compressed = zip.readUInt32LE(at + 20);
    const size = zip.readUInt32LE(at + 24);
    const nameLength = zip.readUInt16LE(at + 28);
    const extraLength = zip.readUInt16LE(at + 30);
    const commentLength = zip.readUInt16LE(at + 32);
    const external = zip.readUInt32LE(at + 38);
    const local = zip.readUInt32LE(at + 42);
    const rawName = zip.subarray(at + 46, at + 46 + nameLength);
    at += 46 + nameLength + extraLength + commentLength;
    const path = rawName.toString("utf8");
    if (flags & 0x1) refuse(`${path}: encrypted zip members are not accepted`);
    if (madeBy >> 8 !== 3) refuse(`${path}: zip member has no Unix mode (made by ${madeBy >> 8})`);
    const unix = external >>> 16;
    const kind = unix & 0o170000;
    const type = kind === 0o100000 ? "file" : kind === 0o040000 ? "dir" : kind === 0o120000 ? "symlink" : "other";
    let data;
    if (type === "file" || type === "symlink") {
      if (zip.readUInt32LE(local) !== 0x04034b50) refuse(`${path}: bad local header`);
      const start = local + 30 + zip.readUInt16LE(local + 26) + zip.readUInt16LE(local + 28);
      const raw = zip.subarray(start, start + compressed);
      if (method === 0) data = Buffer.from(raw);
      else if (method === 8) data = NodeZlib.inflateRawSync(raw);
      else refuse(`${path}: zip method ${method} is not accepted`);
      if (data.length !== size) refuse(`${path}: size does not match the central directory`);
    }
    const name = type === "dir" ? path.replace(/\/$/, "") : path;
    members.push(member(name, type, unix & 0o7777, size, type === "file" ? data : undefined, type === "symlink" ? data.toString("utf8") : undefined));
  }
  return members;
}

/** Members of a folder on disk (lstat: a symlink stays a symlink and is never followed). */
export function treeMembers(root) {
  const members = [];
  const base = NodePath.dirname(root);
  const walk = (dir) => {
    const stat = NodeFS.lstatSync(dir);
    const rel = NodePath.relative(base, dir).split(NodePath.sep).join("/");
    if (stat.isSymbolicLink()) { members.push(member(rel, "symlink", stat.mode & 0o7777, 0, undefined, NodeFS.readlinkSync(dir))); return; }
    if (stat.isFile()) { members.push(member(rel, "file", stat.mode & 0o7777, stat.size, NodeFS.readFileSync(dir))); return; }
    if (!stat.isDirectory()) { members.push(member(rel, "other", stat.mode & 0o7777, 0)); return; }
    members.push(member(rel, "dir", stat.mode & 0o7777, 0));
    for (const entry of NodeFS.readdirSync(dir).sort()) walk(NodePath.join(dir, entry));
  };
  walk(root);
  return members;
}

/** Reads an archive by its name: `.tar.gz` or `.zip`. */
export function archiveMembers(file) {
  const bytes = NodeFS.readFileSync(file);
  if (file.endsWith(".tar.gz")) return tarMembers(bytes);
  if (file.endsWith(".zip")) return zipMembers(bytes);
  refuse(`${file}: not a .tar.gz or .zip`);
}

// ---- archive policy -------------------------------------------------------------------------

/** The layout each release archive must have. */
export function layout(kind, version) {
  const n = names(version);
  switch (kind) {
    case "linux":
      return {
        top: n.linuxFolder,
        required: ["conn-server", "chrome.json", "sdk-host/index.mjs", "sdk-host/package.json", "sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json"],
        executables: ["conn-server"],
        forbidden: [],
      };
    case "macos-unsigned":
    case "macos-signed":
      return {
        top: BUNDLE_NAME,
        required: [
          "Contents/Info.plist",
          "Contents/MacOS/conn-server",
          "Contents/Resources/AppIcon.icns",
          "Contents/Resources/sdk-host/index.mjs",
          "Contents/Resources/sdk-host/package.json",
          `${HELPER_REL}/Contents/Info.plist`,
          `${HELPER_REL}/Contents/MacOS/${HELPER_EXECUTABLE_NAME}`,
          `${HELPER_REL}/Contents/Resources/${HELPER_BUNDLE_ID}.plist`,
          ...(kind === "macos-signed"
            ? ["Contents/_CodeSignature/CodeResources", `${HELPER_REL}/Contents/_CodeSignature/CodeResources`]
            : []),
        ],
        executables: ["Contents/MacOS/conn-server", `${HELPER_REL}/Contents/MacOS/${HELPER_EXECUTABLE_NAME}`],
        forbidden: kind === "macos-unsigned" ? ["Contents/_CodeSignature", `${HELPER_REL}/Contents/_CodeSignature`] : [],
        allowedNestedBundles: [HELPER_REL],
        macosBundle: true,
      };
    default:
      refuse(`unknown archive kind ${kind}`);
  }
}

const DISALLOWED_NESTED_BUNDLE_SUFFIXES = [".app", ".xpc", ".framework", ".appex", ".plugin", ".kext", ".qlgenerator", ".mdimporter"];

function isDisallowedNestedBundleDir(rel, allowedNestedBundles) {
  if (allowedNestedBundles.has(rel)) return false;
  const last = rel.split("/").at(-1).toLowerCase();
  if (DISALLOWED_NESTED_BUNDLE_SUFFIXES.some((ext) => last.endsWith(ext))) return true;
  return last.endsWith(".bundle") && !rel.startsWith("Contents/Resources/");
}

/** Mach-O or Fat Mach-O header (mirrors crates/agent/src/macos/app_sign.rs `is_macho_header`). */
export function isMachO(bytes) {
  if (!bytes || bytes.length < 4) return false;
  const magic = bytes.readUInt32BE(0);
  if (magic === 0xfeedface || magic === 0xcefaedfe || magic === 0xfeedfacf || magic === 0xcffaedfe || magic === 0xcafebabf || magic === 0xbfbafeca) return true;
  if (magic === 0xcafebabe && bytes.length >= 8) {
    const nfat = bytes.readUInt32BE(4);
    return nfat >= 1 && nfat <= 32;
  }
  if (magic === 0xbebafeca && bytes.length >= 8) {
    const nfat = bytes.readUInt32LE(4);
    return nfat >= 1 && nfat <= 32;
  }
  return false;
}

/** Problems of one archive's members against its layout; an empty list is a pass. */
export function archiveProblems(members, { top, required, executables, forbidden, allowedNestedBundles = [], macosBundle = false }) {
  const problems = [];
  const seen = new Map();
  const seenLower = new Set();
  const allowedExecutables = new Set(executables.map((rel) => `${top}/${rel}`));
  const allowedBundles = new Set(allowedNestedBundles);
  for (const m of members) {
    const path = m.path;
    const segments = path.split("/");
    if (path === "" || path.startsWith("/") || /^[A-Za-z]:/.test(path) || path.includes("\\") || /[\0-\x1f\x7f]/.test(path)) {
      problems.push(`${JSON.stringify(path)}: unsafe path`); continue;
    }
    if (segments.some((s) => s === "" || s === "." || s === "..")) { problems.push(`${path}: unsafe path`); continue; }
    if (segments[0] !== top) { problems.push(`${path}: outside ${top}/`); continue; }
    if (segments.some((s) => s === "__MACOSX" || s.startsWith("._"))) { problems.push(`${path}: AppleDouble or resource-fork member`); continue; }
    if (seen.has(path)) { problems.push(`${path}: listed twice`); continue; }
    const lowerPath = path.toLowerCase();
    if (macosBundle && seenLower.has(lowerPath)) { problems.push(`${path}: case-colliding member path`); continue; }
    seen.set(path, m);
    seenLower.add(lowerPath);
    if (m.type !== "file" && m.type !== "dir") { problems.push(`${path}: ${m.type} members are not accepted${m.link ? ` (-> ${m.link})` : ""}`); continue; }
    if (m.mode & 0o7000) problems.push(`${path}: setuid, setgid or sticky mode ${m.mode.toString(8)}`);
    if (m.mode & 0o022) problems.push(`${path}: group or world writable mode ${m.mode.toString(8)}`);
    if (m.type === "file" && (m.mode & 0o444) !== 0o444) problems.push(`${path}: not readable by all (mode ${m.mode.toString(8)})`);
    if (macosBundle) {
      if (m.type === "dir" && path.startsWith(`${top}/`) && isDisallowedNestedBundleDir(path.slice(top.length + 1), allowedBundles)) {
        problems.push(`${path}: nested code bundle outside policy`);
      }
      if (m.type === "file" && !allowedExecutables.has(path)) {
        if ((m.mode & 0o111) !== 0) problems.push(`${path}: unexpected executable mode ${m.mode.toString(8)} outside signing policy`);
        if ((m.data && isMachO(m.data)) || /\.(dylib|so)$/i.test(path)) problems.push(`${path}: unexpected native binary outside signing policy`);
      }
    }
  }
  for (const rel of required) {
    const m = seen.get(`${top}/${rel}`);
    if (!m) problems.push(`${top}/${rel}: missing`);
    else if (m.type !== "file") problems.push(`${top}/${rel}: not a regular file`);
  }
  for (const rel of executables) {
    const m = seen.get(`${top}/${rel}`);
    if (m && m.type === "file" && (m.mode & 0o777) !== 0o755) problems.push(`${top}/${rel}: mode ${m.mode.toString(8)}, expected 755`);
  }
  for (const rel of forbidden) {
    const prefix = `${top}/${rel}`;
    for (const path of seen.keys()) if (path === prefix || path.startsWith(`${prefix}/`)) problems.push(`${path}: must not be in this archive`);
  }
  return problems;
}

export function sha256(bytes) {
  return NodeCrypto.createHash("sha256").update(bytes).digest("hex");
}

/** `<sha256>  <name>` as `sha256sum` and `shasum -a 256` write it; refuses anything else. */
export function checksumLine(text, name) {
  const match = /^([0-9a-f]{64}) [ *](.+)\n?$/.exec(text);
  if (!match) refuse(`checksum file for ${name} is not one sha256sum line`);
  if (match[2] !== name) refuse(`checksum file names ${match[2]}, not ${name}`);
  return match[1];
}

// ---- the Linux Agent Station on builds-main ---------------------------------------------------
//
// station-linux.yml publishes the linux tarball's bytes unchanged, keyed by the main commit, to
// Orbit's rolling builds-main release (monorepo/README.md, "Linux Agent Station on builds-main").
// The same checks run on the build's output and, after upload, on the anonymous download.

export const STATION_PLATFORM = "linux-x86_64";
/** The only package the SDK host ships (release-tarball.mjs). */
export const STATION_SDK_PACKAGE = "@anthropic-ai/claude-agent-sdk";

/** The archive and sidecar names for a full lowercase main commit. */
export function stationNames(sha) {
  if (!/^[0-9a-f]{40}$/.test(sha ?? "")) refuse(`not a full lowercase commit: ${JSON.stringify(sha)}`);
  const archive = `orbit-station-${sha}-${STATION_PLATFORM}.tar.gz`;
  return { archive, sidecar: `${archive}.sha256` };
}

/** The sidecar's only accepted text: lowercase SHA-256, two spaces, the final basename, one LF. */
export function stationSidecar(digest, name) {
  return `${digest}  ${name}\n`;
}

const PT_INTERP = 3;

/** Problems of an executable that must be a static x86-64 Linux ELF (no program interpreter). */
export function staticElfProblems(bytes) {
  if (!bytes || bytes.length < 64 || bytes.readUInt32BE(0) !== 0x7f454c46) return ["not an ELF executable"];
  if (bytes[4] !== 2 || bytes[5] !== 1) return ["not a 64-bit little-endian ELF"];
  const problems = [];
  const type = bytes.readUInt16LE(16);
  if (type !== 2 && type !== 3) problems.push(`ELF type ${type} is not an executable`);
  if (bytes.readUInt16LE(18) !== 62) problems.push(`ELF machine ${bytes.readUInt16LE(18)} is not x86-64`);
  const phoff = Number(bytes.readBigUInt64LE(32));
  const phentsize = bytes.readUInt16LE(54);
  const phnum = bytes.readUInt16LE(56);
  if (phnum === 0 || phentsize < 56 || phoff + phnum * phentsize > bytes.length) return [...problems, "ELF program headers are missing or truncated"];
  for (let i = 0; i < phnum; i++) {
    if (bytes.readUInt32LE(phoff + i * phentsize) === PT_INTERP) problems.push("dynamically linked: it names a program interpreter");
  }
  return problems;
}

/**
 * Problems of a staged or downloaded Station pair. `files` maps each name in the folder to its
 * bytes. It must hold exactly this commit's archive and sidecar. The sidecar must be exactly the
 * archive's line, and the archive must match `expectSha256` when one is given. Its layout must be
 * the versioned linux folder with a static x86-64 `conn-server`, `chrome.json` and an SDK host whose
 * node_modules hold only the Claude Agent SDK. An empty list is a pass.
 */
export function stationProblems(files, { sha, version, expectSha256 }) {
  const { archive, sidecar } = stationNames(sha);
  const names = [...files.keys()].sort();
  if (JSON.stringify(names) !== JSON.stringify([archive, sidecar].sort())) {
    return [`the folder must hold exactly ${archive} and ${sidecar}, not ${JSON.stringify(names)}`];
  }
  const problems = [];
  const bytes = files.get(archive);
  const digest = sha256(bytes);
  if (files.get(sidecar).toString("latin1") !== stationSidecar(digest, archive)) {
    problems.push(`${sidecar}: not exactly '<sha256>  ${archive}' and one LF for the archive's bytes`);
  }
  if (expectSha256 !== undefined && expectSha256 !== digest) problems.push(`${archive}: sha256 ${digest}, expected ${expectSha256}`);
  let members;
  try {
    members = tarMembers(bytes);
  } catch (error) {
    return [...problems, `${archive}: unreadable archive: ${error.message}`];
  }
  const policy = layout("linux", version);
  problems.push(...archiveProblems(members, policy));
  const at = (rel) => members.find((m) => m.path === `${policy.top}/${rel}` && m.type === "file");
  const exe = at("conn-server");
  if (exe) problems.push(...staticElfProblems(exe.data).map((p) => `${policy.top}/conn-server: ${p}`));
  const chrome = at("chrome.json");
  if (chrome) {
    try {
      const pin = JSON.parse(chrome.data.toString("utf8"));
      if (pin === null || typeof pin !== "object" || Array.isArray(pin)) problems.push(`${policy.top}/chrome.json: not a JSON object`);
    } catch {
      problems.push(`${policy.top}/chrome.json: not JSON`);
    }
  }
  const modules = `${policy.top}/sdk-host/node_modules/`;
  const shipped = new Set();
  for (const m of members) {
    if (!m.path.startsWith(modules) || m.path === modules) continue;
    const parts = m.path.slice(modules.length).split("/");
    if (parts[0] === "") continue;
    shipped.add(parts[0].startsWith("@") ? parts.slice(0, 2).join("/") : parts[0]);
  }
  for (const name of shipped) {
    if (name !== STATION_SDK_PACKAGE && name !== "@anthropic-ai") problems.push(`${modules}${name}: only ${STATION_SDK_PACKAGE} may ship`);
  }
  return problems;
}

// ---- bundle metadata ------------------------------------------------------------------------

/** The `<key>`/value pairs of a flat XML property list (what tools/macos-app.sh writes). */
export function plist(xml) {
  const dict = /<plist[^>]*>\s*<dict>([\s\S]*)<\/dict>\s*<\/plist>\s*$/.exec(xml)?.[1];
  if (dict === undefined) refuse("Info.plist is not an XML property list with one dict");
  const values = {};
  const pair = /<key>([^<]*)<\/key>\s*(?:<string>([^<]*)<\/string>|<(true|false)\/>)/g;
  let rest = dict;
  for (const match of dict.matchAll(pair)) {
    if (match[1] in values) refuse(`Info.plist lists ${match[1]} twice`);
    values[match[1]] = match[2] ?? match[3] === "true";
    rest = rest.replace(match[0], "");
  }
  if (rest.trim() !== "") refuse("Info.plist holds values other than strings and booleans");
  return values;
}

/** Arm64 Mach-O (64-bit, little-endian, CPU_TYPE_ARM64), read from the header only. */
export function isArm64MachO(bytes) {
  return bytes.length >= 8 && bytes.readUInt32LE(0) === 0xfeedfacf && bytes.readUInt32LE(4) === 0x0100000c;
}

/** Problems of the bundle's metadata against what this release must be. */
export function bundleProblems(members, { version, commit }) {
  const problems = [];
  if (!isReleaseVersion(version)) problems.push(`release version ${JSON.stringify(version)} must be a valid semantic version (1..=${MAX_VERSION_LENGTH} chars)`);
  if (!COMMIT.test(commit ?? "")) problems.push(`commit ${JSON.stringify(commit)} must be a 40-character lowercase hex SHA`);
  const info = members.find((m) => m.path === `${BUNDLE_NAME}/Contents/Info.plist`);
  const exe = members.find((m) => m.path === APP_EXECUTABLE);
  if (!info?.data) return ["Contents/Info.plist: missing"];
  let values;
  try { values = plist(info.data.toString("utf8")); } catch (error) { return [error.message]; }
  const expect = {
    CFBundleIdentifier: BUNDLE_ID,
    CFBundleExecutable: EXECUTABLE,
    CFBundleName: "Conn Server",
    CFBundlePackageType: "APPL",
    CFBundleShortVersionString: version,
    ConnServerCommit: commit,
    LSUIElement: true,
  };
  for (const [key, value] of Object.entries(expect)) {
    if (values[key] !== value) problems.push(`Info.plist ${key} is ${JSON.stringify(values[key])}, expected ${JSON.stringify(value)}`);
  }
  if (!/^[0-9]+(\.[0-9]+){0,2}$/.test(values.CFBundleVersion ?? "")) problems.push(`Info.plist CFBundleVersion ${JSON.stringify(values.CFBundleVersion)} is not a build number`);
  if (!exe?.data || !isArm64MachO(exe.data)) problems.push(`${APP_EXECUTABLE}: not an arm64 Mach-O`);
  const helperInfo = members.find((m) => m.path === `${HELPER_BUNDLE}/Contents/Info.plist`);
  const helperExe = members.find((m) => m.path === HELPER_EXECUTABLE);
  if (!helperInfo?.data) {
    problems.push(`${HELPER_REL}/Contents/Info.plist: missing`);
  } else {
    try {
      const helperValues = plist(helperInfo.data.toString("utf8"));
      const helperExpect = {
        CFBundleIdentifier: HELPER_BUNDLE_ID,
        CFBundleExecutable: HELPER_EXECUTABLE_NAME,
        CFBundleName: "Factory Portal",
        CFBundlePackageType: "APPL",
        CFBundleShortVersionString: version,
        LSUIElement: true,
      };
      for (const [key, value] of Object.entries(helperExpect)) {
        if (helperValues[key] !== value) problems.push(`${HELPER_REL}/Contents/Info.plist ${key} is ${JSON.stringify(helperValues[key])}, expected ${JSON.stringify(value)}`);
      }
      if (!/^[0-9]+(\.[0-9]+){0,2}$/.test(helperValues.CFBundleVersion ?? "")) problems.push(`${HELPER_REL}/Contents/Info.plist CFBundleVersion ${JSON.stringify(helperValues.CFBundleVersion)} is not a build number`);
    } catch (error) {
      problems.push(`${HELPER_REL}/Contents/Info.plist: ${error.message}`);
    }
  }
  if (!helperExe?.data || !isArm64MachO(helperExe.data)) problems.push(`${HELPER_EXECUTABLE}: not an arm64 Mach-O`);
  return problems;
}

// ---- manifests ------------------------------------------------------------------------------

/** Manifest entries of members, sorted: `{ path, type, mode, size, sha256 }`. */
export function entries(members) {
  return members
    .map((m) => ({ path: m.path, type: m.type, mode: m.mode, size: m.type === "file" ? m.size : 0, sha256: m.type === "file" ? sha256(m.data) : null }))
    .sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
}

/** The manifest of the unsigned app zip: what the signer and the publish check hold it to. */
export function unsignedManifest({ zipName, zipBytes, version, tag, commit, repository, runId, runAttempt }) {
  const members = zipMembers(zipBytes);
  const info = plist(members.find((m) => m.path === `${BUNDLE_NAME}/Contents/Info.plist`).data.toString("utf8"));
  return {
    schema: MANIFEST_SCHEMA,
    kind: "conn-server-macos-arm64-unsigned",
    version,
    tag,
    commit,
    repository,
    run: { id: String(runId), attempt: String(runAttempt) },
    zip: { name: zipName, sha256: sha256(zipBytes), bytes: zipBytes.length },
    bundle: { identifier: info.CFBundleIdentifier, shortVersion: info.CFBundleShortVersionString, build: info.CFBundleVersion, commit: info.ConnServerCommit },
    entries: entries(members),
  };
}

/** Problems of a manifest against the release it must describe and the zip it came with. */
export function manifestProblems(manifest, { version, tag, commit, repository, zipBytes }) {
  const problems = [];
  const n = names(version);
  if (manifest?.schema !== MANIFEST_SCHEMA || manifest?.kind !== "conn-server-macos-arm64-unsigned") return ["not an unsigned Conn Server manifest"];
  if (manifest.version !== version) problems.push(`manifest version ${manifest.version}, expected ${version}`);
  if (manifest.tag !== tag) problems.push(`manifest tag ${manifest.tag}, expected ${tag}`);
  if (manifest.commit !== commit) problems.push(`manifest commit ${manifest.commit}, expected ${commit}`);
  if (manifest.repository !== repository) problems.push(`manifest repository ${manifest.repository}, expected ${repository}`);
  if (manifest.zip?.name !== n.unsignedZip) problems.push(`manifest zip ${manifest.zip?.name}, expected ${n.unsignedZip}`);
  if (zipBytes) {
    if (manifest.zip?.sha256 !== sha256(zipBytes)) problems.push("the unsigned zip's sha256 is not the manifest's");
    else if (JSON.stringify(entries(zipMembers(zipBytes))) !== JSON.stringify(manifest.entries)) problems.push("the unsigned zip's members are not the manifest's");
  }
  return problems;
}

// codesign can resize __LINKEDIT for a different signature and leave that
// allocation in place on removal. Prove the allocation from the original, then reproduce the
// strip byte for byte. Only the release linker's thin arm64 layout qualifies.
function retainedLayout({ original: file, stripped }) {
  const page = 16384;
  if (file.length < 32 || !isArm64MachO(file) || file.readUInt32LE(8) !== 0 ||
      file.readUInt32LE(12) !== 2) return null; // CPU_SUBTYPE_ARM64_ALL, MH_EXECUTE
  const count = file.readUInt32LE(16);
  const end = 32 + file.readUInt32LE(20);
  if (end > stripped.length || end > file.length) return null;

  let at = 32, segmentEnd = 0, vmEnd = 0n;
  let linkedit, signature;
  for (let i = 0; i < count; i++) {
    if (at + 8 > end) return null;
    const cmd = file.readUInt32LE(at);
    const size = file.readUInt32LE(at + 4);
    if (size < 8 || size % 8 || at + size > end) return null;
    if (cmd === 0x19) { // LC_SEGMENT_64
      if (linkedit || size < 72 || size !== 72 + 80 * file.readUInt32LE(at + 64)) return null;
      const address = file.readBigUInt64LE(at + 24);
      const allocation = file.readBigUInt64LE(at + 32);
      const start = Number(file.readBigUInt64LE(at + 40));
      const length = Number(file.readBigUInt64LE(at + 48));
      if (start !== segmentEnd || start % page || start + length > file.length) return null;
      if (address < vmEnd || address % BigInt(page) || allocation < BigInt(length)) return null;
      vmEnd = address + allocation;
      if (vmEnd >= (1n << 64n)) return null;
      segmentEnd = start + length;
      const name = file.subarray(at + 8, at + 24);
      if (start === 0 && length && (!name.equals(Buffer.from("__TEXT".padEnd(16, "\0"))) || length < end)) return null;
      if (name.equals(Buffer.from("__LINKEDIT".padEnd(16, "\0")))) {
        if (size !== 72 || start < end || start >= stripped.length || segmentEnd !== file.length) return null;
        if (allocation !== BigInt(Math.ceil(length / page) * page)) return null;
        if (file.readUInt32LE(at + 56) !== 1 || file.readUInt32LE(at + 60) !== 1) return null; // read-only
        linkedit = { command: at, start };
      }
    } else if (cmd === 0x1d) { // LC_CODE_SIGNATURE, last command and last data in __LINKEDIT
      if (size !== 16 || at + size !== end) return null;
      signature = at;
    }
    at += size;
  }
  if (at !== end || !linkedit || !signature) return null;
  const offset = file.readUInt32LE(signature + 8);
  const size = file.readUInt32LE(signature + 12);
  if (offset !== Math.ceil(stripped.length / 16) * 16 || size < 12 || offset + size !== file.length ||
      file.subarray(stripped.length, offset).some((byte) => byte !== 0)) return null;

  // Bound the big-endian SuperBlob and its index. Apple verifies the signed
  // app separately. Compare the unused space only after checking both slots.
  const used = file.readUInt32BE(offset + 4);
  const blobs = file.readUInt32BE(offset + 8);
  if (file.readUInt32BE(offset) !== 0xfade0cc0 || !blobs || used < 12 + blobs * 8 || used > size) return null;

  // Only the header and load commands need a scratch copy.
  if (!file.subarray(end, stripped.length).equals(stripped.subarray(end))) return null;
  const expected = Buffer.from(file.subarray(0, end));
  expected.writeUInt32LE(count - 1, 16);
  expected.writeUInt32LE(end - 32 - 16, 20);
  expected.fill(0, signature, end);
  expected.writeBigUInt64LE(BigInt(stripped.length - linkedit.start), linkedit.command + 48);
  if (!expected.equals(stripped.subarray(0, end))) return null;
  return { vmSizeOffset: linkedit.command + 32, slotStart: offset, paddingStart: offset + used };
}

function sameExecutable(unsigned, signed) {
  const a = unsigned.stripped, b = signed.stripped;
  if (a.length !== b.length || a.length < 32 || !isArm64MachO(a)) return false;
  if (a.equals(b)) return true;
  const linker = retainedLayout(unsigned);
  const candidate = retainedLayout(signed);
  if (!linker || !candidate || linker.slotStart !== candidate.slotStart ||
      linker.vmSizeOffset !== candidate.vmSizeOffset) return false;

  // codesign can leave bytes from the old signature after the new SuperBlob.
  // Both slots end at EOF. Only the manifest-bound linker file can supply residue.
  if (unsigned.original.subarray(linker.paddingStart).some((byte) => byte !== 0)) return false;
  for (let i = candidate.paddingStart; i < signed.original.length; i++) {
    const byte = signed.original[i];
    if (byte !== 0 && (i >= unsigned.original.length || byte !== unsigned.original[i])) return false;
  }
  const offset = linker.vmSizeOffset;
  return a.subarray(0, offset).equals(b.subarray(0, offset)) && a.subarray(offset + 8).equals(b.subarray(offset + 8));
}

/**
 * Problems of a signed bundle against the unsigned one. Every unsigned member must be in the
 * signed bundle with the same type and mode, and every file with the same bytes, except the
 * main executable and the nested Factory Portal executable, compared after codesign removes each
 * signature. The only new members allowed are under Contents/_CodeSignature and
 * Contents/Helpers/Factory Portal.app/Contents/_CodeSignature.
 */
export function signedProblems(unsignedEntries, signedEntries, executables) {
  const problems = [];
  const signed = new Map(signedEntries.map((e) => [e.path, e]));
  const executablePairs = new Map([
    [APP_EXECUTABLE, executables?.unsigned || executables?.signed ? { unsigned: executables.unsigned, signed: executables.signed } : executables?.[APP_EXECUTABLE]],
    [HELPER_EXECUTABLE, executables?.helper ?? executables?.[HELPER_EXECUTABLE]],
  ]);
  for (const u of unsignedEntries) {
    const s = signed.get(u.path);
    signed.delete(u.path);
    if (!s) { problems.push(`${u.path}: missing from the signed bundle`); continue; }
    if (s.type !== u.type) { problems.push(`${u.path}: ${u.type} became ${s.type}`); continue; }
    if (s.mode !== u.mode) problems.push(`${u.path}: mode ${u.mode.toString(8)} became ${s.mode.toString(8)}`);
    if (executablePairs.has(u.path)) {
      const { unsigned, signed: candidate } = executablePairs.get(u.path) ?? {};
      if (!unsigned || !candidate) problems.push(`${u.path}: missing executable comparison`);
      else if (sha256(unsigned.original) !== u.sha256 || sha256(candidate.original) !== s.sha256) {
        problems.push(`${u.path}: extracted executable differs from archive`);
      } else if (!sameExecutable(unsigned, candidate)) {
        problems.push(`${u.path}: differs beyond its signature`);
      }
    } else if (s.sha256 !== u.sha256) problems.push(`${u.path}: contents changed`);
  }
  const allowedSigDirs = [CODE_SIGNATURE_DIR, HELPER_CODE_SIGNATURE_DIR];
  for (const path of signed.keys()) {
    if (!allowedSigDirs.some((dir) => path === dir || path.startsWith(`${dir}/`))) {
      problems.push(`${path}: added by signing outside Contents/_CodeSignature`);
    }
  }
  return problems;
}

/** Fields of `codesign -dvv` output that the release requires. */
export function signatureProblems(details, { team, identifier, adhoc = false }) {
  const problems = [];
  const field = (name) => new RegExp(`^${name}=(.*)$`, "m").exec(details)?.[1];
  const authorities = [...details.matchAll(/^Authority=(.*)$/gm)].map((m) => m[1]);
  if (field("Identifier") !== identifier) problems.push(`Identifier is ${field("Identifier")}, expected ${identifier}`);
  if (!/flags=0x[0-9a-f]+\([^)]*\bruntime\b/.test(details)) problems.push("no hardened runtime flag");
  if (adhoc) {
    if (!/^Signature=adhoc$/m.test(details)) problems.push("not an ad-hoc signature");
    if (authorities.length) problems.push("an ad-hoc signature has no authorities");
  } else {
    if (field("TeamIdentifier") !== team) problems.push(`TeamIdentifier is ${field("TeamIdentifier")}, expected ${team}`);
    // The whole chain, leaf first: a Developer ID Application leaf of this team, Apple's
    // Developer ID intermediate, Apple's root. The designated requirement proves the same
    // cryptographically (`codesign --verify --test-requirement`); this catches a wrong identity early.
    const leaf = new RegExp(`^Developer ID Application: .+ \\(${team}\\)$`);
    if (authorities.length !== 3 || !leaf.test(authorities[0] ?? "") || authorities[1] !== "Developer ID Certification Authority" || authorities[2] !== "Apple Root CA") {
      problems.push(`not signed by a Developer ID Application certificate of team ${team} under Apple's Developer ID chain (${authorities.join(" < ") || "no authority"})`);
    }
    if (field("Timestamp") === undefined) problems.push("no secure timestamp");
  }
  return problems;
}

/**
 * The designated requirement of a release signature: Apple's root, the Developer ID
 * intermediate, a Developer ID Application leaf of team 9SVJ4SYB9B, and the bundle id. Stricter
 * than codesign's default (no Mac App Store alternative). The signer embeds it
 * (`codesign --requirements "=designated => …"`) and both verifiers test it
 * (`codesign --verify --test-requirement "=…"`), so only Apple-issued Developer ID trust passes.
 */
export function designatedRequirement(identifier = BUNDLE_ID) {
  return `anchor apple generic and identifier "${identifier}" and certificate 1[field.${DEVELOPER_ID_CA_OID}] exists and certificate leaf[field.${DEVELOPER_ID_APPLICATION_OID}] exists and certificate leaf[subject.OU] = "${SIGN_TEAM}"`;
}

/** A requirement's text in one canonical form: codesign prints `exists` as a comment and may quote. */
function canonicalRequirement(text) {
  return text
    .replace(/\/\*\s*exists\s*\*\//g, "exists")
    .replace(/"([A-Za-z0-9.-]+)"/g, "$1")
    .replace(/\s+/g, " ")
    .trim();
}

/** Problems of `codesign -d -r-` output: the embedded designated requirement must be the release's. */
export function requirementProblems(output, identifier = BUNDLE_ID) {
  const lines = [...output.matchAll(/^designated => (.*)$/gm)].map((m) => m[1]);
  if (lines.length !== 1) return [`expected one designated requirement, found ${lines.length}`];
  const expected = designatedRequirement(identifier);
  if (canonicalRequirement(lines[0]) !== canonicalRequirement(expected)) {
    return [`designated requirement is "${lines[0]}", expected "${expected}"`];
  }
  return [];
}

/**
 * Problems of `codesign -d --entitlements - --xml` output. The release grants no entitlement:
 * the hardened runtime with nothing relaxed. Empty output or an empty dict passes; any key fails.
 */
export function entitlementProblems(output) {
  const text = output.replace(/^\uFEFF/, "").trim();
  if (text === "") return [];
  const keys = [...text.matchAll(/<key>([^<]*)<\/key>/g)].map((m) => m[1]);
  if (keys.length) return keys.map((key) => `unexpected entitlement ${key}`);
  const dict = /<plist[^>]*>\s*(<dict\s*\/>|<dict>\s*<\/dict>)\s*<\/plist>\s*$/.test(text);
  return dict ? [] : ["entitlements are not an empty property list"];
}

// ---- release controls, the signing token and the preflight record ---------------------------
//
// What a read-only token can and cannot see (GitHub REST API description, checked against
// github/rest-api-description; README.md "What the signer can see"):
// - a ruleset's `bypass_actors` only for users with write access to it; its `updated_at`, rules,
//   conditions and `current_user_can_bypass` (repository-level endpoint) for readers;
// - an environment's reviewers, `prevent_self_review`, `can_admins_bypass`, branch policy and
//   `updated_at` for readers. `can_admins_bypass` is not in the published REST description; it
//   was measured in both the public and the admin GET of an environment, so it is required here
//   and a missing value is a refusal;
// - no draft release: drafts are listed only for users with push access;
// - nothing about a fine-grained token's own permissions.
// So the signer checks what it can read, and takes the rest only from a preflight record that a
// repository admin made outside the signing account and signed with an SSH key the signer's
// reviewed install trusts. A fact neither shows is a refusal, never a pass.

const DAY_MS = 24 * 60 * 60 * 1000;
export const PREFLIGHT_KIND = "conn-server-release-preflight";
/** `ssh-keygen -Y sign -n` namespace of the preflight record's signature. */
export const PREFLIGHT_NAMESPACE = "conn-server-release-preflight";
export const PREFLIGHT_MAX_AGE_MS = 7 * DAY_MS;
export const TOKEN_MAX_LIFETIME_MS = 8 * DAY_MS;
/** The signing token's fine-grained permissions, exactly: all read, none write. */
export const SIGNER_TOKEN_PERMISSIONS = Object.freeze({ actions: "read", attestations: "read", contents: "read", metadata: "read" });
/** `single-maintainer`: one release maintainer approves explicitly. `two-person`: a second person must. */
export const REVIEW_MODES = ["single-maintainer", "two-person"];
/**
 * Who may bypass the creation rule of release tags: the release admin role (RepositoryRole 5,
 * the repository's admin role), a named team or a named user. Never the organization admin, a
 * write or maintain role, a deploy key or an app.
 */
const ADMIN_ROLE_ID = 5;
const creationBypassAllowed = (a) => (a?.actor_type === "RepositoryRole" && a?.actor_id === ADMIN_ROLE_ID) || a?.actor_type === "Team" || a?.actor_type === "User";
/** The workflow's job names (`name:`), held equal to the workflow by workflows.test.mjs. */
export const JOBS = Object.freeze({
  macos: "Unsigned app (macos-arm64)",
  attest: "Attest the unsigned app",
  draft: "Draft release (approval)",
  intake: "Signed app intake (approval)",
});

function coversReleaseTags(r) {
  const include = r?.conditions?.ref_name?.include;
  const exclude = r?.conditions?.ref_name?.exclude ?? [];
  if (!Array.isArray(include) || !Array.isArray(exclude)) return false;
  // Any exclusion that could match a release tag fails: the ruleset must cover all of them.
  const excludes = (p) => p === "~ALL" || typeof p !== "string" || p.startsWith("refs/tags/conn-server-v") || TAG_PATTERN.startsWith(p.replace(/[*?[].*$/, ""));
  return (include.includes(TAG_PATTERN) || include.includes("~ALL")) && !exclude.some(excludes);
}

const ruleTypes = (r) => new Set((Array.isArray(r?.rules) ? r.rules : []).map((rule) => rule?.type));

/**
 * The active tag rulesets over refs/tags/conn-server-v*: `immutable` ones block updates and
 * deletions, `creation` ones restrict who may create a release tag. One ruleset may be both.
 */
export function releaseRulesets(rulesets) {
  const active = (rulesets ?? []).filter((r) => r?.target === "tag" && r?.enforcement === "active" && coversReleaseTags(r));
  return {
    immutable: active.filter((r) => ruleTypes(r).has("update") && ruleTypes(r).has("deletion")),
    creation: active.filter((r) => ruleTypes(r).has("creation")),
  };
}

/** Problems of one ruleset's bypass actors. Immutable: none at all. Creation: named people only. */
function bypassProblems(r, { immutable, creation }) {
  const actors = r.bypass_actors;
  const problems = [];
  if (immutable && actors.length) {
    problems.push(`ruleset ${r.id} blocks tag updates and deletions but lets ${actors.map((a) => a?.actor_type).join(", ")} bypass it; it must have no bypass actor, administrators included`);
  }
  if (creation && !immutable) {
    for (const a of actors) {
      if (!creationBypassAllowed(a)) {
        problems.push(`ruleset ${r.id}: ${a?.actor_type}${a?.actor_id == null ? "" : ` ${a.actor_id}`} may create release tags; only the release admin role (RepositoryRole ${ADMIN_ROLE_ID}), a team or a user may`);
      }
    }
    if (!actors.length) problems.push(`ruleset ${r.id} restricts release tag creation to nobody; give the release admin role (RepositoryRole ${ADMIN_ROLE_ID}) bypass for creation`);
  }
  return problems;
}

function iso(value) {
  const ms = typeof value === "string" ? Date.parse(value) : Number.NaN;
  return Number.isFinite(ms) ? ms : null;
}

/** The settings view of one environment, as the record keeps it. */
function environmentView(environment, policies) {
  const reviewers = (environment?.protection_rules ?? []).find((rule) => rule?.type === "required_reviewers");
  return {
    id: environment?.id,
    name: environment?.name,
    updated_at: environment?.updated_at,
    reviewers: Array.isArray(reviewers?.reviewers) ? reviewers.reviewers.map((r) => `${r?.type}:${r?.reviewer?.login ?? r?.reviewer?.slug ?? r?.reviewer?.id}`).sort() : null,
    prevent_self_review: typeof reviewers?.prevent_self_review === "boolean" ? reviewers.prevent_self_review : null,
    can_admins_bypass: typeof environment?.can_admins_bypass === "boolean" ? environment.can_admins_bypass : null,
    branch_policies: Array.isArray(policies?.branch_policies) ? policies.branch_policies.map((p) => `${p?.type}:${p?.name}`).sort() : null,
    deployment_branch_policy: environment?.deployment_branch_policy ?? null,
  };
}

/**
 * What the REST API shows of the release controls to the caller. `problems` are settings that
 * are wrong or not shown where they must be; `unknown` lists what this view cannot show (bypass
 * actors without write access). Each unknown must come from a preflight record.
 *
 * The model: two distinct active tag rulesets over refs/tags/conn-server-v*. One blocks updates
 * and deletions and has no bypass actor at all. The other restricts creation, and only the
 * release admin role (or a named team or user) bypasses it, for creation only. The environment
 * has required reviewers, `can_admins_bypass: false`, and deploys from the tag pattern only.
 */
export function controlsView({ rulesets, environment, policies }) {
  const problems = [];
  const unknown = [];
  const { immutable, creation } = releaseRulesets(rulesets);
  if (immutable.length === 0) problems.push(`no active tag ruleset covers ${TAG_PATTERN} with update and deletion rules`);
  if (creation.length === 0) problems.push(`no active tag ruleset covers ${TAG_PATTERN} with a creation rule`);
  const relevant = [...new Set([...immutable, ...creation])];
  for (const r of relevant) {
    const role = { immutable: immutable.includes(r), creation: creation.includes(r) };
    if (iso(r.updated_at) === null) problems.push(`ruleset ${r.id} has no updated_at; the preflight cannot be bound to it`);
    if (Array.isArray(r.bypass_actors)) problems.push(...bypassProblems(r, role));
    else unknown.push(`ruleset ${r.id} bypass actors (shown only with write access)`);
    if (role.immutable) {
      if (r.current_user_can_bypass === undefined) unknown.push(`ruleset ${r.id} current_user_can_bypass`);
      else if (r.current_user_can_bypass !== "never") problems.push(`ruleset ${r.id}: this token's user can bypass it (${r.current_user_can_bypass})`);
    }
  }
  const env = environmentView(environment, policies);
  if (env.name !== ENVIRONMENT) return { problems: [...problems, `environment ${ENVIRONMENT} is missing or not readable`], unknown, env, relevant };
  if (iso(env.updated_at) === null) problems.push(`environment ${ENVIRONMENT} has no updated_at; the preflight cannot be bound to it`);
  if (!env.reviewers?.length) problems.push(`environment ${ENVIRONMENT} has no required reviewers`);
  if (env.prevent_self_review === null) problems.push(`environment ${ENVIRONMENT} does not show prevent_self_review`);
  if (env.can_admins_bypass === null) problems.push(`environment ${ENVIRONMENT} does not show can_admins_bypass; it must be false`);
  else if (env.can_admins_bypass !== false) problems.push(`environment ${ENVIRONMENT} lets administrators bypass its reviewers (can_admins_bypass true)`);
  const policy = env.deployment_branch_policy;
  if (policy?.custom_branch_policies !== true || policy?.protected_branches !== false) problems.push(`environment ${ENVIRONMENT} must allow selected tags only`);
  if (env.branch_policies === null) problems.push(`environment ${ENVIRONMENT} deployment policies are not readable`);
  else if (env.branch_policies.length !== 1 || env.branch_policies[0] !== "tag:conn-server-v*") problems.push(`environment ${ENVIRONMENT} deploys from ${env.branch_policies.join(", ") || "nothing"}, expected only tag:conn-server-v*`);
  return { problems, unknown, env, relevant };
}

/**
 * The review mode and "prevent self-review" agree. Single maintainer: it is off, so the one
 * maintainer can approve the run they started (each environment job, explicitly). Two persons:
 * it is on, so the run's actor cannot approve it.
 */
function modeProblems(mode, preventSelfReview) {
  if (mode === "single-maintainer" && preventSelfReview !== false) return [`single-maintainer mode needs "prevent self-review" off in ${ENVIRONMENT}, so the maintainer can approve`];
  if (mode === "two-person" && preventSelfReview !== true) return [`two-person mode needs "prevent self-review" on in ${ENVIRONMENT}`];
  return [];
}

function tokenSpecProblems(token, { repository, createdMs }) {
  const problems = [];
  if (!/^[0-9a-f]{64}$/.test(token?.sha256 ?? "")) problems.push("the signing token's sha256 is missing");
  const permissions = token?.permissions ?? {};
  const want = SIGNER_TOKEN_PERMISSIONS;
  if (JSON.stringify(Object.keys(permissions).sort().map((k) => [k, permissions[k]])) !== JSON.stringify(Object.keys(want).sort().map((k) => [k, want[k]]))) {
    problems.push(`the signing token's permissions are ${JSON.stringify(permissions)}, expected exactly ${JSON.stringify(want)}`);
  }
  if (JSON.stringify(token?.repositories) !== JSON.stringify([repository])) problems.push(`the signing token must reach ${repository} only, not ${JSON.stringify(token?.repositories)}`);
  const expires = iso(token?.expires_at);
  if (expires === null) problems.push("the signing token has no expiry");
  else if (expires - createdMs > TOKEN_MAX_LIFETIME_MS) problems.push(`the signing token expires ${token.expires_at}, more than 8 days after the preflight`);
  return problems;
}

/**
 * The preflight record, made by a repository admin outside the signing account, from the admin's
 * view of the settings plus what only the settings pages show (attested by that admin).
 * Returns `{ record, problems }`; a record is only written when `problems` is empty.
 */
export function preflightRecord({ repository, rulesets, environment, policies, approvers, reviewMode, token, checkedBy, now }) {
  const view = controlsView({ rulesets, environment, policies });
  const problems = [...view.problems];
  for (const r of view.relevant) if (!Array.isArray(r.bypass_actors)) problems.push(`ruleset ${r.id} bypass actors are not visible; run the preflight as a repository admin`);
  if (!REVIEW_MODES.includes(reviewMode)) problems.push(`review mode must be one of ${REVIEW_MODES.join(", ")}`);
  problems.push(...modeProblems(reviewMode, view.env.prevent_self_review));
  const logins = Array.isArray(approvers) ? [...new Set(approvers)].sort() : [];
  if (!logins.length || logins.some((l) => !/^[A-Za-z0-9-]+$/.test(l))) problems.push("approvers must list the GitHub logins who may approve the environment");
  if (reviewMode === "two-person" && logins.length < 2) problems.push("two-person mode needs at least two approvers");
  if (!/^[A-Za-z0-9-]+$/.test(checkedBy ?? "")) problems.push("the admin's login is unknown");
  const createdMs = now.getTime();
  problems.push(...tokenSpecProblems(token, { repository, createdMs }));
  if ((iso(token?.expires_at) ?? 0) <= createdMs) problems.push("the signing token has already expired");
  const record = {
    schema: 1,
    kind: PREFLIGHT_KIND,
    repository,
    created_at: now.toISOString(),
    checked_by: checkedBy,
    review_mode: reviewMode,
    approvers: logins,
    rulesets: view.relevant.map((r) => ({ id: r.id, name: r.name, updated_at: r.updated_at, bypass_actors: (r.bypass_actors ?? []).map((a) => ({ actor_type: a?.actor_type, actor_id: a?.actor_id ?? null, bypass_mode: a?.bypass_mode ?? null })) })),
    environment: { ...view.env, deployment_branch_policy: undefined },
    // The token's permissions are not readable through the API: the admin copies them from the
    // organization's settings (Personal access tokens), where the token was approved.
    signing_token_from: "organization settings, Personal access tokens",
    signing_token: { sha256: token?.sha256, permissions: token?.permissions, repositories: token?.repositories, expires_at: token?.expires_at },
    result: "pass",
  };
  return { record, problems };
}

/** The headers of `gh api -i` output, lower-cased names. */
export function responseHeaders(text) {
  const headers = {};
  for (const line of text.split(/\r?\n/).slice(1)) {
    if (line.trim() === "") break;
    const colon = line.indexOf(":");
    if (colon <= 0) continue;
    const name = line.slice(0, colon).trim().toLowerCase();
    const value = line.slice(colon + 1).trim();
    headers[name] = [headers[name], value].filter(Boolean).join(", ");
  }
  return headers;
}

/**
 * Problems of the session token, without writing anything: it must be a fine-grained personal
 * access token (`github_pat_`), not a classic or OAuth token (`X-OAuth-Scopes`). Its permissions
 * cannot be read through the API; the preflight record holds them, bound by the token's sha256.
 */
export function tokenProblems(token, headers = {}) {
  const problems = [];
  if (typeof token !== "string" || !/^github_pat_[A-Za-z0-9_]{20,}$/.test(token)) {
    problems.push("GH_TOKEN is not a fine-grained personal access token (github_pat_...); classic and OAuth tokens carry scopes that cannot be limited to read");
  }
  if (headers["x-oauth-scopes"]) problems.push("GitHub reports OAuth scopes for GH_TOKEN; use a fine-grained read-only token");
  return problems;
}

/**
 * Problems of the controls as the signer sees them, against the signed preflight record.
 * `live` is the signer's read-only view; `tokenSha256` the sha256 of its GH_TOKEN; the optional
 * `tokenExpiration` the `GitHub-Authentication-Token-Expiration` header, when GitHub sends one.
 */
export function signerControlsProblems({ record, live, tokenSha256, tokenExpiration, now }) {
  const problems = [];
  if (record?.schema !== 1 || record?.kind !== PREFLIGHT_KIND) return ["not a Conn Server release preflight record"];
  if (record.repository !== REPOSITORY) problems.push(`the preflight is for ${record.repository}, not ${REPOSITORY}`);
  if (record.result !== "pass") problems.push("the preflight did not pass");
  if (!REVIEW_MODES.includes(record.review_mode)) problems.push(`unknown review mode ${JSON.stringify(record.review_mode)}`);
  if (!Array.isArray(record.approvers) || !record.approvers.length) problems.push("the preflight names no approvers");
  const created = iso(record.created_at);
  const nowMs = now.getTime();
  if (created === null || created > nowMs + 5 * 60 * 1000) problems.push(`the preflight time ${record.created_at} is not valid`);
  else if (nowMs - created > PREFLIGHT_MAX_AGE_MS) problems.push(`the preflight of ${record.created_at} is older than 7 days; run it again`);

  // The token: the one the admin reviewed, with read permissions only, not expired.
  problems.push(...tokenSpecProblems(record.signing_token, { repository: REPOSITORY, createdMs: created ?? 0 }));
  if (record.signing_token?.sha256 !== tokenSha256) problems.push("GH_TOKEN is not the token the preflight reviewed");
  const expires = iso(record.signing_token?.expires_at);
  if (expires !== null && expires <= nowMs) problems.push("the signing token has expired");
  if (tokenExpiration !== undefined) {
    const header = iso(tokenExpiration.replace(/ UTC$/, "Z").replace(" ", "T").replace(/ ([+-]\d{4})$/, "$1"));
    if (header === null) problems.push(`GitHub reports an unreadable token expiry ${tokenExpiration}`);
    else if (expires !== null && header > expires + 60 * 1000) problems.push(`GitHub reports the token expires ${tokenExpiration}, later than the preflight's ${record.signing_token.expires_at}`);
  }

  // The settings, as this token sees them now, must be the ones the preflight checked.
  const view = controlsView(live);
  problems.push(...view.problems);
  const recorded = new Map((record.rulesets ?? []).map((r) => [r.id, r]));
  const { immutable, creation } = releaseRulesets(live.rulesets);
  for (const r of view.relevant) {
    const rec = recorded.get(r.id);
    if (!rec) { problems.push(`ruleset ${r.id} is not in the preflight; run it again`); continue; }
    recorded.delete(r.id);
    if (rec.updated_at !== r.updated_at) { problems.push(`ruleset ${r.id} changed since the preflight (${rec.updated_at} -> ${r.updated_at}); run it again`); continue; }
    if (!Array.isArray(rec.bypass_actors)) { problems.push(`the preflight has no bypass actors for ruleset ${r.id}`); continue; }
    problems.push(...bypassProblems({ ...r, bypass_actors: rec.bypass_actors }, { immutable: immutable.includes(r), creation: creation.includes(r) }));
  }
  for (const id of recorded.keys()) problems.push(`ruleset ${id} of the preflight no longer covers release tags; run it again`);
  const env = record.environment ?? {};
  if (env.id !== view.env.id || env.updated_at !== view.env.updated_at) problems.push(`environment ${ENVIRONMENT} changed since the preflight (${env.updated_at} -> ${view.env.updated_at}); run it again`);
  for (const key of ["reviewers", "branch_policies", "prevent_self_review", "can_admins_bypass"]) {
    if (JSON.stringify(view.env[key]) !== JSON.stringify(env[key])) problems.push(`environment ${ENVIRONMENT} ${key} differs from the preflight`);
  }
  problems.push(...modeProblems(record.review_mode, view.env.prevent_self_review));
  return problems;
}

// ---- the run the signer signs for -----------------------------------------------------------

const HOSTED_JOB = (job) =>
  Array.isArray(job?.labels) &&
  job.labels.length === 1 &&
  HOSTED_LABEL.test(job.labels[0]) &&
  (job.runner_group_name === undefined ||
    job.runner_group_name === null ||
    job.runner_group_name.toLowerCase() === "github actions");

// Narrow build-job policy for conn-server-release.yml's unsigned macOS build job only:
// GitHub-hosted xcode-27 (GitHub Actions group) or repo-level orbit-nick in runner group Default.
const MACOS_BUILD_JOB = (job) =>
  (Array.isArray(job?.labels) &&
    job.labels.length === 1 &&
    job.labels[0] === "xcode-27" &&
    (job.runner_group_name === undefined ||
      job.runner_group_name === null ||
      job.runner_group_name.toLowerCase() === "github actions")) ||
  (Array.isArray(job?.labels) &&
    job.labels.length === 1 &&
    job.labels[0] === "orbit-nick" &&
    job.runner_group_name === "Default");

/**
 * Problems of the release run, read with Actions read only (runs/{id}, runs/{id}/jobs?filter=all,
 * runs/{id}/approvals): the release workflow's push run of this tag at this commit, still running;
 * in its current attempt the draft job ran after the attempt started, on a hosted runner, and
 * succeeded, so it was approved in this attempt (the environment's administrator bypass is off,
 * per the preflight); signed intake has not started; an approved review of the environment by a
 * preflight approver (in two-person mode by someone other than the run's actor). With `manifest`
 * and `attestations` it also binds the artifact: the manifest names this run and the attempt of a
 * successful macOS build (`xcode-27` or repo-level `orbit-nick` in `Default`), and an attestation
 * of each file comes from this run, in the attempt of a successful hosted attest job, at or after
 * that build. Returns `{ problems, attempt }`.
 */
export function runProblems({ run, jobs, approvals, record, runId, tag, commit, manifest, attestations }) {
  const problems = [];
  const want = { id: Number(runId), head_sha: commit, path: WORKFLOW, event: "push", head_branch: tag, repository: REPOSITORY };
  const have = { id: run?.id, head_sha: run?.head_sha, path: run?.path, event: run?.event, head_branch: run?.head_branch, repository: run?.repository?.full_name };
  if (JSON.stringify(have) !== JSON.stringify(want)) return { problems: [`run ${runId} is not the release push run of ${tag} at ${commit} (${JSON.stringify(have)})`] };
  if (!["in_progress", "waiting", "queued", "pending", "requested"].includes(run.status)) problems.push(`run ${runId} is ${run.status}${run.conclusion ? ` (${run.conclusion})` : ""}; sign only for a run that waits for signed intake`);
  const attempt = run.run_attempt;
  if (!Number.isInteger(attempt) || attempt < 1) return { problems: [...problems, `run ${runId} has no attempt number`] };
  const started = iso(run.run_started_at);
  if (started === null) return { problems: [...problems, `run ${runId} has no run_started_at`] };

  const named = (name) => (jobs ?? []).filter((j) => j?.name === name && j?.run_id === Number(runId));
  const okHosted = (j) => j.status === "completed" && j.conclusion === "success" && HOSTED_JOB(j);
  const okMacosBuild = (j) => j.status === "completed" && j.conclusion === "success" && MACOS_BUILD_JOB(j);
  const draft = named(JOBS.draft).filter((j) => j.run_attempt === attempt && okHosted(j) && (iso(j.started_at) ?? 0) >= started);
  if (draft.length !== 1) problems.push(`the draft job did not succeed after approval in attempt ${attempt} of run ${runId} (a rerun needs a new approval of the draft job)`);
  const intake = named(JOBS.intake).filter((j) => j.run_attempt === attempt);
  if (intake.length !== 1) problems.push(`signed intake of attempt ${attempt} is not waiting`);
  else if (["in_progress", "completed"].includes(intake[0].status)) problems.push(`signed intake of attempt ${attempt} already ${intake[0].status === "completed" ? `finished (${intake[0].conclusion})` : "started"}`);

  const reviews = (approvals ?? []).filter((a) => (a?.environments ?? []).some((e) => e?.name === ENVIRONMENT));
  const approvers = new Set(record?.approvers ?? []);
  const approved = reviews.filter((a) => a.state === "approved" && approvers.has(a?.user?.login));
  if (!approved.length) problems.push(`run ${runId} has no approved review of ${ENVIRONMENT} by ${[...approvers].join(", ") || "a preflight approver"}`);
  if (record?.review_mode === "two-person") {
    const actors = new Set([run.actor?.login, run.triggering_actor?.login].filter(Boolean));
    if (!approved.some((a) => !actors.has(a.user.login))) problems.push(`two-person mode: no approval of ${ENVIRONMENT} by someone other than ${[...actors].join(", ")}`);
  }

  if (manifest !== undefined) {
    const builds = named(JOBS.macos).filter(okMacosBuild).map((j) => j.run_attempt);
    const attests = named(JOBS.attest).filter(okHosted).map((j) => j.run_attempt);
    const built = Number(manifest?.run?.attempt);
    if (manifest?.run?.id !== String(runId)) problems.push(`the manifest is from run ${manifest?.run?.id}, not ${runId}`);
    if (!builds.includes(built)) problems.push(`the manifest's attempt ${manifest?.run?.attempt} has no successful macOS build job (xcode-27 or orbit-nick in Default)`);
    for (const { file, results } of attestations ?? []) {
      const uris = (Array.isArray(results) ? results : []).map((r) => r?.verificationResult?.signature?.certificate?.runInvocationURI);
      const match = uris.some((uri) => {
        const m = /^https:\/\/github\.com\/([^/]+\/[^/]+)\/actions\/runs\/(\d+)\/attempts\/(\d+)$/.exec(uri ?? "");
        return m !== null && m[1] === REPOSITORY && m[2] === String(runId) && attests.includes(Number(m[3])) && Number(m[3]) >= built;
      });
      if (!match) problems.push(`${file}: no attestation from run ${runId} in the attempt of its attest job (${uris.join(", ") || "none"})`);
    }
    if (!(attestations ?? []).length) problems.push("no attestation to bind");
  }
  return { problems, attempt };
}

// ---- hosted intake of the draft -------------------------------------------------------------

/**
 * Problems of the draft release as the hosted intake job reads it (repos/{repo}/releases/{id},
 * with the job's contents: write token, which can see drafts): the draft the draft job made in
 * this run (same id, by github-actions[bot]), of this tag, still a draft, with exactly the four
 * files, each uploaded, and each asset's `digest` equal to the downloaded bytes' sha256 when
 * GitHub reports one. `digests` maps each file name to the sha256 of its downloaded bytes.
 * Returns `{ problems, notes }`.
 */
export function draftProblems(release, { releaseId, tag, version, digests }) {
  const problems = [];
  const notes = [];
  const want = names(version).releaseAssets;
  if (release?.id !== Number(releaseId)) problems.push(`release ${release?.id} is not the draft ${releaseId} of this run`);
  if (release?.draft !== true) problems.push(`release ${releaseId} is not a draft`);
  if (release?.tag_name !== tag) problems.push(`release ${releaseId} is for ${release?.tag_name}, not ${tag}`);
  if (release?.author?.login !== "github-actions[bot]") problems.push(`release ${releaseId} was made by ${release?.author?.login}, not the release workflow`);
  const assets = Array.isArray(release?.assets) ? release.assets : [];
  const have = assets.map((a) => a?.name).sort();
  if (JSON.stringify(have) !== JSON.stringify([...want].sort())) problems.push(`the draft holds ${have.join(", ") || "no files"}, expected exactly ${want.join(", ")}`);
  for (const a of assets) {
    if (a?.state !== "uploaded") problems.push(`${a?.name}: state ${a?.state}`);
    const local = digests?.[a?.name];
    if (!/^[0-9a-f]{64}$/.test(local ?? "")) { problems.push(`${a?.name}: not downloaded`); continue; }
    if (typeof a?.digest === "string") {
      if (a.digest !== `sha256:${local}`) problems.push(`${a.name}: GitHub's digest ${a.digest} is not the downloaded sha256:${local}`);
    } else notes.push(`${a?.name}: GitHub reports no digest; the downloaded bytes are checked`);
    notes.push(`${a?.name}: uploaded by ${a?.uploader?.login ?? "unknown"}`);
  }
  return { problems, notes };
}

// ---- the published release ------------------------------------------------------------------

/**
 * Problems of a published release (repos/{repo}/releases/tags/{tag}): published, not a draft,
 * exactly the four release files, each uploaded and served from the old download path
 * `{server}/{repo}/releases/download/{tag}/{name}`. Returns `{ problems, assets: [{ name, url, size }] }`.
 */
export function publishedProblems(release, { repository, tag, version, server }) {
  const problems = [];
  const want = names(version).releaseAssets;
  if (release?.tag_name !== tag) problems.push(`release tag is ${release?.tag_name}, expected ${tag}`);
  if (release?.draft !== false) problems.push(`${tag} is not published`);
  const assets = (release?.assets ?? []).map((a) => ({ name: a?.name, url: a?.browser_download_url, size: a?.size, state: a?.state }));
  const have = assets.map((a) => a.name).sort();
  if (JSON.stringify(have) !== JSON.stringify([...want].sort())) problems.push(`${tag} holds ${have.join(", ") || "no files"}, expected exactly ${want.join(", ")}`);
  for (const a of assets) {
    if (a.state !== "uploaded") problems.push(`${a.name}: state ${a.state}`);
    const url = `${server}/${repository}/releases/download/${tag}/${a.name}`;
    if (a.url !== url) problems.push(`${a.name}: served from ${a.url}, expected ${url}`);
  }
  return { problems, assets: want.map((name) => assets.find((a) => a.name === name)).filter(Boolean) };
}

// ---- pull request jobs run on GitHub-hosted runners only ------------------------------------

/** GitHub-hosted runner labels: `ubuntu-…`, `macos-…`, `windows-…` (larger runners included). */
// GitHub's standard runner labels, plus exactly `xcode-27`: the GA macOS 27 arm64 image, which
// GitHub names after its Xcode (macos-latest is still macOS 26). No other xcode-* label passes.
const HOSTED_LABEL = /^(?:(?:ubuntu|macos|windows)-[0-9a-z.-]+|xcode-27)$/;

/**
 * Reviewed `runs-on` expressions that always name a GitHub-hosted runner: ci.yml's rust job picks
 * the 8-core Larger Runner in a private repository and the standard runner in a public one. No
 * repository variable can route a job elsewhere.
 */
export const HOSTED_EXPRESSIONS = [
  "${{ github.event.repository.private && 'ubuntu-24.04-8core' || 'ubuntu-24.04' }}",
];

const SELF_HOSTED_TRUST_CONDITION =
  "github.repository == 'hardimpactdev/orbit' && (" +
  "(github.actor != '' && !endsWith(github.actor, '[bot]') && github.triggering_actor != '' && !endsWith(github.triggering_actor, '[bot]') && github.event.sender.type == 'User' && (" +
  "(github.event_name == 'push' && github.ref == 'refs/heads/main') || " +
  "(github.event_name == 'merge_group' && startsWith(github.ref, 'refs/heads/gh-readonly-queue/main/pr-') && github.actor_id == '18613261') || " +
  "(github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' && github.event.pull_request.user.type == 'User' && github.event.pull_request.user.login != '' && !endsWith(github.event.pull_request.user.login, '[bot]') && (" +
  "github.event.pull_request.author_association == 'OWNER' || github.event.pull_request.author_association == 'MEMBER' || github.event.pull_request.author_association == 'COLLABORATOR' || " +
  "(github.event.pull_request.user.id == 18613261 && github.actor_id == '18613261' && github.triggering_actor == github.actor))))) || " +
  "(github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name == 'hardimpactdev/orbit' && " +
  "((github.event.pull_request.user.type == 'Bot' && github.event.pull_request.user.login == 'orbit-nckrtl[bot]' && github.event.pull_request.user.id == 331678173) || " +
  "(github.event.pull_request.user.type == 'User' && github.event.pull_request.user.login != '' && !endsWith(github.event.pull_request.user.login, '[bot]') && github.event.pull_request.user.id == 18613261)) && " +
  "((github.actor == 'orbit-nckrtl[bot]' && github.actor_id == '331678173' && (github.triggering_actor == 'orbit-nckrtl[bot]' || github.triggering_actor == 'nckrtl') && github.event.sender.type == 'Bot' && github.event.sender.login == 'orbit-nckrtl[bot]' && github.event.sender.id == 331678173) || " +
  "(github.actor != '' && !endsWith(github.actor, '[bot]') && github.actor_id == '18613261' && github.triggering_actor != '' && !endsWith(github.triggering_actor, '[bot]') && github.triggering_actor == github.actor && github.event.sender.type == 'User' && github.event.sender.id == 18613261))) || " +
  "(github.event_name == 'push' && github.ref == 'refs/heads/main' && github.actor == 'github-merge-queue[bot]' && github.actor_id == '118344674' && (github.triggering_actor == 'github-merge-queue[bot]' || github.triggering_actor == 'nckrtl') && github.event.sender.type == 'Bot' && github.event.sender.login == 'github-merge-queue[bot]' && github.event.sender.id == 118344674) || " +
  "(github.event_name == 'merge_group' && startsWith(github.ref, 'refs/heads/gh-readonly-queue/main/pr-') && github.actor == 'orbit-nckrtl[bot]' && github.actor_id == '331678173' && (github.triggering_actor == 'orbit-nckrtl[bot]' || github.triggering_actor == 'nckrtl') && github.event.sender.type == 'Bot' && github.event.sender.login == 'orbit-nckrtl[bot]' && github.event.sender.id == 331678173))";

const RELEASE_SELF_HOSTED_TRUST_CONDITION =
  "github.repository == 'hardimpactdev/orbit' && " +
  "(github.event_name == 'workflow_dispatch' || (github.event_name == 'push' && github.ref_type == 'tag' && startsWith(github.ref, 'refs/tags/conn-server-v'))) && " +
  "((github.actor != '' && !endsWith(github.actor, '[bot]') && github.actor_id == '18613261' && " +
  "github.triggering_actor != '' && !endsWith(github.triggering_actor, '[bot]') && github.triggering_actor == github.actor && " +
  "github.event.sender.type == 'User' && github.event.sender.id == 18613261) || " +
  "(github.actor == 'orbit-nckrtl[bot]' && github.actor_id == '331678173' && github.triggering_actor == 'orbit-nckrtl[bot]' && " +
  "github.event.sender.type == 'Bot' && github.event.sender.login == 'orbit-nckrtl[bot]' && github.event.sender.id == 331678173))";

const MAIN_LINUX_RELEASE_TRUST_CONDITION =
  "github.repository == 'hardimpactdev/orbit' && " +
  "github.event_name == 'push' && " +
  "github.ref == 'refs/heads/main' && " +
  "((github.actor != '' && !endsWith(github.actor, '[bot]') && " +
  "github.triggering_actor != '' && !endsWith(github.triggering_actor, '[bot]') && " +
  "github.event.sender.type == 'User') || " +
  "(github.actor == 'github-merge-queue[bot]' && github.actor_id == '118344674' && " +
  "(github.triggering_actor == 'github-merge-queue[bot]' || github.triggering_actor == 'nckrtl') && " +
  "github.event.sender.type == 'Bot' && github.event.sender.login == 'github-merge-queue[bot]' && " +
  "github.event.sender.id == 118344674))";

function selfHostedMacRunsOn(flagVar, runnerLabel) {
  return `\${{ vars.${flagVar} == 'true' && ${SELF_HOSTED_TRUST_CONDITION} && '${runnerLabel}' || 'xcode-27' }}`;
}

function selfHostedLinuxRunsOn(flagVar, runnerLabel, leaseCondition) {
  return `\${{ vars.${flagVar} == 'true' && ${leaseCondition} && ${SELF_HOSTED_TRUST_CONDITION} && '${runnerLabel}' || 'ubuntu-24.04' }}`;
}

function selfHostedMainLinuxReleaseRunsOn(flagVar, runnerLabel) {
  return `\${{ vars.${flagVar} == 'true' && ${MAIN_LINUX_RELEASE_TRUST_CONDITION} && '${runnerLabel}' || 'ubuntu-24.04' }}`;
}

function selfHostedReleaseMacRunsOn(flagVar, runnerLabel) {
  return `\${{ vars.${flagVar} == 'true' && ${RELEASE_SELF_HOSTED_TRUST_CONDITION} && '${runnerLabel}' || 'xcode-27' }}`;
}

/**
 * The seven reviewed non-hosted `runs-on` exceptions for macOS CI/build jobs (all routed via
 * `ORBIT_NICK_CI_ENABLED` -> `orbit-nick`):
 * - `.github/workflows/ci.yml` `macos-agent`
 * - `.github/workflows/ci.yml` `release-agent-darwin`
 * - `.github/workflows/macos-ipc.yml` `swift`
 * - `.github/workflows/conn-gpui-checks.yml` `macos`
 * - `.github/workflows/conn-ios-checks.yml` `apple`
 * - `.github/workflows/apple-signing-inputs.yml` `build-station`
 * - `.github/workflows/apple-signing-inputs.yml` `build-commander`
 * Each routes to its fixed self-hosted runner label only under its exact expression on
 * `hardimpactdev/orbit` for trusted human same-repo PRs, same-repo PRs from
 * `orbit-nckrtl[bot]` (user ID 331678173) including reruns by owner `nckrtl`, human pushes to `main`, or
 * verified `github-merge-queue[bot]` (user ID 118344674) pushes to `main` (including reruns
 * triggered by owner `nckrtl`), falling back to
 * `xcode-27` otherwise. Never treated as GitHub-hosted: `hostedRunsOn` stays false and
 * `selfHostedJobs` still reports them. Each job also runs a guarded `Reset self-hosted workspace`
 * step from `runner.temp` before `actions/checkout` when `runner.environment != 'github-hosted'`
 * so persistent self-hosted runners never carry over `.git` sparse-checkout state across jobs.
 */
export const REVIEWED_PR_SELF_HOSTED_RUNS_ON = Object.freeze([
  Object.freeze({
    workflow: ".github/workflows/ci.yml",
    job: "release-agent-darwin",
    allowWorkflowCall: false,
    runsOn: selfHostedMacRunsOn("ORBIT_NICK_CI_ENABLED", "orbit-nick"),
  }),
  Object.freeze({
    workflow: ".github/workflows/conn-gpui-checks.yml",
    job: "macos",
    allowWorkflowCall: true,
    runsOn: selfHostedMacRunsOn("ORBIT_NICK_CI_ENABLED", "orbit-nick"),
  }),
  Object.freeze({
    workflow: ".github/workflows/conn-ios-checks.yml",
    job: "apple",
    allowWorkflowCall: true,
    runsOn: selfHostedMacRunsOn("ORBIT_NICK_CI_ENABLED", "orbit-nick"),
  }),
  Object.freeze({
    workflow: ".github/workflows/apple-signing-inputs.yml",
    job: "build-station",
    allowWorkflowCall: true,
    runsOn: selfHostedMacRunsOn("ORBIT_NICK_CI_ENABLED", "orbit-nick"),
  }),
  Object.freeze({
    workflow: ".github/workflows/apple-signing-inputs.yml",
    job: "build-commander",
    allowWorkflowCall: true,
    runsOn: selfHostedMacRunsOn("ORBIT_NICK_CI_ENABLED", "orbit-studio"),
  }),
  Object.freeze({
    workflow: ".github/workflows/apple-signing-inputs.yml",
    job: "build-orbit",
    allowWorkflowCall: true,
    runsOn: selfHostedMacRunsOn("ORBIT_NICK_CI_ENABLED", "orbit-nick"),
  }),
  Object.freeze({
    workflow: ".github/workflows/apple-signing-inputs.yml",
    job: "build-ios",
    allowWorkflowCall: true,
    runsOn: selfHostedMacRunsOn("ORBIT_NICK_CI_ENABLED", "orbit-studio"),
  }),
  Object.freeze({
    workflow: ".github/workflows/ci.yml",
    job: "rust",
    allowWorkflowCall: false,
    runsOn: selfHostedLinuxRunsOn("ORBIT_LINUX_CI_ENABLED", "orbit-linux", "needs.plan.outputs.runner_rust == 'orbit-linux'"),
  }),
  Object.freeze({
    workflow: ".github/workflows/ci.yml",
    job: "rust-clippy",
    allowWorkflowCall: false,
    runsOn: selfHostedLinuxRunsOn("ORBIT_LINUX_CI_ENABLED", "orbit-linux", "needs.plan.outputs.runner_rust_clippy == 'orbit-linux'"),
  }),
  Object.freeze({
    workflow: ".github/workflows/ci.yml",
    job: "nats",
    allowWorkflowCall: false,
    runsOn: selfHostedLinuxRunsOn("ORBIT_LINUX_CI_ENABLED", "orbit-linux", "needs.plan.outputs.runner_nats == 'orbit-linux'"),
  }),
  Object.freeze({
    workflow: ".github/workflows/conn-server-checks.yml",
    job: "check",
    allowWorkflowCall: true,
    runsOn: selfHostedLinuxRunsOn(
      "ORBIT_LINUX_CI_ENABLED",
      "orbit-linux",
      "((matrix.group == 'lint' && inputs.runner_lint == 'orbit-linux') || (matrix.group == 'test' && inputs.runner_test == 'orbit-linux') || (matrix.group == 'flows' && inputs.runner_flows == 'orbit-linux'))",
    ),
  }),
  Object.freeze({
    workflow: ".github/workflows/conn-server-ci.yml",
    job: "musl",
    allowWorkflowCall: true,
    runsOn: selfHostedLinuxRunsOn("ORBIT_LINUX_CI_ENABLED", "orbit-linux", "inputs.runner == 'orbit-linux'"),
  }),
  Object.freeze({
    workflow: ".github/workflows/conn-checks.yml",
    job: "api",
    allowWorkflowCall: true,
    runsOn: selfHostedLinuxRunsOn("ORBIT_LINUX_CI_ENABLED", "orbit-linux", "inputs.api_runner == 'orbit-linux'"),
  }),
  Object.freeze({
    workflow: ".github/workflows/conn-checks.yml",
    job: "contracts",
    allowWorkflowCall: true,
    runsOn: selfHostedLinuxRunsOn("ORBIT_LINUX_CI_ENABLED", "orbit-linux", "inputs.contracts_runner == 'orbit-linux'"),
  }),
  Object.freeze({
    workflow: ".github/workflows/conn-gpui-checks.yml",
    job: "core",
    allowWorkflowCall: true,
    runsOn: selfHostedLinuxRunsOn("ORBIT_LINUX_CI_ENABLED", "orbit-linux", "inputs.core_runner == 'orbit-linux'"),
  }),
  Object.freeze({
    workflow: ".github/workflows/conn-ios-checks.yml",
    job: "bindings",
    allowWorkflowCall: true,
    runsOn: selfHostedLinuxRunsOn("ORBIT_LINUX_CI_ENABLED", "orbit-linux", "inputs.bindings_runner == 'orbit-linux'"),
  }),
]);

/**
 * The two reviewed non-hosted `runs-on` exceptions for `conn-server-release.yml` macOS jobs
 * (`macos` unsigned build and `verify-signed` verification, gated on `ORBIT_NICK_CI_ENABLED` ->
 * `orbit-nick`): routed only on canonical `hardimpactdev/orbit` for direct triggers by the owner
 * (`nckrtl`, immutable actor/sender ID `18613261`, `User`, non-bot, `triggering_actor == actor`)
 * or the owner's official `orbit-nckrtl[bot]` GitHub App (immutable bot user ID `331678173`,
 * `type: Bot`, matching `actor`, `actor_id`, `triggering_actor`, `sender.login` and `sender.id`)
 * via `workflow_dispatch` or a `conn-server-v*` tag push; falling back to GitHub-hosted `xcode-27`
 * otherwise. Never allowed on `pull_request`, `pull_request_target`, or `workflow_call` workflows.
 */
export const REVIEWED_MAIN_LINUX_RELEASE_RUNS_ON = Object.freeze([
  Object.freeze({
    workflow: ".github/workflows/ci.yml",
    job: "release-binaries",
    allowWorkflowCall: false,
    runsOn: selfHostedMainLinuxReleaseRunsOn("ORBIT_LINUX_RELEASE_CI_ENABLED", "orbit-linux-release"),
  }),
]);

export const REVIEWED_RELEASE_SELF_HOSTED_RUNS_ON = Object.freeze([
  Object.freeze({
    workflow: ".github/workflows/conn-server-release.yml",
    job: "macos",
    runsOn: selfHostedReleaseMacRunsOn("ORBIT_NICK_CI_ENABLED", "orbit-nick"),
  }),
  Object.freeze({
    workflow: ".github/workflows/conn-server-release.yml",
    job: "verify-signed",
    runsOn: selfHostedReleaseMacRunsOn("ORBIT_NICK_CI_ENABLED", "orbit-nick"),
  }),
]);

/** A job that calls a reusable workflow in the same repository's `.github/workflows`. */
const LOCAL_REUSABLE = /^\.\/\.github\/workflows\/[A-Za-z0-9_.-]+\.ya?ml$/;

/** A job condition that keeps it off every pull request event. */
const NOT_ON_PULL_REQUESTS = /^github\.event_name != 'pull_request'(\s*&&|$)/;

function reviewedPullRequestSelfHostedRunsOn(name, job, runsOn, onText) {
  if (/\bpull_request_target\b/.test(onText)) return false;
  const match = [...REVIEWED_PR_SELF_HOSTED_RUNS_ON, ...REVIEWED_MAIN_LINUX_RELEASE_RUNS_ON].find(
    (entry) => entry.workflow === name && entry.job === job && entry.runsOn === runsOn,
  );
  if (!match) return false;
  if (!match.allowWorkflowCall && /\bworkflow_call\b/.test(onText)) return false;
  if (match.allowWorkflowCall && /\bpull_request\b/.test(onText)) return false;
  return true;
}

/** The top-level `key:` block of a workflow, or null. */
function workflowSection(lines, key) {
  const start = lines.findIndex((l) => new RegExp(`^${key}:`).test(l));
  if (start === -1) return null;
  let end = lines.findIndex((l, i) => i > start && /^\S/.test(l) && !/^#/.test(l));
  if (end === -1) end = lines.length;
  return lines.slice(start, end);
}

/**
 * The jobs of a workflow: `{ job, runsOn, condition }`, read by its layout (two-space jobs,
 * four-space keys). Returns null when it has no jobs: section.
 */
export function workflowJobs(text) {
  const jobs = workflowSection(text.split("\n"), "jobs");
  if (jobs === null) return null;
  const starts = jobs.map((l, i) => (/^ {2}[A-Za-z0-9_-]+:\s*$/.test(l) ? i : -1)).filter((i) => i !== -1);
  return starts.map((start, n) => {
    const body = jobs.slice(start + 1, starts[n + 1] ?? jobs.length);
    const value = (key) => {
      const at = body.findIndex((l) => new RegExp(`^ {4}${key}:`).test(l));
      if (at === -1) return undefined;
      let text = body[at].replace(new RegExp(`^ {4}${key}:\\s*`), "");
      if (text === "" || /^[>|][-+]?$/.test(text)) {
        const more = [];
        for (const l of body.slice(at + 1)) { if (/^ {6}/.test(l)) more.push(l.trim()); else break; }
        text = more.join(" ");
      }
      return text.replace(/\s+#.*$/, "").replace(/\s+/g, " ").trim();
    };
    return { job: jobs[start].trim().replace(/:$/, ""), runsOn: value("runs-on"), condition: value("if"), name: value("name"), uses: value("uses") };
  });
}

/** Whether a `runs-on` value always names a GitHub-hosted runner. */
export function hostedRunsOn(runsOn) {
  if (runsOn === undefined) return false;
  if (HOSTED_EXPRESSIONS.includes(runsOn)) return true;
  const labels = runsOn.startsWith("[") ? runsOn.replace(/^\[|\]$/g, "").split(",").map((s) => s.trim().replace(/^["']|["']$/g, "")) : [runsOn.replace(/^["']|["']$/g, "")];
  return labels.length === 1 && HOSTED_LABEL.test(labels[0]);
}

/**
 * Problems of one workflow file: every job that a `pull_request` or `pull_request_target` event
 * can start must run on a GitHub-hosted runner, same-repository pull requests included, except the
 * seven reviewed `orbit-nick` opt-in routing expressions (`REVIEWED_PR_SELF_HOSTED_RUNS_ON`, none
 * of which is ever counted as GitHub-hosted). A reusable workflow (`workflow_call`) counts as one
 * a pull request can start. A job that calls a reusable workflow of this repository's
 * `.github/workflows` is checked through that file; any other `uses:` is refused. A job whose
 * `if:` starts with `github.event_name != 'pull_request'` is exempt. Fails closed on anything it
 * cannot read.
 */
export function pullRequestRunnerProblems(name, text) {
  const on = workflowSection(text.split("\n"), "on");
  if (on === null) return [`${name}: no on: section`];
  const onText = on.join("\n").replace(/#.*$/gm, "");
  if (!/\b(pull_request(_target)?|workflow_call)\b/.test(onText)) return [];
  const jobs = workflowJobs(text);
  if (jobs === null) return [`${name}: no jobs: section`];
  const problems = [];
  for (const { job, runsOn, condition, uses } of jobs) {
    if (condition !== undefined && NOT_ON_PULL_REQUESTS.test(condition)) continue;
    if (runsOn === undefined && uses !== undefined && LOCAL_REUSABLE.test(uses)) continue;
    if (runsOn === undefined) { problems.push(`${name}: job ${job} has no runs-on a pull request could use`); continue; }
    if (!hostedRunsOn(runsOn) && !reviewedPullRequestSelfHostedRunsOn(name, job, runsOn, onText)) {
      problems.push(`${name}: job ${job} runs pull request code on ${runsOn}, not a GitHub-hosted runner`);
    }
  }
  return problems;
}

/** Jobs of a workflow that may run on a runner that is not GitHub-hosted, whatever the event. */
export function selfHostedJobs(text) {
  return (workflowJobs(text) ?? []).filter((j) => j.runsOn !== undefined && !hostedRunsOn(j.runsOn)).map((j) => j.job);
}
