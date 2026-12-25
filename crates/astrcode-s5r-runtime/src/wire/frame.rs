use std::{io, sync::Arc};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter, Stdin, Stdout},
    process::{ChildStdin, ChildStdout},
    sync::Mutex,
};

pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_FRAME_HEADER_BYTES: usize = 32;

fn encode_frame_header(
    size: usize,
    buf: &mut [u8; MAX_FRAME_HEADER_BYTES],
) -> Result<&[u8], FrameError> {
    use std::io::Write;
    if size > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge {
            size,
            max: MAX_FRAME_BYTES,
        });
    }
    let mut cursor = &mut buf[..];
    let start_len = cursor.len();
    writeln!(cursor, "{size}").map_err(|error| FrameError::InvalidHeader(error.to_string()))?;
    let written = start_len - cursor.len();
    Ok(&buf[..written])
}

pub(crate) fn parse_frame_header(header: &[u8]) -> Result<usize, FrameError> {
    let header = header.strip_suffix(b"\n").unwrap_or(header);
    if header.is_empty() {
        return Err(FrameError::InvalidHeader("empty frame header".into()));
    }
    if header.len() > MAX_FRAME_HEADER_BYTES {
        return Err(FrameError::HeaderTooLong);
    }
    if !header.iter().all(u8::is_ascii_digit) {
        return Err(FrameError::InvalidHeader(
            "frame header must contain decimal digits only".into(),
        ));
    }
    let header = std::str::from_utf8(header)
        .map_err(|error| FrameError::InvalidHeader(error.to_string()))?;
    let size = header
        .parse::<usize>()
        .map_err(|error| FrameError::InvalidHeader(error.to_string()))?;
    if size > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge {
            size,
            max: MAX_FRAME_BYTES,
        });
    }
    Ok(size)
}

async fn read_frame_from<R>(reader: &mut R) -> Result<Vec<u8>, FrameError>
where
    R: AsyncRead + Unpin + Send,
{
    let mut header = [0u8; MAX_FRAME_HEADER_BYTES];
    let mut header_len = 0usize;
    loop {
        let byte = match reader.read_u8().await {
            Ok(byte) => byte,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                if header_len == 0 {
                    return Err(FrameError::Closed);
                }
                return Err(FrameError::Truncated("unexpected EOF in frame header"));
            },
            Err(error) => return Err(FrameError::Io(error)),
        };
        if byte == b'\n' {
            break;
        }
        if header_len == MAX_FRAME_HEADER_BYTES {
            return Err(FrameError::HeaderTooLong);
        }
        header[header_len] = byte;
        header_len += 1;
    }
    let size = parse_frame_header(&header[..header_len])?;
    let mut payload = vec![0; size];
    if let Err(error) = reader.read_exact(&mut payload).await {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            return Err(FrameError::Truncated("unexpected EOF in frame payload"));
        }
        return Err(FrameError::Io(error));
    }
    Ok(payload)
}

async fn write_frame_to<W>(writer: &mut W, payload: &[u8]) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin + Send,
{
    let mut header_buf = [0u8; MAX_FRAME_HEADER_BYTES];
    let header = encode_frame_header(payload.len(), &mut header_buf)?;
    writer.write_all(header).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("frame transport closed")]
    Closed,
    #[error("truncated frame: {0}")]
    Truncated(&'static str),
    #[error("frame I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("invalid frame header: {0}")]
    InvalidHeader(String),
    #[error("frame header exceeds {MAX_FRAME_HEADER_BYTES} bytes")]
    HeaderTooLong,
    #[error("frame size {size} exceeds max {max}")]
    TooLarge { size: usize, max: usize },
}

#[async_trait::async_trait]
pub trait FrameTransport: Send + Sync {
    async fn read_frame(&self) -> Result<Vec<u8>, FrameError>;
    async fn write_frame(&self, payload: &[u8]) -> Result<(), FrameError>;
}

#[async_trait::async_trait]
impl<T> FrameTransport for Arc<T>
where
    T: FrameTransport + ?Sized,
{
    async fn read_frame(&self) -> Result<Vec<u8>, FrameError> {
        (**self).read_frame().await
    }

    async fn write_frame(&self, payload: &[u8]) -> Result<(), FrameError> {
        (**self).write_frame(payload).await
    }
}

pub struct BufferedFrameTransport<R, W> {
    reader: Arc<Mutex<BufReader<R>>>,
    writer: Arc<Mutex<BufWriter<W>>>,
}

impl<R, W> Clone for BufferedFrameTransport<R, W> {
    fn clone(&self) -> Self {
        Self {
            reader: Arc::clone(&self.reader),
            writer: Arc::clone(&self.writer),
        }
    }
}

impl<R, W> BufferedFrameTransport<R, W>
where
    R: AsyncRead,
    W: AsyncWrite,
{
    pub fn from_io(reader: R, writer: W) -> Self {
        Self {
            reader: Arc::new(Mutex::new(BufReader::new(reader))),
            writer: Arc::new(Mutex::new(BufWriter::new(writer))),
        }
    }
}

#[async_trait::async_trait]
impl<R, W> FrameTransport for BufferedFrameTransport<R, W>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send,
{
    async fn read_frame(&self) -> Result<Vec<u8>, FrameError> {
        read_frame_from(&mut *self.reader.lock().await).await
    }

    async fn write_frame(&self, payload: &[u8]) -> Result<(), FrameError> {
        write_frame_to(&mut *self.writer.lock().await, payload).await
    }
}

pub type StdioFrameTransport = BufferedFrameTransport<ChildStdout, ChildStdin>;

impl StdioFrameTransport {
    pub fn new(stdin: ChildStdin, stdout: ChildStdout) -> Self {
        Self::from_io(stdout, stdin)
    }
}

pub type ProcessStdioTransport = BufferedFrameTransport<Stdin, Stdout>;

impl ProcessStdioTransport {
    pub fn new() -> Self {
        Self::from_io(tokio::io::stdin(), tokio::io::stdout())
    }
}

impl Default for ProcessStdioTransport {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_header_is_strict_and_bounded() {
        let cases: &[(&[u8], Result<usize, &str>)] = &[
            (b"0", Ok(0)),
            (b"12\n", Ok(12)),
            (b"", Err("empty")),
            (b" 12", Err("decimal")),
            (b"+12", Err("decimal")),
        ];
        for (header, expected) in cases {
            match expected {
                Ok(size) => assert_eq!(parse_frame_header(header).unwrap(), *size),
                Err(fragment) => assert!(
                    parse_frame_header(header)
                        .unwrap_err()
                        .to_string()
                        .contains(fragment)
                ),
            }
        }
        assert!(matches!(
            parse_frame_header((MAX_FRAME_BYTES + 1).to_string().as_bytes()),
            Err(FrameError::TooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn read_frame_distinguishes_clean_eof_from_truncated_header_and_payload() {
        let mut clean_eof = io::Cursor::new(Vec::<u8>::new());
        assert!(matches!(
            read_frame_from(&mut clean_eof).await,
            Err(FrameError::Closed)
        ));

        let mut truncated_header = io::Cursor::new(b"12".to_vec());
        assert!(matches!(
            read_frame_from(&mut truncated_header).await,
            Err(FrameError::Truncated(_))
        ));

        let mut truncated_payload = io::Cursor::new(b"10\nhello".to_vec());
        assert!(matches!(
            read_frame_from(&mut truncated_payload).await,
            Err(FrameError::Truncated(_))
        ));

        let (left, right) = tokio::io::duplex(1024);
        let (lr, lw) = tokio::io::split(left);
        let (rr, rw) = tokio::io::split(right);
        let a = BufferedFrameTransport::from_io(lr, lw);
        let b = BufferedFrameTransport::from_io(rr, rw);
        a.write_frame(b"hello").await.unwrap();
        assert_eq!(b.read_frame().await.unwrap(), b"hello");
        drop(a);
        assert!(matches!(b.read_frame().await, Err(FrameError::Closed)));
    }
}
