use com_forward_protocol::{Frame, HELLO_LEN, Hello, WireError, frame_len};
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

fn invalid(e: WireError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

#[derive(Debug)]
pub struct HelloReader {
    bytes: [u8; HELLO_LEN],
    used: usize,
}

impl Default for HelloReader {
    fn default() -> Self {
        Self {
            bytes: [0; HELLO_LEN],
            used: 0,
        }
    }
}

impl HelloReader {
    // 超时取消读取后仍能提取本次握手实际收到的前缀。
    pub fn prefix_hex(&self) -> String {
        self.bytes[..self.used.min(16)]
            .iter()
            .map(|v| format!("{v:02x}"))
            .collect()
    }

    pub async fn verify(
        &mut self,
        input: &mut (impl AsyncRead + Unpin),
        expected: &Hello,
    ) -> io::Result<()> {
        while self.used < HELLO_LEN {
            let n = input.read(&mut self.bytes[self.used..]).await?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.used += n;
        }
        expected.verify(&self.bytes).map_err(invalid)
    }
}

pub async fn read_frame(input: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Frame>> {
    let mut length = [0; 4];
    if input.read(&mut length[..1]).await? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut length[1..]).await?;
    let mut body = vec![0; frame_len(length).map_err(invalid)?];
    input.read_exact(&mut body).await?;
    Frame::decode(&body).map(Some).map_err(invalid)
}

pub async fn write_frame(output: &mut (impl AsyncWrite + Unpin), frame: &Frame) -> io::Result<()> {
    output.write_all(&frame.encode().map_err(invalid)?).await?;
    output.flush().await
}
