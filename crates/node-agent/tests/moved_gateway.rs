//! Runs the real worker with an address of the Gateway that leads to another server, and reads its log.

use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
    time::timeout,
};

#[tokio::test]
async fn a_standby_node_writes_down_where_its_address_leads() {
    let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", gateway.local_addr().unwrap());
    let mut worker = Command::new(env!("CARGO_BIN_EXE_neargpu-node-agent"))
        .args(["standby", "--node-id", "node-1", "--gateway-url", &address])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut log = BufReader::new(worker.stdout.take().unwrap()).lines();

    let line = async {
        let (connection, _) = gateway.accept().await.unwrap();
        let mut connection = BufReader::new(connection);
        let mut request = String::new();
        while !request.ends_with("\r\n\r\n") {
            assert_ne!(connection.read_line(&mut request).await.unwrap(), 0);
        }
        let new = "https://gateway.example/new?token=hidden";
        let answer = format!("HTTP/1.1 308 Moved\r\nLocation: {new}\r\nContent-Length: 0\r\n\r\n");
        connection.write_all(answer.as_bytes()).await.unwrap();
        loop {
            let line = log.next_line().await.unwrap().expect("no worker");
            if line.contains("reconnecting") {
                break line;
            }
        }
    };
    let line = timeout(Duration::from_secs(20), line).await.unwrap();
    assert!(line.contains("https://gateway.example, "), "{line}");
    assert!(!line.contains("hidden"), "{line}");
}
