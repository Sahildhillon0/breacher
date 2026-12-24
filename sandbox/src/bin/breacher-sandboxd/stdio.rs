//! The daemon's stdin and stdout, each on a thread of its own, started once.
//!
//! tokio's own run every read and write on its pool, which ends idle threads: a job that has taken
//! every process the sandbox may have would leave no thread to answer the client with, and the
//! client gives up on a daemon that doesn't answer.

use std::io::{ErrorKind, Read, Write};
use std::pin::Pin;
use std::task::{Context, Poll};

use futures::executor::block_on;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;

use crate::protocol::{FrameError, FromDaemon, Reply, ToDaemon, read_frame, write_frame};

/// A blocking stream for the frame functions, which are async: every call blocks its thread.
pub(crate) struct Blocking<T>(pub T);

impl<T: Read + Unpin> AsyncRead for Blocking<T> {
    fn poll_read(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        loop {
            match self.0.read(buf.initialize_unfilled()) {
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Poll::Ready(Err(err)),
            }
        }
    }
}

impl<T: Write + Unpin> AsyncWrite for Blocking<T> {
    fn poll_write(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        loop {
            match self.0.write(buf) {
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                done => return Poll::Ready(done),
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(self.0.flush())
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.poll_flush(cx)
    }
}

/// Reads frames from `stdin` until it ends. One thread reads them all, so a frame is never
/// half-read when the daemon's loop moves on.
pub(crate) fn read_frames(
    mut stdin: impl AsyncRead + Unpin + Send + 'static,
) -> std::io::Result<mpsc::Receiver<Result<ToDaemon, FrameError>>> {
    let (tx, inbox) = mpsc::channel(16);
    std::thread::Builder::new().name("stdin".into()).spawn(move || {
        loop {
            let frame = block_on(read_frame::<_, ToDaemon>(&mut stdin));
            let fatal = !matches!(frame, Ok(_) | Err(FrameError::Malformed(_)));
            if tx.blocking_send(frame).is_err() || fatal {
                break;
            }
        }
    })?;
    Ok(inbox)
}

/// Writes the frames sent to the returned channel. One thread writes them all, so replies and
/// events never interleave mid-frame. It stops on the first failed write, which closes the channel.
pub(crate) fn write_frames(
    mut stdout: impl AsyncWrite + Unpin + Send + 'static,
) -> std::io::Result<mpsc::UnboundedSender<FromDaemon>> {
    let (out, mut outgoing) = mpsc::unbounded_channel::<FromDaemon>();
    std::thread::Builder::new().name("stdout".into()).spawn(move || {
        while let Some(msg) = outgoing.blocking_recv() {
            if let Err(err) = block_on(write(&mut stdout, msg)) {
                eprintln!("breacher-sandboxd: cannot write: {}", kind_of(&err));
                break;
            }
        }
    })?;
    Ok(out)
}

/// Writes one frame. A reply too large to send is replaced by an error saying so (nothing was
/// written, so the stream is intact).
async fn write(stdout: &mut (impl AsyncWrite + Unpin), msg: FromDaemon) -> Result<(), FrameError> {
    match write_frame(stdout, &msg).await {
        Err(FrameError::TooLarge(n)) => match msg {
            FromDaemon::Reply { id, .. } => {
                let message = format!("the result ({n} bytes) is too large to send back");
                write_frame(stdout, &FromDaemon::Reply { id, reply: Reply::Error { message } }).await
            }
            _ => Ok(()),
        },
        other => other,
    }
}

pub(crate) fn kind_of(err: &FrameError) -> &'static str {
    match err {
        FrameError::Eof => "eof",
        FrameError::TooLarge(_) => "oversized frame",
        FrameError::Malformed(_) => "malformed frame",
        FrameError::Io(_) => "io error",
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use super::*;

    /// Both ways without tokio's pool: a runtime allowed no thread but its own still answers.
    #[test]
    fn frames_go_both_ways_on_threads_of_their_own() {
        let (theirs, ours) = UnixStream::pair().unwrap();
        let mut inbox = read_frames(Blocking(ours.try_clone().unwrap())).unwrap();
        let out = write_frames(Blocking(ours)).unwrap();
        let mut client = Blocking(theirs);
        for id in 0..3 {
            block_on(write_frame(&mut client, &ToDaemon::Cancel { id })).unwrap();
            assert_eq!(inbox.blocking_recv().unwrap().unwrap(), ToDaemon::Cancel { id });
            out.send(FromDaemon::Reply { id, reply: Reply::Done }).unwrap();
            let reply = block_on(read_frame::<_, FromDaemon>(&mut client)).unwrap();
            assert_eq!(reply, FromDaemon::Reply { id, reply: Reply::Done });
        }
        drop(client);
        assert!(matches!(inbox.blocking_recv(), Some(Err(_))), "the end of the input is reported");
        assert!(inbox.blocking_recv().is_none());
    }

    #[test]
    fn a_reply_too_large_to_send_is_an_error_instead() {
        let (theirs, ours) = UnixStream::pair().unwrap();
        let out = write_frames(Blocking(ours)).unwrap();
        let message = "x".repeat(crate::protocol::MAX_FRAME);
        out.send(FromDaemon::Reply { id: 1, reply: Reply::Error { message } }).unwrap();
        match block_on(read_frame::<_, FromDaemon>(&mut Blocking(theirs))).unwrap() {
            FromDaemon::Reply { id: 1, reply: Reply::Error { message } } => {
                assert!(message.contains("too large to send back"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }
}
