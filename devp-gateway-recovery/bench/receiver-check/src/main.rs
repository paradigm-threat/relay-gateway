#[path = "../../../edge/src/synthesis.rs"]
mod synthesis;

use std::env;
use std::net::{IpAddr, TcpListener};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{self, Command};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn main() {
    let mut args = env::args_os().skip(1);
    let first = args.next().expect("source or worker mode");
    let worker = env::var_os("RELAY_TEST_WORKER").expect("path to approved worker");
    if first == "--synthesis-worker" {
        let err = Command::new(worker).arg(first).args(args).exec();
        eprintln!("{err}");
        process::exit(1);
    }
    let bind = args.next().expect("receiver test bind address");
    let peer: IpAddr = args.next().expect("approved receiver address")
        .to_str().unwrap().parse().unwrap();
    let listener = TcpListener::bind(bind.to_str().unwrap()).unwrap();
    let hub = Arc::new(synthesis::Broadcast::default());
    let mut child = synthesis::Worker::start(hub.clone(), 1, Path::new(&first), 0, 0, 45_000).unwrap();

    let mut ready = false;
    for _ in 0..200 {
        match child.status() {
            Ok(true) => { ready = true; break; }
            Ok(false) => thread::sleep(Duration::from_millis(10)),
            Err(error) => panic!("{error}"),
        }
    }
    assert!(ready, "worker did not become ready");
    println!("READY");
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((stream, address)) if address.ip() == peer => {
                stream.set_nonblocking(false).unwrap();
                let hub = hub.clone();
                thread::spawn(move || {
                    use std::io::{BufRead, BufReader};
                    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_ok() {
                        let mut parts = line.split_whitespace();
                        if let (Some(method @ ("GET" | "HEAD")), Some("/lancast/live.aac?stream=1")) =
                            (parts.next(), parts.next()) {
                            let _ = hub.serve(reader.into_inner(), 1, method);
                        }
                    }
                });
            }
            Ok(_) => {},
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(20)),
            Err(err) => panic!("{err}"),
        }
    }
}
