use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Write},
};

pub fn send(output: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    output.write_all(bytes)?;
    output.flush()
}

pub fn executable_hash() -> io::Result<[u8; 32]> {
    let mut exe = File::open(std::env::current_exe()?)?;
    let mut hash = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = exe.read(&mut buf)?;
        if n == 0 {
            return Ok(hash.finalize().into());
        }
        hash.update(&buf[..n]);
    }
}
