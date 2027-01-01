//! Lets the address of the Gateway lead to another server, and checks that this one gets nothing and that
//! the error names it.

use crate::{
    GatewayClient, failed_start,
    s3_sync::{OverflowFetchConfig, build_overflow_http_client, fetch_overflow_shard_bytes},
    tunnel::{LocalEngineSpawner, SpawnedLocalEngine, StandbyTunnelConfig, run_standby_daemon},
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use neargpu_protocol::{NodeRegistrationRequest, WorkerBootstrapPayload};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy, sink},
    net::TcpListener,
};

struct Server {
    url: String,
    requests: Arc<AtomicUsize>,
}

impl Server {
    /// Gives every request this answer, which is a status and can go on with headers.
    async fn answering(answer: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let answer = format!("HTTP/1.1 {answer}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let requests = Arc::<AtomicUsize>::default();
        let count = Arc::clone(&requests);
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let _ = client.read_u8().await;
                let _ = client.write_all(answer.as_bytes()).await;
                let _ = client.shutdown().await;
                // Closing while a part of the request is unread could take the answer away again
                let _ = copy(&mut client, &mut sink()).await;
            }
        });
        Self { url, requests }
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

struct NoEngine;

#[async_trait]
impl LocalEngineSpawner for NoEngine {
    async fn spawn_engine(&self, _: &WorkerBootstrapPayload) -> Result<SpawnedLocalEngine> {
        unreachable!("the Gateway has not asked for one")
    }
}

/// Makes each call of a worker to the Gateway, and returns the errors.
async fn errors_at(gateway: &str) -> [String; 4] {
    let cluster_token = Some("cluster-token".to_string());
    let registration = NodeRegistrationRequest {
        worker_id: "wrk-1".to_string(),
        provider_instance_id: "local-1".to_string(),
        deployment_id: "dep-1".to_string(),
        model_id: "model-1".to_string(),
        inference_base_url: "http://127.0.0.1:1".to_string(),
        join_token: "join-token".to_string(),
    };
    let client = GatewayClient::new(gateway, cluster_token.clone()).unwrap();
    let registered = client.register(&registration).await;
    let reported = client
        .report(&failed_start("join-token", &anyhow!("no engine")))
        .await;

    let shards = OverflowFetchConfig {
        gateway_control_url: Some(gateway.to_string()),
        cluster_token: cluster_token.clone(),
    };
    let http = build_overflow_http_client().unwrap();
    let shard = "model.gguf.part.00016";
    let shard = fetch_overflow_shard_bytes(&http, None, "weights", shard, Some(&shards)).await;

    let node = StandbyTunnelConfig {
        gateway_url: gateway.to_string(),
        cluster_token,
        node_id: "mac-1".to_string(),
        hostname: "mac-1.local".to_string(),
        vram_mb: 1024,
        peer_addr: None,
        rdma_device: None,
        connect_once: true,
    };
    let connected = run_standby_daemon(node, Arc::new(NoEngine)).await;

    [
        registered.unwrap_err(),
        reported.unwrap_err(),
        shard.unwrap_err(),
        connected.unwrap_err(),
    ]
    .map(|err| format!("{err:#}"))
}

#[tokio::test]
async fn no_call_to_the_gateway_goes_on_to_another_server() {
    let elsewhere = Server::answering("200 OK").await;
    let address = format!("{}/new?token=hidden", elsewhere.url);
    for status in [301, 302, 303, 307, 308] {
        let gateway = Server::answering(&format!("{status} Moved\r\nLocation: {address}")).await;
        for error in errors_at(&gateway.url).await {
            assert!(error.contains(&elsewhere.url), "{status}: {error}");
            assert!(!error.contains("hidden"), "{status}: {error}");
        }
        assert_eq!(gateway.requests(), 4, "{status}");
    }
    assert_eq!(elsewhere.requests(), 0);
}

#[tokio::test]
async fn a_redirect_that_leads_nowhere_is_no_success() {
    for answer in ["302 Found", "302 Found\r\nLocation: http://"] {
        let gateway = Server::answering(answer).await;
        for error in errors_at(&gateway.url).await {
            assert!(error.contains("302"), "{error}");
        }
    }
}
