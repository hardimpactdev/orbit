#!/usr/bin/env bash
set -Eeuo pipefail
trap 'printf "task-guard fixture: host-check-line-%s\n" "$LINENO" >&2' ERR
guard=/etc/orbit/ai-router-guard
unit=orbit-ai-router-guard.service
address=10.44.0.3
url="http://$address:8318/v1/responses"
curl_code=(curl --noproxy '*' -s -o /dev/null -w '%{http_code}' --max-time 2 -X POST)
ip netns exec witness bash -c 'timeout 2 bash -c "exec 3<>/dev/tcp/$1/22"' _ "$address"
rules=$(ufw status numbered)
if [[ $1 == apply ]]; then
    systemctl is-active --quiet "$unit"
    systemctl is-enabled --quiet "$unit"
    for key in task anchor; do
        [[ $(stat -c '%u:%g:%a:%s' "$guard/$key.key") == 0:0:600:64 ]]
    done
    [[ $(stat -c '%u:%g:%a' "$guard/Caddyfile") == 0:0:644 ]]
    [[ $(stat -c '%u:%g:%a' "/etc/systemd/system/$unit") == 0:0:644 ]]
    mapfile -t lines < <(grep -E 'orbit:(ai-router-task-guard(-deny)?|wireguard-members)$' <<<"$rules")
    [[ ${#lines[@]} == 3 && ${lines[0]} == *'orbit:ai-router-task-guard' \
        && ${lines[1]} == *'orbit:ai-router-task-guard-deny' && ${lines[2]} == *'orbit:wireguard-members' ]]
    local_code=$({ printf 'Authorization: Bearer '; cat "$guard/task.key"; printf '\n'; } \
        | "${curl_code[@]}" --interface "$address" --header @- "$url")
    [[ $local_code == 403 ]]
    allowed_code=$(ip netns exec witness "${curl_code[@]}" --interface 10.44.0.130 "$url")
    [[ $allowed_code == 401 ]]
    accepted_code=$({ printf 'Authorization: Bearer '; cat "$guard/task.key"; printf '\n'; } \
        | ip netns exec witness "${curl_code[@]}" --interface 10.44.0.130 --header @- "$url")
    if [[ $accepted_code != 204 ]]; then
        [[ $accepted_code =~ ^[0-9]{3}$ ]]
        printf 'task-guard fixture: authenticated-http-%s\n' "$accepted_code" >&2
        pid=$(systemctl show "$unit" -p MainPID --value)
        if [[ $pid =~ ^[1-9][0-9]*$ ]]; then
            loaded="/proc/$pid/root/run/credentials/$unit/task.key"
            if [[ ! -r $loaded ]]; then
                printf 'task-guard fixture: systemd-task-credential-unreadable-from-observer\n' >&2
            elif ! cmp -s "$guard/task.key" "$loaded"; then
                printf 'task-guard fixture: systemd-task-credential-bytes-differ\n' >&2
            fi
        fi
        journalctl -u "$unit" --no-pager -n 40 2>/dev/null | awk '
            /placeholder: failed to read file/ {
                reason = "unknown"
                if (/permission denied/) reason = "permission-denied"
                if (/no such file or directory/) reason = "missing"
                print "task-guard fixture: caddy-credential-read-" reason > "/dev/stderr"
            }
        ' || true
    fi
    external=0
    ip netns exec witness "${curl_code[@]}" --interface 10.44.0.1 "$url" >/dev/null || external=$?
    [[ $external == 28 ]]
    printf '{"ssh_outside":true,"outside_timeout":true,"allowed_no_key":401,"allowed_with_key":%s,"local_with_key":403,"owner_mode_verified":true,"firewall_order_verified":true}\n' "$accepted_code"
else
    [[ $1 == remove && ! -e $guard && ! -e /etc/systemd/system/$unit ]]
    if systemctl is-active --quiet "$unit"; then exit 1; fi
    [[ $rules != *'orbit:ai-router-task-guard'* && $rules == *'orbit:wireguard-members'* ]]
    external=0
    ip netns exec witness "${curl_code[@]}" --interface 10.44.0.1 "$url" >/dev/null || external=$?
    [[ $external == 7 ]]
    printf '{"ssh_outside":true,"outside_closed":true,"guard_absent":true,"trust_preserved":true}\n'
fi
