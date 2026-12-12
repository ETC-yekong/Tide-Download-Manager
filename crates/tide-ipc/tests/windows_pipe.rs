//! Windows-only regression test for the named-pipe listener.
//!
//! The daemon serves one pipe instance per client and its accept loop must be
//! able to accept any number of clients back-to-back. The old implementation
//! left a window between "previous instance connected" and "next instance
//! listening" where every instance is busy, so a client arriving in that
//! window failed with ERROR_PIPE_BUSY (231) even though the daemon was alive.
#![cfg(windows)]

use std::time::Duration;

use tide_ipc::Endpoint;

fn unique_pipe() -> String {
    format!(
        r"\\.\pipe\tide-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn accepts_many_clients_back_to_back() {
    let pipe = unique_pipe();
    let endpoint = Endpoint::from_path(pipe.clone().into());
    let listener = endpoint.bind().await.expect("bind");

    // Mirror the daemon's accept loop.
    let accept_task = tokio::spawn(async move {
        for i in 0..8u32 {
            listener.accept().await.expect("accept");
            eprintln!("accepted #{i}");
        }
    });

    // Give the first pipe instance time to reach ConnectNamedPipe.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Fire 8 clients back-to-back with no delay: the bug used to fail here.
    for i in 0..8u32 {
        let client = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&pipe)
            .unwrap_or_else(|e| panic!("client #{i} connect: {e}"));
        // Hold the handle long enough for the server to see the connection.
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(client);
    }

    accept_task.await.expect("accept task join");
}

#[tokio::test]
async fn client_between_two_served_clients_connects() {
    let pipe = unique_pipe();
    let endpoint = Endpoint::from_path(pipe.clone().into());
    let listener = endpoint.bind().await.expect("bind");

    let accept_task = tokio::spawn(async move {
        let _a = listener.accept().await.expect("accept a");
        let _b = listener.accept().await.expect("accept b");
        let _c = listener.accept().await.expect("accept c");
    });

    tokio::time::sleep(Duration::from_millis(200)).await;

    let c1 = tokio::net::windows::named_pipe::ClientOptions::new()
        .open(&pipe)
        .expect("first client connect");
    let c2 = tokio::net::windows::named_pipe::ClientOptions::new()
        .open(&pipe)
        .expect("second client connect");
    let c3 = tokio::net::windows::named_pipe::ClientOptions::new()
        .open(&pipe)
        .expect("third client connect");

    drop((c1, c2, c3));
    accept_task.await.expect("accept task join");
}