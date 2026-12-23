//! Lets only one instance of an app run, and tells it when another is launched.

use anyhow::{Context as _, Result};
use std::{
    fs::{self, File, TryLockError},
    io::{Read as _, Write as _},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

const ACTIVATE: &[u8] = b"activate";
const REPLY_TIMEOUT: Duration = Duration::from_secs(1);

/// Held by the one instance that runs.
pub(super) struct SingleInstance {
    /// The system releases the lock when the process ends, however it ends.
    _lock: File,
    port_path: PathBuf,
    address: SocketAddr,
    stop: Arc<AtomicBool>,
    listener_thread: Option<thread::JoinHandle<()>>,
}

impl SingleInstance {
    /// Become the running instance of `app_id`, or fail after telling the one
    /// that is. `on_activate` runs when another instance is launched.
    pub(super) fn acquire(
        app_id: &str,
        on_activate: impl Fn() + Send + 'static,
    ) -> Result<SingleInstance> {
        let app_hash = seahash::hash(app_id.as_bytes());
        let path = std::env::temp_dir().join(format!("gpui-single-instance-{app_hash:016x}"));
        let port_path = path.with_extension("port");

        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                if let Err(error) = activate_running_instance(&port_path) {
                    log::warn!("could not activate the running instance: {error:#}");
                }
                anyhow::bail!("another instance is already running");
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        fs::write(&port_path, address.port().to_string())?;

        let stop = Arc::new(AtomicBool::new(false));
        let listener_thread = thread::Builder::new()
            .name("single-instance".into())
            .spawn({
                let stop = stop.clone();
                move || listen(listener, &stop, on_activate)
            })?;

        Ok(SingleInstance {
            _lock: lock,
            port_path,
            address,
            stop,
            listener_thread: Some(listener_thread),
        })
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // The thread sleeps until something connects.
        let woken = TcpStream::connect_timeout(&self.address, REPLY_TIMEOUT).is_ok();
        if woken
            && let Some(listener_thread) = self.listener_thread.take()
            && listener_thread.join().is_err()
        {
            log::error!("the single-instance listener panicked");
        }
        if let Err(error) = fs::remove_file(&self.port_path) {
            log::warn!("could not remove {:?}: {error}", self.port_path);
        }
    }
}

fn listen(listener: TcpListener, stop: &AtomicBool, on_activate: impl Fn()) {
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        match stream.and_then(is_activation) {
            Ok(true) => on_activate(),
            Ok(false) => {}
            Err(error) => {
                log::warn!("single-instance connection failed: {error}");
                // `accept` can fail again at once, for example while the
                // process has no file handles left.
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// Anything on this machine can connect, so only the expected message counts.
fn is_activation(mut stream: TcpStream) -> std::io::Result<bool> {
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    let mut message = [0; ACTIVATE.len()];
    match stream.read_exact(&mut message) {
        Ok(()) => Ok(message == ACTIVATE),
        Err(_) => Ok(false),
    }
}

fn activate_running_instance(port_path: &Path) -> Result<()> {
    let port: u16 = fs::read_to_string(port_path)
        .context("reading its port")?
        .trim()
        .parse()?;
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&address, REPLY_TIMEOUT)?.write_all(ACTIVATE)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn app_id(test: &str) -> String {
        format!("{test}-{}", std::process::id())
    }

    #[test]
    fn a_second_instance_is_refused_and_activates_the_first() {
        let app_id = app_id("second-instance");
        let (sender, activations) = mpsc::channel();
        let running = SingleInstance::acquire(&app_id, move || sender.send(()).unwrap()).unwrap();

        // Not the message: ignored.
        TcpStream::connect(running.address)
            .unwrap()
            .write_all(b"GET / HTTP/1.1")
            .unwrap();
        assert!(SingleInstance::acquire(&app_id, || {}).is_err());
        activations.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(activations.try_recv().is_err());

        drop(running);
        assert!(SingleInstance::acquire(&app_id, || {}).is_ok());
    }

    /// What a crash leaves behind: both files, a port that is now somebody
    /// else's, and no lock.
    #[test]
    fn files_left_by_a_crash_do_not_keep_the_app_from_starting() {
        let app_id = app_id("after-a-crash");
        let somebody_else = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port_path = SingleInstance::acquire(&app_id, || {})
            .unwrap()
            .port_path
            .clone();
        let port = somebody_else.local_addr().unwrap().port();
        fs::write(&port_path, port.to_string()).unwrap();

        assert!(SingleInstance::acquire(&app_id, || {}).is_ok());
    }
}
