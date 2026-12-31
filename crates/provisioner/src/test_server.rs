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
        Self::answering_in_turn(&[(status, body)]).await
    }

    /// Gives one answer after the other, and the last one to all further requests.
    pub(crate) async fn answering_in_turn(answers: &[(&str, &str)]) -> Self {
        let answer = |(status, body): &(&str, &str)| {
            format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        Self::start(answers.iter().map(answer).collect(), false).await
    }

    /// Answers every request with `status` and with the beginning of a message. Then it either goes on
    /// for ever, or hangs up.
    pub(crate) async fn without_an_end(status: &str, goes_on: bool) -> Self {
        let beginning = "{\"detail\":\"no capacity";
        let answer =
            format!("HTTP/1.1 {status}\r\nContent-Length: 1000000000000\r\n\r\n{beginning}");
        Self::start(vec![answer], goes_on).await
    }

    /// Takes every request and never answers.
    pub(crate) async fn silent() -> Self {
        Self::start(Vec::new(), false).await
    }

    async fn start(answers: Vec<String>, goes_on: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (arrived, requests) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut unanswered = Vec::new();
            let mut count = 0;
            while let Ok((mut stream, _)) = listener.accept().await {
                let Some(request) = read_request(&mut stream).await else {
                    continue;
                };
                match answers.get(count).or(answers.last()) {
                    Some(answer) => {
                        let _ = stream.write_all(answer.as_bytes()).await;
                        if goes_on {
                            let more = " and so on".repeat(1000);
                            tokio::spawn(async move {
                                while stream.write_all(more.as_bytes()).await.is_ok() {}
                            });
                        }
                    }
                    None => unanswered.push(stream),
                }
                count += 1;
                let _ = arrived.send(request);
            }
        });
        Self { url, requests }
    }

    /// The next request, with its head and its body.
    pub(crate) async fn next_request(&mut self) -> String {
        self.requests.recv().await.expect("the stand-in has ended")
    }

    /// The requests that have arrived and that `next_request` has not returned.
    pub(crate) fn other_requests(&mut self) -> usize {
        std::iter::from_fn(|| self.requests.try_recv().ok()).count()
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
