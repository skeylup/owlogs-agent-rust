//! A tiny local HTTP server that plays the Owlogs ingest API, shared by the
//! client's integration tests.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::io::Read;
use std::sync::{Arc, Mutex};

use flate2::read::GzDecoder;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub type Reply = (u16, &'static str, &'static str);

#[derive(Clone, Default)]
pub struct FakeOwlogs {
    pub batches: Arc<Mutex<Vec<Vec<Value>>>>,
    pub replies: Arc<Mutex<VecDeque<Reply>>>,
    /// The `x-owlogs-batch-id` of every request, accepted or not.
    pub batch_ids: Arc<Mutex<Vec<String>>>,
}

impl FakeOwlogs {
    pub async fn start(replies: Vec<Reply>) -> (Self, String) {
        let fake = Self {
            replies: Arc::new(Mutex::new(replies.into())),
            ..Self::default()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = fake.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(server.clone().serve(stream));
            }
        });
        (fake, url)
    }

    async fn serve(self, mut stream: TcpStream) {
        let mut pending = Vec::new();
        loop {
            let header_end = loop {
                if let Some(at) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at + 4;
                }
                let mut chunk = [0u8; 8192];
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return,
                    Ok(read) => pending.extend_from_slice(&chunk[..read]),
                }
            };
            let headers = String::from_utf8_lossy(&pending[..header_end]).to_lowercase();
            let length: usize = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(0);
            while pending.len() < header_end + length {
                let mut chunk = [0u8; 8192];
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return,
                    Ok(read) => pending.extend_from_slice(&chunk[..read]),
                }
            }
            let body: Vec<u8> = pending
                .drain(..header_end + length)
                .skip(header_end)
                .collect();
            let mut json = String::new();
            GzDecoder::new(body.as_slice())
                .read_to_string(&mut json)
                .unwrap();
            let logs: Vec<Value> = serde_json::from_str::<Value>(&json).unwrap()["logs"]
                .as_array()
                .unwrap()
                .clone();
            let count = logs.len();
            let batch_id = headers
                .lines()
                .find_map(|line| line.strip_prefix("x-owlogs-batch-id:"))
                .map(|value| value.trim().to_owned())
                .unwrap_or_default();
            self.batch_ids.lock().unwrap().push(batch_id);

            let reply = self.replies.lock().unwrap().pop_front();
            let (status, extra, body) = match reply {
                Some(reply) => (reply.0, reply.1.to_owned(), reply.2.to_owned()),
                None => {
                    self.batches.lock().unwrap().push(logs);
                    (
                        202,
                        String::new(),
                        format!(r#"{{"accepted":{count},"buffered":0,"rejected":[]}}"#),
                    )
                }
            };
            let response = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{extra}\r\n{body}",
                body.len()
            );
            if stream.write_all(response.as_bytes()).await.is_err() {
                return;
            }
        }
    }

    pub fn rows(&self) -> Vec<Value> {
        self.batches
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .cloned()
            .collect()
    }
}
