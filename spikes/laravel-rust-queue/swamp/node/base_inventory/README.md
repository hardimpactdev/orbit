# Services inventory SSH fixture

Run `./ssh-preflight` from the migration worktree on `mig-node-tool`. It starts OpenSSH inside disposable network, PID and mount namespaces on `nested-gateway`. The launcher keeps the guest user namespace so OpenSSH can set supplementary groups. A private mount supplies a public-key-only account view and a synthetic agent secret. The fixture accepts traffic only on its own loopback.

The `orbit` SSH client rejects an incorrect host key and executes the SHA-256-pinned stock collector once with the correct pin. The fixture supplies the verifier on stdin and checks the services profile, Node 17, bounded JSON, Boolean secret comparison and unchanged test secret. The launcher removes its temporary SSH keys, private input and output before it prints sanitized evidence.

The Operation workflow in `proof.yaml` needs a complete fixture adapter providing the stock Gateway, Swamp vault lifecycle and Doctor observations. The Rust leg also needs the authenticated fixed-collector transport on the existing SSH identity holder.
