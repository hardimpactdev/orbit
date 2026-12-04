# Sourced in a proof namespace with fixture and bundle set.
mkdir -p "$ORBIT_HOME/ca" "$fixture/reverb/cache" "$fixture/reverb/storage/logs"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
    -subj '/CN=Orbit fixture CA' -addext 'basicConstraints=critical,CA:TRUE' \
    -keyout "$fixture/reverb/ca.key" -out "$ORBIT_HOME/ca/root.pem" >"$fixture/tls.log" 2>&1
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
    -subj /CN=reverb.orbit -keyout "$fixture/reverb/key.pem" \
    -out "$fixture/reverb/server.csr" >>"$fixture/tls.log" 2>&1
printf '%s\n' 'basicConstraints=critical,CA:FALSE' 'subjectAltName=DNS:reverb.orbit' 'extendedKeyUsage=serverAuth' \
    >"$fixture/reverb/server.ext"
openssl x509 -req -days 1 -in "$fixture/reverb/server.csr" -CA "$ORBIT_HOME/ca/root.pem" \
    -CAkey "$fixture/reverb/ca.key" -CAcreateserial -extfile "$fixture/reverb/server.ext" \
    -out "$fixture/reverb/server.pem" >>"$fixture/tls.log" 2>&1
cat >"$fixture/reverb/Caddyfile" <<CADDY
{
    admin off
    auto_https disable_redirects
    persist_config off
}
https://reverb.orbit {
    bind 127.0.0.4
    tls $fixture/reverb/server.pem $fixture/reverb/key.pem
    reverse_proxy 127.0.0.1:18080
}
CADDY
caddy run --config "$fixture/reverb/Caddyfile" >"$fixture/caddy.log" 2>&1 &
reverb_proxy_pid=$!
(
    cd "$bundle/reverb"
    export APP_CONFIG_CACHE="$fixture/reverb/cache/config.php"
    export APP_PACKAGES_CACHE="$fixture/reverb/cache/packages.php"
    export APP_SERVICES_CACHE="$fixture/reverb/cache/services.php"
    export LARAVEL_STORAGE_PATH="$fixture/reverb/storage"
    export CACHE_STORE=array
    exec php artisan reverb:start --host=127.0.0.1 --port=18080
) >"$fixture/reverb.log" 2>&1 &
reverb_server_pid=$!
