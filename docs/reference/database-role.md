---
title: "Database role"
description: "What the database role converges on a Node, which roles it shares a Node with, and how add, converge, and remove behave."
covers:
  - apps/gateway/app/Infrastructure/Nodes/Roles/DatabaseRoleBaseline.php
---

# Database role

The `database` role ensures a Linux Node can run Docker and marks it as a host for shared database Processes. The role owns no database containers itself: shared MySQL, PostgreSQL, and Valkey containers are managed as Node [Processes](/reference/processes-and-schedules) or [Database servers](/reference/database-servers), and the [database connection](/reference/database-connections) registry does not require this role.

## Add and converge

Add the role to an active Linux Node (or pass `--role=database` during `node:add`):

```bash
orbit node:role:add <node> database
```

Retry a failed or active assignment with `--converge`. Convergence requires a WireGuard IP (`database.wireguard_ip_missing` at `role-prerequisites`) and installs Ubuntu's `docker.io` package via `role.install-prerequisites` unless Docker CE is already installed and running (`database.prerequisite_failed` on error, wrapped in `node_role.convergence_failed`). No extra options are accepted (`validation.failed` otherwise), and Docker is not recorded as a Tool.

## Shared Nodes

`database` shares a Node with `app-dev`, `app-prod`, `router`, `metrics`, `websocket`, `analytics`, `ci-runner`, and `swamp` in any order. It conflicts with `gateway`, `vpn`, and `ingress` (`validation.failed`). See [Role compatibility](/reference/node-provisioning#role-compatibility).

## Remove

Remove the role with `orbit node:role:remove <node> database --force`. Removal deletes only the role assignment; Docker, its service, and all Node Processes stay intact (`--purge-data` has no additional effect). While assigned, [Doctor](/cli/doctor) verifies that Docker is installed and running.

## Why it works this way

### Processes own the containers

Keeping container lifecycles in Node Processes avoids giving shared databases two owners, and keeping Docker installed on role removal ensures existing Processes continue running.

### The remaining conflicts

`gateway`, `vpn`, and `ingress` are dedicated control-plane, network, or public-edge roles where shared database hosts do not belong.

### Production apps beside a database

`app-prod` shares a Node with `database` because the two roles own nothing in common on the host. The `database` role owns only its Docker prerequisite: it adds no database firewall rules, Caddy sites, Incus pools, or bridges, and removing it leaves Docker and every Process in place. `app-prod` already installs the same Docker package itself.

Like every role, a `database` converge also applies the Node's shared firewall baseline. It keeps `orbit:wireguard-members`, which trusts WireGuard members, and removes `orbit:public-ssh-recovery` and the old `orbit:vpn-ssh` rule that no role uses any more. This closes public SSH recovery without changing database Process port publications. Removing `database` when it is the Node's last host role restores `orbit:public-ssh-recovery` (see [Public SSH](/reference/node-provisioning#public-ssh)). These rules belong to the Node, not to either role, so they are the same whichever of the two roles converges.

The `app-prod` role owns the `orbit-releases` Incus pool and project, the release bridge with its egress proxy and lease rule, the memory-reclaim service, and its Caddy sites. A release container reaches the outside only through the egress proxy and reaches its databases through listeners that connect from the host, so Docker's forwarding rules do not affect it. The production converge allows DHCP and egress-proxy traffic on the release bridge; it removes the old `orbit:app-prod-http` and `orbit:app-prod-https` rules.
