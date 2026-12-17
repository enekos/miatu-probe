//! The HTTP sink against a fake server: request shape, retry on 429 with
//! `Retry-After`, drop on 401.

#![allow(clippy::unwrap_used, reason = "test helpers fail by panicking")]

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use miatu_probe::Config;
use support::{pprof, workload};

/// The sampler is process-wide: one test at a time.
static ONE_PROBE: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone)]
struct Request {
    at: Instant,
    line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Answers the n-th request with `script[n]`, then with 200.
fn serve(script: Vec<&'static str>) -> (String, Arc<Mutex<Vec<Request>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut headers = Vec::new();
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                let (name, value) = header.split_once(':').unwrap();
                headers.push((name.trim().to_owned(), value.trim().to_owned()));
            }
            let length = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map(|(_, value)| value.parse::<usize>().unwrap())
                .expect("the probe sends Content-Length");
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();

            let mut seen = seen.lock().unwrap();
            let answer = script.get(seen.len()).copied().unwrap_or(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 36\r\nConnection: close\r\n\r\n{\"samples\": 1,\"stacks\":1,\"frames\":1}",
            );
            seen.push(Request {
                at: Instant::now(),
                line: line.trim_end().to_owned(),
                headers,
                body,
            });
            drop(seen);
            stream.write_all(answer.as_bytes()).unwrap();
        }
    });
    (origin, requests)
}

#[test]
fn posts_per_the_wire_contract_retries_429_and_drops_401() {
    let _guard = ONE_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    let (origin, requests) = serve(vec![
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 17\r\nConnection: close\r\n\r\n{\"error\":\"nope\"}\n",
    ]);

    let config = Config::new()
        .url(format!("{origin}/"))
        .key("ingest key/1")
        .project("p 1")
        .service("svc&co")
        .version("1.2.3")
        .environment("test")
        .revision("abc123")
        .repository("https://github.com/enekos/miatu-probe")
        .hz(499)
        .period(Duration::from_millis(300))
        .quiet(true);
    let probe = miatu_probe::start(config).unwrap();
    if support::skipped_under_emulation(&probe) {
        return;
    }
    assert_eq!(probe.disabled_reason(), None);
    workload::burn_for(1, Duration::from_millis(2500));
    let stats = probe.stop();

    let requests = requests.lock().unwrap().clone();
    println!("requests={} stats={stats:?}", requests.len());
    assert!(requests.len() >= 4, "{} requests", requests.len());

    let expected_line = format!(
        "POST /api/projects/p%201/profiles?service=svc%26co&runtime=rust&version=1.2.3&env=test\
         &revision=abc123&repository=https%3A%2F%2Fgithub.com%2Fenekos%2Fmiatu-probe\
         &probe=miatu-probe-rust%2F{} HTTP/1.1",
        env!("CARGO_PKG_VERSION")
    );
    for request in &requests {
        assert_eq!(request.line, expected_line);
        assert_eq!(request.header("authorization"), Some("Bearer ingest key/1"));
        assert_eq!(
            request.header("content-type"),
            Some("application/octet-stream")
        );
        assert_eq!(request.header("content-encoding"), None);
        assert_eq!(&request.body[..2], [0x1f, 0x8b], "gzip magic");
        let profile = pprof::decode_gzipped(&request.body);
        assert_eq!(
            profile.sample_types.last().unwrap(),
            &("cpu".to_owned(), "nanoseconds".to_owned())
        );
        assert!(profile.total() > 0);
        assert!(pprof::gunzip(&request.body).len() <= 16 * 1024 * 1024);
    }

    // 429 with Retry-After: 1 -> the same batch again, no sooner than a second later.
    assert_eq!(requests[0].body, requests[1].body);
    let waited = requests[1].at.duration_since(requests[0].at);
    assert!(
        waited >= Duration::from_millis(990),
        "retried after {waited:?}"
    );
    assert!(waited < Duration::from_secs(3), "retried after {waited:?}");

    // 401 -> dropped: that batch is never offered again, and later windows still go out.
    assert_ne!(requests[2].body, requests[1].body);
    for later in &requests[3..] {
        assert_ne!(later.body, requests[2].body);
    }
    let mut bodies: Vec<&Vec<u8>> = requests[1..].iter().map(|r| &r.body).collect();
    bodies.sort();
    bodies.dedup();
    assert_eq!(
        bodies.len(),
        requests.len() - 1,
        "only the 429 batch was sent twice"
    );

    assert_eq!(stats.uploads_ok, requests.len() as u64 - 2);
    assert_eq!(stats.uploads_failed, 2);
    assert_eq!(stats.batches_dropped, 1);
}

#[test]
fn an_unreachable_server_costs_bounded_time_at_stop() {
    let _guard = ONE_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    // Bind and drop: nothing listens on this port any more.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let config = Config::new()
        .url(format!("http://127.0.0.1:{port}"))
        .key("k")
        .hz(499)
        .period(Duration::from_millis(200))
        .flush_timeout(Duration::from_secs(1))
        .quiet(true);
    let probe = miatu_probe::start(config).unwrap();
    if support::skipped_under_emulation(&probe) {
        return;
    }
    assert_eq!(probe.disabled_reason(), None);
    workload::burn_for(1, Duration::from_millis(700));
    let stopping = Instant::now();
    let stats = probe.stop();
    assert!(
        stopping.elapsed() < Duration::from_secs(3),
        "{:?}",
        stopping.elapsed()
    );
    assert_eq!(stats.uploads_ok, 0);
    assert!(stats.uploads_failed >= 1, "{stats:?}");
    assert!(stats.batches_dropped >= 2, "{stats:?}");
}
