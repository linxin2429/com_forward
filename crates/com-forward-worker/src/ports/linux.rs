use super::*;
use serialport::{DataBits, FlowControl, Parity, SerialPort, StopBits};
use std::{fs, os::unix::fs::FileTypeExt, path::Path};

pub(crate) type Port = serialport::TTYPort;

fn allowed(sys: &Path, name: &str) -> PortResult<bool> {
    let dir = sys.join(name);
    if !dir
        .try_exists()
        .map_err(|e| io_fault(&dir.display().to_string(), e))?
    {
        return Ok(false);
    }
    if let Some(num) = name.strip_prefix("ttyS")
        && !num.is_empty()
        && num.bytes().all(|c| c.is_ascii_digit())
    {
        let attr = dir.join("type");
        match fs::read_to_string(&attr) {
            Ok(s) => {
                return s.trim().parse::<u32>().map(|n| n != 0).map_err(|_| {
                    fault(
                        Code::SerialFailed,
                        format!("list: invalid {}", attr.display()),
                    )
                });
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return dir
                    .try_exists()
                    .map_err(|e| io_fault(&dir.display().to_string(), e));
            }
            Err(e) => return Err(io_fault(&attr.display().to_string(), e)),
        }
    }
    Ok(true)
}

pub(super) fn candidate(port: &str) -> PortResult<Option<String>> {
    let Some(name) = port.strip_prefix("/dev/") else {
        return Ok(None);
    };
    if matches!(name, "" | "." | "..") || name.contains('/') || name.chars().any(char::is_control) {
        return Ok(None);
    }
    if !allowed(Path::new("/sys/class/tty"), name)? {
        return Ok(None);
    }
    match fs::symlink_metadata(port) {
        Ok(m) => Ok(m.file_type().is_char_device().then(|| port.to_owned())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_fault("list device", e)),
    }
}

/// `/dev/serial/by-id`、`by-path` 中指向各端口的链接名，目录不存在时为空。
pub(super) fn links() -> PortResult<Links> {
    scan_links(Path::new("/dev/serial"))
}

fn scan_links(root: &Path) -> PortResult<Links> {
    let mut map = Links::new();
    for (i, kind) in ["by-id", "by-path"].into_iter().enumerate() {
        let dir = root.join(kind);
        let read = match fs::read_dir(&dir) {
            Ok(read) => read,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io_fault(&format!("list {}", dir.display()), e)),
        };
        let mut entries = read
            .collect::<io::Result<Vec<_>>>()
            .map_err(|e| io_fault(&format!("list {}", dir.display()), e))?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            // 拔出过程中链接可能悬空，跳过该项
            let Ok(target) = fs::canonicalize(entry.path()) else {
                continue;
            };
            let file_name = entry.file_name();
            let (Some(name), Some(target)) = (file_name.to_str(), target.to_str()) else {
                continue;
            };
            if name.len() > 255 || name.chars().any(char::is_control) {
                continue;
            }
            let links = map.entry(target.to_owned()).or_default();
            let list = if i == 0 { &mut links.0 } else { &mut links.1 };
            if list.len() < com_forward_protocol::MAX_LINKS {
                list.push(name.to_owned())
            }
        }
    }
    Ok(map)
}

fn serial_error(e: serialport::Error) -> Fault {
    use serialport::ErrorKind::*;
    let code = match e.kind() {
        NoDevice => Code::PortBusy,
        Io(io::ErrorKind::NotFound) => Code::PortNotFound,
        Io(io::ErrorKind::PermissionDenied) => Code::PermissionDenied,
        _ => Code::SerialFailed,
    };
    fault(code, format!("open: {e}"))
}

pub(super) fn open(name: &str, s: &Settings, _stop: Stop) -> PortResult<(Port, Port)> {
    let bits = [
        DataBits::Five,
        DataBits::Six,
        DataBits::Seven,
        DataBits::Eight,
    ][(s.bits - 5) as usize];
    let stop = [StopBits::One, StopBits::Two][(s.stop - 1) as usize];
    let parity = [Parity::None, Parity::Odd, Parity::Even][s.parity as usize];
    let read = serialport::new(name, s.baud)
        .data_bits(bits)
        .stop_bits(stop)
        .parity(parity)
        .flow_control(FlowControl::None)
        .preserve_dtr_on_open()
        .exclusive(true)
        .timeout(READ_POLL)
        .open_native()
        .map_err(serial_error)?;
    if !read.exclusive()
        || read.baud_rate().map_err(serial_error)? != s.baud
        || read.data_bits().map_err(serial_error)? != bits
        || read.parity().map_err(serial_error)? != parity
        || read.stop_bits().map_err(serial_error)? != stop
        || read.flow_control().map_err(serial_error)? != FlowControl::None
    {
        return Err(fault(Code::SerialFailed, "open: serial settings mismatch"));
    }
    let mut write = read.try_clone_native().map_err(serial_error)?;
    write.set_timeout(WRITE_LIMIT).map_err(serial_error)?;
    Ok((read, write))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sysfs_type_filter() {
        let root = tempfile::tempdir().unwrap();
        let sys = root.path();
        for name in ["ttyS0", "ttyS1", "ttyS2", "ttyUSB0"] {
            fs::create_dir(sys.join(name)).unwrap();
        }
        // serialport 在 serial-base 子系统返回 Unknown，不能据此丢弃端口。
        let base = sys.join("serial-base");
        fs::create_dir(&base).unwrap();
        fs::create_dir(sys.join("ttyS1/device")).unwrap();
        std::os::unix::fs::symlink(&base, sys.join("ttyS1/device/subsystem")).unwrap();
        fs::write(sys.join("ttyS0/type"), "0\n").unwrap();
        fs::write(sys.join("ttyS1/type"), "4").unwrap();
        fs::write(sys.join("ttyUSB0/type"), "0").unwrap();
        let subsystem = fs::canonicalize(sys.join("ttyS1/device/subsystem")).unwrap();
        let entry = serialport::SerialPortInfo {
            port_name: "/dev/ttyS1".into(),
            port_type: match subsystem.file_name().unwrap().to_str().unwrap() {
                "serial-base" => serialport::SerialPortType::Unknown,
                other => panic!("unexpected subsystem {other}"),
            },
        };
        let list = collect_ports(
            vec![entry],
            |port| Ok(allowed(sys, port.strip_prefix("/dev/").unwrap())?.then(|| port.to_owned())),
            |_| Default::default(),
        )
        .unwrap();
        assert_eq!(list[0].port, "/dev/ttyS1");
        assert!(!allowed(sys, "ttyS0").unwrap());
        for name in ["ttyS1", "ttyS2", "ttyUSB0"] {
            assert!(allowed(sys, name).unwrap());
        }
        assert!(!allowed(sys, "ttyS3").unwrap());
        fs::create_dir(sys.join("ttyS2/type")).unwrap();
        assert!(
            allowed(sys, "ttyS2")
                .unwrap_err()
                .message
                .contains("ttyS2/type")
        );
        fs::write(sys.join("ttyS1/type"), "bad").unwrap();
        assert!(allowed(sys, "ttyS1").is_err());
        for name in ["/tmp/x", "/dev/../tty", "/dev/", "/dev/.", "/dev/tty\n"] {
            assert!(candidate(name).unwrap().is_none());
        }
    }
    #[test]
    fn serial_links() {
        let root = tempfile::tempdir().unwrap();
        let r = root.path();
        assert!(scan_links(r).unwrap().is_empty(), "目录不存在时为空");
        for dir in ["dev", "serial/by-id", "serial/by-path"] {
            fs::create_dir_all(r.join(dir)).unwrap();
        }
        for tty in ["ttyUSB0", "ttyACM0"] {
            fs::write(r.join("dev").join(tty), "").unwrap();
        }
        let link = |kind: &str, name: &str, target: &str| {
            std::os::unix::fs::symlink(
                r.join("dev").join(target),
                r.join("serial").join(kind).join(name),
            )
            .unwrap()
        };
        link("by-id", "usb-FTDI_FT232R_A1-if00-port0", "ttyUSB0");
        link("by-path", "pci-0000:00:14.0-usb-0:2:1.0-port0", "ttyUSB0");
        link("by-path", "pci-0000:00:14.0-usbv2-0:2:1.0-port0", "ttyUSB0");
        link("by-id", "usb-Espressif_JTAG-if00", "ttyACM0");
        link("by-id", "usb-gone-if00", "ttyUSB9");
        let map = scan_links(&root.path().join("serial")).unwrap();
        let key = |tty: &str| {
            fs::canonicalize(r.join("dev").join(tty))
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(map.len(), 2, "悬空链接跳过");
        assert_eq!(
            map[&key("ttyUSB0")],
            (
                vec!["usb-FTDI_FT232R_A1-if00-port0".to_owned()],
                vec![
                    "pci-0000:00:14.0-usb-0:2:1.0-port0".to_owned(),
                    "pci-0000:00:14.0-usbv2-0:2:1.0-port0".to_owned()
                ]
            )
        );
        assert_eq!(map[&key("ttyACM0")].0, ["usb-Espressif_JTAG-if00"]);
    }
}
