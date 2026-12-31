//! Runs the real Gateway and looks at how it starts.

#![allow(clippy::disallowed_methods)]

use std::{
    net::TcpListener,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{
    process::Command,
    time::{Instant, sleep, timeout},
};

const PATIENCE: Duration = Duration::from_secs(20);

struct Addresses {
    public: String,
    internal: String,
}

fn free_addresses() -> Addresses {
    let [public, internal] = [(); 2].map(|()| TcpListener::bind("127.0.0.1:0").unwrap());
    Addresses {
        public: public.local_addr().unwrap().to_string(),
        internal: internal.local_addr().unwrap().to_string(),
    }
}

/// No Control Plane listens on that port, so the Gateway leaves the workers of a real one alone.
fn gateway(addresses: &Addresses, cluster_token: Option<&str>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_neargpu-gateway"));
    command
        .env("GATEWAY_PUBLIC_ADDR", &addresses.public)
        .env("GATEWAY_INTERNAL_ADDR", &addresses.internal)
        .env("CONTROL_PLANE_URL", "http://127.0.0.1:9")
        .env_remove("GATEWAY_CLUSTER_TOKEN")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(token) = cluster_token {
        command.env("GATEWAY_CLUSTER_TOKEN", token);
    }
    command
}

/// What the Gateway said when it stopped by itself, or `None` if it went on running.
async fn stopped(cluster_token: Option<&str>) -> Option<Output> {
    let mut command = gateway(&free_addresses(), cluster_token);
    let output = timeout(Duration::from_secs(5), command.output()).await;
    output.ok().map(Result::unwrap)
}

#[tokio::test]
async fn without_a_cluster_token_the_gateway_does_not_start() {
    for token in [None, Some(""), Some("  ")] {
        let output = stopped(token)
            .await
            .unwrap_or_else(|| panic!("the Gateway runs with the token {token:?}"));
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{token:?}: {said}");
        assert!(said.contains("GATEWAY_CLUSTER_TOKEN"), "{token:?}: {said}");
    }
}

#[tokio::test]
async fn both_listeners_ask_for_the_cluster_token() {
    let addresses = free_addresses();
    // A token read from a file can end in a line break, which no header can carry.
    let _gateway = gateway(&addresses, Some("cluster-token\n"))
        .spawn()
        .unwrap();
    let http = reqwest::Client::new();
    let deadline = Instant::now() + PATIENCE;
    let health = format!("http://{}/health", addresses.public);
    while http.get(&health).send().await.is_err() {
        assert!(Instant::now() < deadline, "the Gateway did not start");
        sleep(Duration::from_millis(50)).await;
    }

    for address in [&addresses.public, &addresses.internal] {
        let fleet = format!("http://{address}/internal/fleet");
        let status = async |token: Option<&str>| {
            let mut request = http.get(&fleet);
            if let Some(token) = token {
                request = request.header("x-cluster-token", token);
            }
            request.send().await.unwrap().status().as_u16()
        };
        assert_eq!(status(None).await, 401);
        assert_eq!(status(Some("")).await, 401);
        assert_eq!(status(Some("another-token")).await, 401);
        assert_eq!(status(Some("cluster-token")).await, 200);
    }
}
