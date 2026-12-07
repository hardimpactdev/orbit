#!/usr/bin/env bash
# Sets up the services-like prod data fixture on s6n-services inside a fan-out clone (run as root in the clone).
# Uses private WG (10.232.2.24) + same-/24 LAN (10.232.20.24) addresses, matching real Node 17 + Node 4.
set -euo pipefail

# 1. Secondary LAN /24 addresses on s6n-services (.24) and app-prod (.13) for same-data-centre LAN traffic.
incus exec s6n-services -- sh -c 'ip addr show eth0 | grep -q 10.232.20.24/24 || ip addr add 10.232.20.24/24 dev eth0'
incus exec app-prod -- sh -c 'ip addr show eth0 | grep -q 10.232.20.13/24 || ip addr add 10.232.20.13/24 dev eth0'

# 2. Ensure Docker + clients + images on s6n-services.
incus exec s6n-services -- bash -s <<'INNER'
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
export HTTP_PROXY=http://10.232.2.1:3128 HTTPS_PROXY=http://10.232.2.1:3128 NO_PROXY=localhost,127.0.0.1,10.232.2.0/24,10.232.20.0/24
export http_proxy=$HTTP_PROXY https_proxy=$HTTPS_PROXY no_proxy=$NO_PROXY

WG=10.232.2.24
LAN=10.232.20.24

# Ensure orbit user exists for systemd Processes and Schedules.
id -u orbit >/dev/null 2>&1 || useradd --system --create-home --shell /bin/bash orbit

docker pull -q postgres:18
docker pull -q valkey/valkey:8.1
docker pull -q python:3.12-alpine

# Clean previous fixture containers/units if rerunning.
for c in orbit-process-245-services-postgres orbit-process-162-valkey bad-public-db \
         orbit-process-268-powersync-hauzer orbit-process-267-powersync-mealou; do
  docker rm -f "$c" >/dev/null 2>&1 || true
done
docker volume rm -f s6d-pg-data s6d-valkey-data >/dev/null 2>&1 || true

# 2a. PostgreSQL 18 bound ONLY on WG + LAN (port 5434), wal_level=logical.
docker volume create s6d-pg-data >/dev/null
docker run -d --name orbit-process-245-services-postgres \
  --restart unless-stopped \
  -p "${WG}:5434:5432/tcp" \
  -p "${LAN}:5434:5432/tcp" \
  -v s6d-pg-data:/var/lib/postgresql \
  -e POSTGRES_PASSWORD=s6d-pg-admin-pass \
  -e "POSTGRES_INITDB_ARGS=--auth-local=peer --auth-host=scram-sha-256" \
  postgres:18 \
  postgres -c wal_level=logical -c max_slot_wal_keep_size=4GB -c max_replication_slots=16 -c max_wal_senders=16 >/dev/null

for i in $(seq 1 60); do
  if docker exec -u postgres orbit-process-245-services-postgres pg_isready -q; then
    break
  fi
  sleep 1
done

docker exec -i -u postgres orbit-process-245-services-postgres psql -v ON_ERROR_STOP=1 --dbname=postgres <<'SQL'
CREATE ROLE hauzer LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD 's6d-hauzer-pw-01';
CREATE DATABASE hauzer OWNER hauzer TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER builtin BUILTIN_LOCALE 'C.UTF-8';
REVOKE ALL ON DATABASE hauzer FROM PUBLIC;

CREATE ROLE ps_hauzer LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE REPLICATION PASSWORD 's6d-ps-hauzer-pw-02';
GRANT CONNECT ON DATABASE hauzer TO ps_hauzer;

CREATE ROLE mealou LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD 's6d-mealou-pw-03';
CREATE DATABASE mealou OWNER mealou TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER builtin BUILTIN_LOCALE 'C.UTF-8';
REVOKE ALL ON DATABASE mealou FROM PUBLIC;

CREATE ROLE ps_mealou LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE REPLICATION PASSWORD 's6d-ps-mealou-pw-04';
GRANT CONNECT ON DATABASE mealou TO ps_mealou;

CREATE ROLE device_catalog LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD 's6d-devcat-pw-05';
CREATE DATABASE device_catalog OWNER device_catalog TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER builtin BUILTIN_LOCALE 'C.UTF-8';
REVOKE ALL ON DATABASE device_catalog FROM PUBLIC;

CREATE ROLE hauzer_device_catalog_reader LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD 's6d-devcat-reader-pw-06';
GRANT CONNECT ON DATABASE device_catalog TO hauzer_device_catalog_reader;

CREATE ROLE mealou_food_catalog LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD 's6d-foodcat-pw-07';
CREATE DATABASE mealou_food_catalog OWNER mealou_food_catalog TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER builtin BUILTIN_LOCALE 'C.UTF-8';
REVOKE ALL ON DATABASE mealou_food_catalog FROM PUBLIC;

CREATE ROLE powersync_storage_hauzer LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD 's6d-ps-store-hauzer-08';
CREATE DATABASE powersync_storage_hauzer OWNER powersync_storage_hauzer;

CREATE ROLE powersync_storage_mealou LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD 's6d-ps-store-mealou-09';
CREATE DATABASE powersync_storage_mealou OWNER powersync_storage_mealou;

\connect hauzer
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT ALL ON SCHEMA public TO hauzer;
CREATE TABLE items (id serial primary key, label text not null);
ALTER TABLE items OWNER TO hauzer;
INSERT INTO items (label) VALUES ('alpha'), ('beta');
GRANT USAGE ON SCHEMA public TO ps_hauzer;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO ps_hauzer;

\connect device_catalog
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT ALL ON SCHEMA public TO device_catalog;
GRANT USAGE ON SCHEMA public TO hauzer_device_catalog_reader;
SQL

# 2b. Valkey 8.1 bound ONLY on WG + LAN (port 6379), protected default + per-app ACL users.
mkdir -p /var/lib/s6d-valkey
H_DEF=$(printf '%s' 's6d-valkey-root-pw' | sha256sum | awk '{print $1}')
H_HZ=$(printf '%s' 's6d-valkey-hauzer-pw' | sha256sum | awk '{print $1}')
H_ML=$(printf '%s' 's6d-valkey-mealou-pw' | sha256sum | awk '{print $1}')
H_HN=$(printf '%s' 's6d-valkey-horizon-pw' | sha256sum | awk '{print $1}')
cat > /var/lib/s6d-valkey/users.acl <<ACL
user default on #${H_DEF} ~* &* +@all
user hauzer-prod-valkey on #${H_HZ} ~hauzer:* ~queue:* +@read +@write +@list +@connection +ping
user mealou-prod-valkey on #${H_ML} ~mealou:* +@read +@write +@list +@connection +ping
user horizon-new-dawn-prod-valkey on #${H_HN} ~horizon:* +@read +@write +@list +@connection +ping
ACL
chmod 644 /var/lib/s6d-valkey/users.acl

docker run -d --name orbit-process-162-valkey \
  --restart unless-stopped \
  -p "${WG}:6379:6379/tcp" \
  -p "${LAN}:6379:6379/tcp" \
  -v /var/lib/s6d-valkey:/data \
  valkey/valkey:8.1 \
  valkey-server --appendonly yes --dir /data --aclfile /data/users.acl >/dev/null

for i in $(seq 1 30); do
  if redis-cli -h "$WG" -p 6379 --user default --pass s6d-valkey-root-pw PING 2>/dev/null | grep -q PONG; then
    break
  fi
  sleep 1
done

# 2c. Bad-bind container (0.0.0.0) to prove refusal.
docker run -d --name bad-public-db \
  -p "0.0.0.0:15434:6379/tcp" \
  valkey/valkey:8.1 >/dev/null

# 2d. PowerSync-like Docker Processes bound ONLY on WG + LAN.
docker run -d --name orbit-process-268-powersync-hauzer \
  --restart unless-stopped \
  -p "${WG}:8093:8080/tcp" \
  -p "${LAN}:8093:8080/tcp" \
  python:3.12-alpine \
  python3 -c 'import http.server; s=http.server.HTTPServer(("0.0.0.0",8080), type("H",(http.server.BaseHTTPRequestHandler,),{"do_GET":lambda self:(self.send_response(200),self.end_headers(),self.wfile.write(b"powersync-hauzer-ok"))})); print("powersync-hauzer-ready",flush=True); s.serve_forever()' >/dev/null

docker run -d --name orbit-process-267-powersync-mealou \
  --restart unless-stopped \
  -p "${WG}:8095:8080/tcp" \
  -p "${LAN}:8095:8080/tcp" \
  python:3.12-alpine \
  python3 -c 'import http.server; s=http.server.HTTPServer(("0.0.0.0",8080), type("H",(http.server.BaseHTTPRequestHandler,),{"do_GET":lambda self:(self.send_response(200),self.end_headers(),self.wfile.write(b"powersync-mealou-ok"))})); print("powersync-mealou-ready",flush=True); s.serve_forever()' >/dev/null

# 2e. Systemd import Process (steady PID).
cat > /etc/systemd/system/orbit-process-301-mealou-import.service <<'UNIT'
[Unit]
Description=Mealou food-catalog import worker (old Orbit)
[Service]
Type=simple
User=orbit
ExecStart=/bin/sh -c 'echo mealou-import-started; exec sleep 86400'
Restart=always
[Install]
WantedBy=multi-user.target
UNIT

# 2f. Old systemd timers: minute schedule + 02:30 food import + 04:00 EPREL + 03:17 PowerSync compaction.
rm -f /tmp/s6-minute-ticks.log
touch /tmp/s6-minute-ticks.log
chown orbit:orbit /tmp/s6-minute-ticks.log
chmod 666 /tmp/s6-minute-ticks.log

cat > /etc/systemd/system/orbit-schedule-old-minute.service <<'UNIT'
[Unit]
Description=Old minute schedule
[Service]
Type=oneshot
User=orbit
ExecStart=/bin/sh -c 'echo "$(date -u +%%Y-%%m-%%dT%%H:%%M) old $(date -u +%%S)" >> /tmp/s6-minute-ticks.log'
UNIT
cat > /etc/systemd/system/orbit-schedule-old-minute.timer <<'UNIT'
[Unit]
Description=Old minute schedule timer
[Timer]
OnCalendar=*-*-* *:*:00
AccuracySec=1s
Unit=orbit-schedule-old-minute.service
[Install]
WantedBy=timers.target
UNIT

for pair in "food:02:30" "eprel:04:00" "ps-compact:03:17"; do
  name=${pair%%:*}
  hhmm=${pair#*:}
  cat > "/etc/systemd/system/orbit-schedule-old-${name}.service" <<UNIT
[Unit]
Description=Old ${name} schedule
[Service]
Type=oneshot
User=orbit
ExecStart=/bin/true
UNIT
  cat > "/etc/systemd/system/orbit-schedule-old-${name}.timer" <<UNIT
[Unit]
Description=Old ${name} timer
[Timer]
OnCalendar=*-*-* ${hhmm}:00
AccuracySec=1s
Unit=orbit-schedule-old-${name}.service
[Install]
WantedBy=timers.target
UNIT
done

systemctl daemon-reload
systemctl enable --now orbit-process-301-mealou-import.service
systemctl enable --now orbit-schedule-old-minute.timer orbit-schedule-old-food.timer orbit-schedule-old-eprel.timer orbit-schedule-old-ps-compact.timer

echo "Fixture ready on s6n-services!"
INNER
