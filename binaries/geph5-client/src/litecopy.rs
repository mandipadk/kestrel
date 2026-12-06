use std::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

const HALF_CLOSE_IDLE_GRACE: Duration = Duration::from_secs(30);

/// Copy one direction of a duplex stream until EOF, then propagate the EOF by
/// shutting down the writer (half-close).
async fn litecopy_until_eof<R, W>(
    mut reader: R,
    mut writer: W,
    bytes: &AtomicU64,
) -> std::io::Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut n = 0;
    loop {
        // `None` signals EOF in async-io-bufpool 0.2.
        match geph5_rt::pooled_read(&mut reader, 8192).await? {
            Some(val) => {
                writer.write_all(&val).await?;
                n += val.len() as u64;
                bytes.store(n, Ordering::Relaxed);
            }
            None => {
                // Forward the half-close so the peer learns this direction
                // ended; ignore the error if it is already gone.
                let _ = writer.shutdown().await;
                return Ok(n);
            }
        }
    }
}

async fn drain_with_idle_grace<F>(
    mut fut: Pin<&mut F>,
    bytes: &AtomicU64,
    idle_grace: Duration,
) -> std::io::Result<()>
where
    F: Future<Output = std::io::Result<u64>>,
{
    loop {
        let before = bytes.load(Ordering::Relaxed);
        match tokio::time::timeout(idle_grace, &mut fut).await {
            Ok(res) => {
                res?;
                return Ok(());
            }
            Err(_) => {
                if bytes.load(Ordering::Relaxed) == before {
                    // Remaining direction made no progress during the grace window.
                    return Ok(());
                }
            }
        }
    }
}

/// Copies both directions of two duplex streams, propagating half-close (EOF ->
/// `shutdown`). Once either direction reaches EOF, the remaining direction is
/// allowed to keep transferring as long as it makes forward progress, but stops
/// after `HALF_CLOSE_IDLE_GRACE` of inactivity so a peer that ignores FIN cannot
/// pin the tunnel (and its session) open forever.
pub async fn litecopy_bidirectional<A, B>(a: A, b: B) -> std::io::Result<()>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (ra, wa) = tokio::io::split(a);
    let (rb, wb) = tokio::io::split(b);
    litecopy_bidirectional_halves_with_grace(ra, wa, rb, wb, HALF_CLOSE_IDLE_GRACE).await
}

/// Same as [`litecopy_bidirectional`], for callers that already split one or
/// both streams into read/write halves.
pub async fn litecopy_bidirectional_halves<RA, WA, RB, WB>(
    ra: RA,
    wa: WA,
    rb: RB,
    wb: WB,
) -> std::io::Result<()>
where
    RA: AsyncRead + Unpin,
    WA: AsyncWrite + Unpin,
    RB: AsyncRead + Unpin,
    WB: AsyncWrite + Unpin,
{
    litecopy_bidirectional_halves_with_grace(ra, wa, rb, wb, HALF_CLOSE_IDLE_GRACE).await
}

async fn litecopy_bidirectional_halves_with_grace<RA, WA, RB, WB>(
    ra: RA,
    wa: WA,
    rb: RB,
    wb: WB,
    half_close_idle_grace: Duration,
) -> std::io::Result<()>
where
    RA: AsyncRead + Unpin,
    WA: AsyncWrite + Unpin,
    RB: AsyncRead + Unpin,
    WB: AsyncWrite + Unpin,
{
    let a_to_b_bytes = AtomicU64::new(0);
    let b_to_a_bytes = AtomicU64::new(0);
    let a_to_b = litecopy_until_eof(ra, wb, &a_to_b_bytes);
    let b_to_a = litecopy_until_eof(rb, wa, &b_to_a_bytes);
    tokio::pin!(a_to_b);
    tokio::pin!(b_to_a);

    tokio::select! {
        res = &mut a_to_b => {
            res?;
            drain_with_idle_grace(b_to_a, &b_to_a_bytes, half_close_idle_grace).await
        }
        res = &mut b_to_a => {
            res?;
            drain_with_idle_grace(a_to_b, &a_to_b_bytes, half_close_idle_grace).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn half_close_times_out_when_remaining_peer_stays_idle() {
        let (mut local_peer, local_side) = tokio::io::duplex(1024);
        let (mut remote_peer, remote_side) = tokio::io::duplex(1024);

        let (ra, wa) = tokio::io::split(local_side);
        let (rb, wb) = tokio::io::split(remote_side);
        let copy = tokio::spawn(litecopy_bidirectional_halves_with_grace(
            ra,
            wa,
            rb,
            wb,
            Duration::from_millis(50),
        ));

        // Remote closes cleanly; local_peer receives FIN (EOF) but never closes its write half.
        remote_peer.shutdown().await.unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(local_peer.read(&mut buf).await.unwrap(), 0);

        tokio::time::timeout(Duration::from_secs(1), copy)
            .await
            .expect("copy should finish after idle grace")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn half_close_allows_active_response_past_grace_window() {
        let (mut local_peer, local_side) = tokio::io::duplex(1024);
        let (mut remote_peer, remote_side) = tokio::io::duplex(1024);

        let (ra, wa) = tokio::io::split(local_side);
        let (rb, wb) = tokio::io::split(remote_side);
        let copy = tokio::spawn(litecopy_bidirectional_halves_with_grace(
            ra,
            wa,
            rb,
            wb,
            Duration::from_millis(60),
        ));

        // Local sends request then half-closes.
        local_peer.write_all(b"req").await.unwrap();
        local_peer.shutdown().await.unwrap();

        let mut req = [0u8; 3];
        remote_peer.read_exact(&mut req).await.unwrap();
        assert_eq!(&req, b"req");

        // Remote streams 4 chunks spaced 30ms apart (120ms total > 60ms grace).
        let writer = tokio::spawn(async move {
            for _ in 0..4 {
                tokio::time::sleep(Duration::from_millis(30)).await;
                remote_peer.write_all(b"chunk").await.unwrap();
            }
            remote_peer.shutdown().await.unwrap();
        });

        let mut resp = Vec::new();
        local_peer.read_to_end(&mut resp).await.unwrap();
        assert_eq!(resp, b"chunkchunkchunkchunk");

        writer.await.unwrap();
        copy.await.unwrap().unwrap();
    }
}
