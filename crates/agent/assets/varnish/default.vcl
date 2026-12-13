vcl 4.1;

# Managed by Orbit. The ingress role writes this file.
# Multi-tenant Inertia-aware HTTP edge cache behind {{prefix}}-caddy.

import std;
import xkey;

backend origin {
    .host = "127.0.0.1";
    .port = "{{origin_port}}";
    .connect_timeout = 5s;
    .first_byte_timeout = 30s;
    .between_bytes_timeout = 10s;
}

acl local_only {
    "127.0.0.1";
    "::1";
}

sub vcl_recv {
    set req.backend_hint = origin;

    if (!req.http.X-Forwarded-Proto) {
        set req.http.X-Forwarded-Proto = "https";
    }

    # Internal authenticated PURGE from ingress Caddy or orbit-agent on loopback only.
    if (req.method == "PURGE") {
        if (
            client.ip !~ local_only
            || req.http.X-Orbit-Internal-Purge != "1"
            || !req.http.X-Orbit-Cache-Site
        ) {
            return (synth(405, "Method not allowed"));
        }

        set req.http.X-Orbit-Cache-Site = regsub(std.tolower(req.http.X-Orbit-Cache-Site), ":[0-9]+$", "");

        if (req.http.X-Purge-Keys) {
            set req.http.X-Scoped-Keys = regsuball(
                " " + req.http.X-Purge-Keys,
                "[[:space:]]+([^[:space:]]+)",
                " " + req.http.X-Orbit-Cache-Site + ":\1"
            );
            set req.http.X-Scoped-Keys = regsub(req.http.X-Scoped-Keys, "^[[:space:]]+", "");
        } else {
            set req.http.X-Scoped-Keys = req.http.X-Orbit-Cache-Site + ":__site";
        }

        if (req.http.X-Purge-Soft == "1") {
            set req.http.X-Purged-Count = xkey.softpurge(req.http.X-Scoped-Keys);
        } else {
            set req.http.X-Purged-Count = xkey.purge(req.http.X-Scoped-Keys);
        }

        return (synth(200, req.http.X-Purged-Count));
    }

    # Only cache GET and HEAD.
    if (req.method != "GET" && req.method != "HEAD") {
        return (pass);
    }

    # Never cache requests carrying Authorization credentials.
    if (req.http.Authorization) {
        return (pass);
    }

    # Never trust client-supplied internal scratch headers.
    unset req.http.X-Orbit-App-Cookies;

{{cookie_handling}}

    # Strip tracking query parameters on cookieless cacheable requests so shared links hit cache.
    if (req.url ~ "[?&](utm_[^=&]+|fbclid|gclid|mc_cid|mc_eid)=") {
        set req.url = regsuball(req.url, "&(utm_[^=&]+|fbclid|gclid|mc_cid|mc_eid)=[^&]*", "");
        set req.url = regsuball(req.url, "\?(utm_[^=&]+|fbclid|gclid|mc_cid|mc_eid)=[^&]*&", "?");
        set req.url = regsub(req.url, "\?(utm_[^=&]+|fbclid|gclid|mc_cid|mc_eid)=[^&]*$", "");
    }

    # Normalize query parameter ordering; each app decides via Cache-Control which queries cache.
    if (req.url ~ "\?") {
        set req.url = std.querysort(req.url);
    }

    return (hash);
}

sub vcl_hash {
    hash_data(req.url);
    if (req.http.Host) {
        hash_data(regsub(std.tolower(req.http.Host), ":[0-9]+$", ""));
    } else {
        hash_data(server.ip);
    }
    hash_data(std.tolower(req.http.X-Forwarded-Proto));

    # Hash all Inertia response-shaping headers so HTML and Inertia JSON variants stay isolated.
    if (req.http.X-Inertia) {
        hash_data("inertia:" + req.http.X-Inertia);
    }
    if (req.http.X-Inertia-Version) {
        hash_data("inertia-ver:" + req.http.X-Inertia-Version);
    }
    if (req.http.X-Inertia-Partial-Component) {
        hash_data("inertia-pc:" + req.http.X-Inertia-Partial-Component);
    }
    if (req.http.X-Inertia-Partial-Data) {
        hash_data("inertia-pd:" + req.http.X-Inertia-Partial-Data);
    }
    if (req.http.X-Inertia-Partial-Except) {
        hash_data("inertia-pe:" + req.http.X-Inertia-Partial-Except);
    }
    if (req.http.X-Inertia-Reset) {
        hash_data("inertia-rst:" + req.http.X-Inertia-Reset);
    }
    if (req.http.X-Inertia-Infinite-Scroll-Merge-Intent) {
        hash_data("inertia-inf:" + req.http.X-Inertia-Infinite-Scroll-Merge-Intent);
    }
    if (req.http.X-Inertia-Except-Once-Props) {
        hash_data("inertia-once:" + req.http.X-Inertia-Except-Once-Props);
    }
    if (req.http.X-Inertia-Error-Bag) {
        hash_data("inertia-err:" + req.http.X-Inertia-Error-Bag);
    }

    return (lookup);
}

sub vcl_backend_fetch {
    # Never carry a caller-supplied wake attribution to the origin.
    unset bereq.http.X-Orbit-Cache-Refresh;
    if (bereq.is_bgfetch) {
        set bereq.http.X-Orbit-Cache-Refresh = "1";
    }
    if (bereq.http.Host) {
        set bereq.http.X-Orbit-Cache-Host = regsub(std.tolower(bereq.http.Host), ":[0-9]+$", "");
    }
    unset bereq.http.X-Orbit-App-Cookies;
    unset bereq.http.X-Orbit-Internal-Purge;
    unset bereq.http.X-Orbit-Cache-Site;
    unset bereq.http.X-Orbit-Cache-Purge-Token;
}

sub vcl_backend_response {
    unset beresp.http.Alt-Svc;

    # Only cache explicit public responses (200, 301, 308, 404) with positive TTL and no Set-Cookie.
    if (
        (beresp.status == 200 || beresp.status == 301 || beresp.status == 308 || beresp.status == 404)
        && beresp.http.Cache-Control ~ "public"
        && beresp.ttl > 0s
        && !beresp.http.Set-Cookie
        && beresp.http.Cache-Control !~ "(private|no-cache|no-store)"
    ) {
        set beresp.grace = 24h;
        set beresp.keep = 1h;

        # Scope every backend xkey tag to this host and always tag path:<path> and __site.
        if (bereq.http.X-Orbit-Cache-Host) {
            set beresp.http.X-Orbit-Path-Key = bereq.http.X-Orbit-Cache-Host + ":path:" + regsub(bereq.url, "\?.*$", "");
            if (beresp.http.xkey) {
                set beresp.http.xkey = regsuball(
                    " " + beresp.http.xkey,
                    "[[:space:]]+([^[:space:]]+)",
                    " " + bereq.http.X-Orbit-Cache-Host + ":\1"
                );
                set beresp.http.xkey = regsub(beresp.http.xkey, "^[[:space:]]+", "")
                    + " " + beresp.http.X-Orbit-Path-Key
                    + " " + bereq.http.X-Orbit-Cache-Host + ":__site";
            } else {
                set beresp.http.xkey = beresp.http.X-Orbit-Path-Key
                    + " " + bereq.http.X-Orbit-Cache-Host + ":__site";
            }
            unset beresp.http.X-Orbit-Path-Key;
        }

        if (
            beresp.status == 301
            || beresp.status == 308
            || beresp.http.Content-Type ~ "(?i)(text/(html|plain|xml)|application/([^;]*\+)?(json|xml))"
        ) {
            set beresp.http.X-Orbit-Edge-Cached = "1";
        }
        return (deliver);
    }

    # Do not cache private, Set-Cookie, non-200, or unflagged responses.
    # Keep hit-for-miss short so random query-string probes expire quickly.
    set beresp.uncacheable = true;
    set beresp.ttl = 30s;
    return (deliver);
}

sub vcl_deliver {
    # Never expose internal tag headers publicly.
    unset resp.http.xkey;

    if (resp.http.X-Orbit-Edge-Cached == "1") {
        unset resp.http.X-Orbit-Edge-Cached;
        # Varnish already enforces s-maxage; tell CDNs & browsers to revalidate against Varnish
        # so Inertia Vary headers never collide upstream and Varnish purges take effect immediately.
        set resp.http.Cache-Control = "public, max-age=0, must-revalidate";
    }

    if (obj.hits > 0) {
        set resp.http.X-Cache = "HIT";
    } else {
        set resp.http.X-Cache = "MISS";
    }
    set resp.http.X-Cache-Hits = obj.hits;
}

sub vcl_synth {
    if (resp.status == 200 && req.method == "PURGE") {
        set resp.http.Content-Type = "application/json; charset=utf-8";
        if (req.http.X-Purge-Soft == "1") {
            synthetic({"{"status":"ok","purged":"} + resp.reason + {","soft":true,"message":"Purged "} + resp.reason + {" objects""} + "}");
        } else {
            synthetic({"{"status":"ok","purged":"} + resp.reason + {","soft":false,"message":"Purged "} + resp.reason + {" objects""} + "}");
        }
        return (deliver);
    }
}
