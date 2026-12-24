//! Newline delimited JSON-RPC over a byte stream, with a bounded message size in both directions.

use std::time::Duration;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::mpsc;

use super::{
    ConnectedTransport, TransportFault, TransportIo, TransportTasks, INCOMING_CHANNEL_CAPACITY,
    OUTGOING_CHANNEL_CAPACITY,
};
use crate::mcp::jsonrpc::JsonRpcMessage;

/// A server that does not take one message within this time is treated as gone.
const WRITE_STALL_LIMIT: Duration = Duration::from_secs(30);

pub(crate) const FAULT_FRAME_TOO_LARGE: &str = "the server sent a message above the size limit";
pub(crate) const FAULT_WRITE_STALLED: &str = "the server stopped reading";

enum Frame {
    Line(Vec<u8>),
    TooLarge,
    End,
}

async fn read_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
    max_bytes: usize,
) -> std::io::Result<Frame> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if line.is_empty() {
                Frame::End
            } else {
                Frame::Line(line)
            });
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.unwrap_or(available.len());
        if line.len() + take > max_bytes {
            return Ok(Frame::TooLarge);
        }
        line.extend_from_slice(&available[..take]);
        let consumed = take + usize::from(newline.is_some());
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(Frame::Line(line));
        }
    }
}

/// Runs the writer and reader of one connection. `keep` is dropped when both have ended.
pub(crate) fn line_connection<R, W>(read: R, write: W, max_message_bytes: usize) -> ConnectedTransport
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (outgoing_tx, mut outgoing_rx) =
        mpsc::channel::<JsonRpcMessage>(OUTGOING_CHANNEL_CAPACITY);
    let (incoming_tx, incoming_rx) = mpsc::channel::<JsonRpcMessage>(INCOMING_CHANNEL_CAPACITY);
    let fault = TransportFault::default();

    let writer_fault = fault.clone();
    let writer = tokio::spawn(async move {
        let mut writer = BufWriter::new(write);
        while let Some(message) = outgoing_rx.recv().await {
            let Ok(mut line) = serde_json::to_vec(&message) else {
                continue;
            };
            line.push(b'\n');
            let written = tokio::time::timeout(WRITE_STALL_LIMIT, async {
                writer.write_all(&line).await?;
                writer.flush().await
            })
            .await;
            match written {
                Ok(Ok(())) => {}
                Ok(Err(_)) => break,
                Err(_) => {
                    let _ = writer_fault.set(FAULT_WRITE_STALLED);
                    break;
                }
            }
        }
    });

    let reader_fault = fault.clone();
    let reader = tokio::spawn(async move {
        let mut reader = BufReader::new(read);
        loop {
            let line = match read_frame(&mut reader, max_message_bytes).await {
                Ok(Frame::Line(line)) => line,
                Ok(Frame::TooLarge) => {
                    let _ = reader_fault.set(FAULT_FRAME_TOO_LARGE);
                    break;
                }
                Ok(Frame::End) | Err(_) => break,
            };
            // A line that is not a JSON-RPC message is not part of the protocol.
            let Ok(message) = serde_json::from_slice::<JsonRpcMessage>(&line) else {
                continue;
            };
            if incoming_tx.send(message).await.is_err() {
                break;
            }
        }
    });

    ConnectedTransport {
        io: TransportIo {
            outgoing: outgoing_tx,
            incoming: incoming_rx,
        },
        tasks: TransportTasks::new(vec![writer, reader]).with_fault(fault),
    }
}
