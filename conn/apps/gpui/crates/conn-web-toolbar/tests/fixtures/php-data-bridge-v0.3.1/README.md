# PHP Data Bridge v0.3.1 fixtures

Synthetic responses in the shapes php-data-bridge v0.3.1 sends (release asset digest
`f13fa9716a769e6098dc717613cc8c8a2d12187f7792c5d2b7d2afa084fa99c4`, pinned in Orbit's
`crates/core-yaml/core.yaml`), for a Laravel 12.77.0 and a Symfony 8.2.1 app like the ones in
`swamp/proof/instance/php_bridge_apps/`. The payloads follow `bridge/src/Payload.php`,
`Store.php` and `Adapters/{Laravel,Symfony}.php` of that release field by field, including
PHP's `\/` escapes and, for the inline page, its `JSON_HEX_*` escapes and the bridge's client
script.

Nothing here is a capture. Hosts are `*.test` names, the client address is from
`192.0.2.0/24` (TEST-NET-1), paths are under `/var/www/app` and `/opt/fixture`, request ids
are made-up 16-hex values, and every cookie, header secret and query binding is the bridge's
own `[redacted]` marker. `feed::tests::fixtures_are_synthetic` keeps it that way.

| File | Response |
| --- | --- |
| `<app>-html.json` | Ordinary HTML with a Content-Security-Policy: full payload in `x-toolbar` |
| `<app>-forced-header.json` | `X-Toolbar: 1` request: HTML body untouched, full payload in `x-toolbar` |
| `<app>-xhr.json` | `X-Requested-With: XMLHttpRequest`: `x-toolbar`, `history_row.is_xhr` true |
| `<app>-inline.json` | HTML without a policy: `window.__LARAVEL_TOOLBAR_DATA__` in the body |
| `<app>-large.json` | Over the 32 KiB cut-off: `x-toolbar-summary`, and `details` is the same-origin `/_toolbar/requests/{id}` reply |
| `unrelated.json` | A page with no toolbar data |
| `malformed.json` | Broken toolbar header values |

Each JSON file has `request` (`method`, `url`, `headers`), `response` (`status`, `url`,
`headers` as `[name, value]` pairs, `body`) and, for the large case, `details`.
