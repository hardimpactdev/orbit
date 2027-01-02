use std::{collections::BTreeMap, time::Duration};

use orbit_extension::insights::Gap;
use reqwest::{RequestBuilder, StatusCode, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::Plausible;

const TIMEOUT: Duration = Duration::from_secs(5);
const TIMED_OUT: &str = "analytics.stats_timeout";
/// The most a Stats API answer may hold. Orbit asks for aggregates and at most a page of breakdown rows.
const BODY_LIMIT: usize = 2 * 1024 * 1024;
const METRICS: &str = "visitors,pageviews";
const PAGE_LIMIT: usize = 10;

#[derive(Clone, Copy, Deserialize)]
pub(crate) enum Period {
    #[serde(rename = "day")]
    Day,
    #[serde(rename = "7d")]
    Week,
    #[serde(rename = "30d")]
    Month,
}

impl Period {
    const fn query_value(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "7d",
            Self::Month => "30d",
        }
    }

    const fn response_key(self) -> &'static str {
        match self {
            Self::Day => "past_24h",
            Self::Week => "past_7d",
            Self::Month => "past_30d",
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Stats {
    live_visitors: u64,
    visitors: BTreeMap<&'static str, u64>,
    pageviews: BTreeMap<&'static str, u64>,
    pages: Vec<Page>,
}

#[derive(Deserialize)]
struct Results<T> {
    results: T,
}

#[derive(Deserialize)]
struct Totals {
    visitors: Count,
    pageviews: Count,
}

#[derive(Deserialize)]
struct Count {
    value: u64,
}

#[derive(Deserialize, Serialize)]
struct Page {
    #[serde(rename(deserialize = "page"))]
    path: String,
    #[serde(skip_deserializing, rename = "page_key")]
    key: String,
    visitors: u64,
    pageviews: u64,
}

#[derive(Debug)]
pub(crate) struct ReadError {
    pub code: &'static str,
    pub message: &'static str,
}

impl ReadError {
    pub(crate) const UNREACHABLE: Self = Self {
        code: "analytics.stats_unreadable",
        message: "The Hub could not reach the Plausible Stats API.",
    };

    pub(crate) const KEY_MISSING: Self = Self {
        code: "analytics.stats_key_missing",
        message: "Store a Plausible Stats API key with analytics:credentials:set.",
    };

    pub(super) const INVALID_RESPONSE: Self = Self {
        code: "analytics.stats_unreadable",
        message: "Plausible returned an invalid stats response.",
    };

    /// The same reason as the Dashboard names it.
    pub(crate) fn gap(&self) -> Gap {
        match self.code {
            TIMED_OUT => Gap::TimedOut,
            "analytics.stats_key_missing" => Gap::KeyMissing,
            "analytics.stats_unauthorized" => Gap::Unauthorized,
            "analytics.stats_site_missing" => Gap::SiteMissing,
            "analytics.stats_refused" => Gap::Refused,
            _ => Gap::Unavailable,
        }
    }

    fn from_request(error: &reqwest::Error) -> Self {
        if error.is_timeout() {
            Self {
                code: TIMED_OUT,
                message: "The Plausible Stats API did not answer within five seconds.",
            }
        } else if error.is_decode() {
            Self::INVALID_RESPONSE
        } else {
            Self::UNREACHABLE
        }
    }

    fn from_status(status: StatusCode) -> Self {
        match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Self {
                code: "analytics.stats_unauthorized",
                message: "Plausible denied access to the site. Check the stored Stats API key and its site access.",
            },
            StatusCode::NOT_FOUND => Self {
                code: "analytics.stats_site_missing",
                message: "Plausible has no site for this Instance domain.",
            },
            status if status.is_client_error() => Self {
                code: "analytics.stats_refused",
                message: "The Plausible Stats API refused the request.",
            },
            status if status.is_server_error() => Self {
                code: "analytics.stats_unavailable",
                message: "The Plausible Stats API is unavailable.",
            },
            _ => Self::INVALID_RESPONSE,
        }
    }
}

impl Plausible {
    pub(crate) async fn stats(
        &self,
        domain: &str,
        period: Option<Period>,
    ) -> Result<Stats, ReadError> {
        let periods = period.as_slice();
        let periods = if periods.is_empty() {
            &[Period::Day, Period::Week, Period::Month]
        } else {
            periods
        };
        let live_query = [("site_id", domain)];
        let page_limit = PAGE_LIMIT.to_string();
        let page_query = [
            ("site_id", domain),
            ("period", period.unwrap_or(Period::Month).query_value()),
            ("property", "event:page"),
            ("metrics", METRICS),
            ("limit", page_limit.as_str()),
        ];
        let totals = periods.iter().map(|period| async move {
            let query = [
                ("site_id", domain),
                ("period", period.query_value()),
                ("metrics", METRICS),
            ];
            self.stats_query::<Results<Totals>>("aggregate", &query)
                .await
                .map(|report| (period.response_key(), report.results))
        });
        let (live_visitors, totals, pages) = futures::try_join!(
            self.stats_query("realtime/visitors", &live_query),
            futures::future::try_join_all(totals),
            self.stats_query::<Results<Vec<Page>>>("breakdown", &page_query),
        )?;
        Ok(Stats {
            live_visitors,
            visitors: totals
                .iter()
                .map(|(key, totals)| (*key, totals.visitors.value))
                .collect(),
            pageviews: totals
                .iter()
                .map(|(key, totals)| (*key, totals.pageviews.value))
                .collect(),
            pages: visible_pages(pages.results, self.key.expose())?,
        })
    }

    async fn stats_query<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        query: &[(&str, &str)],
    ) -> Result<T, ReadError> {
        let request = self
            .client
            .get(format!("{}/api/v1/stats/{endpoint}", self.origin));
        self.read(request.query(query)).await
    }

    /// Sends `request` with the stored key and reads its answer. No error holds anything that Plausible said.
    pub(super) async fn read<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
    ) -> Result<T, ReadError> {
        let response = request
            .header(header::ACCEPT, "application/json")
            .bearer_auth(self.key.expose())
            .timeout(TIMEOUT)
            .send()
            .await
            .map_err(|error| ReadError::from_request(&error))?;
        if !response.status().is_success() {
            return Err(ReadError::from_status(response.status()));
        }
        orbit_http::read_bounded_json(response, BODY_LIMIT)
            .await
            .map_err(|error| match error {
                orbit_http::BodyError::Transport(error) => ReadError::from_request(&error),
                _ => ReadError::INVALID_RESPONSE,
            })
    }
}

fn visible_pages(mut pages: Vec<Page>, key: &str) -> Result<Vec<Page>, ReadError> {
    pages.truncate(PAGE_LIMIT);
    // A path is the only arbitrary text Plausible can contribute to the report.
    pages.retain(|page| !page.path.contains(key));
    for page in &mut pages {
        if page.path.is_empty() {
            return Err(ReadError::INVALID_RESPONSE);
        }
        page.key = orbit_extension::page_key(&page.path);
        if let Some((end, _)) = page.path.char_indices().nth(500) {
            page.path.truncate(end);
        }
    }
    Ok(pages)
}

#[cfg(test)]
mod tests {
    use super::{Page, visible_pages};

    #[test]
    fn limits_page_count_and_truncates_long_paths_on_a_character_boundary() {
        let pages = (0..11)
            .map(|_| Page {
                key: String::new(),
                path: format!("/{}", "é".repeat(500)),
                visitors: 1,
                pageviews: 1,
            })
            .collect();
        let pages = visible_pages(pages, "fixture-key").expect("valid page paths");
        assert_eq!(pages.len(), 10);
        assert_eq!(
            pages[0].key,
            orbit_extension::page_key(&format!("/{}", "é".repeat(500)))
        );
        assert_eq!(pages[0].path, format!("/{}", "é".repeat(499)));
    }
}
