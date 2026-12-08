use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::snapshot::{Provider, Window};

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| n.is_finite())
}

fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(seconds) = value.as_i64() {
        return DateTime::from_timestamp_secs(seconds);
    }
    let input = value.as_str()?;
    DateTime::parse_from_rfc3339(input)
        .or_else(|_| DateTime::parse_from_str(input, "%Y-%m-%dT%H:%M:%S%.f%z"))
        .ok()
        .map(|time| time.to_utc())
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or_default(Vec::as_slice)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn present<'a>(values: &[&'a Value]) -> &'a Value {
    values
        .iter()
        .find(|v| !v.is_null() && **v != "")
        .copied()
        .unwrap_or(&Value::Null)
}
fn push(result: &mut Vec<Window>, title: &str, used: Option<f64>, reset: &Value) {
    let Some(used) = used.filter(|n| n.is_finite()) else {
        return;
    };
    let label = match title {
        "5-hour limit" | "5h limit" => "5h",
        "7-day limit" | "Weekly limit" => "7d",
        "Daily limit" => "1d",
        _ => title,
    };
    result.push(Window::new(label.into(), used, timestamp(reset)));
}
pub(crate) fn sort(windows: &mut [Window]) {
    fn rank(label: &str) -> u8 {
        if label.ends_with(['d', 'w']) {
            0
        } else if label.ends_with(['h', 'm', 's']) {
            1
        } else {
            2
        }
    }
    windows.sort_by(|a, b| (rank(&a.label), &a.label).cmp(&(rank(&b.label), &b.label)));
}
pub(crate) fn windows(provider: Provider, body: &Value) -> Result<Vec<Window>, &'static str> {
    let parsed;
    let body = if let Some(body) = body.as_str() {
        parsed =
            serde_json::from_str::<Value>(body).map_err(|_| "Invalid provider quota response")?;
        &parsed
    } else {
        body
    };
    let mut result = Vec::new();
    match provider {
        Provider::Codex => {
            let mut limits = vec![("", &body["rate_limit"])];
            for item in array(&body["additional_rate_limits"]) {
                let scope = text(present(&[&item["limit_name"], &item["metered_feature"]]));
                limits.push((
                    if scope.is_empty() {
                        "Additional"
                    } else {
                        scope
                    },
                    &item["rate_limit"],
                ));
            }
            for (scope, limit) in limits {
                for slot in ["primary_window", "secondary_window"] {
                    let w = &limit[slot];
                    let seconds = integer(&w["limit_window_seconds"]).unwrap_or_default();
                    let title = match seconds {
                        18_000 => "5-hour limit".into(),
                        86_400 => "Daily limit".into(),
                        604_800 => "Weekly limit".into(),
                        0 => "Quota".into(),
                        _ => format!("{}-hour limit", seconds / 3600),
                    };
                    let title = if scope.is_empty() {
                        title
                    } else {
                        format!("{scope} {title}")
                    };
                    push(
                        &mut result,
                        &title,
                        number(&w["used_percent"]),
                        &w["reset_at"],
                    );
                }
            }
        }
        Provider::Grok => {
            let c = if body["config"].is_object() {
                &body["config"]
            } else {
                body
            };
            let period = &c["currentPeriod"];
            push(
                &mut result,
                if text(&period["type"]).to_uppercase().contains("MONTHLY") {
                    "Monthly credits"
                } else {
                    "Weekly limit"
                },
                number(&c["creditUsagePercent"]),
                &period["end"],
            );
        }
        Provider::Kimi => {
            for (index, item) in array(&body["limits"]).iter().enumerate() {
                let detail = if item["detail"].is_object() {
                    &item["detail"]
                } else {
                    item
                };
                let duration = integer(present(&[
                    &item["window"]["duration"],
                    &item["duration"],
                    &detail["duration"],
                ]))
                .unwrap_or_default();
                let unit = text(present(&[
                    &item["window"]["timeUnit"],
                    &item["timeUnit"],
                    &detail["timeUnit"],
                ]))
                .to_uppercase();
                let unit = unit.trim_start_matches("TIME_UNIT_").trim_end_matches('S');
                let mut suffix = match unit {
                    "SECOND" => "s",
                    "HOUR" => "h",
                    "DAY" => "d",
                    "WEEK" => "w",
                    _ => "m",
                };
                let mut amount = duration;
                if suffix == "m" && amount != 0 && amount % 60 == 0 {
                    amount /= 60;
                    suffix = "h";
                }
                let named = text(present(&[
                    &detail["name"],
                    &item["name"],
                    &detail["title"],
                    &item["title"],
                    &detail["scope"],
                    &item["scope"],
                ]))
                .trim();
                let title = if !named.is_empty() {
                    named.to_owned()
                } else if amount != 0 {
                    format!("{amount}{suffix} limit")
                } else {
                    format!("Limit #{}", index + 1)
                };
                kimi_window(&mut result, detail, &title);
            }
            if body["usage"].is_object() {
                let title = text(present(&[&body["usage"]["name"], &body["usage"]["title"]]));
                kimi_window(
                    &mut result,
                    &body["usage"],
                    if title.is_empty() {
                        "Weekly limit"
                    } else {
                        title
                    },
                );
            }
            if result.is_empty() {
                for (key, title) in [
                    ("limit_5h", "5h limit"),
                    ("limit_month_total", "Monthly limit"),
                    ("limit_month_code", "Monthly coding limit"),
                ] {
                    let w = &body["usages"][key];
                    push(
                        &mut result,
                        title,
                        number(&w["used_ratio"]).map(|n| n * 100.),
                        &w["reset_time"],
                    );
                }
            }
        }
        Provider::Antigravity => {
            for group in array(&body["groups"]) {
                let name = match text(&group["displayName"]) {
                    "Gemini Models" => "Gemini models",
                    "Claude and GPT Models" => "Claude and GPT models",
                    "" => "Models",
                    other => other,
                };
                for bucket in array(&group["buckets"]) {
                    let label = match text(&bucket["window"]) {
                        "weekly" => "Weekly limit",
                        "5h" => "5-hour limit",
                        "daily" => "Daily limit",
                        "monthly" => "Monthly limit",
                        _ => "Quota",
                    };
                    push(
                        &mut result,
                        &format!("{name} · {label}"),
                        number(&bucket["remainingFraction"]).map(|n| 100. * (1. - n)),
                        &bucket["resetTime"],
                    );
                }
            }
        }
        Provider::Claude => {
            let scoped: Vec<_> = array(&body["limits"])
                .iter()
                .filter(|w| {
                    w["kind"] == "weekly_scoped"
                        && matches!(
                            text(&w["scope"]["model"]["display_name"])
                                .to_lowercase()
                                .as_str(),
                            "fable" | "fable 5"
                        )
                        && number(&w["percent"]).is_some()
                })
                .collect();
            let fable = scoped
                .iter()
                .find(|w| w["is_active"] == true)
                .or_else(|| scoped.first());
            for (key, title) in [
                ("five_hour", "5-hour limit"),
                ("seven_day", "7-day limit"),
                ("seven_day_oauth_apps", "7-day OAuth apps"),
                ("seven_day_opus", "7-day Opus"),
                ("seven_day_sonnet", "7-day Sonnet"),
                ("seven_day_cowork", "7-day Cowork"),
                ("iguana_necktie", "7-day Fable 5"),
            ] {
                if key == "iguana_necktie"
                    && let Some(w) = fable
                {
                    push(&mut result, title, number(&w["percent"]), &w["resets_at"]);
                    continue;
                }
                push(
                    &mut result,
                    title,
                    number(&body[key]["utilization"]),
                    &body[key]["resets_at"],
                );
            }
        }
    }
    sort(&mut result);
    Ok(result)
}
fn kimi_window(result: &mut Vec<Window>, detail: &Value, title: &str) {
    if let Some(limit) = number(&detail["limit"]).filter(|n| *n > 0.) {
        let used =
            number(&detail["used"]).or_else(|| number(&detail["remaining"]).map(|n| limit - n));
        push(
            result,
            title,
            used.map(|n| 100. * n / limit),
            present(&[
                &detail["reset_at"],
                &detail["resetAt"],
                &detail["reset_time"],
                &detail["resetTime"],
            ]),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_proxied_json_quota_and_normalizes_the_window() {
        let body = Value::String(r#"{"rate_limit":{"primary_window":{"used_percent":"42.5","limit_window_seconds":18000,"reset_at":2000000000}}}"#.into());
        let windows = windows(Provider::Codex, &body).expect("provider body");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "5h");
        assert!((windows[0].remaining_percent - 57.5).abs() < f64::EPSILON);
        assert_eq!(
            windows[0].resets_at,
            DateTime::from_timestamp_secs(2_000_000_000)
        );
    }

    #[test]
    fn scoped_claude_quota_uses_the_active_limit_and_accepts_compact_offsets() {
        let body = serde_json::json!({"limits": [
            {"kind": "weekly_scoped", "scope": {"model": {"display_name": "Fable 5"}}, "percent": 1},
            {"kind": "weekly_scoped", "scope": {"model": {"display_name": "Fable 5"}}, "percent": 25,
             "is_active": true, "resets_at": "2033-05-18T03:33:20+0000"}
        ]});
        let windows = windows(Provider::Claude, &body).expect("provider body");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "7-day Fable 5");
        assert!((windows[0].used_percent - 25.).abs() < f64::EPSILON);
        assert_eq!(
            windows[0].resets_at,
            DateTime::from_timestamp_secs(2_000_000_000)
        );
    }
}
