use com_forward_protocol::{Message::*, *};

fn frame(id: u32, message: Message) -> Frame {
    Frame { id, message }
}

#[test]
fn rejects_bad_fields() {
    for invalid in [
        &[0, 0, 0, 0, 1][..],
        &[1, 0, 0, 0, 1, 0],
        &[1, 0, 0, 0, 0],
        &[0x90, 0, 0, 0, 1],
        &[2, 0, 0, 0, 1, 0, 1, 255, 0, 0, 0, 1, 8, 0, 1],
        &[0x81, 0, 0, 0, 1, 255, 255],
        &[3, 0, 0, 0, 1],
        &[255, 0, 0, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    ] {
        assert!(Frame::decode(invalid).is_err());
    }
    for invalid in [
        frame(1, Write(vec![0; 65537])),
        frame(
            0,
            Rx {
                ts: i64::MAX,
                data: vec![0],
            },
        ),
        frame(
            1,
            Ports(vec![
                PortInfo {
                    port: "a".into(),
                    description: "b".repeat(1024)
                };
                1024
            ]),
        ),
        frame(
            1,
            Ports(vec![PortInfo {
                port: "a\0b".into(),
                description: String::new(),
            }]),
        ),
        frame(
            1,
            Open(Settings {
                port: "COM1".into(),
                baud: 0,
                bits: 8,
                stop: 1,
                parity: 0,
            }),
        ),
    ] {
        assert!(invalid.encode().is_err());
    }
    let max = frame(1, Write(vec![0; 65536]));
    assert_eq!(Frame::decode(&max.encode().unwrap()[4..]).unwrap(), max);
}

#[test]
fn sequence() {
    let mut seq = Sequence::default();
    assert!(seq.request(&frame(1, Opened)).is_err());
    assert!(seq.response(&frame(1, List)).is_err());
    assert!(seq.request(&frame(2, List)).is_err());
    seq.request(&frame(
        1,
        Open(Settings {
            port: "COM1".into(),
            baud: 1,
            bits: 8,
            stop: 1,
            parity: 0,
        }),
    ))
    .unwrap();
    let rx = frame(
        0,
        Rx {
            ts: 1,
            data: vec![0],
        },
    );
    assert!(seq.response(&rx).is_err());
    seq.response(&frame(1, Opened)).unwrap();
    seq.request(&frame(2, Write(vec![1, 2]))).unwrap();
    assert!(seq.request(&frame(3, Write(vec![1]))).is_err());
    assert!(seq.request(&frame(3, Close)).is_err());
    seq.request(&frame(3, Ping)).unwrap();
    seq.response(&rx).unwrap();
    seq.response(&frame(3, Pong)).unwrap();
    assert!(seq.response(&frame(3, Pong)).is_err());
    assert!(
        seq.response(&frame(2, Written { ts: 1, accepted: 1 }))
            .is_err()
    );
    let ack = frame(2, Written { ts: 1, accepted: 2 });
    seq.response(&ack).unwrap();
    assert!(seq.response(&ack).is_err());
    seq.request(&frame(4, Close)).unwrap();
    seq.response(&rx).unwrap();
    seq.response(&frame(4, Closed)).unwrap();
    assert!(seq.finished());
    assert!(seq.response(&rx).is_err());
}
