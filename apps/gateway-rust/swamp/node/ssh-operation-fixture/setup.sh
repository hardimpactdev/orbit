# Sourced only inside the nested harness's private network, PID and mount namespaces.
proof=$(<"$base/proof")
chmod o+x /etc/orbit
install -d -m 0755 /etc/orbit/swamp-role-worker
mount -t tmpfs -o mode=0755 node-ssh-identity /etc/orbit/swamp-role-worker
install -o orbit -g orbit -m 0600 "$base/id" /etc/orbit/swamp-role-worker/ssh-identity
if [[ $proof == base_inventory ]]; then
    # Match the Wave 3 private agent view, with an independent bearer for fact ingestion.
    mkdir -p /etc/orbit/agent
    mount -t tmpfs -o mode=0755 node-inventory /etc/orbit/agent
    openssl rand -hex 32 | tr -d '\n' >"$base/fact-token"
    chown orbit:orbit "$base/fact-token"
    install -m 0600 "$base/fact-token" /etc/orbit/agent/secret
    sha256sum /etc/orbit/agent/secret | cut -d' ' -f1 >"$base/secret-before"
    chown orbit:orbit "$base/secret-before"
    printf 'services-fixture\n' >/etc/orbit/agent/config.toml
    chmod 0644 /etc/orbit/agent/config.toml
else
    ssh_host=127.0.0.1
    runuser -u orbit -- ssh-keygen -q -t ed25519 -N '' -C operator-fixture -f "$base/operator"
    runuser -u orbit -- cp "$base/operator.pub" "$base/ssh/authorized_keys"
    chmod 0600 "$base/ssh/authorized_keys"
    authorized_keys=.ssh/authorized_keys
    if [[ $owner == stock-php ]]; then
        # The existing stock writer must log in before it can append. Once
        # appended, sshd's first file satisfies the fresh verification login.
        authorized_keys="$authorized_keys $base/id.pub"
    fi
fi
runuser -u orbit -- bash -c '
    read -r type key _ <"$1/host.pub"
    printf "%s %s %s\n" "$2" "$type" "$key" >"$1/ssh/known_hosts"
' _ "$base" "$ssh_host"
