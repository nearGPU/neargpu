//! A local stand-in for a provider's API, for the tests of the drivers.

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};

pub(crate) struct ApiStandIn {
    pub(crate) url: String,
    requests: mpsc::UnboundedReceiver<String>,
}

impl ApiStandIn {
    /// Answers every request with `status`, such as `404 Not Found`, and `body`.
    pub(crate) async fn answering(status: &str, body: &str) -> Self {
        Self::start(Some(format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )))
        .await
    }

    /// Takes every request and never answers.
    pub(crate) async fn silent() -> Self {
        Self::start(None).await
    }

    async fn start(answer: Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (arrived, requests) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut unanswered = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                let Some(request) = read_request(&mut stream).await else {
                    continue;
                };
                match &answer {
                    Some(answer) => {
                        let _ = stream.write_all(answer.as_bytes()).await;
                    }
                    None => unanswered.push(stream),
                }
                let _ = arrived.send(request);
            }
        });
        Self { url, requests }
    }

    /// The next request, with its head and its body.
    pub(crate) async fn next_request(&mut self) -> String {
        self.requests.recv().await.expect("the stand-in has ended")
    }
}

/// Reads one request to its end. Returns nothing if the connection closes before that.
async fn read_request(stream: &mut TcpStream) -> Option<String> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(head_end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..head_end]).to_ascii_lowercase();
            let body_length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map_or(0, |length| length.trim().parse::<usize>().unwrap());
            if data.len() >= head_end + 4 + body_length {
                return Some(String::from_utf8_lossy(&data).into_owned());
            }
        }
        match stream.read(&mut chunk).await {
            Ok(n) if n > 0 => data.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    }
}
