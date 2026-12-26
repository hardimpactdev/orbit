//! Routes Chrome's screencast frames to the recording of their page session.
use crate::Error;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;

type Routes = Arc<Mutex<HashMap<String, mpsc::Sender<Value>>>>;
#[derive(Debug)]
pub(crate) struct Frames {
    routes: Routes,
    session: String,
    rx: mpsc::Receiver<Value>,
}
impl Frames {
    pub(crate) fn new(routes: Routes, session: &str) -> Result<Self, Error> {
        let (tx, rx) = mpsc::channel(3);
        {
            let mut routes = routes.lock().map_err(crate::err)?;
            if routes.len() >= 40 || routes.contains_key(session) {
                return Err(Error("The browser capture limit is reached.".into()));
            }
            routes.insert(session.into(), tx);
        }
        Ok(Self {
            routes,
            session: session.into(),
            rx,
        })
    }
    pub(crate) async fn recv(&mut self) -> Option<Value> {
        self.rx.recv().await
    }
}
impl Drop for Frames {
    fn drop(&mut self) {
        if let Ok(mut routes) = self.routes.lock() {
            routes.remove(&self.session);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Browser, Launch};
    use serde_json::json;

    #[tokio::test]
    async fn a_session_has_one_frame_subscriber_until_it_drops() {
        let root =
            std::env::temp_dir().join(format!("conn-preview-frames-{}", conn_support::uuid_v4()));
        std::fs::create_dir(&root).unwrap();
        let browser = Browser::launch(Launch {
            executable: std::path::absolute("tests/fake-chrome.py").unwrap(),
            args: vec![],
            directory: root.clone(),
        })
        .await
        .unwrap();
        let mut frames = browser.frames("page").unwrap();
        browser
            .send("Fixture.frame", json!({}), Some("page"))
            .await
            .unwrap();
        let frame = frames.recv().await.unwrap();
        assert_eq!(frame["params"]["data"], "Zml4dHVyZQ==");

        assert_eq!(
            browser.frames("page").unwrap_err().0,
            "The browser capture limit is reached."
        );
        let other = browser.frames("other").unwrap();

        drop(frames);
        let _again = browser.frames("page").unwrap();
        drop(other);
        browser.close().await;
        std::fs::remove_dir_all(root).unwrap();
    }
}
