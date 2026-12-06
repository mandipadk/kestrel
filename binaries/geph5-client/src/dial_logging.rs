use std::{fmt, io, time::Instant};

use async_trait::async_trait;
use sillad::{Pipe, dialer::Dialer};

/// Preserves the deepest dial stage that failed so branch-level logging can
/// report one concise failure instead of cascading duplicate lines per layer.
#[derive(Debug)]
struct StageError {
    stage: &'static str,
    source: io::Error,
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.source)
    }
}

impl std::error::Error for StageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

pub fn tagged_stage<D: Dialer>(stage: &'static str, inner: D) -> StageDialer<D> {
    StageDialer { stage, inner }
}

pub struct StageDialer<D: Dialer> {
    stage: &'static str,
    inner: D,
}

#[async_trait]
impl<D: Dialer> Dialer for StageDialer<D> {
    type P = D::P;

    async fn dial(&self) -> io::Result<Self::P> {
        self.inner.dial().await.map_err(|err| {
            if err
                .get_ref()
                .and_then(|e| e.downcast_ref::<StageError>())
                .is_some()
            {
                err
            } else {
                io::Error::new(
                    err.kind(),
                    StageError {
                        stage: self.stage,
                        source: err,
                    },
                )
            }
        })
    }
}

pub fn logged_branch<D: Dialer>(branch: String, inner: D) -> BranchLoggedDialer<D> {
    BranchLoggedDialer { branch, inner }
}

pub struct BranchLoggedDialer<D: Dialer> {
    branch: String,
    inner: D,
}

fn extract_stage_error(err: &io::Error) -> (&'static str, String) {
    if let Some(stage_err) = err.get_ref().and_then(|e| e.downcast_ref::<StageError>()) {
        return (stage_err.stage, stage_err.source.to_string());
    }
    if err.kind() == io::ErrorKind::TimedOut {
        return ("timeout", err.to_string());
    }
    ("dial", err.to_string())
}

#[async_trait]
impl<D: Dialer> Dialer for BranchLoggedDialer<D> {
    type P = D::P;

    async fn dial(&self) -> io::Result<Self::P> {
        let start = Instant::now();
        match self.inner.dial().await {
            Ok(pipe) => {
                tracing::debug!(
                    branch = %self.branch,
                    remote_addr = pipe.remote_addr(),
                    elapsed_ms = start.elapsed().as_millis(),
                    "dial branch won"
                );
                Ok(pipe)
            }
            Err(err) => {
                let (stage, msg) = extract_stage_error(&err);
                tracing::debug!(
                    branch = %self.branch,
                    stage,
                    elapsed_ms = start.elapsed().as_millis(),
                    err = %msg,
                    "dial branch failed"
                );
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        pin::Pin,
        sync::{Arc, Mutex},
        task::{Context, Poll},
    };

    use async_trait::async_trait;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tracing_subscriber::layer::SubscriberExt as _;

    use super::*;

    #[derive(Clone)]
    struct TestPipe {
        remote_addr: Option<&'static str>,
    }

    impl AsyncRead for TestPipe {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for TestPipe {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(0))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Pipe for TestPipe {
        fn protocol(&self) -> &str {
            "test"
        }

        fn remote_addr(&self) -> Option<&str> {
            self.remote_addr
        }
    }

    struct OkDialer {
        remote_addr: Option<&'static str>,
    }

    #[async_trait]
    impl Dialer for OkDialer {
        type P = TestPipe;

        async fn dial(&self) -> io::Result<Self::P> {
            Ok(TestPipe {
                remote_addr: self.remote_addr,
            })
        }
    }

    struct ErrDialer;

    #[async_trait]
    impl Dialer for ErrDialer {
        type P = TestPipe;

        async fn dial(&self) -> io::Result<Self::P> {
            Err(io::Error::other("boom"))
        }
    }

    #[derive(Clone, Default)]
    struct TestWriter {
        buf: Arc<Mutex<Vec<u8>>>,
    }

    impl io::Write for TestWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.buf.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn capture_logs<T>(f: impl FnOnce() -> T) -> (String, T) {
        let writer = TestWriter::default();
        let captured = writer.buf.clone();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .without_time()
                .with_ansi(false)
                .compact()
                .with_writer(move || writer.clone()),
        );

        let result = tracing::subscriber::with_default(subscriber, f);
        let logs = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        (logs, result)
    }

    #[test]
    fn branch_logged_dialer_logs_single_win() {
        let (logs, result) = capture_logs(|| {
            let dialer = logged_branch(
                "sosistab3/127.0.0.1:9000".into(),
                tagged_stage(
                    "sosistab3",
                    tagged_stage(
                        "tcp",
                        OkDialer {
                            remote_addr: Some("127.0.0.1:9000"),
                        },
                    ),
                ),
            );
            geph5_rt::block_on(async move { dialer.dial().await })
        });

        assert!(result.is_ok());
        assert_eq!(logs.matches("dial branch won").count(), 1);
        assert!(logs.contains("sosistab3/127.0.0.1:9000"));
    }

    #[test]
    fn nested_stage_failures_log_once_with_root_stage() {
        let (logs, result) = capture_logs(|| {
            let dialer = logged_branch(
                "sosistab3/127.0.0.1:9000".into(),
                tagged_stage("sosistab3", tagged_stage("tcp", ErrDialer)),
            );
            geph5_rt::block_on(async move { dialer.dial().await })
        });

        assert!(result.is_err());
        assert_eq!(logs.matches("dial branch failed").count(), 1);
        assert!(logs.contains("stage=\"tcp\"") || logs.contains("stage=tcp"));
        assert!(logs.contains("sosistab3/127.0.0.1:9000"));
        assert!(logs.contains("boom"));
    }
}
