# Disposable Vaultwarden fixture

The smoke check starts Vaultwarden inside a fresh network and PID namespace in `nested-gateway`. It registers a disposable account, seeds an organization and collection, and verifies that the stock Bitwarden CLI can log in with the generated API key, unlock the vault, and decrypt the collection name over TLS. The runner removes the processes and fixture directory on exit.

Stage the `vaultwarden` executable and `libmariadb.so.3` from the Linux AMD64 `vaultwarden/server:1.37.5` image. The image digest is `sha256:4fe17f415f90087377d37c755e0ea3cf189dcc6794e49cdd2a9adbb4937d9e1f`. Install `@bitwarden/cli@2026.6.0` into a temporary directory on the outer instance and pass that directory as the third argument.

```bash
./smoke /path/to/vaultwarden /path/to/libmariadb.so.3 /path/to/cli-install
```

`seed.mjs` uses the private loopback Vaultwarden endpoint at port 8222. It creates the credential file with mode 0600 and fails if that file already exists. The HTTPS endpoint in the smoke check is separate and uses a fixture-only certificate trusted by the CLI.
