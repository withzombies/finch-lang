//! The Rust callback pushes owned chunks. A shared, synchronized
//! receiver lets two Finch tasks compete for the next chunk.

use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::thread;
use std::time::Duration;

static DROPS: AtomicUsize = AtomicUsize::new(0);

fn produce(input: Vec<u8>, mut on_data: impl FnMut(Vec<u8>) + Send + 'static) {
    thread::spawn(move || {
        on_data(input);
        on_data(vec![9]);
    });
}

pub struct Feed(Mutex<mpsc::Receiver<Vec<u8>>>);
impl Feed {
    pub fn start(input: Vec<u8>) -> Self {
        let (tx, rx) = mpsc::channel();
        produce(input, move |chunk| {
            let _ = tx.send(chunk);
        });
        Self(Mutex::new(rx))
    }

    pub fn pull(&self) -> Result<Option<Vec<u8>>, String> {
        let rx = self.0.lock().map_err(|_| "lost receiver")?;
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(None),
            Err(mpsc::RecvTimeoutError::Timeout) => Err("timeout".into()),
        }
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::SeqCst);
    }
}

pub fn drops() -> usize {
    DROPS.load(Ordering::SeqCst)
}
