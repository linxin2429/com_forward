use com_forward_protocol::{Frame, Message::*, Settings};

pub fn vectors() -> Vec<(Frame, Vec<u8>)> {
    let open = Settings {
        port: "COM4".into(),
        baud: 115200,
        bits: 8,
        parity: 0,
        stop: 1,
    };
    [
        (1, List, "000000050100000001"),
        (
            1,
            Open(open),
            "0000001202000000010004434f4d340001c200080001",
        ),
        (2, Write(b"AT\r\n".to_vec()), "00000009030000000241540d0a"),
        (
            2,
            Written { ts: 1, accepted: 4 },
            "000000118300000002000000000000000100000004",
        ),
        (
            0,
            Rx {
                ts: 1,
                data: vec![0, 255],
            },
            "0000000f9000000000000000000000000100ff",
        ),
        (3, Ping, "000000050500000003"),
        (3, Pong, "000000058500000003"),
        (
            2,
            Write(vec![0, 10, 13, 26, 255, 10, 126, 46]),
            "0000000d0300000002000a0d1aff0a7e2e",
        ),
        (
            0,
            Rx {
                ts: 0,
                data: vec![0, 10, 13, 26, 255, 10, 126, 46],
            },
            "0000001590000000000000000000000000000a0d1aff0a7e2e",
        ),
    ]
    .into_iter()
    .map(|(id, message, hex)| {
        let bytes = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        (Frame { id, message }, bytes)
    })
    .collect()
}
