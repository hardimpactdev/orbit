#!/usr/bin/env bash
# Process and target mechanics of one fixture, run by `fx` as root inside its namespaces. It prints one observation per
# call and decides no verdicts.
#   E=<fixture folder> ctl.sh ACTION [ARG...]
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/lib.sh"
ACTION=$1; shift
M=$(target_root)
case $ACTION in
ufw) in_target chroot "$M" ufw status numbered 2>/dev/null | grep -E '^Status|^\[' ;;
ufw-disable) in_target chroot "$M" ufw disable >/dev/null 2>&1; echo "ok ufw-disable" ;;
ufw-enable) in_target chroot "$M" ufw --force enable >/dev/null 2>&1; echo "ok ufw-enable" ;;
# A ufw whose delete reports success and changes nothing, for remove's "rule still present after delete" case. The
# target's overlay root is mounted only in the target's own mount namespace, so both act and observe through in_target;
# each prints what it then observes there.
ufw-sticky-delete)
    in_target sh -c 'M=$1; [ -e "$M/usr/sbin/ufw.real" ] || mv "$M/usr/sbin/ufw" "$M/usr/sbin/ufw.real"
        printf "#!/bin/sh\n# fx ufw-sticky-delete\nfor a in \"\$@\"; do [ \"\$a\" = delete ] && { echo \"Rule deleted\"; exit 0; }; done\nexec /usr/sbin/ufw.real \"\$@\"\n" >"$M/usr/sbin/ufw"
        chmod 0755 "$M/usr/sbin/ufw"' _ "$M"
    in_target sh -c 'grep -q "^# fx ufw-sticky-delete" "$1/usr/sbin/ufw" && [ -x "$1/usr/sbin/ufw.real" ] && echo "ok ufw-sticky-delete wrapper=installed" || echo "ufw-sticky-delete wrapper=absent"' _ "$M" ;;
ufw-sticky-delete-off)
    in_target sh -c '[ -e "$1/usr/sbin/ufw.real" ] && mv -f "$1/usr/sbin/ufw.real" "$1/usr/sbin/ufw"; true' _ "$M"
    in_target sh -c '! grep -q "^# fx ufw-sticky-delete" "$1/usr/sbin/ufw" && [ ! -e "$1/usr/sbin/ufw.real" ] && echo "ok ufw-sticky-delete-off wrapper=removed" || echo "ufw-sticky-delete-off wrapper=present"' _ "$M" ;;
restart-serve) stop_pid serve; start_serve "${1:-}" && echo "ok restart-serve" || echo "serve not listening" ;;
restart-engine) stop_pid engine; start_engine engine "$E/engine.log" "${1:-}" "${2:-3000}" && echo "ok restart-engine" || echo "engine not ready" ;;
start-engine2) start_engine engine2 "$E/engine2.log" "${1:-}" "${2:-3000}" && echo "ok start-engine2" || echo "engine2 not ready" ;;
stop-engine) stop_pid engine; echo "ok stop-engine" ;;
stop-engine2) stop_pid engine2; echo "ok stop-engine2" ;;
stop-serve) stop_pid serve; echo "ok stop-serve" ;;
# The TLS front the Orbit CLI needs (it accepts only an https Gateway URL): a fixture-only CA and a 127.0.0.1 leaf in
# $E/tls, and tls-front.php relaying 127.0.0.1:18443 to the Gateway. Prints the CA path for the CLI's ca_path.
tls-front)
    T=$E/tls; mkdir -p "$T"
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=fx-ca -keyout "$T/ca.key" -out "$T/ca.pem" 2>/dev/null
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=127.0.0.1 -keyout "$T/key.pem" -out "$T/req.csr" 2>/dev/null
    printf 'subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n' >"$T/ext"
    openssl x509 -req -in "$T/req.csr" -CA "$T/ca.pem" -CAkey "$T/ca.key" -CAcreateserial -days 1 -extfile "$T/ext" -out "$T/cert.pem" 2>/dev/null
    chown -R "$AGENT_UID:$AGENT_GID" "$T"
    setsid setpriv --reuid="$AGENT_UID" --regid="$AGENT_GID" --init-groups php "$HERE/tls-front.php" 127.0.0.1:18443 127.0.0.1:18431 \
        "$T/cert.pem" "$T/key.pem" </dev/null >>"$E/tls-front.log" 2>&1 &
    echo $! >"$E/pid/tls-front"
    for _ in $(seq 1 50); do (exec 3<>/dev/tcp/127.0.0.1/18443) 2>/dev/null && { echo "ok tls-front ca=$T/ca.pem"; exit 0; }; sleep 0.1; done
    echo "tls-front not listening" ;;
alive)
    case $1 in executor) alive_pid "$E/target/executor.pid" ;; *) alive_pid "$E/pid/$1" ;; esac ;;
stop-executor)
    pid=$(cat "$E/target/executor.pid")
    [[ $(tr '\0' ' ' </proc/"$pid"/cmdline 2>/dev/null) == "/usr/local/bin/orbit-agent execute serve " ]] || { echo "not the executor"; exit 0; }
    kill -TERM "$pid"; for _ in $(seq 1 50); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
    echo "ok stop-executor" ;;
start-executor)
    setsid nsenter --target "$(cat "$E/target/pid")" --net --mount chroot "$M" /usr/local/bin/orbit-agent execute serve \
        </dev/null >/dev/null 2>>"$E/target/executor.log" &
    echo $! >"$E/target/executor.pid"; echo "ok start-executor" ;;
barrier-launch)
    BAR=$E/barrier; rm -rf "$BAR"; mkdir -p "$BAR"; chmod 0777 "$BAR"
    for i in $(seq 1 "$1"); do
        setsid setpriv --reuid="$AGENT_UID" --regid="$AGENT_GID" --init-groups env RUST_LOG=info SPIKE_RECONCILE_BARRIER="$BAR" \
            sh -c '"$0" engine:reconcile; echo $? >"$1"' "$B" "$E/reconcile-$i.rc" </dev/null >"$E/reconcile-$i.log" 2>&1 &
        echo $! >"$E/pid/reconcile-$i"
    done
    for _ in $(seq 1 100); do [[ $(ls "$BAR" | grep -c '^ready-') -ge $1 ]] && break; sleep 0.1; done
    echo "ready $(ls "$BAR" | grep -c '^ready-')" ;;
barrier-release)
    touch "$E/barrier/go"; codes=()
    for f in "$E"/pid/reconcile-*; do
        i=${f##*-}
        for _ in $(seq 1 100); do [[ -s $E/reconcile-$i.rc ]] && break; sleep 0.1; done
        codes+=("$(cat "$E/reconcile-$i.rc" 2>/dev/null || echo timeout)")
    done
    echo "done ${codes[*]}" ;;
publish)
    printf '%s' "$3" | as_agent env RUST_LOG=warn "$B" bus:publish "$1" "$2" >>"$E/publish.log" 2>&1 && echo ok || echo "publish failed" ;;
*) echo "unknown action $ACTION" ;;
esac
