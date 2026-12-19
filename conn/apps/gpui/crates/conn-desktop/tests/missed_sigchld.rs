//! The child reaper, and Vault requests, with every SIGCHLD lost.
//!
//! In the app, Chromium resets SIGCHLD to its default handling while CEF starts. Tokio then never
//! learns that a child exited, so `Child::wait()` and `Child::kill()` hang. This test runs with
//! `harness = false`: `main` blocks SIGCHLD before any thread starts, so every thread inherits the
//! block and no SIGCHLD is ever delivered. The process cases check that a request owning a child
//! returns at once however it ends, and that the child is still collected (no zombie left
//! behind). The Vault cases check that `VaultClient` still answers, times out and cancels there.

#[cfg(unix)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    unix::run()
}

#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
mod unix {
    use std::error::Error;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use conn_desktop::vault::VaultClient;
    use conn_desktop::vault::fake::{FakeReply, FakeVault};
    use conn_process::{self as child_reaper, OwnedChild};
    use nix::sys::signal::{SigSet, SigmaskHow, Signal, sigprocmask};
    use serde_json::json;
    use tokio::process::Command;

    type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

    pub(super) fn run() -> Result {
        let mut block = SigSet::empty();
        block.add(Signal::SIGCHLD);
        sigprocmask(SigmaskHow::SIG_BLOCK, Some(&block), None)?;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        runtime.block_on(async {
            premise_tokio_wait_hangs().await?;
            owned_child_is_collected_when_its_request_returns().await?;
            deadline_ends_a_silent_child_and_collects_it().await?;
            cancelled_request_collects_its_child().await?;
            wait_polled_reads_the_exit_status().await?;
            vault_reply_arrives_at_once().await?;
            vault_deadline_ends_a_silent_exchange().await?;
            vault_cancellation_releases_the_exchange().await?;
            println!("missed_sigchld: all cases passed");
            Ok(())
        })
    }

    /// Without SIGCHLD, Tokio's own wait never sees the exit. If this fails, the test does not
    /// simulate the bug and proves nothing.
    async fn premise_tokio_wait_hangs() -> Result {
        let mut child = Command::new("/bin/sleep").arg("0.2").spawn()?;
        let started = Instant::now();
        // When the timer fires, `timeout` polls `wait()` once more, which then finds the exit:
        // the app's "success at exactly the deadline". So check the time, not the result.
        let _ = tokio::time::timeout(Duration::from_millis(1500), child.wait()).await;
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(1400),
            "SIGCHLD is blocked, so tokio's wait() must not see the exit at 0.2 s (took {took:?})"
        );
        child_reaper::retire(child);
        Ok(())
    }

    /// A child that runs until it is killed, owned by one request.
    fn long_running_child() -> Result<(OwnedChild, u32)> {
        let mut child = OwnedChild::new(
            Command::new("/bin/sleep")
                .arg("60")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()?,
        );
        let pid = child.child().id().ok_or("the child has a pid")?;
        Ok((child, pid))
    }

    async fn owned_child_is_collected_when_its_request_returns() -> Result {
        let started = Instant::now();
        let pid = {
            let (_child, pid) = long_running_child()?;
            pid
        };
        let took = started.elapsed();
        assert!(
            took < Duration::from_secs(1),
            "dropping the child must not wait for its exit, took {took:?}"
        );
        assert_collected(pid).await
    }

    async fn deadline_ends_a_silent_child_and_collects_it() -> Result {
        let (mut child, pid) = long_running_child()?;
        let started = Instant::now();
        let outcome = tokio::time::timeout(Duration::from_millis(300), child.exit_status()).await;
        assert!(
            outcome.is_err(),
            "a child that never exits hits the deadline"
        );
        drop(child);
        let took = started.elapsed();
        assert!(
            took < Duration::from_secs(3),
            "the deadline must end the request, took {took:?}"
        );
        assert_collected(pid).await
    }

    async fn cancelled_request_collects_its_child() -> Result {
        let (pid_tx, pid_rx) = tokio::sync::oneshot::channel();
        // Dropping the future mid-request, as a closed page or a newer lookup does.
        let request = async move {
            let (mut child, pid) = long_running_child()?;
            let _ = pid_tx.send(pid);
            child.exit_status().await?;
            Result::Ok(())
        };
        let cancelled = tokio::time::timeout(Duration::from_millis(300), request).await;
        assert!(cancelled.is_err(), "the request is dropped mid-flight");
        assert_collected(pid_rx.await?).await
    }

    async fn wait_polled_reads_the_exit_status() -> Result {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 3"])
            .stdin(Stdio::null())
            .spawn()?;
        let status = tokio::time::timeout(
            Duration::from_secs(3),
            child_reaper::wait_polled(&mut child),
        )
        .await??;
        assert_eq!(status.code(), Some(3), "wait_polled returns the exit code");
        Ok(())
    }

    async fn vault_reply_arrives_at_once() -> Result {
        let fake = FakeVault::always(FakeReply::Json(json!({
            "status": "databases",
            "databases": [{"id": "item-1", "name": "Production", "driver": "postgresql",
                "host": "127.0.0.1", "port": 5432, "database": "app", "username": "readonly",
                "tls": "disabled"}],
        })));
        let client = VaultClient::with_transport(fake.clone());
        let started = Instant::now();
        let list = client.list_databases(false).await?;
        let took = started.elapsed();
        assert_eq!(list.len(), 1, "the reply carries one database");
        assert!(took < Duration::from_secs(3), "the reply took {took:?}");
        assert_eq!(fake.in_flight(), 0, "the exchange ended");
        Ok(())
    }

    async fn vault_deadline_ends_a_silent_exchange() -> Result {
        let fake = FakeVault::always(FakeReply::Hang);
        let client =
            VaultClient::with_transport(fake.clone()).with_timeout(Duration::from_millis(300));
        let started = Instant::now();
        let err = client
            .list_databases(false)
            .await
            .err()
            .ok_or("a Vault that never answers must fail")?;
        let took = started.elapsed();
        assert!(
            err.message.contains("in time"),
            "unexpected error: {}",
            err.message
        );
        assert!(took < Duration::from_secs(3), "the deadline took {took:?}");
        assert_eq!(fake.dropped(), 1, "the exchange was cancelled");
        Ok(())
    }

    async fn vault_cancellation_releases_the_exchange() -> Result {
        let fake = FakeVault::always(FakeReply::Hang);
        let client = VaultClient::with_transport(fake.clone());
        let cancelled =
            tokio::time::timeout(Duration::from_millis(300), client.list_databases(true)).await;
        assert!(cancelled.is_err(), "the request is dropped mid-flight");
        assert_eq!(fake.in_flight(), 0, "dropping the call ended the exchange");
        assert_eq!(fake.dropped(), 1, "the exchange never settled");
        Ok(())
    }

    /// Waits until `pid` is gone from the process table: killed and collected, not a zombie.
    async fn assert_collected(pid: u32) -> Result {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            let state = process_state(pid)?;
            if state.is_empty() {
                return Ok(());
            }
            if Instant::now() > until {
                return Err(format!("child {pid} was not collected (state {state})").into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// `ps` state of `pid` (`Z` for a zombie), or empty once the process is gone. `std`'s
    /// `output()` collects `ps` with a blocking `waitpid`, so it does not need SIGCHLD.
    fn process_state(pid: u32) -> Result<String> {
        let out = std::process::Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }
}
