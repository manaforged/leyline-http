use std::net::SocketAddr;
use std::time::{Duration, Instant};

use leyline::{Protocol, Session};

const HOST: &str = "api.venue.example";
const URL: &str = "https://api.venue.example/v1/orders";
const PAYLOAD: &str = r#"{"symbol":"BTCUSDT","side":"BUY","qty":"0.1"}"#;

fn sign_request(path: &str, body: &[u8]) -> String {
    format!("{}:{:x}", path, body.len())
}

fn main() -> leyline::Result<()> {
    let builder = Session::builder()
        .protocol(Protocol::Http2)
        .resolve(HOST, [SocketAddr::from(([198, 51, 100, 10], 443))])
        .tcp_nodelay(true)
        .tcp_quickack(true)
        .tcp_busy_poll(Duration::from_micros(50))
        .tcp_user_timeout(Duration::from_secs(5))
        .before_send(|req| {
            let body = req.body().as_bytes().unwrap_or_default();
            let sig = sign_request(req.uri().path(), body);
            let value = http::HeaderValue::from_str(&sig).map_err(leyline::Error::request)?;
            req.headers_mut().insert("x-request-sig", value);
            Ok(())
        });

    let results = builder.run_per_core(|session| async move {
        session.preconnect(URL).await?;
        let started = Instant::now();
        let resp = session
            .post(URL)
            .header("content-type", "application/json")
            .body(PAYLOAD)
            .await?;
        leyline::Result::Ok((resp.status(), started.elapsed()))
    })?;

    for (core, outcome) in results.into_iter().enumerate() {
        match outcome {
            Ok((status, elapsed)) => println!("core {core}: {status} in {elapsed:?}"),
            Err(err) => eprintln!("core {core}: {err}"),
        }
    }
    Ok(())
}
