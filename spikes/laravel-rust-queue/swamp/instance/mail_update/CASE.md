# development-mail-delivers-through-socket

Run `./run-pair` on the migration Instance with `MIG_MAIL_WORKER`, `MIG_MAIL_AGENT`, `MIG_MAIL_NATS` and `MIG_MAILPIT` pointing to the rebuilt worker, rebuilt orbit-agent, verified NATS server and verified Mailpit binary. Set `MIG_INSTANCE_SERVICE_BINARY_REVISION` to the commit used for the Rust binaries. The fixture uses Mailpit v1.34.1 and the Linux amd64 release archive whose SHA-256 is `018fb5d931f8d3725ea46839622fcb89ab2440a104186c7f410a74ada04895cc`.

The fixture runs a real Mailpit server. It gives the guest a disposable link to the Node and publishes the fixture port through one Docker-chain DNAT rule. The same stock and Rust operations resolve that mapping and admit its bridge rule before they enable the guest SMTP sockets. The fixture sends a message through each loopback port and verifies that both distinct subjects arrive in Mailpit.

Swamp compares the public mail and mailer results. The fixture checks the current-file mailer edit, exact unrelated bytes and file metadata, scoped ACL, Laravel configuration cache and fresh managed web invocation. Teardown removes the isolated guest, Mailpit unit and database, link, DNAT and firewall rules, owned ACL tuples, endpoint records and Gateway fixture.
