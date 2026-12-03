# Stock PHP Wake · frozen web guest

Run the proof from the outer development Instance.

```bash
spikes/laravel-rust-queue/swamp/instance/sleep/run-stock wake
```

The shared fixture submits and polls a real signed Sleep during setup. It requires the same guest to be frozen with the marker present before submitting the keyed Wake. The observer checks the original Wake Operation and its signed receipt, fence release, and delivery of the queued follow-up. It uses the trusted HTTPS Route after the marker is gone to read a response from the resumed guest. [Workflow](proof.yaml) · [Fixture and teardown](../sleep/README.md)

A subsequent case covers an authoritative `instance.container_stopped` receipt followed by the same-row Swamp boot. That branch must preserve the initial receipt and Instance hold until real start evidence is bound.

The stock PHP run passed all workflow assertions and teardown checks. [Native evidence](evidence/php-frozen-web.json)

Pass `wake php` and `wake rust` to the [power runner](../sleep/README.md) with the same Gateway revision and executor binary. Both public admissions resumed the same guest init that the setup Sleep froze. Each leg observed one signed Wake order, one bound receipt, the released hold, a delivered follow-up and a successful HTTPS response after the marker went away. Both cleaned up all fixture resources. [PHP proof](evidence/php-public-pair.json) · [Rust proof](evidence/rust-public-pair.json)

Run [check-reboot-web](check-reboot-web) to verify the stopped-boot fixture's guest service in isolation. It provisions an owned guest on the existing app-dev Incus daemon, installs an enabled systemd service, checks HTTP before and after a cold stop and start, verifies a new service invocation, and checks guest and volume removal. This is a guest component check. The paired stopped Wake proof also needs the HTTPS route and the product Swamp workflow bound to the same Wake Operation.
