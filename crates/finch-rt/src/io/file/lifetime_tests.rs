#![cfg(test)]
//! Real stream waiters and independent operations use the same file.
use super::*;
use std::io::Write;
use std::os::fd::IntoRawFd;
use std::sync::mpsc;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(5);

fn pipe() -> std::io::Result<(File, std::io::PipeWriter)> {
    let (read, write) = std::io::pipe()?;
    // SAFETY: This is the only reader and we surrender it to File.
    Ok((unsafe { File::from_raw_fd(read.into_raw_fd()) }, write))
}

#[test]
fn close_does_not_wait_for_a_blocked_read_or_let_an_alias_steal_its_byte() -> std::io::Result<()> {
    let (file, mut writer) = pipe()?;
    let reader = file.clone();
    let handle = std::thread::spawn(move || {
        let mut buf = [0];
        let n = reader.read(&mut buf)?;
        Ok::<_, IoError>((n, buf))
    });
    let start = std::time::Instant::now();
    while file.inner.usage.load(Ordering::Acquire) & lease::STREAM == 0 {
        assert!(start.elapsed() < LIMIT, "reader was never admitted");
        std::thread::yield_now();
    }

    let (tx, rx) = mpsc::channel();
    let closer = file.clone();
    let close = std::thread::spawn(move || {
        closer.close();
        let _ = tx.send(closer.native_close_count());
    });
    // Unblock even a broken implementation before reporting a timeout.
    let observed = rx.recv_timeout(LIMIT);
    let alias = file.clone();
    writer.write_all(b"F")?;
    drop(writer);
    close.join().unwrap();
    assert_eq!(handle.join().unwrap(), Ok((1, *b"F")));
    assert_eq!(observed, Ok(0), "revoke immediately and defer native close");
    assert_eq!(alias.read(&mut [0]), Err(IoError::Closed));
    assert_eq!(file.native_close_count(), 1);
    Ok(())
}

#[test]
fn closing_wakes_every_contender_before_cursor_release() -> std::io::Result<()> {
    let (file, _writer) = pipe()?;
    let cursor = file.wait_for_stream().unwrap();
    let (tx, rx) = mpsc::channel();
    let start = Arc::new(std::sync::Barrier::new(5));
    let mut threads = Vec::new();
    for _ in 0..4 {
        let (start, alias, tx) = (start.clone(), file.clone(), tx.clone());
        threads.push(std::thread::spawn(move || {
            start.wait();
            let result = alias.wait_for_stream();
            let _ = tx.send(result.err());
        }));
    }
    start.wait();
    file.close();
    for _ in 0..4 {
        assert_eq!(rx.recv_timeout(LIMIT), Ok(Some(IoError::Closed)));
    }
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(file.native_close_count(), 0);
    drop(cursor);
    assert_eq!(file.native_close_count(), 1);
    Ok(())
}

#[test]
fn positional_and_stream_leases_can_finish_on_other_threads() -> std::io::Result<()> {
    let (file, _writer) = pipe()?;
    let cursor = file.wait_for_stream().unwrap();
    let independent = file.independent().unwrap();
    let start = Arc::new(std::sync::Barrier::new(3));
    std::thread::scope(|scope| {
        for permit in [cursor, independent] {
            let start = start.clone();
            scope.spawn(move || {
                start.wait();
                drop(permit);
            });
        }
        start.wait();
        file.close();
    });
    assert_eq!(file.native_close_count(), 1);
    Ok(())
}
