//! A parameterized async test is a test item: its literals pass.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_a_fixture() {
    assert_eq!("/etc/orbit/tokio", "/etc/orbit/tokio", "a test fixture");
}
