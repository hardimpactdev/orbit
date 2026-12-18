//! The Files panel's Orbit document reader: [`conn_orbit::OrbitDocumentsClient`] over the live
//! Orbit Gateway (the same authenticated WireGuard transport every Orbit call uses), run on
//! [`crate::live::RT`]. A failure comes back as the words the panel shows; nothing is logged, so
//! neither a token nor a private document's contents can reach a log.

use std::time::Duration;

use conn_desktop::orbit::{OrbitDocumentBody, OrbitDocumentsClient, OrbitGateway};
use conn_panel_files::{
    LocalFuture, OrbitDocumentContent, OrbitDocumentSource, OrbitDocumentView, document_ref_of_url,
};
use conn_state::OrbitDocumentRef;

/// The largest inline `http(s)` picture a Markdown document may pull in.
const MAX_WEB_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const WEB_IMAGE_TIMEOUT: Duration = Duration::from_secs(20);

/// Reads Orbit documents from the live Gateway.
pub(crate) struct LiveOrbitDocuments;

/// The Gateway client. Builds with `automation` may point it at another origin for a scripted
/// end-to-end check (`CONN_ORBIT_DOCUMENTS_GATEWAY_URL`); release builds always use
/// `https://gateway.orbit`.
fn client() -> Result<OrbitDocumentsClient, String> {
    #[cfg(feature = "automation")]
    if let Ok(url) = std::env::var("CONN_ORBIT_DOCUMENTS_GATEWAY_URL")
        && !url.trim().is_empty()
    {
        return OrbitGateway::with_base_url(&url)
            .map(|gateway| OrbitDocumentsClient::new(std::sync::Arc::new(gateway)))
            .map_err(|error| format!("The Orbit Gateway is unreachable: {error}"));
    }
    OrbitGateway::new()
        .map(|gateway| OrbitDocumentsClient::new(std::sync::Arc::new(gateway)))
        .map_err(|error| format!("The Orbit Gateway is unreachable: {error}"))
}

impl OrbitDocumentSource for LiveOrbitDocuments {
    fn load(&self, document: OrbitDocumentRef) -> LocalFuture<Result<OrbitDocumentView, String>> {
        let task = crate::live::RT.spawn(async move {
            let client = client()?;
            let loaded = client
                .load(document.project(), document.entry())
                .await
                .map_err(|error| error.to_string())?;
            let content = match loaded.body {
                OrbitDocumentBody::Text(text) => OrbitDocumentContent::Text(text),
                OrbitDocumentBody::Image { mime, bytes } => {
                    OrbitDocumentContent::Image { mime, bytes }
                }
            };
            Ok(OrbitDocumentView {
                name: loaded.name,
                path: loaded.path,
                revision: loaded.revision,
                media_type: loaded.media_type,
                content,
            })
        });
        Box::pin(async move {
            task.await
                .unwrap_or_else(|_| Err("The Orbit document read stopped.".to_owned()))
        })
    }

    fn load_image(&self, url: String) -> LocalFuture<Result<(&'static str, Vec<u8>), String>> {
        let task = crate::live::RT.spawn(async move {
            if let Some(document) = document_ref_of_url(&url) {
                return client()?
                    .load_image(document.project(), document.entry())
                    .await
                    .map_err(|error| error.to_string());
            }
            fetch_web_image(&url).await
        });
        Box::pin(async move {
            task.await
                .unwrap_or_else(|_| Err("The image read stopped.".to_owned()))
        })
    }
}

/// An `http(s)` picture a Markdown document links: its media type from the answer (or the
/// URL's extension) and its bytes, up to 10 MiB.
async fn fetch_web_image(url: &str) -> Result<(&'static str, Vec<u8>), String> {
    let client = reqwest::Client::builder()
        .timeout(WEB_IMAGE_TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| error.without_url().to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "the server answered {}",
            response.status().as_u16()
        ));
    }
    let header = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let mime = image_mime(&header)
        .or_else(|| image_mime_for_path(url))
        .ok_or_else(|| "it is not an image".to_owned())?;
    if response
        .content_length()
        .is_some_and(|len| len > MAX_WEB_IMAGE_BYTES as u64)
    {
        return Err("it is larger than 10 MiB".to_owned());
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| error.without_url().to_string())?;
    if bytes.len() > MAX_WEB_IMAGE_BYTES {
        return Err("it is larger than 10 MiB".to_owned());
    }
    Ok((mime, bytes.to_vec()))
}

fn image_mime(content_type: &str) -> Option<&'static str> {
    let media = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    [
        "image/png",
        "image/jpeg",
        "image/gif",
        "image/webp",
        "image/svg+xml",
        "image/bmp",
    ]
    .into_iter()
    .find(|mime| *mime == media)
}

fn image_mime_for_path(url: &str) -> Option<&'static str> {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "svg" => Some("image/svg+xml"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_web_pictures_take_their_type_from_the_answer_or_the_url() {
        assert_eq!(image_mime("image/png; charset=binary"), Some("image/png"));
        assert_eq!(image_mime("text/html"), None);
        assert_eq!(
            image_mime_for_path("https://a.test/x.JPG?w=2"),
            Some("image/jpeg")
        );
        assert_eq!(image_mime_for_path("https://a.test/x"), None);
    }
}
