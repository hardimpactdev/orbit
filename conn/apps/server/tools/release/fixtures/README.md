# Fixtures

Responses of the GitHub REST API in the shapes it returns them, for `handoff.test.mjs` and
`sign-macos.test.mjs`. Logins, ids and times are made up. They model one release run of
`conn-server-v0.7.5` at commit `aaaa…` in `hardimpactdev/orbit`, run 9001 attempt 1, in
single-maintainer mode:

- `ruleset-101.*`: the tag ruleset that blocks updates and deletions, with no bypass actor.
- `ruleset-102.*`: the tag ruleset that restricts creation, bypassed for creation only by
  the repository admin role (`RepositoryRole` 5, `always`).
- `*.admin.json` is what a repository admin's GET returns; `*.public.json` is what a
  read-only token's GET returns: the same without `bypass_actors` (measured on GitHub).
- `environment.json`: `conn-server-release` with one required reviewer, `prevent_self_review`
  off, `can_admins_bypass: false` (present in both the public and the admin GET, measured),
  and the tag policy `conn-server-v*` (`policies.json`).
- `run.json`, `jobs.jsonl` (`jobs?filter=all`, one JSON object per line), `approvals.jsonl`:
  the run waits for signed intake after the draft job succeeded in attempt 1.
- `attestation.json`: `gh attestation verify --format json` output for the unsigned app,
  signed in attempt 1 of run 9001.
- `draft-release.json`: `GET /releases/7700` as the hosted intake job sees the draft. Each
  asset's bytes are `bytes of <name>\n`, and `digest` is their sha256.

The tests change one field at a time to make each failing case.
