//! An opt-in integration test of Caddy and the agent's wake socket.

use std::sync::{Arc, atomic::Ordering};

use orbit_caddy::{
    Applied, Caddy, Dial,
    live_test_support::{Live, answer, backend, dev, serves},
};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn the_first_caddy_visit_wakes_the_instance_and_reaches_the_app() {
    use crate::wake::server::{self, Backend, Flavor, Target, Waker};
    use futures::{FutureExt as _, future::BoxFuture};

    struct LocalWake {
        caddy: Arc<Caddy>,
        address: String,
        count: std::sync::atomic::AtomicUsize,
    }

    impl Backend for LocalWake {
        fn resolve(&self, host: &str) -> BoxFuture<'_, Option<Target>> {
            let target = (host == "dev.orbit").then_some(Target {
                instance_id: 7,
                flavor: Flavor::Dev,
            });
            async move { target }.boxed()
        }

        fn wake(
            &self,
            target: Target,
            _: Option<server::Visit>,
        ) -> BoxFuture<'static, Result<String, String>> {
            let id = target.instance_id;
            self.count.fetch_add(1, Ordering::Relaxed);
            let caddy = Arc::clone(&self.caddy);
            let address = self.address.clone();
            async move {
                assert_eq!(caddy.swap_upstream(id, None, None).await?, Applied::Patched);
                Ok(address)
            }
            .boxed()
        }
    }

    let live = Live::start().await;
    let app = backend("app").await;
    let caddy = Arc::new(Caddy::new(
        live.caddy.base().admin_socket,
        live.caddy.base(),
        live.path().join("agent/caddy.json"),
    ));
    caddy
        .reconcile(vec![dev(7, "dev.orbit", app)], &[])
        .await
        .unwrap();
    let socket = live.path().join("wake.sock");
    let listener = crate::wake::bind(socket.to_str().unwrap()).unwrap();
    let power = Arc::new(LocalWake {
        caddy: Arc::clone(&caddy),
        address: format!("127.0.0.1:{app}"),
        count: std::sync::atomic::AtomicUsize::new(0),
    });
    let wake = tokio::spawn(server::serve(
        listener,
        Arc::new(Waker::new(Arc::clone(&power))),
        server::AllowedPeers::current_uid(),
    ));
    assert_eq!(
        caddy
            .swap_upstream(7, Some(Dial::unix(socket.to_str().unwrap())), None)
            .await
            .unwrap(),
        Applied::Patched,
    );
    let response = answer(live.http, "dev.orbit", |_, _| {
        power.count.load(Ordering::Relaxed) == 1
    })
    .await;
    assert_eq!(response, (200, "app".into()));
    assert_eq!(power.count.load(Ordering::Relaxed), 1);
    serves(live.http, "dev.orbit", 200, "app").await;
    assert_eq!(power.count.load(Ordering::Relaxed), 1);
    wake.abort();
}
