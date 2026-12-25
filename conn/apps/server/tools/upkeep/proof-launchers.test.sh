#!/usr/bin/env bash
# Exercise staging and its failures without entering the privileged sandbox.
set -euo pipefail
cd "$(dirname "$0")"
scratch=$(mktemp -d)
src=$scratch/source
trap 'find -P "$scratch" -type d -exec chmod u+rwx -- {} +; rm -rf -- "$scratch"' EXIT
mkdir -p "$src/tools/upkeep" "$scratch/outside" "$scratch/stages"
for provider in codex claude; do
  # Redirect only the stage template so a failed cleanup stays inside this test.
  sed 's|/tmp/conn-|"$TMPDIR"/conn-|' "$provider-proof.sh" > "$src/tools/upkeep/$provider-proof.sh"
  ln -s "$scratch/outside" "$src/tools/upkeep/$provider-proof.mjs"
done
chmod 500 "$src/tools" "$src/tools/upkeep" "$scratch/outside"

for provider in codex claude; do
  # Missing sealed-env.mjs forces failure after cp restores the read-only parents.
  status=0
  env -i HOME="$scratch" TMPDIR="$scratch/stages" PATH=/usr/bin:/bin \
    /bin/bash -p "$src/tools/upkeep/$provider-proof.sh" --self-test 2>"$scratch/log" || status=$?
  grep -q 'sealed-env.mjs' "$scratch/log"
  [[ $status == 2 && -z $(find "$scratch/stages" -mindepth 1 -print -quit) ]] || { cat "$scratch/log" >&2; exit 1; }
  [[ -L $src/tools/upkeep/$provider-proof.mjs && -d $scratch/outside && ! -w $scratch/outside ]]
  [[ ! -w $src/tools && ! -w $src/tools/upkeep ]]
  echo "PASS: $provider setup failure preserved exit 2 and cleaned only its stage"
done

# The private root holds only what a launcher stages, so a proof must import nothing else.
server=$(cd ../.. && pwd)
for provider in codex claude; do
  imports=$(sed -n 's/^import .* from "\(\.[^"]*\)";$/\1/p' "$provider-proof.mjs")
  [[ -n $imports ]]
  while read -r import; do
    file=$(realpath --relative-to="$server" "$import")
    grep -qE "(^| )$file( |\$)" "$provider-proof.sh" || { echo "$provider-proof.sh does not stage $file" >&2; exit 1; }
  done <<< "$imports"
  echo "PASS: $provider launcher stages every module its proof imports"
done
