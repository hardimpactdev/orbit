# The standing fixture Project

Orbit's standing fixture: the Project `fixture` from
[hardimpactdev/orbit-fixture-laravel-php](https://github.com/hardimpactdev/orbit-fixture-laravel-php), a tiny Laravel app
with PostgreSQL, one queue job and Reverb. Later work proves itself against it. It lives in the fan-out clone
`omega-fixture` on Beast (`dev/fanout/`), which stays running.

| Thing | Where |
| --- | --- |
| Default Instance | `fixture-dev.omega` on `app-dev`, database `fixture-dev`, websocket app `fixture-dev` |
| Production Instance | `fixture.omega` on `app-prod` (release containers), database `fixture-prod`, websocket app `fixture-prod` |
| Database server | the one on `app-dev` (made as `app-dev-pg` when the node has none) |
| Setup steps | `composer` and `migrate`; also the production build steps |
| Dev deploy steps | `composer` (input `composer.lock`) and `migrate` (input `database/migrations`) |
| Project processes | `web` (`php artisan serve` on 127.0.0.1:8000) and `queue` (migrate, then `queue:work`), development and production |

## Run

On Beast, from this checkout:

```sh
dev/fixture/fixture-setup.sh               # make or repair the Project, databases, apps and both Instances
dev/fixture/fixture-proof.sh               # prove both Instances
dev/fixture/fixture-proof.sh --release     # also deploy the fixture's head to production and roll back, each proven
```

`FIXTURE_CLONE=<clone>` points both at another clone; `FIXTURE_CLONE=` runs them inside a clone or base as root. The setup
script talks only to the inner Gateway's API (`fixture-lib.sh` reads the token inside the `gateway` container and never
prints it). Every step checks what exists first, so it runs again on a clone, a snapshot or a fresh fleet.

The fleet needs `app-dev` with the app-dev, database and websocket roles active, `app-prod` with app-prod active, and the
Gateway's `ORBIT_DOMAIN_SUFFIX=omega` (in `/etc/orbit/gateway.env` of the inner `gateway`), so both domains are private
Routes and Reverb's listener is `reverb.omega`. A clone of the fan-out base has all of this, and room on `app-prod` for a
production deploy beside a running release (dev/fanout/README.md, "Sizes").

## What the proof checks

For each Instance (`fixture-check.py` runs in the inner `gateway` container, standard library only):

- the Instance is active and its Processes `web` and `queue` are active;
- `/up` and `/` answer 200 through the Route, over TLS checked against the node's Caddy CA;
- `/fixture/status` names the Instance's own PostgreSQL database and websocket app, Reverb as the broadcaster at
  `reverb.omega`, and a running `web` Process;
- a Pusher client subscribes to the channel `fixture` on Reverb (TLS checked against the registry's listener CA);
- a queued `RecordPing` job writes its row in the Instance's database and broadcasts `fixture.pinged`, which the client
  hears;
- the two Instances use different databases and websocket apps.

`--release` deploys the fixture's branch head to the production Instance (after the default deploys it), proves both
Instances, rolls back, and proves them again. When the head is already live or retained it proves rollbacks only; push a
new fixture commit (change `VERSION`) to prove a deploy again.

## A new fixture commit

Change `VERSION` (and anything else) in the fixture repository, push to `main`, then run `fixture-proof.sh --release`.
