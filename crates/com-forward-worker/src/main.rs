use com_forward_worker::{ports, runtime};
use std::time::Duration;

fn main() {
    if std::env::args_os().len() != 1 {
        eprintln!("Worker does not take arguments");
        std::process::exit(2);
    }
    std::process::exit(runtime::run(ports::enumerate, Duration::from_secs(30)));
}
