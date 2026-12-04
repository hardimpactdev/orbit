#!/bin/bash
# Installs the web build of the commit from its CI artifact, checked against the artifact digest. Arguments: release id, repository, artifact id, size, digest. The GitHub token arrives on stdin.
# Run by the step "Install the web build" of swamp/workflows/workflow-operation-gateway-release.yaml.
set -euo pipefail
id=$1 repository=$2 artifact=$3 size=$4 digest=${5#sha256:}
web=/home/orbit/web/releases
rust=/usr/local/libexec/orbit-gateway-rust
install_rust=${ORBIT_GATEWAY_INSTALL_RUST:-0}
fail() { echo "$1: $2" >&2; exit 1; }
if [[ -f $web/$id/index.html && $(cat "$web/.$id.digest" 2>/dev/null) == "$digest" ]] && [[ $install_rust != 1 || -x $rust ]]; then exit 0; fi
# A directory without index.html is a stopped install; it is replaced.
rm -rf "${web:?}/$id"
[ "$size" -le 134217728 ] || fail gateway.release_web_build_invalid "artifact of $size bytes is above 128 MiB"
work=$(mktemp -d) && trap 'rm -rf "$work"' EXIT
umask 077
if [[ ${ORBIT_GATEWAY_WEB_ARCHIVE_STDIN:-0} == 1 ]]; then
  cat > "$work/web.zip"
else
  { printf 'Authorization: Bearer '; cat; printf '\n'; } > "$work/header"
  # curl sends the custom header only to api.github.com, not to the storage host it redirects to.
  curl -fsSL --max-time 600 -H @"$work/header" -o "$work/web.zip" \
    "https://api.github.com/repos/$repository/actions/artifacts/$artifact/zip" || fail gateway.release_web_build_unavailable "artifact $artifact download failed"
fi
[ "$(sha256sum "$work/web.zip" | cut -d' ' -f1)" = "$digest" ] || fail gateway.release_web_build_invalid "artifact $artifact does not match its digest"
owner=$(stat -c %U /home/orbit/web)
group=${ORBIT_GATEWAY_WEB_GROUP:-caddy}
install -d -m 0750 -o "$owner" -g "$group" "$web"
partial="$web/.$id.partial" && rm -rf "$partial"
python3 -I -c '
import os, shutil, stat, sys, zipfile
archive, target, binary = sys.argv[1:]
with zipfile.ZipFile(archive) as z:
    entries = z.infolist()
    if len(entries) > 20000 or sum(e.file_size for e in entries) > 536870912:
        sys.exit("too many entries or bytes")
    names = set()
    for e in entries:
        name = e.filename
        mode = (e.external_attr >> 16) & 0o170000
        if (name.startswith("/") or "\\" in name or any(p in ("", ".", "..") for p in name.rstrip("/").split("/"))
                or name in names or e.flag_bits & 1 or mode not in (0, stat.S_IFREG, stat.S_IFDIR)):
            sys.exit("unsafe entry " + repr(name))
        names.add(name)
    for entry in entries:
        if entry.filename == ".orbit-gateway-rust":
            # Keep the executable inside the private verification directory.
            with z.open(entry) as source, open(binary, "xb") as destination:
                shutil.copyfileobj(source, destination)
        else:
            z.extract(entry, target)
if not os.path.isfile(os.path.join(target, "index.html")):
    sys.exit("no index.html")
' "$work/web.zip" "$partial" "$work/gateway-rust" || { rm -rf "$partial"; fail gateway.release_web_build_invalid "artifact $artifact is no valid web build"; }
# The binary is authenticated by the same archive digest. Remove it before publishing any web files.
if [[ $install_rust == 1 ]]; then
  payload="$work/gateway-rust"
  [[ -f $payload && -s $payload ]] || fail gateway.release_rust_build_missing "artifact $artifact has no Rust Gateway"
  install -d -m 0755 /usr/local/libexec
  binary=$(mktemp /usr/local/libexec/.orbit-gateway-rust.XXXXXXXX)
  install -m 0755 -o root -g root "$payload" "$binary"
  mv -fT "$binary" "$rust"
fi
chown -R "$owner:$group" "$partial"
find "$partial" -type d -exec chmod 0750 {} + && find "$partial" -type f -exec chmod 0640 {} +
mv -T "$partial" "$web/$id"
printf '%s\n' "$digest" > "$web/.$id.digest"
