use super::*;
use std::{
    mem::{size_of, zeroed},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::atomic::Ordering,
};
use windows_sys::Win32::{
    Devices::Communication::*,
    Foundation::*,
    Storage::FileSystem::*,
    System::{
        IO::*,
        Threading::{CreateEventW, WaitForSingleObject},
    },
};

pub(super) fn candidate(port: &str) -> PortResult<Option<String>> {
    Ok(com_name(port))
}

/// Windows 没有 by-id、by-path 链接，位置取自 SetupAPI 的位置路径。
pub(super) fn links() -> PortResult<Links> {
    Ok(Links::new())
}

pub(crate) struct Port {
    device: Arc<OwnedHandle>,
    event: OwnedHandle,
    stop: Stop,
}

fn check(success: BOOL) -> io::Result<()> {
    if success == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn state(handle: HANDLE) -> io::Result<DCB> {
    // DCB 只含整数，调用前按 Win32 契约设置长度。
    unsafe {
        let mut dcb: DCB = zeroed();
        dcb.DCBlength = size_of::<DCB>() as u32;
        check(GetCommState(handle, &mut dcb))?;
        Ok(dcb)
    }
}

fn configure(handle: HANDLE, s: &Settings) -> io::Result<()> {
    let mut dcb = state(handle)?;
    dcb.BaudRate = s.baud;
    dcb.ByteSize = s.bits;
    dcb.Parity = s.parity;
    dcb.StopBits = if s.stop == 1 { ONESTOPBIT } else { TWOSTOPBITS };
    // 保留固定的 DTR/RTS 电平，关闭握手、流控、字符替换和丢弃。
    let dtr = dcb._bitfield & (3 << 4);
    let rts = dcb._bitfield & (3 << 12);
    dcb._bitfield = 1 | (u32::from(s.parity != 0) << 1) | (dtr & (1 << 4)) | (rts & (1 << 12));
    let timeout = COMMTIMEOUTS {
        ReadIntervalTimeout: u32::MAX,
        ReadTotalTimeoutMultiplier: u32::MAX,
        ReadTotalTimeoutConstant: READ_POLL.as_millis() as u32,
        WriteTotalTimeoutMultiplier: 0,
        WriteTotalTimeoutConstant: WRITE_LIMIT.as_millis() as u32,
    };
    unsafe {
        check(SetCommState(handle, &dcb))?;
        check(SetCommTimeouts(handle, &timeout))?;
    }
    let actual = state(handle)?;
    if actual.BaudRate != s.baud
        || actual.ByteSize != s.bits
        || actual.Parity != s.parity
        || actual.StopBits != dcb.StopBits
        || (actual._bitfield ^ dcb._bitfield) & 0x7fff != 0
    {
        return Err(io::Error::other("serial settings mismatch"));
    }
    Ok(())
}

pub(super) fn open(name: &str, s: &Settings, stop: Stop) -> PortResult<(Port, Port)> {
    if s.bits == 5 && s.stop == 2 {
        return Err(fault(Code::SerialFailed, "open: unsupported stop bits"));
    }
    let path: Vec<u16> = format!(r"\\.\{name}").encode_utf16().chain([0]).collect();
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(windows_open_error(unsafe { GetLastError() } as i32));
    }
    // 成功获得的原始句柄只在此处接管一次。
    let device = Arc::new(unsafe { OwnedHandle::from_raw_handle(handle as _) });
    configure(handle, s).map_err(|e| io_fault("open: configure", e))?;
    let make = || {
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event == 0 {
            return Err(io_fault("open: event", io::Error::last_os_error()));
        }
        Ok(Port {
            device: device.clone(),
            event: unsafe { OwnedHandle::from_raw_handle(event as _) },
            stop: stop.clone(),
        })
    };
    Ok((make()?, make()?))
}

impl Port {
    fn transfer(
        &mut self,
        begin: impl FnOnce(HANDLE, *mut u32, *mut OVERLAPPED) -> BOOL,
    ) -> io::Result<usize> {
        let h = self.device.as_raw_handle() as HANDLE;
        let mut op: OVERLAPPED = unsafe { zeroed() };
        op.hEvent = self.event.as_raw_handle() as HANDLE;
        let mut n = 0;
        // 每个方向只有一次在途调用，返回前必须等系统释放 op 和借用的缓冲区。
        if begin(h, &mut n, &mut op) == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(e);
            }
            loop {
                match unsafe { WaitForSingleObject(op.hEvent, READ_POLL.as_millis() as u32) } {
                    WAIT_OBJECT_0 => break,
                    WAIT_TIMEOUT if !self.stop.load(Ordering::Acquire) => continue,
                    _ => {
                        // 取消与完成可能并发，实际结果以 GetOverlappedResult 为准。
                        unsafe {
                            CancelIoEx(h, &op);
                        }
                        break;
                    }
                }
            }
            check(unsafe { GetOverlappedResult(h, &op, &mut n, 1) })?;
        }
        Ok(n as usize)
    }
}

impl io::Read for Port {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let result = self.transfer(|h, n, op| unsafe {
            ReadFile(h, data.as_mut_ptr(), data.len() as u32, n, op)
        });
        if let Err(e) = &result
            && e.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32)
            && self.stop.load(Ordering::Acquire)
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = result?;
        let mut errors = 0;
        check(unsafe {
            ClearCommError(
                self.device.as_raw_handle() as HANDLE,
                &mut errors,
                null_mut(),
            )
        })?;
        if errors & (CE_OVERRUN | CE_RXOVER) != 0 {
            return Err(io::Error::other(
                "serial receive overflow: possible data loss",
            ));
        }
        if n == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(n)
    }
}

impl io::Write for Port {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.transfer(|h, n, op| unsafe { WriteFile(h, data.as_ptr(), data.len() as u32, n, op) })
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
