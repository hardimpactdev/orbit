#!/usr/bin/env bash
# Called inside the fixture network namespace after migrating the Gateway store.
set -euo pipefail
umask 077
base=$1
mkdir -p "$ORBIT_HOME/ca" "$base/reverb-cache" "$base/reverb-storage"
php -r '
    require "vendor/autoload.php";
    $app = require "bootstrap/app.php";
    $app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
    $node = App\Models\Node::withoutEvents(fn () => App\Models\Node::query()->create([
        "name"=>"reverb", "wireguard_ip"=>"127.0.0.7", "public_ssh_host"=>"127.0.0.7", "status"=>"active", "platform"=>"linux", "architecture"=>"x86_64", "user"=>"orbit",
    ]));
    $node->roles()->create(["role"=>"websocket", "status"=>"active"]);
    (new App\Infrastructure\WebSocket\WebSocketDnsTarget)->markServing($node->id);
    $issued = (new App\Domain\WebSocket\WebSocketAppIssuer)->issue(App\Models\WebSocketApp::GatewayName);
    App\Models\WebSocketRuntime::create([
        "id"=>(string) Illuminate\Support\Str::uuid(), "node_id"=>$node->id, "slot"=>"default",
        "registry_token"=>Illuminate\Support\Str::random(64), "required"=>true, "boot_id"=>(string) Illuminate\Support\Str::uuid(),
        "epoch"=>(new App\Domain\WebSocket\WebSocketRegistry)->version()["epoch"], "applied_revision"=>1,
        "state"=>"serving", "reported_at"=>now(),
    ]);
    file_put_contents($argv[1], "REVERB_APP_ID={$issued->app_id}\nREVERB_APP_KEY={$issued->key}\nREVERB_APP_SECRET={$issued->secret}\n");
' "$base/reverb.env" >"$base/reverb-setup.log" 2>&1
root_key=${ORBIT_PROOF_CA_KEY:-"$base/reverb-ca.key"}
if [[ -z ${ORBIT_PROOF_CA_KEY:-} ]]; then
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=reverb-proof-ca \
        -addext 'basicConstraints=critical,CA:TRUE' -keyout "$root_key" -out "$ORBIT_HOME/ca/root.pem" >"$base/reverb-tls.log" 2>&1
fi
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=reverb.orbit \
    -keyout "$base/reverb.key" -out "$base/reverb.csr" >>"$base/reverb-tls.log" 2>&1
printf 'subjectAltName=DNS:reverb.orbit\nextendedKeyUsage=serverAuth\n' >"$base/reverb.ext"
openssl x509 -req -in "$base/reverb.csr" -CA "$ORBIT_HOME/ca/root.pem" -CAkey "$root_key" -set_serial 9 \
    -days 1 -extfile "$base/reverb.ext" -out "$base/reverb.pem" >>"$base/reverb-tls.log" 2>&1
(
    cd "$base/reverb"
    export APP_CONFIG_CACHE="$base/reverb-cache/config.php" APP_PACKAGES_CACHE="$base/reverb-cache/packages.php"
    export APP_SERVICES_CACHE="$base/reverb-cache/services.php" LARAVEL_STORAGE_PATH="$base/reverb-storage"
    export LOG_CHANNEL=stderr CACHE_STORE=array
    set -a; source "$base/reverb.env"; set +a
    exec php artisan reverb:start --host=127.0.0.1 --port=18080
) >"$base/reverb-server.log" 2>&1 &
php "$base/tls-front.php" 127.0.0.7:443 127.0.0.1:18080 "$base/reverb.pem" "$base/reverb.key" >"$base/reverb-proxy.log" 2>&1 &
timeout 15 bash -c 'until curl --noproxy "*" --cacert "$ORBIT_HOME/ca/root.pem" --resolve reverb.orbit:443:127.0.0.7 -fs -o /dev/null https://reverb.orbit/up; do sleep .3; done'
