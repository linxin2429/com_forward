use com_forward_protocol::{Code, Fault, PortInfo, Settings, WRITE_LIMIT};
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

fn collect_ports(
    ports: Vec<serialport::SerialPortInfo>,
    normalize: impl Fn(&str) -> PortResult<Option<String>>,
) -> PortResult<Vec<PortInfo>> {
    let mut result = BTreeMap::<String, String>::new();
    for p in ports {
        let Some(name) = normalize(&p.port_name)? else {
            continue;
        };
        let desc = match p.port_type {
            serialport::SerialPortType::UsbPort(u) => u
                .product
                .filter(|v| !v.is_empty())
                .or(u.manufacturer)
                .unwrap_or_default(),
            _ => String::new(),
        };
        if name.len() > 255 || desc.len() > 1024 || desc.contains('\0') {
            return Err(fault(Code::ResourceLimit, "list: invalid port metadata"));
        }
        let entry = result.entry(name).or_default();
        if entry.is_empty() {
            *entry = desc;
        }
    }
    Ok(result
        .into_iter()
        .map(|(port, description)| PortInfo { port, description })
        .collect())
}

pub fn enumerate() -> PortResult<Vec<PortInfo>> {
    #[cfg(target_os = "linux")]
    std::fs::read_dir("/sys/class/tty").map_err(|e| io_fault("list /sys/class/tty", e))?;
    let ports = serialport::available_ports()
        .map_err(|e| fault(Code::SerialFailed, format!("list: {e}")))?;
    collect_ports(ports, platform::candidate)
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
        let ports = collect_ports(input.into(), |s| Ok(com_name(s))).unwrap();
        assert_eq!(
            ports.iter().map(|p| p.port.as_str()).collect::<Vec<_>>(),
            ["COM1", "COM10", "COM3", "COM4"]
        );
        assert_eq!(windows_open_error(32).code, Code::PortBusy);
        let denied = windows_open_error(5);
        assert_eq!(denied.code, Code::PermissionDenied);
        assert_eq!(denied.os_code, Some(5));
        assert!(denied.message.contains("permissions") && denied.message.contains("processes"));
    }
}
