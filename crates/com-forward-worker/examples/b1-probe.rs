use com_forward_protocol::Hello;
// 探针只共享二进制输出和哈希实现，避免链接平台串口后端。
#[path = "../src/stdio.rs"]
mod stdio;
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use stdio::{executable_hash, send};

const PREFIX: [u8; 10] = [0, 10, 13, 26, 255, 126, 46, 10, 126, 46];
const SIZE: usize = PREFIX.len() + 65536;

// 反向向量由本机独立生成，不能直接回显正向载荷。
fn reverse_vector(round: u8) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(SIZE);
    bytes.extend(PREFIX);
    for i in 0..2048u32 {
        let mut hash = Sha256::new();
        hash.update(b"com-forward/B1");
        hash.update([round]);
        hash.update(i.to_be_bytes());
        bytes.extend(hash.finalize());
    }
    bytes
}

fn main() -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    send(&mut output, &Hello(executable_hash()?).encode())?;
    let mut buf = vec![0; SIZE];
    for round in 0..2 {
        input.read_exact(&mut buf)?;
        let mut ack = (buf.len() as u32).to_be_bytes().to_vec();
        ack.extend(Sha256::digest(&buf));
        send(&mut output, &ack)?;
        let reverse = reverse_vector(round);
        if round == 0 {
            send(&mut output, &reverse)?;
        } else {
            send(&mut output, &reverse[..8])?;
            for chunk in reverse[8..].chunks(257) {
                send(&mut output, chunk)?;
            }
        }
    }
    // 等待本机关闭写端，确保第二轮末尾没有输入噪声。
    if input.read(&mut buf[..1])? != 0 {
        return Err(io::Error::other("trailing stdin data"));
    }
    Ok(())
}
