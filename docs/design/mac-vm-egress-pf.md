# Can macOS pf stop a VM from bypassing the Orbit Proxy?

Host enforcement: unverified

**Keep task 19 blocked.** The [candidate anchor](mac-vm-egress-pf.conf) parses. We still need to see `pf` drop a real guest's direct traffic before VMPal's shared NAT translates it. Run the live test on the physical **studio** Mac in an isolated maintenance window with a disposable `studio-vm` clone.

## What we measured

The runner was a `studio-vm` guest on macOS 27.2.1 (26B131), arm64. `sysctl -n kern.hv_vmm_present` returned `1`. There was no VM bridge in `ifconfig -l` and this VM cannot host another VM. The guest's main rules called `com.apple/*` once and had no `orbit/` call. These observations say nothing about the host's active rules.

On 2026-12-22 we hashed each successful command's raw standard output with `shasum -a 256` under `pipefail`. The two snapshots bracket the offline checks. We excluded stderr, including the ALTQ warnings. `pfctl -si` showed disabled both times. We never enabled, loaded, flushed or reloaded anything.

| Runner command | Before, 21:49:41 UTC | After, 21:49:48 UTC |
| --- | --- | --- |
| `pfctl -sr` | `80a4aba0003d04855da31ea24b6e63ec4aee91da2570b488596a80d8beca202f` | `80a4aba0003d04855da31ea24b6e63ec4aee91da2570b488596a80d8beca202f` |
| `pfctl -sa` | `7b5bfe1e44d61891f8b429992fbae9a946da6c4b1b4d616c20d710a38d10da08` | `7b5bfe1e44d61891f8b429992fbae9a946da6c4b1b4d616c20d710a38d10da08` |

`pfctl -nf docs/design/mac-vm-egress-pf.conf` exited 0 without sudo. The warning about `-f` is generic. According to macOS `pfctl(8)`, `-n` only parses. With `-a orbit/egress-spike -o none -vnRf` the parser expanded one lease to 13 rules and two synthetic leases to 21. Both ended in the two labelled drops. That run predates the UDP rule for the inbound forwards, so parse the candidate again before loading it. We used `-o none` because `-R` alone with default optimization warned that table loading was required and printed no expanded rules despite exit 0.

## How to read the candidate

All packet behavior below is **untested**. The rule order follows macOS `pf.conf(5)`. A matching `quick` rule ends evaluation, including in the parent. `in` means entering the Mac from a guest. Matching on the physical uplink after translation could lose the guest identity.

`bridge100` and `192.168.64.9` are examples. Confirm that **only Orbit guests use the interface**. The final drops cover every source on it, including a guest that changes its address. On a mixed bridge they would also cut off other VMs. Look for a dedicated guest interface in that case. Stop if none exposes the packets to `pf`. An IPv4 lease list alone cannot identify IPv6 traffic or prevent spoofing.

1. **DHCP.** Allow UDP source port 68 from `0.0.0.0` or a listed lease to the limited broadcast on port 67, then allow unicast renewal to `192.168.64.1:67`. Allow replies from that gateway's port 67 to port 68 on broadcast or the shared subnet, including an offer to a new address. These rules use no state because the reply addresses may differ from the request.
2. **DNS.** Allow listed guests to query only `192.168.64.1:53` over UDP or TCP. Confirm the resolver offered by DHCP. DNS can still carry data outside the proxy's policy.
3. **Doors.** Allow TCP to the gateway's internet door on `3128` and services door on `8319`. DNS and both doors keep state on the same interface for replies. TCP state starts with a SYN without ACK. The proxy still decides which requests it accepts.
4. **Inbound forwards.** Allow the gateway to open TCP and UDP to Conn Server on guest port `3773` and Remote Control on `3780`. Only matching state admits replies. Omit `3780` for clones without Remote Control. Never allow a guest connection just because it uses either source port. The [private route](https://github.com/hardimpactdev/orbit/blob/main/crates/agent/src/macos/vmpal/route.rs) relays each reserved node port to VMPal on loopback. [Clone setup](https://github.com/hardimpactdev/orbit/blob/main/crates/agent/src/macos/vmpal/lifecycle.rs) requests separate forwards, for example `41000:3773` and `41001:3780`. VMPal forwards TCP only, so the private route sends UDP from its own socket on the host bridge address straight to the guest port. Capture the guest leg to confirm its source and direction. The anchor leaves loopback and the private listener alone.
5. **Drops.** Silently drop all remaining IPv4 and IPv6 entering on this interface, including other host ports and forwarded traffic. This also suppresses IPv6 neighbor discovery if visible here. Traffic switched directly between peers may never traverse this hook.

## How the agent would test a temporary anchor

This procedure is **untested**. It assumes an isolated host, a local recovery console and an operator-provided filter call such as `anchor "orbit/*"` in the active main ruleset. The agent must never edit `/etc/pf.conf`, reload the main ruleset or put rules under `com.apple`. Loading a child by name does not create its parent call. If the call is absent, stop.

1. Record the host's own status and digests as above. Inspect `pfctl -sr`, `pfctl -a '*' -sr`, `pfctl -sn` and `pfctl -v -s Anchors`. Require an unused child and a call in both directions. Check for a skipped interface, earlier terminating pass or translation that bypasses the anchor. Reject any order where Orbit's quick passes would override a user restriction. Enabling a disabled firewall can activate unrelated rules. Review those effects with the host operator first.
2. Compare `vmpal status <clone> --json` (`vm.internetAddress`), the lease and `ifconfig` with packet headers captured on the bridge, its members and the uplink. Confirm ownership, the gateway and the pre-NAT path. Render only current Orbit addresses in `192.168.64.0/24`, excluding network, gateway and broadcast. Use separate forward rules for different service sets. Keep untrusted guests disconnected until protected. For first boot allow only DHCP and the drops until the lease is known.
3. Inspect `pfctl -ss` locally. Existing pass or NAT state may outlive rule replacement. Drain test connections and wait for stale states to expire before admitting or reassigning a lease. Never flush the host state table. Use a fresh connection for each probe.
4. Set `rendered` to the path of the reviewed, root-owned candidate. Run the commands below individually with host privileges. Stop on error or unexpected output and follow rollback. Before the load, compare every expanded rule with the intended policy. After the load, acquire one Orbit enable reference and keep its token private for cleanup.

```sh
anchor=orbit/egress-spike
pfctl -a "$anchor" -o none -vnRf "$rendered"
# Only after review, with the test VM isolated
pfctl -a "$anchor" -o none -Rf "$rendered"
pfctl -E
pfctl -si
pfctl -sr
pfctl -a "$anchor" -vvsr
pfctl -a "$anchor" -s labels
```

Confirm filtering is enabled and the parent still calls the child. Compare the loaded interfaces, directions, addresses, ports, state options and rule order with the parse. Check packet counts before and after each probe. A populated child with zero matching packets proves nothing.

## Live test on studio

Use a controlled dual-stack endpoint. Before loading the anchor, show that the disposable guest can connect directly, for example with `curl --noproxy '*' -4` to a numeric HTTP address. Repeat with `-6` on a routed IPv6 path. Then load the temporary anchor and repeat with fresh connections.

For each expected drop, use `tcpdump -ni` on the guest-facing interface and uplink, filtered to the test destination and port. Match the attempt on ingress to an increase in the drop label's **packet** count and confirm nothing arrives on the uplink or at the endpoint. Check that the host can still connect and that guest access returns after rollback. A timeout, missing IPv6 route or failed DNS lookup alone cannot verify a drop.

| Traffic or check | Expected with the candidate | Observed |
| --- | --- | --- |
| Offline syntax and expansion | Both families end in a drop | Passed on the runner |
| DHCP discover, offer, request, ACK and renewal | Guest gets and keeps its lease | Untested |
| Hub DNS over UDP and TCP | Both resolve | Untested |
| Internet door HTTP and HTTPS CONNECT, services door authenticated request | Allowed requests complete through the correct door | Untested |
| Proxy stopped, direct TCP to a numeric public IPv4 address | Door fails, direct request still hits `orbit-vm-drop-v4` | Untested |
| Direct IPv4 TCP 80/443, UDP 443, external DNS on UDP/TCP 53, ICMP | Each hits the IPv4 drop even with the proxy running | Untested |
| LAN, peer VM, another gateway port, changed guest source | No direct access, investigate any path invisible to the anchor | Untested |
| Direct IPv6 TCP, UDP and ICMPv6 with a working baseline | Hit `orbit-vm-drop-v6`, no forwarded packets | Untested |
| Private Conn Server and Remote Control routes through both forwards | Correct clone identity and interactive session, replies pass, invalid credentials refused | Untested |
| Private Conn Server and Remote Control routes over UDP | Datagrams from the host bridge reach the guest and replies pass, a peer VM's datagrams to guest port 3773 are refused | Untested |
| Guest starts TCP or UDP using source port 3773 or 3780 | No new outbound connection | Untested |
| Host traffic and non-Orbit VM on another interface | Baseline connectivity unchanged | Untested |

## Reloads, restarts and rollback

These cases are **untested**. Repeat the matrix across each event, including continuous direct probes from the controlled clone during the transition. A single successful direct connection during recovery blocks rollout.

| Event | Risk and required response | Observed |
| --- | --- | --- |
| `pfctl` reload | A parent reload can remove or reorder the call even if the child survives. Test child replacement and an operator's normal parent reload separately. Recheck enablement, traversal, state and counters. | Untested |
| Host reboot | Assume the child and enable reference are gone. Verify startup ordering, acquire a fresh reference and restore the anchor before any untrusted guest can send. | Untested |
| VMPal restart or last VM stops and starts | The bridge, member, lease or forwards may change. Rediscover all four, retire stale entries and retest both routes before resuming. | Untested |

For rollback, disconnect the test guest first. Confirm the child is still ours, run `pfctl -a orbit/egress-spike -F rules`, then check `pfctl -a orbit/egress-spike -sr` is empty or the child has disappeared. Let test states expire. Release only the reference acquired for the test with `pfctl -X "$token"`. Never use global flushes or `pfctl -d`. Repeat the status, digests and connectivity baseline. Investigate changes to other rules. Live counters and states can change the `-sa` digest on a busy host.

For task 19, require the real drop evidence above and a way to keep guests isolated whenever the hook is missing. A check after a reload leaves a window for direct access. If shared NAT bypasses `pf`, the interface also carries unrelated guests, or the host cannot guarantee startup and reload ordering, keep task 19 blocked and test an isolated VM network where Orbit controls forwarding.
