use std::io;

use bytes::BytesMut;
use ironrdp_pdu::{Action, find_size};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadHalf, WriteHalf};

use crate::error::{Error, Result};

/// Async TPKT (X.224) and Fast-Path PDU framer over an async byte stream.
pub(crate) struct FramedStream<S> {
    stream: S,
    read_buf: BytesMut,
}

impl<S> FramedStream<S> {
    pub(crate) fn new(stream: S) -> Self {
        Self {
            stream,
            read_buf: BytesMut::with_capacity(8192),
        }
    }

    pub(crate) fn into_inner_no_leftover(self) -> Result<S> {
        if !self.read_buf.is_empty() {
            return Err(Error::protocol(format!(
                "unexpected {} leftover bytes before TLS upgrade",
                self.read_buf.len()
            )));
        }
        Ok(self.stream)
    }
}

impl<S> FramedStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    pub(crate) async fn read_pdu(&mut self) -> Result<(Action, BytesMut)> {
        read_pdu_from(&mut self.stream, &mut self.read_buf).await
    }

    pub(crate) async fn write_all(&mut self, data: &[u8]) -> Result<()> {
        self.stream.write_all(data).await?;
        self.stream.flush().await?;
        Ok(())
    }

    pub(crate) async fn shutdown(&mut self) -> Result<()> {
        self.stream.shutdown().await?;
        Ok(())
    }

    /// After sending the disconnect reason, allow the peer to close its end.
    /// Dropping TCP with unread input (e.g. Enter key-up) can trigger a reset.
    pub(crate) async fn shutdown_and_drain(mut self) -> Result<()> {
        self.shutdown().await?;
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            tokio::io::copy(&mut self.stream, &mut tokio::io::sink()),
        )
        .await;
        Ok(())
    }

    pub(crate) fn into_split(self) -> (FramedReader<S>, FramedWriter<S>) {
        let (read, write) = tokio::io::split(self.stream);
        (
            FramedReader {
                read,
                buf: self.read_buf,
            },
            FramedWriter { write },
        )
    }

    pub(crate) fn from_split(reader: FramedReader<S>, writer: FramedWriter<S>) -> Self {
        Self {
            stream: reader.read.unsplit(writer.write),
            read_buf: reader.buf,
        }
    }
}

pub(crate) struct FramedReader<S> {
    read: ReadHalf<S>,
    buf: BytesMut,
}

impl<S> FramedReader<S>
where
    S: AsyncRead + Unpin,
{
    pub(crate) async fn read_pdu(&mut self) -> Result<(Action, BytesMut)> {
        read_pdu_from(&mut self.read, &mut self.buf).await
    }
}

pub(crate) struct FramedWriter<S> {
    write: WriteHalf<S>,
}

impl<S> FramedWriter<S>
where
    S: AsyncWrite + Unpin,
{
    pub(crate) async fn write_all(&mut self, data: &[u8]) -> Result<()> {
        self.write.write_all(data).await?;
        self.write.flush().await?;
        Ok(())
    }
}

async fn read_pdu_from<R>(reader: &mut R, buf: &mut BytesMut) -> Result<(Action, BytesMut)>
where
    R: AsyncRead + Unpin,
{
    loop {
        if let Some(info) = find_size(buf)? {
            if buf.len() >= info.length {
                return Ok((info.action, buf.split_to(info.length)));
            }
            buf.reserve(info.length - buf.len());
        } else {
            buf.reserve(4096);
        }

        let n = reader.read_buf(buf).await?;
        if n == 0 {
            return Err(Error::Io(io::Error::from(io::ErrorKind::UnexpectedEof)));
        }
    }
}
