//! A fake host for tests: serves queued JSON replies over local HTTP.
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;

pub(crate) struct ReceivedRequest {
    pub(crate) headers: String,
    pub(crate) payload: Value,
}

fn read_request(reader: &mut BufReader<TcpStream>) -> Option<ReceivedRequest> {
    let mut headers = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
        headers.push_str(&line);
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(ReceivedRequest {
        headers,
        payload: serde_json::from_slice(&body).unwrap(),
    })
}

/// Answers one request per connection, closing it after each reply.
pub(crate) fn host_fixture(
    responses: Vec<Value>,
) -> (String, mpsc::Receiver<ReceivedRequest>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    let server = std::thread::spawn(move || {
        for response in responses {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let request = read_request(&mut reader).unwrap();
            let _ = sender.send(request);
            let body = response.to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        }
    });
    (endpoint, receiver, server)
}

/// Answers every request with the next reply and keeps connections open, so
/// the number of connections it accepted shows whether a client reused one.
pub(crate) fn keep_alive_host(responses: Vec<Value>) -> (String, Arc<AtomicUsize>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = connections.clone();
    let server = std::thread::spawn(move || {
        let mut responses = responses.into_iter();
        let mut next = responses.next();
        while next.is_some() {
            let (mut stream, _) = listener.accept().unwrap();
            accepted.fetch_add(1, Ordering::SeqCst);
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            while let Some(response) = next.take() {
                if read_request(&mut reader).is_none() {
                    next = Some(response);
                    break;
                }
                let body = response.to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{}", body.len(), body).unwrap();
                next = responses.next();
            }
        }
    });
    (endpoint, connections, server)
}

/// Serves one kept-alive connection per entry of `script`, answering its
/// requests in turn. `None` reads the request and closes the connection
/// unanswered, as a host whose idle close meets an arriving request does.
pub(crate) fn closing_host(
    script: Vec<Vec<Option<Value>>>,
) -> (String, mpsc::Receiver<ReceivedRequest>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    let server = std::thread::spawn(move || {
        for replies in script {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            for reply in replies {
                let Some(request) = read_request(&mut reader) else {
                    break;
                };
                let _ = sender.send(request);
                let Some(reply) = reply else {
                    break;
                };
                let body = reply.to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{}", body.len(), body).unwrap();
            }
        }
    });
    (endpoint, receiver, server)
}

/// Reads one request, hands it to the test, and answers only once the test
/// releases it, so the test can act while a call is in flight.
pub(crate) fn gated_host(
    response: Value,
) -> (
    String,
    mpsc::Receiver<ReceivedRequest>,
    mpsc::Sender<()>,
    JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let request = read_request(&mut reader).unwrap();
        let _ = sender.send(request);
        let _ = released.recv_timeout(Duration::from_secs(5));
        let body = response.to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
    });
    (endpoint, receiver, release, server)
}
