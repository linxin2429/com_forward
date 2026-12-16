use super::*;
use serialport::{DataBits, FlowControl, Parity, SerialPort, StopBits};
use std::{fs, os::unix::fs::FileTypeExt, path::Path, time::Duration};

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
        .timeout(Duration::from_millis(100))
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
    write
        .set_timeout(Duration::from_secs(50))
        .map_err(serial_error)?;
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
        let list = collect_ports(vec![entry], |port| {
            Ok(allowed(sys, port.strip_prefix("/dev/").unwrap())?.then(|| port.to_owned()))
        })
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
}
