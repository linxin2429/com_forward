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
        frame(1, Ports(vec![PortInfo::named("a", "b".repeat(1024)); 1024])),
        frame(1, Ports(vec![PortInfo::named("a\0b", "")])),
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

fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

#[test]
fn ports_v2_vector() {
    // COM4，USB 0403:6001，序列号 A1，产品 FT232R，接口 0，by-id 链接 x，位置 1-2
    let port = PortInfo {
        usb: Some(Usb {
            vid: 0x0403,
            pid: 0x6001,
            serial: "A1".into(),
            manufacturer: String::new(),
            product: "FT232R".into(),
            interface: Some(0),
        }),
        by_id: vec!["x".into()],
        location: "1-2".into(),
        ..PortInfo::named("COM4", "USB")
    };
    let vector = hex(
        "00 00 00 30 81 00 00 00 01 00 01 00 04 43 4f 4d 34 00 03 55 53 42
         01 04 03 60 01 00 02 41 31 00 00 00 06 46 54 32 33 32 52 00
         01 00 01 78 00 00 03 31 2d 32",
    );
    let f = frame(1, Ports(vec![port.clone(), PortInfo::named("COM1", "")]));
    let mut both = vector.clone();
    // 第二项：无 USB、无链接、位置未知
    both.extend(hex("00 04 43 4f 4d 31 00 00 00 00 00 00 00"));
    both[3] += 13;
    both[10] = 2;
    assert_eq!(f.encode().unwrap(), both);
    assert_eq!(Frame::decode(&both[4..]).unwrap(), f);
    assert_eq!(
        Frame::decode(&vector[4..]).unwrap(),
        frame(1, Ports(vec![port.clone()]))
    );
    // 接口号未知在线上为 0xff
    let mut unknown = vector.clone();
    unknown[41] = 0xff;
    let Ports(list) = Frame::decode(&unknown[4..]).unwrap().message else {
        panic!()
    };
    assert_eq!(list[0].usb.as_ref().unwrap().interface, None);
    // 非法标志位、链接数超限、接口号 0xff 不能编码
    let mut flags = vector.clone();
    flags[22] = 2;
    assert!(Frame::decode(&flags[4..]).is_err());
    let mut links = vector.clone();
    links[42] = 9;
    assert!(Frame::decode(&links[4..]).is_err());
    let mut bad = port.clone();
    bad.usb.as_mut().unwrap().interface = Some(0xff);
    assert!(frame(1, Ports(vec![bad])).encode().is_err());
    let mut many = port;
    many.by_path = vec!["p".into(); 9];
    assert!(frame(1, Ports(vec![many])).encode().is_err());
}

#[test]
fn hello_version_is_exact() {
    // v1 的 Worker 与 v2 的服务（或反之）在握手时拒绝，不会按错误格式解析 Ports
    let hello = Hello([7; 32]);
    let bytes = hello.encode();
    assert_eq!(&bytes[8..10], &[0, 2]);
    hello.verify(&bytes).unwrap();
    let mut old = bytes;
    old[9] = 1;
    assert_eq!(hello.verify(&old).unwrap_err().0, "unsupported version");
}
