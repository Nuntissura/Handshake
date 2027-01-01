use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

const MAX_HEADER_BYTES: u64 = 32 * 1024;

/// What one message is on the streams of the program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    /// `Content-Length: <bytes>`, an empty line and the body: language servers and debug adapters.
    ContentLength,
    /// One line of text each, without its line end.
    Lines,
}

impl Framing {
    pub(crate) fn frame(self, message: Vec<u8>) -> Vec<u8> {
        match self {
            Self::ContentLength => {
                let mut frame = format!("Content-Length: {}\r\n\r\n", message.len()).into_bytes();
                frame.extend(message);
                frame
            }
            Self::Lines => {
                let mut frame = message;
                frame.push(b'\n');
                frame
            }
        }
    }

    /// The next message, or `None` at the end of the stream.
    pub(crate) async fn read(
        self,
        stream: &mut (impl AsyncBufRead + Unpin),
        max_bytes: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        match self {
            Self::Lines => read_line(stream, max_bytes as u64).await,
            Self::ContentLength => {
                let Some(length) = read_header(stream).await? else {
                    return Ok(None);
                };
                if length > max_bytes as u64 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "a message is too large"));
                }
                // Grows with what really arrives, not with what the header promises.
                let mut body = Vec::new();
                let read = stream.take(length).read_to_end(&mut body).await?;
                if (read as u64) < length {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                Ok(Some(body))
            }
        }
    }
}

/// The length in the next header. Lines that are no header are skipped: some programs print text between frames.
async fn read_header(stream: &mut (impl AsyncBufRead + Unpin)) -> io::Result<Option<u64>> {
    let mut length = None;
    while let Some(line) = read_line(stream, MAX_HEADER_BYTES).await? {
        if line.is_empty() {
            if length.is_some() {
                return Ok(length);
            }
            continue;
        }
        let line = String::from_utf8_lossy(&line);
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().ok();
            }
        }
    }
    Ok(None)
}

async fn read_line(stream: &mut (impl AsyncBufRead + Unpin), max_bytes: u64) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let read = stream.take(max_bytes + 1).read_until(b'\n', &mut line).await?;
    if read == 0 {
        return Ok(None);
    }
    if read as u64 > max_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "a line is too long"));
    }
    if line.ends_with(b"\n") {
        line.pop();
        if line.ends_with(b"\r") {
            line.pop();
        }
    }
    Ok(Some(line))
}
