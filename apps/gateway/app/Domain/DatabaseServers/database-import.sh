set -u -o pipefail
f=$1 c=$2 img=$3 drv=$4 u=$5 d=$6
say() { printf 'orbit-import %s\n' "$1"; exit 0; }
IFS= read -r pw || say 'outcome=login_failed state=unchanged'
# A FIFO would hold the open until the time limit; the checks on the open file below still decide.
[ -f "$f" ] && [ ! -p "$f" ] && exec 3<"$f" 2>/dev/null || say 'outcome=file_refused state=unchanged'
[ "$(readlink "/proc/$$/fd/3")" = "$f" ] && [ -f "/proc/$$/fd/3" ] && [ "$(stat -L -c %u "/proc/$$/fd/3")" = "$(id -u)" ] \
  || say 'outcome=file_refused state=unchanged'
# The client never shares the server's 127.0.0.1: the server image trusts loopback logins. It joins the server's network
# and reaches the container's own address, where the server asks for the owner's password.
read -r net ip < <(sudo -n docker inspect -f '{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{$v.IPAddress}}{{"\n"}}{{end}}' "$c" 2>/dev/null | head -n 1) \
  && [[ $net =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ && $net != host && $ip =~ ^[0-9]+(\.[0-9]+){3}$ ]] || say 'outcome=login_failed state=unchanged'
if [ "$drv" = pgsql ]; then
  cl='IFS= read -r PGPASSWORD && export PGPASSWORD && u=$1 d=$2 h=$3 && shift 3 && exec psql --no-psqlrc --host="$h" --username="$u" --dbname="$d" --no-align --tuples-only --quiet --set=ON_ERROR_STOP=1 --set=VERBOSITY=sqlstate "$@"'
  count="SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\_%';"
  load=(--single-transaction --file=-)
  key=$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')
  [[ $key =~ ^[0-9a-f]{48}$ ]] || say 'outcome=login_failed state=unchanged'
  # Orbit's key first; the dump's own restrict pair is dropped, so nothing in the dump can lift the restriction.
  fence() { printf '\\restrict %s\n' "$key"; awk 'head && /^\\restrict [A-Za-z0-9]+\r?$/ { k = $2; sub(/\r$/, "", k); head = 0; next }
    head && !/^(--.*)?\r?$/ { head = 0 } k != "" && ($0 == "\\unrestrict " k || $0 == "\\unrestrict " k "\r") { next } { print }' head=1; }
else
  fence() { cat; }
  cl='IFS= read -r MYSQL_PWD && export MYSQL_PWD && u=$1 d=$2 h=$3 && shift 3 && exec mysql --skip-commands --skip-system-command --protocol=TCP --host="$h" --user="$u" --database="$d" --batch --skip-column-names "$@"'
  count='SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE();'
  load=(--max-allowed-packet=1G)
fi
run() {
  { printf '%s\n' "$pw"; cat; } | sudo -n docker run --rm -i --pull=never --network "$net" --read-only --tmpfs /tmp \
    --cap-drop ALL --security-opt no-new-privileges --user 65534:65534 --entrypoint sh "$img" -c "$cl" sh "$u" "$d" "$ip" "$@" 3<&-
}
tables() { local n; n=$(printf '%s\n' "$count" | run 2>/dev/null) && [[ $n =~ ^[0-9]+$ ]] && printf '%s' "$n"; }
before=$(tables) || say 'outcome=login_failed state=unchanged'
[ "$before" = 0 ] || say "outcome=not_empty state=unchanged tables=$before"
out=$({ { case "$f" in *.gz) gzip -dc <&3 ;; *) cat <&3 ;; esac | fence | run "${load[@]}" >/dev/null; } 2>&1; printf 'rc=%s\n' "$?"; } \
  | sed -n -E -e 's/^(ERROR [0-9]+ \([0-9A-Z]{5}\) at line [0-9]+).*/\1/p' -e 's/^psql:[^:]*:([0-9]+): ERROR: +([0-9A-Z]{5}).*/ERROR \2 at line \1/p' \
    -e 's/^gzip: .*/gzip failed/p' -e 's/^(rc=[0-9]+)$/\1/p')
rc=$(printf '%s\n' "$out" | sed -n 's/^rc=//p' | tail -n 1)
err=$(printf '%s\n' "$out" | grep -v '^rc=' | head -n 1)
bytes=$(sed -n 's/^pos:[[:space:]]*//p' "/proc/$$/fdinfo/3")
after=$(tables) || after=unknown
if [ "$rc" = 0 ]; then say "outcome=ok state=done exit=0 bytes=$bytes tables=$after"; fi
case $after in 0) state=empty ;; unknown) state=unknown ;; *) state=partial ;; esac
say "outcome=failed state=$state exit=$rc bytes=$bytes tables=$after${err:+ error=$err}"
