//! One paced decoder process per station, with bounded transient receiver buffers.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ct_music_core::lan::CAST_SAMPLE_RATE;

const STARTUP: Duration = Duration::from_secs(6);
const STALL: Duration = Duration::from_millis(750);
const RECEIVER_FRAMES: usize = 12;

#[derive(Default)]
struct Stream {
    id: Option<u64>,
    started: Option<Instant>,
    last: Option<Instant>,
    subscribers: Vec<SyncSender<Arc<[u8]>>>,
}

#[derive(Default)]
pub struct Broadcast(Mutex<Stream>);

impl Broadcast {
    pub fn serve(&self, mut stream: TcpStream, id: u64, method: &str) -> io::Result<()> {
        let subscribe = || {
            let mut state = self.0.lock().unwrap();
            if state.id != Some(id) || state.last.is_none() {
                return None;
            }
            if method == "HEAD" {
                return Some(None);
            }
            if state.subscribers.len() >= 32 {
                return None;
            }
            let (tx, rx) = mpsc::sync_channel(RECEIVER_FRAMES);
            state.subscribers.push(tx);
            Some(Some(rx))
        };
        let Some(rx) = subscribe() else {
            return stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        };
        stream.set_write_timeout(Some(STALL))?;
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/aac\r\nAccess-Control-Allow-Origin: null\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
        if let Some(rx) = rx {
            while let Ok(frame) = rx.recv_timeout(STARTUP) {
                if self.0.lock().unwrap().id != Some(id) {
                    break;
                }
                stream.write_all(&frame)?;
            }
        }
        Ok(())
    }

    fn begin(&self, id: u64) {
        *self.0.lock().unwrap() = Stream {
            id: Some(id),
            started: Some(Instant::now()),
            ..Default::default()
        };
    }

    fn push(&self, id: u64, frame: Arc<[u8]>) -> bool {
        let mut state = self.0.lock().unwrap();
        if state.id != Some(id) {
            return false;
        }
        state.last = Some(Instant::now());
        state
            .subscribers
            .retain(|tx| tx.try_send(frame.clone()).is_ok());
        true
    }

    fn stop(&self, id: u64) {
        let mut state = self.0.lock().unwrap();
        if state.id == Some(id) {
            *state = Stream::default();
        }
    }
}

pub struct Worker {
    child: Child,
    pump: Option<thread::JoinHandle<io::Result<()>>>,
    broadcast: Arc<Broadcast>,
    pub id: u64,
}

impl Worker {
    pub fn start(
        broadcast: Arc<Broadcast>,
        id: u64,
        path: &Path,
        subsong: u32,
        position: i64,
        duration: i64,
        chip_fade_ms: Option<u32>,
    ) -> io::Result<Self> {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("--synthesis-worker")
            .arg(path)
            .arg(subsong.to_string())
            .arg(position.to_string())
            .arg(duration.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        if let Some(fade) = chip_fade_ms {
            command.arg(fade.to_string());
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            // Bound address space before opening a score or archive on the 1 GiB ARM host.
            unsafe {
                command.pre_exec(|| {
                    let limit = libc::rlimit {
                        rlim_cur: 96 * 1024 * 1024,
                        rlim_max: 96 * 1024 * 1024,
                    };
                    if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        Self::spawn(broadcast, id, command)
    }

    fn spawn(broadcast: Arc<Broadcast>, id: u64, mut command: Command) -> io::Result<Self> {
        let mut child = command.spawn()?;
        let output = child.stdout.take().expect("piped synthesis output");
        broadcast.begin(id);
        let hub = broadcast.clone();
        let pump = thread::Builder::new()
            .name("lancast-synthesis-aac".into())
            .spawn(move || pace(output, &hub, id));
        match pump {
            Ok(pump) => Ok(Self {
                child,
                pump: Some(pump),
                broadcast,
                id,
            }),
            Err(error) => {
                broadcast.stop(id);
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        }
    }

    pub fn status(&mut self) -> Result<bool, &'static str> {
        let state = self.broadcast.0.lock().unwrap();
        if let Some(last) = state.last {
            if last.elapsed() > STALL {
                return Err("live decoder could not sustain real-time playback");
            }
        } else if state.started.is_some_and(|at| at.elapsed() > STARTUP) {
            return Err("live decoder missed its startup deadline");
        }
        if self.pump.as_ref().is_some_and(|pump| pump.is_finished()) {
            return Err("live decoder ended or its audio stream failed");
        }
        Ok(state.last.is_some())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.broadcast.stop(self.id);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(pump) = self.pump.take() {
            let _ = pump.join();
        }
    }
}

fn read_frame(input: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut header = [0; 7];
    input.read_exact(&mut header)?;
    if header[0] != 0xff || header[1] & 0xf7 != 0xf1 || header[6] & 3 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid ADTS frame",
        ));
    }
    let size = ((usize::from(header[3]) & 3) << 11)
        | (usize::from(header[4]) << 3)
        | (usize::from(header[5]) >> 5);
    if size < header.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid ADTS frame size",
        ));
    }
    let mut frame = vec![0; size];
    frame[..7].copy_from_slice(&header);
    input.read_exact(&mut frame[7..])?;
    Ok(frame)
}

fn pace(mut input: impl Read, hub: &Broadcast, id: u64) -> io::Result<()> {
    let mut start = None;
    for index in 0u64.. {
        let frame = read_frame(&mut input)?;
        let anchor = *start.get_or_insert_with(Instant::now);
        let due =
            anchor + Duration::from_micros(index * 1024 * 1_000_000 / u64::from(CAST_SAMPLE_RATE));
        let now = Instant::now();
        if now > due + STALL {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "synthesis missed the audio clock",
            ));
        }
        thread::sleep(due.saturating_duration_since(now));
        if !hub.push(id, frame.into()) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ct_music_core::lan::adts_header;

    #[test]
    fn reads_exactly_one_aac_frame() {
        let mut bytes = adts_header(3, CAST_SAMPLE_RATE, 2).to_vec();
        bytes.extend([10, 20, 30]);
        let mut input = bytes.as_slice();
        assert_eq!(read_frame(&mut input).unwrap(), bytes);
        assert!(read_frame(&mut input).is_err());
        assert!(read_frame(&mut &[0; 7][..]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn kills_a_renderer_that_misses_the_startup_deadline() {
        let hub = Arc::new(Broadcast::default());
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec sleep 60"]).stdout(Stdio::piped());
        let mut worker = Worker::spawn(hub.clone(), 10, command).unwrap();
        assert_eq!(worker.status(), Ok(false));
        hub.0.lock().unwrap().started = Some(Instant::now() - STARTUP);
        assert_eq!(
            worker.status(),
            Err("live decoder missed its startup deadline")
        );
        let start = Instant::now();
        drop(worker);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(hub.0.lock().unwrap().id, None);
    }

    #[test]
    fn stale_worker_cannot_publish_after_transition() {
        let hub = Broadcast::default();
        hub.begin(1);
        assert!(hub.push(1, vec![1].into()));
        hub.begin(2);
        hub.stop(1);
        assert!(!hub.push(1, vec![1].into()));
        assert!(hub.push(2, vec![2].into()));
    }
}
