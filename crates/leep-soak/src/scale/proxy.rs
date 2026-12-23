//! A TCP forwarder that delays every chunk by a fixed time in each
//! direction, preserving order, so a request/response round trip costs
//! twice the delay more than on plain localhost. Bandwidth is not limited.
//! Counts bytes each way, for how much a retried checkout downloads again.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    listen: SocketAddr,
    #[arg(long)]
    upstream: SocketAddr,
    /// Delay added to each chunk, each way, in milliseconds.
    #[arg(long, default_value_t = 25)]
    delay_ms: u64,
    /// Rewritten every 200 ms with `{"up":N,"down":N,"connections":N}`.
    #[arg(long)]
    stats: Option<PathBuf>,
}

#[derive(Default)]
struct Stats {
    up: AtomicU64,
    down: AtomicU64,
    connections: AtomicU64,
}

pub fn run(a: Args) -> Result<()> {
    // A test tool: it never listens on, or forwards to, another machine.
    if !a.listen.ip().is_loopback() || !a.upstream.ip().is_loopback() {
        anyhow::bail!("--listen and --upstream must be loopback addresses");
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(a))
}

async fn serve(a: Args) -> Result<()> {
    let listener = TcpListener::bind(a.listen).await?;
    let stats = Arc::new(Stats::default());
    if let Some(path) = a.stats.clone() {
        let stats = stats.clone();
        tokio::spawn(async move {
            loop {
                let line = format!(
                    "{{\"up\":{},\"down\":{},\"connections\":{}}}\n",
                    stats.up.load(Ordering::Relaxed),
                    stats.down.load(Ordering::Relaxed),
                    stats.connections.load(Ordering::Relaxed)
                );
                let tmp = path.with_extension("tmp");
                if tokio::fs::write(&tmp, line).await.is_ok() {
                    let _ = tokio::fs::rename(&tmp, &path).await;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
    }
    let delay = Duration::from_millis(a.delay_ms);
    loop {
        let (client, _) = listener.accept().await?;
        let upstream = a.upstream;
        let stats = stats.clone();
        stats.connections.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(async move {
            let Ok(server) = TcpStream::connect(upstream).await else {
                return;
            };
            let _ = client.set_nodelay(true);
            let _ = server.set_nodelay(true);
            let (cr, cw) = client.into_split();
            let (sr, sw) = server.into_split();
            let s2 = stats.clone();
            let up = tokio::spawn(pipe(cr, sw, delay, move |n| {
                s2.up.fetch_add(n, Ordering::Relaxed);
            }));
            pipe(sr, cw, delay, move |n| {
                stats.down.fetch_add(n, Ordering::Relaxed);
            })
            .await;
            up.abort();
        });
    }
}

async fn pipe<R, W>(mut r: R, mut w: W, delay: Duration, count: impl Fn(u64) + Send + 'static)
where
    R: AsyncReadExt + Unpin + Send + 'static,
    W: AsyncWriteExt + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let writer = tokio::spawn(async move {
        while let Some((due, chunk)) = rx.recv().await {
            tokio::time::sleep_until(due).await;
            if w.write_all(&chunk).await.is_err() {
                return;
            }
        }
        let _ = w.shutdown().await;
    });
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                count(n as u64);
                if tx
                    .send((Instant::now() + delay, buf[..n].to_vec()))
                    .is_err()
                {
                    break;
                }
            }
        }
    }
    drop(tx);
    let _ = writer.await;
}
