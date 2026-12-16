use com_forward::channel::*;
use com_forward_protocol::Hello;
use tokio::io::AsyncWriteExt;
#[path = "../../../tests/vectors.rs"]
mod vectors;

#[tokio::test]
async fn async_pipe() {
    let vectors = vectors::vectors();
    let bytes: Vec<_> = vectors
        .iter()
        .flat_map(|(_, b)| b.iter().copied())
        .collect();
    for step in 1..=bytes.len() {
        let (mut tx, mut rx) = tokio::io::duplex(step);
        let sender = async {
            tx.write_all(&bytes).await.unwrap();
            tx.shutdown().await.unwrap();
        };
        let reader = async {
            let mut output = vec![];
            for (frame, _) in &vectors {
                assert_eq!(read_frame(&mut rx).await.unwrap().as_ref(), Some(frame));
                write_frame(&mut output, frame).await.unwrap();
            }
            assert_eq!(read_frame(&mut rx).await.unwrap(), None);
            assert_eq!(output, bytes);
        };
        tokio::join!(sender, reader);
    }
}

#[tokio::test]
async fn malformed_pipe() {
    for n in [4, 1048577, u32::MAX] {
        assert_eq!(
            read_frame(&mut n.to_be_bytes().as_slice())
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
    }
    for (_, v) in vectors::vectors() {
        for n in 1..v.len() {
            assert_eq!(
                read_frame(&mut &v[..n]).await.unwrap_err().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        }
    }
}

#[tokio::test]
async fn hello_prefix() {
    let hello = Hello([1; 32]);
    let bytes = hello.encode();
    assert_eq!(&bytes[..10], b"CFW\0\n\r\x1a\xff\0\x01");
    HelloReader::default()
        .verify(&mut bytes.as_slice(), &hello)
        .await
        .unwrap();
    for n in [0, 9, 41] {
        let mut broken = bytes;
        broken[n] ^= 1;
        assert!(
            HelloReader::default()
                .verify(&mut broken.as_slice(), &hello)
                .await
                .is_err()
        );
    }
    let mut h = HelloReader::default();
    assert!(h.verify(&mut b"abc".as_slice(), &hello).await.is_err());
    assert_eq!(h.prefix_hex(), "616263");
    let stream = [b"banner".as_slice(), &bytes].concat();
    let mut h = HelloReader::default();
    assert!(h.verify(&mut stream.as_slice(), &hello).await.is_err());
    assert_eq!(h.prefix_hex().len(), 32);
}
