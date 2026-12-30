// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! A pipe read on a thread of its own that can say, at any moment, how many
//! bytes of the pipe's output the reader has not yet been given.
//!
//! A daemon's exit read (RFC 0014, Template Schemas §4.6 item 4 case 2)
//! takes the bytes waiting in its output pipe when its process group has
//! been ended, and no byte written after that. POSIX counts them with
//! `FIONREAD`. On Windows an anonymous pipe is read with blocking
//! `ReadFile` calls, and a read in progress takes bytes out of the pipe
//! that `PeekNamedPipe` no longer counts and the reader has not yet been
//! given. So this reader never blocks in a read: its thread reads only
//! bytes the pipe reports waiting, under the same lock as [`CountedPipe::count`],
//! and otherwise sleeps for at most [`MAX_IDLE`] before it looks again. A
//! count is then the bytes the thread has read and not yet handed on plus
//! the bytes waiting in the pipe, with nothing in between.
//!
//! Both the Windows cross-user helper (`runner_win.rs`) and openjd-sessions'
//! same-user `run_subprocess` (`subprocess.rs`, through `#[path]`) read a
//! daemon's output through it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The first wait after the pipe was found empty. Each further empty look
/// doubles it, up to [`MAX_IDLE`], and output resets it.
const MIN_IDLE: Duration = Duration::from_millis(1);

/// The longest the thread sleeps between two looks at an empty pipe, so
/// output reaches the reader at most this much later than a blocking read
/// would give it.
pub const MAX_IDLE: Duration = Duration::from_millis(16);

/// The most the thread reads at once: the size of the chunks it hands on.
const CHUNK: usize = 8 * 1024;

/// What a look at the pipe found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waiting {
    /// This many bytes can be read at once.
    Bytes(usize),
    /// Every write end has closed and nothing is left to read.
    Closed,
}

/// The read end of a pipe, as [`CountedPipe`] uses it.
pub trait PipeEnd: Send + Sync + 'static {
    /// The bytes waiting in the pipe, or that it has closed.
    fn waiting(&self) -> std::io::Result<Waiting>;
    /// Read at most `buf.len()` bytes. Called only for bytes
    /// [`PipeEnd::waiting`] just reported, so it returns at once.
    fn read_waiting(&self, buf: &mut [u8]) -> std::io::Result<usize>;
}

struct Shared<P> {
    pipe: P,
    /// Bytes the thread has read from the pipe, in all. The thread holds
    /// this lock across each read, and a count takes it.
    read: Mutex<usize>,
    /// Bytes the receiver has taken, in all. An atomic, so that taking
    /// bytes never waits behind the thread's read.
    handed: AtomicUsize,
}

/// A pipe read on a thread of its own (see the module docs). Clones share
/// the pipe and the count.
pub struct CountedPipe<P> {
    shared: Arc<Shared<P>>,
}

impl<P> Clone for CountedPipe<P> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<P: PipeEnd> CountedPipe<P> {
    /// Start a thread that reads `pipe` and gives each chunk it reads to
    /// `sink`, in order, until the pipe closes, a read fails, or `sink`
    /// returns `false` (its receiver has gone). The thread ends then and
    /// drops `sink`, which is how the receiver learns of the end. The
    /// receiver calls [`CountedPipe::handed_on`] for each byte it takes.
    pub fn spawn(
        pipe: P,
        mut sink: impl FnMut(Vec<u8>) -> bool + Send + 'static,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            pipe,
            read: Mutex::new(0),
            handed: AtomicUsize::new(0),
        });
        let thread_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("counted-pipe-reader".into())
            .spawn(move || {
                let mut buf = vec![0u8; CHUNK];
                let mut idle = MIN_IDLE;
                loop {
                    let n = match thread_shared.read_some(&mut buf) {
                        Some(n) => n,
                        None => return,
                    };
                    if n == 0 {
                        std::thread::sleep(idle);
                        idle = (idle * 2).min(MAX_IDLE);
                        continue;
                    }
                    idle = MIN_IDLE;
                    if !sink(buf[..n].to_vec()) {
                        return;
                    }
                }
            })?;
        Ok(Self { shared })
    }

    /// The bytes of the pipe's output the receiver has not yet taken: those
    /// the thread has read and not handed on, and those waiting in the pipe.
    /// `None` when the pipe cannot be asked. Callers outside the tests use
    /// [`CountedPipe::count_within`], which never waits behind a read.
    #[cfg(test)]
    pub fn count(&self) -> Option<usize> {
        let read = self.shared.lock_read();
        self.shared.count_locked(*read)
    }

    /// [`CountedPipe::count`], waiting at most `wait` for the lock. The
    /// thread holds the lock across one read of bytes the pipe reported
    /// waiting, which returns at once unless those bytes went away in
    /// between (on Windows, the data of a writer's pending write when the
    /// writer is ended), and then the read waits for new output. `None`
    /// when the lock is not free by then, as when the pipe cannot be asked.
    pub fn count_within(&self, wait: Duration) -> Option<usize> {
        let until = std::time::Instant::now() + wait;
        loop {
            match self.shared.read.try_lock() {
                Ok(read) => return self.shared.count_locked(*read),
                Err(std::sync::TryLockError::Poisoned(e)) => {
                    return self.shared.count_locked(*e.into_inner());
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= until {
                        return None;
                    }
                    std::thread::sleep(MIN_IDLE);
                }
            }
        }
    }

    /// The receiver has taken `n` bytes of what the thread handed on. It
    /// never waits, even while the thread is in a read.
    pub fn handed_on(&self, n: usize) {
        self.shared.handed.fetch_add(n, Ordering::SeqCst);
    }
}

impl<P: PipeEnd> Shared<P> {
    fn lock_read(&self) -> std::sync::MutexGuard<'_, usize> {
        // A poisoned lock holds a count that is still right: nothing panics
        // between reading the pipe and adding to it.
        self.read.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The count, given the bytes `read` in all, under the lock the caller
    /// holds. A byte taken while this runs is no longer the receiver's to
    /// take, so the count leaves it out either way.
    fn count_locked(&self, read: usize) -> Option<usize> {
        let pending = read.saturating_sub(self.handed.load(Ordering::SeqCst));
        match self.pipe.waiting() {
            Ok(Waiting::Bytes(n)) => Some(pending.saturating_add(n)),
            Ok(Waiting::Closed) => Some(pending),
            Err(_) => None,
        }
    }

    /// One look at the pipe and, when bytes are waiting, one read of them,
    /// under the count's lock. `Some(0)` when nothing is waiting (or a
    /// signal interrupted the read), `None` at the end of the pipe or on an
    /// error.
    fn read_some(&self, buf: &mut [u8]) -> Option<usize> {
        let mut read = self.lock_read();
        let waiting = match self.pipe.waiting() {
            Ok(Waiting::Bytes(n)) => n,
            Ok(Waiting::Closed) | Err(_) => return None,
        };
        if waiting == 0 {
            return Some(0);
        }
        let want = waiting.min(buf.len());
        match self.pipe.read_waiting(&mut buf[..want]) {
            Ok(0) => None,
            Ok(n) => {
                *read = read.saturating_add(n);
                Some(n)
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Some(0),
            Err(_) => None,
        }
    }
}

/// An anonymous pipe's read end on Windows: `PeekNamedPipe` counts what is
/// waiting, and reports `ERROR_BROKEN_PIPE` once every write end has closed.
#[cfg(windows)]
impl PipeEnd for std::fs::File {
    fn waiting(&self) -> std::io::Result<Waiting> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::{ERROR_BROKEN_PIPE, HANDLE};
        use windows::Win32::System::Pipes::PeekNamedPipe;
        let mut available: u32 = 0;
        // SAFETY: the handle is this file's, open for the call; only the
        // count of available bytes is asked for, written to a local.
        let result = unsafe {
            PeekNamedPipe(
                HANDLE(self.as_raw_handle()),
                None,
                0,
                None,
                Some(&mut available as *mut u32),
                None,
            )
        };
        match result {
            Ok(()) => Ok(Waiting::Bytes(
                usize::try_from(available).unwrap_or(usize::MAX),
            )),
            Err(e) if e.code() == ERROR_BROKEN_PIPE.to_hresult() => Ok(Waiting::Closed),
            Err(e) => Err(std::io::Error::other(e)),
        }
    }

    fn read_waiting(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::Read;
        let mut file: &std::fs::File = self;
        file.read(buf)
    }
}

/// A POSIX pipe, for the tests of the reader on every platform: `FIONREAD`
/// counts what is waiting, and a zero-timeout `poll` that reports `POLLHUP`
/// with nothing waiting is the end.
#[cfg(all(test, unix))]
impl PipeEnd for std::io::PipeReader {
    fn waiting(&self) -> std::io::Result<Waiting> {
        use std::os::fd::AsRawFd;
        let fd = self.as_raw_fd();
        let mut n: nix::libc::c_int = 0;
        // SAFETY: FIONREAD writes one c_int to a valid local.
        if unsafe { nix::libc::ioctl(fd, nix::libc::FIONREAD, &mut n) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let n = usize::try_from(n).map_err(std::io::Error::other)?;
        if n > 0 {
            return Ok(Waiting::Bytes(n));
        }
        let mut fds = [nix::libc::pollfd {
            fd,
            events: nix::libc::POLLIN,
            revents: 0,
        }];
        // SAFETY: one valid pollfd, zero timeout.
        let r = unsafe { nix::libc::poll(fds.as_mut_ptr(), 1, 0) };
        if r > 0 && fds[0].revents & nix::libc::POLLHUP != 0 {
            Ok(Waiting::Closed)
        } else {
            Ok(Waiting::Bytes(0))
        }
    }

    fn read_waiting(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::Read;
        let mut reader: &std::io::PipeReader = self;
        reader.read(buf)
    }
}

/// The read end of a new anonymous pipe as a [`PipeEnd`], for tests on
/// every platform: a POSIX pipe, or on Windows the `File` of the anonymous
/// pipe `PeekNamedPipe` reads, as a daemon's output is.
#[cfg(all(test, unix))]
pub(crate) type TestPipe = std::io::PipeReader;
/// See the Unix definition.
#[cfg(all(test, windows))]
pub(crate) type TestPipe = std::fs::File;

/// A new pipe's read end, as a [`TestPipe`], and its write end.
#[cfg(test)]
pub(crate) fn test_pipe() -> (TestPipe, std::io::PipeWriter) {
    let (reader, writer) = std::io::pipe().unwrap();
    #[cfg(windows)]
    let reader = std::fs::File::from(std::os::windows::io::OwnedHandle::from(reader));
    (reader, writer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::mpsc;

    fn spawn_pipe() -> (
        CountedPipe<TestPipe>,
        mpsc::Receiver<Vec<u8>>,
        std::io::PipeWriter,
    ) {
        let (reader, writer) = test_pipe();
        let (tx, rx) = mpsc::channel();
        let pipe = CountedPipe::spawn(reader, move |chunk| tx.send(chunk).is_ok()).unwrap();
        (pipe, rx, writer)
    }

    /// The count covers bytes still in the pipe and bytes the thread has
    /// handed on that the receiver has not taken, and only those.
    #[test]
    fn the_count_is_what_the_receiver_has_not_taken() {
        let (pipe, rx, mut writer) = spawn_pipe();
        assert_eq!(pipe.count(), Some(0));
        writer.write_all(&[b'x'; 100]).unwrap();
        // Whether or not the thread has read them yet, all 100 are counted.
        assert_eq!(pipe.count(), Some(100));
        let mut got = 0;
        while got < 100 {
            let chunk = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            got += chunk.len();
        }
        assert_eq!(got, 100);
        // Handed on but not yet taken.
        assert_eq!(pipe.count(), Some(100));
        pipe.handed_on(60);
        assert_eq!(pipe.count(), Some(40));
        pipe.handed_on(40);
        assert_eq!(pipe.count(), Some(0));
        pipe.handed_on(1);
        assert_eq!(
            pipe.count(),
            Some(0),
            "taking more than was counted saturates"
        );
    }

    /// Output arrives in order, in chunks of at most 8 KiB, and the thread
    /// ends, dropping the sink, when the write end closes.
    #[test]
    fn output_arrives_in_order_and_the_end_drops_the_sink() {
        let (pipe, rx, mut writer) = spawn_pipe();
        let data: Vec<u8> = (0..50_000u32).map(|i| (i % 251) as u8).collect();
        writer.write_all(&data).unwrap();
        drop(writer);
        let mut got = Vec::new();
        while let Ok(chunk) = rx.recv_timeout(Duration::from_secs(5)) {
            assert!(chunk.len() <= CHUNK, "a chunk of {} bytes", chunk.len());
            got.extend_from_slice(&chunk);
        }
        assert_eq!(got, data);
        assert_eq!(pipe.count(), Some(got.len()));
    }

    /// The thread reads at most a chunk at once, and a whole one when that
    /// much is waiting: with 20,000 bytes waiting before it starts, the
    /// first chunk is 8 KiB.
    #[test]
    fn a_chunk_is_8_kib_when_that_much_is_waiting() {
        let (reader, mut writer) = test_pipe();
        writer.write_all(&[b'y'; 20_000]).unwrap();
        let (tx, rx) = mpsc::channel();
        let _pipe = CountedPipe::spawn(reader, move |chunk| tx.send(chunk).is_ok()).unwrap();
        let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first.len(), 8 * 1024);
    }

    /// A pipe whose reads fail as `errors` says, in turn, then give `b"z"`
    /// once; it always reports one byte waiting.
    struct FailingReads {
        errors: Mutex<Vec<std::io::ErrorKind>>,
    }

    impl PipeEnd for FailingReads {
        fn waiting(&self) -> std::io::Result<Waiting> {
            Ok(Waiting::Bytes(1))
        }
        fn read_waiting(&self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.errors.lock().unwrap().pop() {
                Some(kind) => Err(kind.into()),
                None => {
                    buf[0] = b'z';
                    Ok(1)
                }
            }
        }
    }

    /// A read a signal interrupts is tried again; any other read error ends
    /// the thread, which drops the sink.
    #[test]
    fn an_interrupted_read_is_retried_and_another_error_ends_the_thread() {
        let (tx, rx) = mpsc::channel();
        let pipe = FailingReads {
            errors: Mutex::new(vec![std::io::ErrorKind::Interrupted]),
        };
        let counted = CountedPipe::spawn(pipe, move |chunk| tx.send(chunk).is_ok()).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), b"z");
        // The fake gives "z" for ever: the thread ends at its next send.
        drop(rx);
        drop(counted);

        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let pipe = FailingReads {
            errors: Mutex::new(vec![std::io::ErrorKind::BrokenPipe]),
        };
        let _counted = CountedPipe::spawn(pipe, move |chunk| tx.send(chunk).is_ok()).unwrap();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    /// A pipe that reports 5 bytes waiting, and whose read takes them out of
    /// the pipe when it starts, as a Windows `ReadFile` in progress does,
    /// then blocks until released.
    struct BlockingRead {
        started: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<mpsc::Receiver<()>>,
        taken: std::sync::atomic::AtomicBool,
    }

    impl PipeEnd for BlockingRead {
        fn waiting(&self) -> std::io::Result<Waiting> {
            if self.taken.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(Waiting::Bytes(0))
            } else {
                Ok(Waiting::Bytes(5))
            }
        }
        fn read_waiting(&self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.taken.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(started) = self.started.lock().unwrap().take() {
                started.send(()).unwrap();
            }
            let _ = self.release.lock().unwrap().recv();
            buf[..5].copy_from_slice(b"12345");
            Ok(5)
        }
    }

    /// A count made while the thread is in a read waits for it and counts
    /// its bytes, which are then in neither the pipe nor the queue;
    /// `count_within` gives up when the read takes too long.
    #[test]
    fn a_count_during_a_read_waits_for_it_and_includes_it() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let pipe = BlockingRead {
            started: Mutex::new(Some(started_tx)),
            release: Mutex::new(release_rx),
            taken: std::sync::atomic::AtomicBool::new(false),
        };
        let (tx, rx) = mpsc::channel();
        let counted = CountedPipe::spawn(pipe, move |chunk| tx.send(chunk).is_ok()).unwrap();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(counted.count_within(Duration::from_millis(50)), None);
        let counting = {
            let counted = counted.clone();
            std::thread::spawn(move || counted.count())
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !counting.is_finished(),
            "the count did not wait for the read"
        );
        release_tx.send(()).unwrap();
        assert_eq!(counting.join().unwrap(), Some(5));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), b"12345");
        assert_eq!(counted.count_within(Duration::from_secs(5)), Some(5));
        drop(rx);
        drop(release_tx);
    }

    /// `count_within` waits for a lock held briefly, and reads a poisoned
    /// lock's count, which is still right.
    #[test]
    fn count_within_waits_for_a_brief_lock_and_reads_a_poisoned_one() {
        let (pipe, _rx, mut writer) = spawn_pipe();
        writer.write_all(b"abc").unwrap();
        let shared = Arc::clone(&pipe.shared);
        let (held_tx, held_rx) = mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _read = shared.read.lock().unwrap();
            held_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(30));
        });
        held_rx.recv().unwrap();
        assert_eq!(pipe.count_within(Duration::from_secs(5)), Some(3));
        holder.join().unwrap();

        let shared = Arc::clone(&pipe.shared);
        let poisoner = std::thread::spawn(move || {
            let _read = shared.read.lock().unwrap();
            panic!("poison the count's lock");
        });
        assert!(poisoner.join().is_err());
        assert!(pipe.shared.read.is_poisoned());
        assert_eq!(pipe.count_within(Duration::from_millis(50)), Some(3));
        assert_eq!(pipe.count(), Some(3));
    }

    /// Taking bytes never waits behind the thread's read: `handed_on`
    /// returns while the thread is stuck in a read.
    #[test]
    fn handed_on_does_not_wait_for_a_read() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let pipe = BlockingRead {
            started: Mutex::new(Some(started_tx)),
            release: Mutex::new(release_rx),
            taken: std::sync::atomic::AtomicBool::new(false),
        };
        let (tx, _rx) = mpsc::channel();
        let counted = CountedPipe::spawn(pipe, move |chunk| tx.send(chunk).is_ok()).unwrap();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let taking = {
            let counted = counted.clone();
            std::thread::spawn(move || counted.handed_on(1))
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(taking.is_finished(), "handed_on waited for the read");
        release_tx.send(()).unwrap();
        taking.join().unwrap();
    }

    /// A sink whose receiver has gone ends the thread at its next chunk.
    #[test]
    fn a_refused_chunk_ends_the_thread() {
        let (reader, mut writer) = test_pipe();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let mut calls = 0;
        let _pipe = CountedPipe::spawn(reader, move |_| {
            calls += 1;
            let _keep = &done_tx;
            calls < 1
        })
        .unwrap();
        writer.write_all(b"one").unwrap();
        // The sink (and its `done_tx`) is dropped when the thread ends.
        assert!(matches!(
            done_rx.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    /// Output written after a count is not in it.
    #[test]
    fn bytes_written_after_a_count_are_not_in_it() {
        let (pipe, _rx, mut writer) = spawn_pipe();
        writer.write_all(b"before\n").unwrap();
        let counted = pipe.count();
        writer.write_all(b"after\n").unwrap();
        assert_eq!(counted, Some(7));
    }
}
