fn main() {
    unsafe {
        libc::umask(0o077);
    }
    if let Err(error) = com_forward::run() {
        eprintln!("{error:#}");
        std::process::exit(1)
    }
}
