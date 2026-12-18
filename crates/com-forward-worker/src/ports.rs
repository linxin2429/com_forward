use com_forward_protocol::{Code, Fault, PortInfo, Settings, Usb, WRITE_LIMIT};
use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

// 串口读调用的最长阻塞时间，决定停止标志的响应延迟和 Rx 的最大合并延迟。
const READ_POLL: Duration = Duration::from_millis(100);

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

pub(crate) type Port = platform::Port;
/// 端口名到指向它的 by-id、by-path 链接名。
pub(crate) type Links = BTreeMap<String, (Vec<String>, Vec<String>)>;
pub(crate) type Stop = Arc<AtomicBool>;
pub(crate) type PortResult<T> = Result<T, Fault>;

pub(crate) fn fault(code: Code, message: impl Into<String>) -> Fault {
    Fault {
        code,
        os_code: None,
        accepted: 0,
        message: message.into(),
    }
}

pub(crate) fn io_fault(stage: &str, e: io::Error) -> Fault {
    Fault {
        code: Code::SerialFailed,
        os_code: e.raw_os_error(),
        accepted: 0,
        message: format!("{stage}: {e}"),
    }
}

#[cfg(any(windows, test))]
fn com_name(name: &str) -> Option<String> {
    let digits = name.get(3..)?;
    if !name[..3].eq_ignore_ascii_case("COM")
        || digits.is_empty()
        || digits.starts_with('0')
        || !digits.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    Some(name.to_ascii_uppercase())
}

#[cfg(any(windows, test))]
fn windows_open_error(os: i32) -> Fault {
    let (code, reason) = match os {
        2 | 3 => (Code::PortNotFound, "open: port not found"),
        32 => (Code::PortBusy, "open: port held by another process"),
        5 => (
            Code::PermissionDenied,
            "open: check permissions and other processes using this port",
        ),
        _ => (Code::SerialFailed, "open: CreateFileW failed"),
    };
    Fault {
        os_code: Some(os),
        ..fault(code, reason)
    }
}

/// 元数据字段：超长或含 NUL 时按未知处理，不影响端口本身的枚举。
fn field(value: Option<String>) -> String {
    value
        .map(|v| v.trim().to_owned())
        .filter(|v| v.len() <= 255 && !v.contains('\0'))
        .unwrap_or_default()
}

/// Windows 的产品名取自设备友好名，含随 COM 号变化的 ` (COMn)` 后缀，去掉后才能跨插拔比较。
#[cfg(any(windows, test))]
fn strip_com(product: &str) -> &str {
    if let Some(head) = product.strip_suffix(')')
        && let Some(i) = head.rfind(" (")
        && com_name(&head[i + 2..]).is_some()
    {
        return &head[..i];
    }
    product
}

/// Windows 为没有序列号的设备生成含 `&` 的实例序号，随插口变化，不作为序列号。
#[cfg(any(windows, test))]
fn real_serial(serial: String) -> String {
    if serial.contains('&') {
        String::new()
    } else {
        serial
    }
}

fn usb_info(u: serialport::UsbPortInfo) -> (Usb, String) {
    let usb = Usb {
        vid: u.vid,
        pid: u.pid,
        serial: field(u.serial_number),
        manufacturer: field(u.manufacturer),
        product: field(u.product),
        interface: u.interface.filter(|n| *n != 0xff),
    };
    #[cfg(windows)]
    let usb = Usb {
        product: strip_com(&usb.product).to_owned(),
        serial: real_serial(usb.serial),
        ..usb
    };
    let location = field(u.location.map(|l| l.to_string()));
    (usb, location)
}

/// links 返回指向该端口的 by-id、by-path 链接名。
fn collect_ports(
    ports: Vec<serialport::SerialPortInfo>,
    normalize: impl Fn(&str) -> PortResult<Option<String>>,
    links: impl Fn(&str) -> (Vec<String>, Vec<String>),
) -> PortResult<Vec<PortInfo>> {
    let mut result = BTreeMap::<String, PortInfo>::new();
    for p in ports {
        let Some(name) = normalize(&p.port_name)? else {
            continue;
        };
        let mut info = PortInfo::named(name.clone(), "");
        if let serialport::SerialPortType::UsbPort(u) = p.port_type {
            let (usb, location) = usb_info(u);
            info.description = if usb.product.is_empty() {
                usb.manufacturer.clone()
            } else {
                usb.product.clone()
            };
            info.usb = Some(usb);
            info.location = location;
        }
        if name.len() > 255 {
            return Err(fault(Code::ResourceLimit, "list: invalid port metadata"));
        }
        (info.by_id, info.by_path) = links(&name);
        // 同名端口只保留第一项；第一项没有 USB 信息时以带信息的一项为准
        let entry = result.entry(name).or_insert_with(|| info.clone());
        if entry.usb.is_none() && info.usb.is_some() {
            *entry = info;
        }
    }
    Ok(result.into_values().collect())
}

pub fn enumerate() -> PortResult<Vec<PortInfo>> {
    #[cfg(target_os = "linux")]
    std::fs::read_dir("/sys/class/tty").map_err(|e| io_fault("list /sys/class/tty", e))?;
    let ports = serialport::available_ports()
        .map_err(|e| fault(Code::SerialFailed, format!("list: {e}")))?;
    let links = platform::links()?;
    collect_ports(ports, platform::candidate, |port| {
        links.get(port).cloned().unwrap_or_default()
    })
}

pub(crate) fn open(
    settings: &Settings,
    ports: &[PortInfo],
    stop: Stop,
) -> PortResult<(Port, Port)> {
    settings
        .validate()
        .map_err(|e| fault(Code::ProtocolError, e.0))?;
    #[cfg(windows)]
    let name = com_name(&settings.port)
        .ok_or_else(|| fault(Code::PortNotFound, "open: invalid COM name"))?;
    #[cfg(target_os = "linux")]
    let name = settings.port.clone();
    if !ports.iter().any(|p| p.port == name) {
        return Err(fault(Code::PortNotFound, "open: port not enumerated"));
    }
    platform::open(&name, settings, stop)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_names_and_errors() {
        let input = [
            "COM1",
            "com3",
            "COM4",
            "com4",
            "COM10",
            "COM",
            "COM0",
            "COM3:",
            "\\\\.\\COM4",
            "LPT1",
        ]
        .map(|s| serialport::SerialPortInfo {
            port_name: s.into(),
            port_type: serialport::SerialPortType::Unknown,
        });
        let ports =
            collect_ports(input.into(), |s| Ok(com_name(s)), |_| Default::default()).unwrap();
        assert_eq!(
            ports.iter().map(|p| p.port.as_str()).collect::<Vec<_>>(),
            ["COM1", "COM10", "COM3", "COM4"]
        );
        // 友好名中的 COM 号与系统生成的实例序号不作为稳定标识
        assert_eq!(strip_com("USB-SERIAL CH340 (COM7)"), "USB-SERIAL CH340");
        assert_eq!(strip_com("Board (rev A)"), "Board (rev A)");
        assert_eq!(strip_com("X (COM07)"), "X (COM07)");
        assert_eq!(real_serial("A50285BI".into()), "A50285BI");
        assert_eq!(real_serial("6&1A2B3C4D&0&2".into()), "");
        assert_eq!(windows_open_error(32).code, Code::PortBusy);
        let denied = windows_open_error(5);
        assert_eq!(denied.code, Code::PermissionDenied);
        assert_eq!(denied.os_code, Some(5));
        assert!(denied.message.contains("permissions") && denied.message.contains("processes"));
    }
    #[test]
    fn usb_metadata() {
        let usb = |serial: Option<&str>, product: &str| serialport::UsbPortInfo {
            vid: 0x0403,
            pid: 0x6001,
            serial_number: serial.map(Into::into),
            manufacturer: Some("FTDI".into()),
            product: Some(product.into()),
            location: Some(serialport::Location::new("1".into(), vec![2, 3])),
            interface: Some(1),
        };
        let input = vec![
            serialport::SerialPortInfo {
                port_name: "/dev/ttyUSB0".into(),
                port_type: serialport::SerialPortType::UsbPort(usb(Some(" A1 "), "FT232R")),
            },
            serialport::SerialPortInfo {
                port_name: "/dev/ttyUSB1".into(),
                port_type: serialport::SerialPortType::UsbPort(usb(None, "")),
            },
            serialport::SerialPortInfo {
                port_name: "/dev/ttyUSB2".into(),
                port_type: serialport::SerialPortType::UsbPort(usb(Some(&"x".repeat(256)), "a\0b")),
            },
        ];
        let ports = collect_ports(
            input,
            |s| Ok(Some(s.into())),
            |s| match s {
                "/dev/ttyUSB0" => (vec!["usb-FTDI_A1-if01-port0".into()], vec![]),
                _ => Default::default(),
            },
        )
        .unwrap();
        let u = ports[0].usb.as_ref().unwrap();
        assert_eq!(
            (u.vid, u.pid, u.serial.as_str(), u.interface),
            (0x0403, 0x6001, "A1", Some(1))
        );
        assert_eq!(
            (ports[0].description.as_str(), ports[0].location.as_str()),
            ("FT232R", "1-2.3")
        );
        assert_eq!(ports[0].by_id, ["usb-FTDI_A1-if01-port0"]);
        // 没有产品名时描述取厂商；超长或含 NUL 的字段按未知处理
        assert_eq!(ports[1].description, "FTDI");
        assert_eq!(ports[1].usb.as_ref().unwrap().serial, "");
        let u = ports[2].usb.as_ref().unwrap();
        assert_eq!((u.serial.as_str(), u.product.as_str()), ("", ""));
        com_forward_protocol::Frame {
            id: 1,
            message: com_forward_protocol::Message::Ports(ports),
        }
        .encode()
        .unwrap();
    }
}
