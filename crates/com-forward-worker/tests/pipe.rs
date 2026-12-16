use com_forward_worker::pipe::*;
use std::io::{self, Read, Write};
#[path = "../../../tests/vectors.rs"]
mod vectors;

struct Pieces(Vec<u8>, usize);
impl Read for Pieces {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.1.min(out.len()).min(self.0.len());
        out[..n].copy_from_slice(&self.0[..n]);
        self.0.drain(..n);
        Ok(n)
    }
}
impl Write for Pieces {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = bytes.len().min(self.1);
        self.0.extend_from_slice(&bytes[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn sync_pipe() {
    let vectors = vectors::vectors();
    let bytes: Vec<_> = vectors
        .iter()
        .flat_map(|(_, b)| b.iter().copied())
        .collect();
    for step in 1..=bytes.len() {
        let mut input = Pieces(bytes.clone(), step);
        let mut output = Pieces(vec![], step);
        for (frame, _) in &vectors {
            assert_eq!(read_frame(&mut input).unwrap().as_ref(), Some(frame));
            send(&mut output, &frame.encode().unwrap()).unwrap();
        }
        assert_eq!(read_frame(&mut input).unwrap(), None);
        assert_eq!(output.0, bytes);
    }
}

#[test]
fn rejects_before_body_and_distinguishes_eof() {
    for n in [4, 1048577, u32::MAX] {
        let mut input = Pieces(n.to_be_bytes().to_vec(), 1);
        assert_eq!(
            read_frame(&mut input).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
    for (_, v) in vectors::vectors() {
        for n in 1..v.len() {
            assert_eq!(
                read_frame(&mut &v[..n]).unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
    }
}
