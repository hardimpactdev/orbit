# Command output samples

`nft.txt` and `nft-after.txt` were recorded on Beast with the real `nft list ruleset` in a disposable network namespace. Each namespace contained only the three fixture rules below, with counters of 12 packets / 720 bytes or 13 packets / 780 bytes. No host rules changed.

```nft
table inet orbit_fixture {
  chain forward {
    ip daddr 10.44.0.3 tcp dport 8318 counter packets 12 bytes 720 drop
  }
  chain output {
    ip daddr 10.44.0.3 tcp dport 8318 meta skuid != 999 counter packets 12 bytes 720 reject with tcp reset
  }
  chain input {
    ip daddr 10.253.0.1 tcp dport 8319 iifname != "orbitinst0" counter packets 12 bytes 720 reject with tcp reset
  }
}
```

To record them, load these rules with `sudo unshare -n sh -c 'nft -f rules.nft && nft list ruleset'`. Repeat with the higher counters. Addresses and user IDs are test values.

`dpkg-abbrev.txt` and `dpkg-status.txt` were recorded with real `dpkg-query --admindir=<temporary-directory> -W`. The format strings were `${db:Status-Abbrev} ${binary:Package}\n` and `${binary:Package} ${db:Status-Status}\n`. The disposable `status` database contained three packages with `Status: install ok installed`, `Status: hold ok installed` and `Status: deinstall ok config-files`. The abbreviation sample preserves the distinction that caused F14: `ii` and `hi` both mean installed. The production parser uses the status word; held packages must also skip installation. An absent package supplies empty stdout.

Other contexts in `cases.yaml` are sanitized format examples for the named commands. They contain no live host identities or secrets. The table selects expressions and inherited variables from production YAML. It never copies a production regex. Jinja syntax trees identify regex filters and native tests, including selector forms. Every regex-bearing field needs cases or an explicit reason why it does not parse command output; new unclassified fields fail the inventory check.

`incus-volumes-spares.json` has the shape of `incus query /1.0/storage-pools/<pool>/volumes?project=<project>&recursion=1`, the read before a default's spares go. Its fields follow a row read from the nested Incus of an Orbit task copy. The names are test values: the default's inner volume, its builder, a spare in each name format, and another default's spare whose name starts the same.

`tool-helper-refusal.txt` was recorded by running the Tool helper (`ansible-input/converge_tool.ts plan`) on a protected apt package: stdout was exactly `{"error_code":"tool.package_protected"}` and the exit code 1. The converge's Tool failure record reads that code from the failed task. The other `tool-*` contexts are sanitized failures: a package manager's own error, the helper's line inside other output (which names no code), and an assert whose message is the code.
