//! On-demand thread history paging (`GET /api/orchestration/threads/:id/history`)
//! and single turn-item hydration (`orchestration.getTurnItem`).

use std::time::Duration;

use conn_contract::{
    ORCHESTRATION_PROTOCOL_VERSION, OrchestrationV2GetTurnItemInput,
    OrchestrationV2ThreadHistoryPage, OrchestrationV2TurnItem,
};
use reqwest::StatusCode;
use url::Url;

use crate::{ClientError, Connection};

const ORCHESTRATION_PROTOCOL_HEADER: &str = "x-conn-orchestration-protocol";
const UNSUPPORTED_ANCHOR: &str = "server does not support history anchors";
const HISTORY_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const TAG_GET_TURN_ITEM: &str = "orchestration.getTurnItem";

/// Builds `GET {http_base_url}/api/orchestration/threads/{thread_id}/history?cursor={cursor}`
/// with proper path-segment and query-value percent-encoding.
///
/// # Errors
///
/// Returns [`ClientError::Connection`] if `http_base_url` cannot be a base URL.
pub fn build_thread_history_url(
    http_base_url: &Url,
    thread_id: &str,
    cursor: &str,
) -> Result<Url, ClientError> {
    let mut url = thread_url(http_base_url, thread_id, "history")?;
    url.query_pairs_mut().append_pair("cursor", cursor);
    Ok(url)
}

fn thread_url(http_base_url: &Url, thread_id: &str, resource: &str) -> Result<Url, ClientError> {
    let mut url = http_base_url.clone();
    url.set_query(None);
    url.set_fragment(None);
    {
        let mut segments = url.path_segments_mut().map_err(|()| {
            ClientError::Connection(format!(
                "server url cannot be a base: {}",
                http_base_url.as_str()
            ))
        })?;
        segments.pop_if_empty();
        segments.extend(["api", "orchestration", "threads", thread_id, resource]);
    }
    Ok(url)
}

/// The server rejected a cursor or does not understand an item-based query.
/// Keep the current window on transport errors so the same read can be retried.
#[must_use]
pub fn is_invalid_history_cursor(error: &ClientError) -> bool {
    matches!(error, ClientError::Connection(message)
        if message == UNSUPPORTED_ANCHOR || message.starts_with("thread history request failed (400 "))
}

impl Connection {
    /// Fetches one older page of timeline items for `thread_id` starting at `cursor` via
    /// `GET {base_url}/api/orchestration/threads/{thread_id}/history?cursor={urlencoded_cursor}`.
    ///
    /// Safe to await from any async executor (including GPUI's main executor).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Auth`] if the server rejects credentials (`401`/`403`),
    /// [`ClientError::Codec`] if the response JSON cannot be decoded as
    /// [`OrchestrationV2ThreadHistoryPage`], or [`ClientError::Connection`] on URL, network,
    /// or non-success HTTP status errors.
    pub async fn fetch_thread_history_page(
        &self,
        thread_id: &str,
        cursor: &str,
    ) -> Result<OrchestrationV2ThreadHistoryPage, ClientError> {
        let url = build_thread_history_url(&self.http_base_url, thread_id, cursor)?;
        self.get_history_json(url).await
    }

    /// Reads one timeline window containing the visible item and its neighbors.
    ///
    /// # Errors
    /// Returns an error on an invalid anchor, unsupported server or failed request.
    pub async fn fetch_thread_history_around(
        &self,
        thread_id: &str,
        item_id: &str,
    ) -> Result<OrchestrationV2ThreadHistoryPage, ClientError> {
        self.history_from_item(thread_id, "aroundItemId", item_id)
            .await
    }

    /// Recovers an older edge when live eviction left no server cursor and
    /// the device cache is unavailable. Use the cursor directly when present.
    ///
    /// # Errors
    /// Returns an error on an invalid anchor, unsupported server or failed request.
    pub async fn fetch_thread_history_before(
        &self,
        thread_id: &str,
        item_id: &str,
    ) -> Result<OrchestrationV2ThreadHistoryPage, ClientError> {
        let mut page = self.fetch_thread_history_around(thread_id, item_id).await?;
        let Some(at) = page.items.iter().position(|row| {
            row.source_item_id == item_id
                || serde_json::to_value(&row.item).is_ok_and(|item| item["id"] == item_id)
        }) else {
            return Err(ClientError::Connection(UNSUPPORTED_ANCHOR.into()));
        };
        // One oversized anchor may have used the whole byte budget.
        if at == 0
            && let Some(cursor) = page.next_cursor
        {
            return self.fetch_thread_history_page(thread_id, &cursor).await;
        }
        page.items.truncate(at);
        page.has_newer = Some(true);
        Ok(page)
    }

    /// Reads one newer timeline page, excluding the visible boundary item.
    ///
    /// # Errors
    /// Returns an error on an invalid anchor, unsupported server or failed request.
    pub async fn fetch_thread_history_after(
        &self,
        thread_id: &str,
        item_id: &str,
    ) -> Result<OrchestrationV2ThreadHistoryPage, ClientError> {
        self.history_from_item(thread_id, "afterItemId", item_id)
            .await
    }

    async fn history_from_item(
        &self,
        thread_id: &str,
        parameter: &str,
        item_id: &str,
    ) -> Result<OrchestrationV2ThreadHistoryPage, ClientError> {
        let mut url = thread_url(&self.http_base_url, thread_id, "history")?;
        url.query_pairs_mut().append_pair(parameter, item_id);
        let page: OrchestrationV2ThreadHistoryPage = self.get_history_json(url).await?;
        // A legacy server can silently ignore unknown parameters and return an
        // unrelated tail. Never splice that response onto a historical window.
        if page.has_newer.is_none() {
            return Err(ClientError::Connection(UNSUPPORTED_ANCHOR.into()));
        }
        Ok(page)
    }

    /// Fetches the ordered prompt index without downloading transcript bodies.
    ///
    /// # Errors
    /// Returns the transport, authentication or decoding error.
    pub async fn fetch_thread_outline(
        &self,
        thread_id: &str,
    ) -> Result<conn_contract::ThreadOutline, ClientError> {
        self.get_history_json(thread_url(&self.http_base_url, thread_id, "outline")?)
            .await
    }

    /// Whether the server still has `thread_id` and has not deleted it, from its outline. Asked
    /// before opening a thread the shell does not list, such as an idle child.
    ///
    /// # Errors
    /// Returns the transport, authentication or decoding error; a missing thread is `Ok(false)`.
    pub async fn thread_is_live(&self, thread_id: &str) -> Result<bool, ClientError> {
        let outline: Option<conn_contract::ThreadOutline> = self
            .get_history_json_if_found(thread_url(&self.http_base_url, thread_id, "outline")?)
            .await?;
        Ok(outline.is_some())
    }

    /// Fetches a bounded page containing a visible prompt and its neighbors.
    ///
    /// # Errors
    /// Returns an error for an unknown target, rejected request or invalid response.
    pub async fn fetch_thread_window(
        &self,
        thread_id: &str,
        entry_id: &str,
    ) -> Result<OrchestrationV2ThreadHistoryPage, ClientError> {
        let mut url = thread_url(&self.http_base_url, thread_id, "window")?;
        url.query_pairs_mut().append_pair("entryId", entry_id);
        self.get_history_json(url).await
    }

    async fn get_history_json<T: serde::de::DeserializeOwned + Send + 'static>(
        &self,
        url: Url,
    ) -> Result<T, ClientError> {
        self.get_history_json_if_found(url).await?.ok_or_else(|| {
            ClientError::Connection(format!(
                "thread history request failed ({})",
                StatusCode::NOT_FOUND
            ))
        })
    }

    /// [`Self::get_history_json`], with `None` for a `404`.
    async fn get_history_json_if_found<T: serde::de::DeserializeOwned + Send + 'static>(
        &self,
        url: Url,
    ) -> Result<Option<T>, ClientError> {
        let http = self.http.clone();
        let bearer = self.bearer.read().ok().and_then(|g| g.clone());

        let path = url.path().rsplit('/').next().unwrap_or_default().to_owned();
        self.run_on_tokio(
            async move {
                let mut req = http
                    .get(url)
                    .timeout(HISTORY_REQUEST_TIMEOUT)
                    .header(reqwest::header::ACCEPT, "application/json")
                    .header(
                        ORCHESTRATION_PROTOCOL_HEADER,
                        ORCHESTRATION_PROTOCOL_VERSION.to_string(),
                    );
                if let Some(token) = bearer {
                    req = req.bearer_auth(token);
                }

                let started = std::time::Instant::now();
                let resp = req.send().await.map_err(|err| {
                    ClientError::Connection(format!("thread history request: {err}"))
                })?;
                let status = resp.status();
                if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                    let body = resp.text().await.unwrap_or_default();
                    let detail = if body.is_empty() {
                        format!("thread history unauthorized ({status})")
                    } else {
                        format!("thread history unauthorized ({status}): {body}")
                    };
                    return Err(ClientError::Auth(detail));
                }
                if status == StatusCode::NOT_FOUND {
                    return Ok(None);
                }
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    let detail = if body.is_empty() {
                        format!("thread history request failed ({status})")
                    } else {
                        format!("thread history request failed ({status}): {body}")
                    };
                    return Err(ClientError::Connection(detail));
                }

                let bytes = resp.bytes().await.map_err(|err| {
                    ClientError::Connection(format!("thread history body: {err}"))
                })?;
                crate::perf_log!(
                    "client.history kind={path} bytes={} ms={:.1}",
                    bytes.len(),
                    crate::perf::ms_since(started)
                );
                Ok(Some(serde_json::from_slice(&bytes)?))
            },
            "thread history",
        )
        .await
    }

    /// Fetches a single turn item (e.g., to hydrate a deferred or compacted item body) via
    /// the typed `orchestration.getTurnItem` RPC.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Codec`] if payload/response serialization fails, or any RPC or
    /// transport error from [`Self::call`].
    pub async fn get_turn_item(
        &self,
        thread_id: &str,
        item_id: &str,
        revision: Option<&str>,
    ) -> Result<Option<OrchestrationV2TurnItem>, ClientError> {
        let payload = OrchestrationV2GetTurnItemInput {
            thread_id: thread_id.to_owned(),
            item_id: item_id.to_owned(),
            revision: revision.map(str::to_owned),
        };
        let result = self
            .call::<conn_contract::rpc::orchestration::get_turn_item::Payload, conn_contract::rpc::orchestration::get_turn_item::Success>(
                TAG_GET_TURN_ITEM,
                &payload,
            )
            .await?;
        Ok(result.item)
    }
}

#[cfg(test)]
mod tests {
    use conn_contract::{
        OrchestrationV2ProjectedTurnItemVisibility, OrchestrationV2ThreadProjectionTurnItemsItem,
    };
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{Credential, ServerConfig};

    #[test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    fn encodes_thread_history_url_path_and_query() -> Result<(), Box<dyn std::error::Error>> {
        let base = Url::parse("http://127.0.0.1:3773")?;
        let url = build_thread_history_url(&base, "thread-1", "cur_abc")?;
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:3773/api/orchestration/threads/thread-1/history?cursor=cur_abc",
            "simple base url must produce exact history endpoint"
        );

        let prefixed = Url::parse("https://node.example.test/prefix/?ignored=1#frag")?;
        let encoded = build_thread_history_url(&prefixed, "t/a b?", "v1+2/3=4&x=y")?;
        assert_eq!(
            encoded.as_str(),
            "https://node.example.test/prefix/api/orchestration/threads/t%2Fa%20b%3F/history?cursor=v1%2B2%2F3%3D4%26x%3Dy",
            "thread_id and cursor must be safely percent-encoded and preserve base prefix"
        );
        Ok(())
    }

    #[test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    fn deserializes_history_page_with_known_and_unknown_items()
    -> Result<(), Box<dyn std::error::Error>> {
        let raw = json!({
            "snapshotSequence": 42,
            "items": [
                {
                    "position": 0,
                    "visibility": "local",
                    "sourceThreadId": "thread-1",
                    "sourceItemId": "item-u1",
                    "item": {
                        "id": "item-u1",
                        "threadId": "thread-1",
                        "runId": "run-1",
                        "nodeId": null,
                        "providerThreadId": null,
                        "providerTurnId": null,
                        "nativeItemRef": null,
                        "parentItemId": null,
                        "ordinal": 1,
                        "status": "completed",
                        "title": null,
                        "startedAt": "2026-11-22T10:00:00.000Z",
                        "completedAt": "2026-11-22T10:00:00.000Z",
                        "updatedAt": "2026-11-22T10:00:00.000Z",
                        "createdBy": "user",
                        "creationSource": "web",
                        "type": "user_message",
                        "messageId": "msg-u1",
                        "inputIntent": "turn_start",
                        "text": "Earlier question",
                        "attachments": []
                    }
                },
                {
                    "position": 1,
                    "visibility": "local",
                    "sourceThreadId": "thread-1",
                    "sourceItemId": "item-future",
                    "item": {
                        "type": "future_item_kind",
                        "extra": 123
                    }
                }
            ],
            "nextCursor": "cursor-page-2",
            "hasMoreHistory": true
        });

        let page: OrchestrationV2ThreadHistoryPage = serde_json::from_value(raw)?;
        assert_eq!(page.snapshot_sequence, 42);
        assert_eq!(page.next_cursor.as_deref(), Some("cursor-page-2"));
        assert!(page.has_more_history);
        assert_eq!(page.items.len(), 2);
        assert_eq!(
            page.items[0].visibility,
            OrchestrationV2ProjectedTurnItemVisibility::Local
        );
        assert!(matches!(
            page.items[0].item,
            OrchestrationV2ThreadProjectionTurnItemsItem::UserMessage(_)
        ));
        assert!(matches!(
            page.items[1].item,
            OrchestrationV2ThreadProjectionTurnItemsItem::Unknown(_)
        ));
        Ok(())
    }

    #[tokio::test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    async fn fetch_thread_history_page_sends_auth_protocol_header_and_decodes_page()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let body_json = serde_json::to_string(&json!({
            "snapshotSequence": 15,
            "items": [],
            "nextCursor": null,
            "hasMoreHistory": false
        }))?;
        let body_for_server = body_json.clone();

        let server = tokio::spawn(async move {
            let mut captured_requests = Vec::new();
            while captured_requests.len() < 4 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();

                let response = if req_text.starts_with(
                    "GET /api/orchestration/threads/thread-99/history?cursor=cur%2B1%2F2%3D3 ",
                ) {
                    captured_requests.push(req_text);
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body_for_server.len(),
                        body_for_server
                    )
                } else if req_text.starts_with(
                    "GET /api/orchestration/threads/thread-99/history?aroundItemId=i%2F%2B%26 ",
                ) || req_text.starts_with(
                    "GET /api/orchestration/threads/thread-99/history?afterItemId=i%2F%2B%26 ",
                ) {
                    captured_requests.push(req_text);
                    let body = body_for_server.replace(r#""items""#, r#""hasNewer":true,"items""#);
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else if req_text
                    .starts_with("GET /api/orchestration/threads/thread-99/history?cursor=cur-2 ")
                {
                    captured_requests.push(req_text);
                    "HTTP/1.1 401 Unauthorized\r\ncontent-length: 12\r\nconnection: close\r\n\r\nunauthorized"
                        .to_owned()
                } else {
                    // Connection::start also attempts /ws in the background; reject cleanly.
                    "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_owned()
                };
                let _ = stream.write_all(response.as_bytes()).await;
            }
            captured_requests
        });

        let config = ServerConfig {
            http_base_url: Url::parse(&format!("http://{addr}"))?,
            credential: Credential::Bearer("secret-token".to_owned()),
        };
        let (conn, _events) = Connection::start(config, &tokio::runtime::Handle::current());

        let page = conn
            .fetch_thread_history_page("thread-99", "cur+1/2=3")
            .await?;
        assert_eq!(page.snapshot_sequence, 15);
        assert_eq!(page.next_cursor, None);
        assert!(!page.has_more_history);

        assert_eq!(page.has_newer, None);
        assert_eq!(
            conn.fetch_thread_history_around("thread-99", "i/+&")
                .await?
                .has_newer,
            Some(true)
        );
        assert_eq!(
            conn.fetch_thread_history_after("thread-99", "i/+&")
                .await?
                .has_newer,
            Some(true)
        );
        let err = conn.fetch_thread_history_page("thread-99", "cur-2").await;
        assert!(
            matches!(err, Err(ClientError::Auth(_))),
            "401 response must map to ClientError::Auth, got {err:?}"
        );

        conn.close();
        let requests = server.await?;
        assert!(
            !requests.is_empty(),
            "mock server must receive history HTTP request"
        );
        let first_req = &requests[0];
        let first_lower = first_req.to_ascii_lowercase();
        assert!(
            first_req.starts_with(
                "GET /api/orchestration/threads/thread-99/history?cursor=cur%2B1%2F2%3D3 HTTP/1.1"
            ),
            "request line must target encoded thread history path & cursor, got:\n{first_req}"
        );
        assert!(
            first_lower.contains("authorization: bearer secret-token"),
            "request must include bearer auth header, got:\n{first_req}"
        );
        assert!(
            first_lower.contains("x-conn-orchestration-protocol: 2"),
            "request must include orchestration protocol header, got:\n{first_req}"
        );
        Ok(())
    }

    /// A thread the server has is live, a `404` is a missing thread, and any other failure
    /// stays an error so a network problem never reads as a deleted thread.
    #[tokio::test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    async fn thread_is_live_reads_the_outline_status() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let response = if req.starts_with("GET /api/orchestration/threads/live/outline ") {
                    let body = r#"{"snapshotSequence":3,"markers":[]}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else if req.starts_with("GET /api/orchestration/threads/gone/outline ") {
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_owned()
                } else {
                    "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_owned()
                };
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        let config = ServerConfig {
            http_base_url: Url::parse(&format!("http://{addr}"))?,
            credential: Credential::Bearer("secret-token".to_owned()),
        };
        let (conn, _events) = Connection::start(config, &tokio::runtime::Handle::current());

        assert!(conn.thread_is_live("live").await?);
        assert!(!conn.thread_is_live("gone").await?);
        assert!(conn.thread_is_live("broken").await.is_err());
        conn.close();
        Ok(())
    }
}
