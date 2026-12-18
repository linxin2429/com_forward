use com_forward_protocol::HEARTBEAT_TIMEOUT;
use com_forward_worker::{ports, runtime};

fn main() {
    if std::env::args_os().len() != 1 {
        eprintln!("Worker does not take arguments");
        std::process::exit(2);
    }
    std::process::exit(runtime::run(ports::enumerate, HEARTBEAT_TIMEOUT));
}
