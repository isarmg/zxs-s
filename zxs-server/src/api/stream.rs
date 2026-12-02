use std::{
    fs::File,
    future::poll_fn,
    io::{self, Read, Seek, SeekFrom},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use axum::body::{Body, Bytes, HttpBody};
use futures_core::Stream;
use tokio::sync::{
    OwnedSemaphorePermit,
    mpsc::{self, Receiver, Sender},
};

use super::{BUFFER, Result, invalid};

pub async fn feed(mut body: Body, sender: Sender<Vec<u8>>, size: u64) -> Result<()> {
    let mut buffer = Vec::new();
    let capacity = usize::try_from(size).unwrap_or(BUFFER).clamp(1, BUFFER);
    while let Some(frame) = tokio::select! {
        biased;
        () = sender.closed() => return Ok(()),
        frame = poll_fn(|context| Pin::new(&mut body).poll_frame(context)) => frame,
    } {
        let frame = frame.map_err(|error| invalid(format!("upload body: {error}")))?;
        let Ok(bytes) = frame.into_data() else {
            continue;
        };
        let mut bytes = bytes.as_ref();
        while !bytes.is_empty() {
            if buffer.capacity() == 0 {
                buffer.reserve_exact(capacity);
            }
            let count = bytes.len().min(BUFFER - buffer.len());
            let (chunk, remaining) = bytes.split_at(count);
            buffer.extend_from_slice(chunk);
            bytes = remaining;
            if buffer.len() == BUFFER && sender.send(std::mem::take(&mut buffer)).await.is_err() {
                return Ok(());
            }
        }
    }
    if !buffer.is_empty() {
        let _ = sender.send(buffer).await;
    }
    Ok(())
}

type Chunk = io::Result<Bytes>;

/// Streams chunks while sharing the transfer permit with the blocking reader thread:
/// dropping the body closes the channel so the reader exits, and the permit returns once both end.
struct Download {
    receiver: Receiver<Chunk>,
    _permit: Arc<OwnedSemaphorePermit>,
}

impl Stream for Download {
    type Item = Chunk;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(context)
    }
}

pub fn download(mut file: File, start: u64, remaining: u64, permit: OwnedSemaphorePermit) -> Body {
    let (sender, receiver) = mpsc::channel(1);
    let permit = Arc::new(permit);
    let download = Download {
        receiver,
        _permit: Arc::clone(&permit),
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let result = file
            .seek(SeekFrom::Start(start))
            .and_then(|_| send_file(file, remaining, &sender));
        if let Err(error) = result {
            let _ = sender.blocking_send(Err(error));
        }
    });
    Body::from_stream(download)
}

fn send_file(mut file: File, mut remaining: u64, sender: &Sender<Chunk>) -> io::Result<()> {
    // Three slots cover the active disk read, the single queued chunk and the chunk hyper is writing,
    // so the oldest buffer is normally unique again when its slot rotates back to the front.
    const RECENT_BUFFERS: usize = 3;
    let mut recent = [const { Bytes::new() }; RECENT_BUFFERS];
    while remaining > 0 {
        let size = usize::try_from(remaining).unwrap_or(BUFFER).min(BUFFER);
        // Hyper may still hold a slice. Only reclaim the original allocation when unique.
        let mut chunk = std::mem::take(&mut recent[0])
            .try_into_mut()
            .unwrap_or_default();
        chunk.resize(size, 0);
        file.read_exact(&mut chunk)?;
        remaining -= size as u64;
        let chunk = chunk.freeze();
        if remaining > 0 {
            recent[0] = chunk.clone();
            recent.rotate_left(1);
        }
        if sender.blocking_send(Ok(chunk)).is_err() {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs::File, future::Future, io::Write, time::Duration};

    use crate::domain::Error;

    use super::{BUFFER, Body, Chunk, Context, Pin, Poll, Result, Stream, feed, mpsc, poll_fn};

    struct UploadBody(Option<std::io::Error>);

    impl Stream for UploadBody {
        type Item = Chunk;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            match self.0.take() {
                Some(error) => Poll::Ready(Some(Err(error))),
                None => Poll::Pending,
            }
        }
    }

    #[tokio::test]
    async fn upload_stops_waiting_for_body_after_storage_receiver_closes() {
        let (sender, receiver) = mpsc::channel(1);
        let pump = feed(Body::from_stream(UploadBody(None)), sender, 1);
        tokio::pin!(pump);
        poll_fn(|context| {
            assert!(pump.as_mut().poll(context).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(receiver);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), pump).await,
            Ok(Ok(()))
        ));
    }

    #[tokio::test]
    async fn storage_failure_is_not_masked_by_a_later_body_error() -> Result<()> {
        let (sender, receiver) = mpsc::channel(1);
        let disconnected =
            || Body::from_stream(UploadBody(Some(std::io::Error::other("connection closed"))));
        assert!(matches!(
            feed(disconnected(), sender.clone(), 1).await,
            Err(Error::Invalid(_))
        ));
        drop(receiver);
        feed(disconnected(), sender, 1).await
    }

    #[tokio::test]
    async fn downloads_reuse_released_blocks_and_preserve_live_slices() -> Result<()> {
        let root = crate::test_support::TestDir::create()?;
        let path = root.0.join("payload");
        let mut output = File::create(&path)?;
        for marker in 1..=4 {
            output.write_all(&vec![marker; BUFFER])?;
        }
        output.write_all(&[5; 31])?;
        drop(output);
        let input = File::open(path)?;
        let size = input.metadata()?.len();
        let (sender, mut receiver) = mpsc::channel(1);
        let reader = tokio::task::spawn_blocking(move || super::send_file(input, size, &sender));
        let first = receiver.recv().await.ok_or(Error::Recovery)??.slice(1..10);
        let second = receiver.recv().await.ok_or(Error::Recovery)??;
        let released = second.as_ptr();
        drop(second);
        for marker in [3, 4] {
            let chunk = receiver.recv().await.ok_or(Error::Recovery)??;
            assert_eq!(chunk.len(), BUFFER);
            assert!(chunk.iter().all(|byte| *byte == marker));
        }
        let last = receiver.recv().await.ok_or(Error::Recovery)??;
        assert_eq!(last.as_ptr(), released);
        assert_eq!(&last[..], &[5; 31]);
        assert_eq!(&first[..], &[1; 9]);
        reader.await??;
        Ok(())
    }

    #[tokio::test]
    async fn small_upload_uses_a_small_buffer() -> Result<()> {
        const CONTENTS: [u8; 4096] = [7; 4096];
        let (sender, mut receiver) = mpsc::channel(1);
        feed(
            Body::from(CONTENTS.as_slice()),
            sender,
            CONTENTS.len() as u64,
        )
        .await?;
        let chunk = receiver.recv().await.ok_or(Error::Recovery)?;
        assert_eq!(chunk, CONTENTS);
        assert!(chunk.capacity() < BUFFER);
        Ok(())
    }
}
