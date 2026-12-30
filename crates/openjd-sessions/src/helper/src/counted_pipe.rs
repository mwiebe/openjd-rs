// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! A pipe read on a thread of its own that can say, at a daemon's exit, how
//! many bytes of the pipe's output the reader has not yet been given, with
//! every one of them already in the reader's queue.
//!
//! A daemon's exit read (RFC 0014, Template Schemas §4.6 item 4 case 2)
//! takes the bytes waiting in its output pipe when its process group has
//! been ended, read without waiting, and no byte written after that. POSIX
//! counts them with `FIONREAD` and reads them at once. On Windows an
//! anonymous pipe is read with blocking `ReadFile` calls, so this reader's
//! thread reads only bytes `PeekNamedPipe` reports waiting, and hands each
//! chunk to its sink under a lock, so that every byte it has read is
//! queued whenever the lock is free. When nothing is waiting it sleeps for
//! at most [`MAX_IDLE`] before it looks again.
//!
//! At the exit, [`CountedPipe::exit_count`] takes that lock, reads the pipe
//! dry once (the bytes `PeekNamedPipe` reports then, and no more) and
//! queues them, and returns the bytes not yet taken: all of them are then
//! in the queue, so the exit read takes them without waiting for anything.
//! The count waits for the lock at most while the thread finishes the one
//! look it is in, a read of bytes the pipe reported waiting.
//!
//! Both the Windows cross-user helper (`runner_win.rs`, through
//! [`take_at_exit`]) and openjd-sessions' same-user `run_subprocess`
//! (`subprocess.rs`, through `#[path]`) read a daemon's output through it.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// The first wait after the pipe was found empty. Each further empty look
/// doubles it, up to [`MAX_IDLE`], and output resets it.
const MIN_IDLE: Duration = Duration::from_millis(1);

/// The longest the thread sleeps between two looks at an empty pipe, so
/// output reaches the reader at most this much later than a blocking read
/// would give it.
pub const MAX_IDLE: Duration = Duration::from_millis(16);

/// The most the thread reads at once: the size of the chunks it hands on.
pub const CHUNK: usize = 8 * 1024;

/// What a look at the pipe found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waiting {
    /// This many bytes can be read at once.
    Bytes(usize),
    /// Every write end has closed and nothing is left to read.
    Closed,
}

/// What [`CountedPipe::exit_count`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitCount {
    /// Bytes the thread had read and handed on, and the receiver had not
    /// taken, when the count took the lock. They are already in hand: the
    /// instance's own output under Template Schemas §4.6 item 4 case 1, and
    /// not part of case 2's minimum.
    pub queued: usize,
    /// Bytes the count read from the pipe and handed on after them.
    pub read: usize,
}

impl ExitCount {
    /// All the bytes not yet taken: those queued and those the count read.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "the helper's Windows runner uses it; the session reads the two parts"
        )
    )]
    pub fn total(&self) -> usize {
        self.queued.saturating_add(self.read)
    }
}

/// The read end of a pipe, as [`CountedPipe`] uses it.
pub trait PipeEnd: Send + Sync + 'static {
    /// The bytes waiting in the pipe, or that it has closed.
    fn waiting(&self) -> std::io::Result<Waiting>;
    /// Read at most `buf.len()` bytes. Called only for bytes
    /// [`PipeEnd::waiting`] just reported, so it returns at once.
    fn read_waiting(&self, buf: &mut [u8]) -> std::io::Result<usize>;
}

/// Where the read chunks go, in order. It is called under the count's lock,
/// so it must never wait (an unbounded channel's `send`); it returns
/// `false` once its receiver has gone.
type Sink = Box<dyn FnMut(Vec<u8>) -> bool + Send>;

struct State {
    /// Bytes read from the pipe, in all, by the thread and by
    /// [`CountedPipe::exit_count`].
    read: usize,
    /// `None` once the pipe has ended or the receiver has gone: dropping it
    /// is how the receiver learns of the end.
    sink: Option<Sink>,
}

struct Shared<P> {
    pipe: P,
    /// The thread holds this lock across each look at the pipe: the read of
    /// what it reports waiting and the hand-off to the sink.
    state: Mutex<State>,
    /// Bytes the receiver has taken, in all. An atomic, so that taking
    /// bytes never waits behind the thread's read.
    handed: AtomicUsize,
    /// Set while [`CountedPipe::exit_count`] waits for the lock: the thread
    /// takes it again only once this is clear, so a flood cannot hold the
    /// count past the one look the thread is in.
    count_wanted: AtomicBool,
    /// The thread reads no more while this many bytes it handed on are not
    /// yet taken, so a slow receiver holds the child back at its pipe
    /// rather than growing memory.
    cap: usize,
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

/// What one look of the thread did.
enum Look {
    /// It read and handed on this many bytes.
    Read,
    /// Nothing was waiting, the receiver is behind by the cap, or a signal
    /// interrupted the read.
    Idle,
    /// The pipe ended, a read failed, or the receiver has gone: the sink is
    /// dropped and the thread ends.
    End,
}

impl<P: PipeEnd> CountedPipe<P> {
    /// Start a thread that reads `pipe` and gives each chunk it reads to
    /// `sink`, in order, until the pipe closes, a read fails, or `sink`
    /// returns `false` (its receiver has gone); the sink is then dropped,
    /// which is how the receiver learns of the end. `sink` is called under
    /// the count's lock and must never wait. The thread reads no more while
    /// `cap` bytes it handed on are not yet taken. The receiver calls
    /// [`CountedPipe::handed_on`] for each byte it takes.
    pub fn spawn(
        pipe: P,
        cap: usize,
        sink: impl FnMut(Vec<u8>) -> bool + Send + 'static,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            pipe,
            state: Mutex::new(State {
                read: 0,
                sink: Some(Box::new(sink)),
            }),
            handed: AtomicUsize::new(0),
            count_wanted: AtomicBool::new(false),
            cap,
        });
        let thread_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("counted-pipe-reader".into())
            .spawn(move || {
                let mut buf = vec![0u8; CHUNK];
                let mut idle = MIN_IDLE;
                loop {
                    // Every handle has gone: nobody will take or count
                    // more, so the thread ends and closes the pipe, though
                    // a writer still holds it.
                    if Arc::strong_count(&thread_shared) == 1 {
                        return;
                    }
                    if thread_shared.count_wanted.load(Ordering::SeqCst) {
                        std::thread::sleep(MIN_IDLE);
                        continue;
                    }
                    match thread_shared.look(&mut buf) {
                        Look::Read => idle = MIN_IDLE,
                        Look::Idle => {
                            std::thread::sleep(idle);
                            idle = (idle * 2).min(MAX_IDLE);
                        }
                        Look::End => return,
                    }
                }
            })?;
        Ok(Self { shared })
    }

    /// The bytes of the pipe's output the receiver has not yet taken, each
    /// already handed to the sink, for a daemon's exit read (see the module
    /// docs), as those queued before the count and those it read. Under the count's lock it reads the pipe dry once: the bytes
    /// [`PipeEnd::waiting`] reports then, and no more, handed to the sink
    /// in order after everything the thread handed on, and at most `max_read`
    /// of them: the rest stays in the pipe, not counted, so the work and the
    /// memory a count costs are bounded whatever the pipe reports. It looks
    /// again before each read and reads no more than the pipe then reports.
    /// Where the pipe cannot be asked, or a read of it fails, the bytes left
    /// in it are not read and not counted. It never waits for output; it
    /// waits for the lock only while the thread finishes the look it is in.
    pub fn exit_count(&self, max_read: usize) -> ExitCount {
        self.shared.count_wanted.store(true, Ordering::SeqCst);
        let mut guard = self.shared.lock_state();
        self.shared.count_wanted.store(false, Ordering::SeqCst);
        let state = &mut *guard;
        let queued = self.shared.pending(state.read);
        let mut read = 0usize;
        let mut left = match self.shared.pipe.waiting() {
            Ok(Waiting::Bytes(n)) => n.min(max_read),
            Ok(Waiting::Closed) | Err(_) => 0,
        };
        while left > 0 {
            let Some(sink) = state.sink.as_mut() else {
                break;
            };
            // Look again before each read and read no more than the pipe
            // reports now, so a byte that went away since the first look
            // (on Windows, a killed writer's pending write) is not waited
            // for.
            let now = match self.shared.pipe.waiting() {
                Ok(Waiting::Bytes(n)) => n,
                Ok(Waiting::Closed) | Err(_) => 0,
            };
            let want = left.min(now).min(CHUNK);
            if want == 0 {
                break;
            }
            let mut chunk = vec![0u8; want];
            let n = match self.shared.pipe.read_waiting(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            chunk.truncate(n);
            left = left.saturating_sub(n);
            read = read.saturating_add(n);
            state.read = state.read.saturating_add(n);
            if !sink(chunk) {
                state.sink = None;
            }
        }
        ExitCount { queued, read }
    }

    /// The bytes of the pipe's output the receiver has not yet taken: those
    /// read and not handed on, and those waiting in the pipe. `None` when
    /// the pipe cannot be asked.
    #[cfg(test)]
    pub fn count(&self) -> Option<usize> {
        let state = self.shared.lock_state();
        let pending = self.shared.pending(state.read);
        match self.shared.pipe.waiting() {
            Ok(Waiting::Bytes(n)) => Some(pending.saturating_add(n)),
            Ok(Waiting::Closed) => Some(pending),
            Err(_) => None,
        }
    }

    /// The pipe end, for tests that look at it.
    #[cfg(test)]
    #[allow(dead_code, reason = "only openjd-sessions' tests use it")]
    pub fn pipe_end(&self) -> &P {
        &self.shared.pipe
    }

    /// The receiver has taken `n` bytes of what was handed on. It never
    /// waits, even while the thread is in a read.
    pub fn handed_on(&self, n: usize) {
        self.shared.handed.fetch_add(n, Ordering::SeqCst);
    }
}

impl<P: PipeEnd> Shared<P> {
    fn lock_state(&self) -> MutexGuard<'_, State> {
        // A poisoned lock holds a count that is still right: nothing panics
        // between reading the pipe and adding to it.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The bytes handed on and not yet taken, given the bytes `read` in all.
    fn pending(&self, read: usize) -> usize {
        read.saturating_sub(self.handed.load(Ordering::SeqCst))
    }

    /// One look at the pipe and, when bytes are waiting and the receiver is
    /// less than the cap behind, one read of them and their hand-off, all
    /// under the count's lock.
    fn look(&self, buf: &mut [u8]) -> Look {
        let mut state = self.lock_state();
        let state = &mut *state;
        let Some(sink) = state.sink.as_mut() else {
            return Look::End;
        };
        if self.pending(state.read) >= self.cap {
            return Look::Idle;
        }
        let waiting = match self.pipe.waiting() {
            Ok(Waiting::Bytes(n)) => n,
            Ok(Waiting::Closed) | Err(_) => {
                state.sink = None;
                return Look::End;
            }
        };
        if waiting == 0 {
            return Look::Idle;
        }
        let want = waiting.min(buf.len());
        match self.pipe.read_waiting(&mut buf[..want]) {
            Ok(n) if n > 0 => {
                state.read = state.read.saturating_add(n);
                if sink(buf[..n].to_vec()) {
                    Look::Read
                } else {
                    state.sink = None;
                    Look::End
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Look::Idle,
            Ok(_) | Err(_) => {
                state.sink = None;
                Look::End
            }
        }
    }
}

/// Frames one stream's bytes into lines, as the helper's `LineFramer` does.
pub trait Frame {
    /// Take `chunk`, calling `emit` with each line a newline in it ends.
    fn push_chunk(&mut self, chunk: &[u8], emit: &mut dyn FnMut(String));
}

/// The stream index [`take_at_exit`] reads as the daemon's own output.
pub const STDOUT: usize = 0;
/// The stream index [`take_at_exit`] reads as late lines.
pub const STDERR: usize = 1;

/// The Windows cross-user helper's exit read of a daemon (`runner_win.rs`,
/// Template Schemas §4.6 item 4 case 2), once what is left of its process
/// tree is ended and each pipe's [`CountedPipe::exit_count`] has queued its
/// bytes. `counts` are those counts, for [`STDOUT`] and [`STDERR`], and
/// `minimum` the one each count was taken with; `next` gives the next
/// queued chunk and its stream, without waiting, or `None` when the queue
/// is empty. For each stream it frames the first bytes up to its count's
/// total and no byte past it: each [`STDERR`] line is sent as late
/// (`send(line, true)`), and each [`STDOUT`] line as the daemon's own
/// (`send(line, false)`), at most stdout's queued bytes plus `minimum` of
/// them. The queued bytes are in hand (case 1) and the count read at most
/// `minimum` more, so no valid count passes that cap, since each line
/// takes at least its newline. Past the cap the lines of the chunk it falls
/// in are not sent, no later chunk of stdout is framed, and stderr still
/// is. A part after the last newline stays in its framer for the caller.
/// Nothing here waits.
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "the helper's Windows runner uses it; openjd-sessions includes this file for CountedPipe"
    )
)]
pub fn take_at_exit<F: Frame>(
    counts: [ExitCount; 2],
    minimum: usize,
    mut next: impl FnMut() -> Option<(usize, Vec<u8>)>,
    framers: &mut [F; 2],
    mut send: impl FnMut(&str, bool),
) {
    let mut lines = counts[STDOUT].queued.saturating_add(minimum);
    let mut remaining = counts.map(|c| c.total());
    while remaining.iter().any(|&r| r > 0) {
        let Some((stream, chunk)) = next() else {
            return;
        };
        let take = chunk.len().min(remaining[stream]);
        remaining[stream] -= take;
        if stream == STDERR {
            framers[STDERR].push_chunk(&chunk[..take], &mut |line| send(&line, true));
            continue;
        }
        let mut stop = false;
        framers[STDOUT].push_chunk(&chunk[..take], &mut |line| {
            if lines > 0 {
                lines -= 1;
                send(&line, false);
            } else {
                stop = true;
            }
        });
        if stop {
            remaining[STDOUT] = 0;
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

    /// A cap no test reaches.
    const NO_CAP: usize = usize::MAX;

    fn spawn_pipe(
        cap: usize,
    ) -> (
        CountedPipe<TestPipe>,
        mpsc::Receiver<Vec<u8>>,
        std::io::PipeWriter,
    ) {
        let (reader, writer) = test_pipe();
        let (tx, rx) = mpsc::channel();
        let pipe = CountedPipe::spawn(reader, cap, move |chunk| tx.send(chunk).is_ok()).unwrap();
        (pipe, rx, writer)
    }

    /// Every chunk queued now, taken without waiting.
    fn queued(rx: &mpsc::Receiver<Vec<u8>>) -> Vec<u8> {
        let mut got = Vec::new();
        while let Ok(chunk) = rx.try_recv() {
            got.extend_from_slice(&chunk);
        }
        got
    }

    /// The count covers bytes still in the pipe and bytes the thread has
    /// handed on that the receiver has not taken, and only those.
    #[test]
    fn the_count_is_what_the_receiver_has_not_taken() {
        let (pipe, rx, mut writer) = spawn_pipe(NO_CAP);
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
        let (pipe, rx, mut writer) = spawn_pipe(NO_CAP);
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
        // At the end of the pipe the exit count reads nothing more.
        assert_eq!(pipe.exit_count(NO_CAP).total(), got.len());
    }

    /// The thread reads at most a chunk at once, and a whole one when that
    /// much is waiting: with 20,000 bytes waiting before it starts, the
    /// first chunk is 8 KiB.
    #[test]
    fn a_chunk_is_8_kib_when_that_much_is_waiting() {
        let (reader, mut writer) = test_pipe();
        writer.write_all(&[b'y'; 20_000]).unwrap();
        let (tx, rx) = mpsc::channel();
        let _pipe =
            CountedPipe::spawn(reader, NO_CAP, move |chunk| tx.send(chunk).is_ok()).unwrap();
        let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first.len(), 8 * 1024);
    }

    /// The exit count queues every byte it counts: with 30,000 bytes written
    /// just before it, whether or not the thread has looked yet, the count
    /// is 30,000 and the queue holds exactly those bytes, in order, taken
    /// without waiting.
    #[test]
    fn the_exit_count_queues_every_byte_it_counts() {
        for _ in 0..20 {
            let (pipe, rx, mut writer) = spawn_pipe(NO_CAP);
            let data: Vec<u8> = (0..30_000u32).map(|i| (i % 249) as u8).collect();
            writer.write_all(&data).unwrap();
            assert_eq!(pipe.exit_count(NO_CAP).total(), data.len());
            assert_eq!(queued(&rx), data);
        }
    }

    /// The exit count reads the pipe dry once: a byte written after it is
    /// neither counted nor queued by it.
    #[test]
    fn bytes_written_after_the_exit_count_are_not_in_it() {
        let (pipe, rx, mut writer) = spawn_pipe(NO_CAP);
        writer.write_all(b"before\n").unwrap();
        let counted = pipe.exit_count(NO_CAP).total();
        writer.write_all(b"after\n").unwrap();
        assert_eq!(counted, 7);
        let got = queued(&rx);
        assert_eq!(&got[..7], b"before\n");
    }

    /// The thread reads no more while the cap's worth it handed on is not
    /// taken, so the rest stays in the pipe; the exit count still reads it
    /// all, past the cap. With a cap of one byte, 100 bytes are read, 100
    /// more stay in the pipe, and the exit count queues all 200.
    #[test]
    fn the_cap_holds_the_thread_back_but_not_the_exit_count() {
        let (pipe, rx, mut writer) = spawn_pipe(1);
        writer.write_all(&[b'a'; 100]).unwrap();
        let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first, vec![b'a'; 100]);
        writer.write_all(&[b'b'; 100]).unwrap();
        // Let the thread look several times: it reads nothing.
        std::thread::sleep(MAX_IDLE * 4);
        assert!(rx.try_recv().is_err(), "the thread read past its cap");
        assert_eq!(pipe.exit_count(NO_CAP).total(), 200);
        assert_eq!(queued(&rx), vec![b'b'; 100]);
        // Once the receiver takes what was handed on, the thread reads again.
        pipe.handed_on(200);
        writer.write_all(b"c").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), b"c");
    }

    /// Once every handle has gone the thread ends, dropping the sink and the
    /// pipe, though the cap holds it back and a writer still holds the pipe
    /// open.
    #[test]
    fn the_thread_ends_when_every_handle_has_gone() {
        let (pipe, rx, mut writer) = spawn_pipe(1);
        writer.write_all(b"held back").unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            b"held back"
        );
        writer.write_all(b"more").unwrap();
        drop(pipe);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    /// A pipe that reports 1,000,000 bytes waiting, less what it has given,
    /// and gives each read what it asks: more than any pipe the thread is
    /// let read before the count.
    struct Big {
        given: AtomicUsize,
    }

    impl PipeEnd for Big {
        fn waiting(&self) -> std::io::Result<Waiting> {
            Ok(Waiting::Bytes(
                1_000_000 - self.given.load(Ordering::SeqCst),
            ))
        }
        fn read_waiting(&self, buf: &mut [u8]) -> std::io::Result<usize> {
            buf.fill(b'g');
            self.given.fetch_add(buf.len(), Ordering::SeqCst);
            Ok(buf.len())
        }
    }

    /// The exit count reads at most its bound of the pipe: with 1,000,000
    /// bytes reported and a bound of 70,000, it queues exactly 70,000 and
    /// returns that count, and the rest stays in the pipe.
    #[test]
    fn the_exit_count_reads_at_most_its_bound() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        // A cap of 0 keeps the thread from reading at all.
        let counted = CountedPipe::spawn(
            Big {
                given: AtomicUsize::new(0),
            },
            0,
            move |c| tx.send(c).is_ok(),
        )
        .unwrap();
        assert_eq!(counted.exit_count(70_000).total(), 70_000);
        assert_eq!(queued(&rx).len(), 70_000);
        assert_eq!(
            counted.shared.pipe.given.load(Ordering::SeqCst),
            70_000,
            "the count read past its bound"
        );
    }

    /// The thread reads no more once exactly the cap's worth is handed on and
    /// not taken: with a cap of 100 and 100 bytes handed on, a later write
    /// stays in the pipe.
    #[test]
    fn the_cap_holds_the_thread_back_at_exactly_the_cap() {
        let (pipe, rx, mut writer) = spawn_pipe(100);
        writer.write_all(&[b'a'; 100]).unwrap();
        let mut got = 0;
        while got < 100 {
            got += rx.recv_timeout(Duration::from_secs(5)).unwrap().len();
        }
        writer.write_all(b"b").unwrap();
        std::thread::sleep(MAX_IDLE * 4);
        assert!(rx.try_recv().is_err(), "the thread read at its cap");
        pipe.handed_on(1);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), b"b");
    }

    /// The exit count tells the bytes queued before it from those it read:
    /// with 100 bytes handed on and not taken, held back by a cap of one
    /// byte, and 50 more in the pipe, it finds 100 queued and 50 read.
    #[test]
    fn the_exit_count_tells_queued_bytes_from_those_it_read() {
        let (pipe, rx, mut writer) = spawn_pipe(1);
        writer.write_all(&[b'q'; 100]).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap().len(), 100);
        writer.write_all(&[b'r'; 50]).unwrap();
        assert_eq!(
            pipe.exit_count(NO_CAP),
            ExitCount {
                queued: 100,
                read: 50
            }
        );
        assert_eq!(queued(&rx), vec![b'r'; 50]);
    }

    /// A pipe that reports `n` bytes waiting on every look and gives them at
    /// once, for ever: a flood the thread never finds empty.
    struct Flood {
        n: usize,
    }

    impl PipeEnd for Flood {
        fn waiting(&self) -> std::io::Result<Waiting> {
            Ok(Waiting::Bytes(self.n))
        }
        fn read_waiting(&self, buf: &mut [u8]) -> std::io::Result<usize> {
            buf.fill(b'f');
            Ok(buf.len())
        }
    }

    /// Under a flood the thread never sleeps, yet the exit count gets the
    /// lock after the look the thread is in, reads the 100 bytes the pipe
    /// reports, and returns.
    #[test]
    fn the_exit_count_is_not_held_off_by_a_flood() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let pipe = CountedPipe::spawn(Flood { n: 100 }, 10_000, move |chunk| {
            tx.send(chunk).is_ok()
        })
        .unwrap();
        // Let the flood start.
        let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        pipe.handed_on(first.len());
        for _ in 0..50 {
            let started = std::time::Instant::now();
            let counted = pipe.exit_count(NO_CAP).total();
            assert!(started.elapsed() < Duration::from_secs(2));
            assert!(counted >= 100);
            let got = queued(&rx);
            assert!(
                got.len() >= counted,
                "{} queued, {counted} counted",
                got.len()
            );
            pipe.handed_on(got.len());
        }
        drop(rx);
    }

    /// A pipe that reports a byte waiting but whose read gives none, the end
    /// of the pipe: the thread ends and drops the sink rather than hand on
    /// an empty chunk.
    struct EmptyRead;

    impl PipeEnd for EmptyRead {
        fn waiting(&self) -> std::io::Result<Waiting> {
            Ok(Waiting::Bytes(1))
        }
        fn read_waiting(&self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }

    /// A read that gives no bytes ends the thread, which hands on nothing.
    #[test]
    fn a_read_of_no_bytes_ends_the_thread() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let _counted =
            CountedPipe::spawn(EmptyRead, NO_CAP, move |chunk| tx.send(chunk).is_ok()).unwrap();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    /// A flood whose every read takes 2 ms under the count's lock, and which
    /// counts the reads its reader thread makes.
    struct SlowFlood {
        thread_reads: AtomicUsize,
    }

    impl PipeEnd for SlowFlood {
        fn waiting(&self) -> std::io::Result<Waiting> {
            Ok(Waiting::Bytes(10))
        }
        fn read_waiting(&self, buf: &mut [u8]) -> std::io::Result<usize> {
            if std::thread::current().name() == Some("counted-pipe-reader") {
                self.thread_reads.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(2));
            }
            buf.fill(b'w');
            Ok(buf.len())
        }
    }

    /// The thread lets an exit count have the lock after the look it is in:
    /// though its next look would start at once, it reads at most twice
    /// between the two loads around each count (the look the count waits
    /// for, and one that starts after the count returns).
    #[test]
    fn the_thread_yields_the_lock_to_an_exit_count() {
        let pipe = Arc::new(SlowFlood {
            thread_reads: AtomicUsize::new(0),
        });
        struct Shared(Arc<SlowFlood>);
        impl PipeEnd for Shared {
            fn waiting(&self) -> std::io::Result<Waiting> {
                self.0.waiting()
            }
            fn read_waiting(&self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0.read_waiting(buf)
            }
        }
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let counted = CountedPipe::spawn(Shared(Arc::clone(&pipe)), NO_CAP, move |c| {
            tx.send(c).is_ok()
        })
        .unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        for _ in 0..50 {
            let before = pipe.thread_reads.load(Ordering::SeqCst);
            counted.exit_count(NO_CAP).total();
            let during = pipe.thread_reads.load(Ordering::SeqCst) - before;
            assert!(
                during <= 2,
                "the thread read {during} times while the count waited"
            );
        }
        drop(rx);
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
        let counted =
            CountedPipe::spawn(pipe, NO_CAP, move |chunk| tx.send(chunk).is_ok()).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), b"z");
        // The fake gives "z" for ever: the thread ends at its next send.
        drop(rx);
        drop(counted);

        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let pipe = FailingReads {
            errors: Mutex::new(vec![std::io::ErrorKind::BrokenPipe]),
        };
        let _counted =
            CountedPipe::spawn(pipe, NO_CAP, move |chunk| tx.send(chunk).is_ok()).unwrap();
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

    impl BlockingRead {
        fn new(started: mpsc::Sender<()>, release: mpsc::Receiver<()>) -> Self {
            Self {
                started: Mutex::new(Some(started)),
                release: Mutex::new(release),
                taken: std::sync::atomic::AtomicBool::new(false),
            }
        }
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

    /// An exit count made while the thread is in a read waits for that look
    /// to end and counts its bytes, which are then queued.
    #[test]
    fn an_exit_count_during_a_read_waits_for_it_and_includes_it() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let counted = CountedPipe::spawn(
            BlockingRead::new(started_tx, release_rx),
            NO_CAP,
            move |chunk| tx.send(chunk).is_ok(),
        )
        .unwrap();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let counting = {
            let counted = counted.clone();
            std::thread::spawn(move || counted.exit_count(NO_CAP).total())
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !counting.is_finished(),
            "the count did not wait for the read"
        );
        release_tx.send(()).unwrap();
        assert_eq!(counting.join().unwrap(), 5);
        assert_eq!(queued(&rx), b"12345");
        drop(release_tx);
    }

    /// The exit count reads a poisoned lock's count, which is still right.
    #[test]
    fn the_exit_count_reads_a_poisoned_lock() {
        let (pipe, rx, mut writer) = spawn_pipe(NO_CAP);
        writer.write_all(b"abc").unwrap();
        let shared = Arc::clone(&pipe.shared);
        let poisoner = std::thread::spawn(move || {
            let _state = shared.state.lock().unwrap();
            panic!("poison the count's lock");
        });
        assert!(poisoner.join().is_err());
        assert!(pipe.shared.state.is_poisoned());
        assert_eq!(pipe.exit_count(NO_CAP).total(), 3);
        assert_eq!(queued(&rx), b"abc");
    }

    /// Taking bytes never waits behind the thread's read: `handed_on`
    /// returns while the thread is stuck in a read.
    #[test]
    fn handed_on_does_not_wait_for_a_read() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (tx, _rx) = mpsc::channel();
        let counted = CountedPipe::spawn(
            BlockingRead::new(started_tx, release_rx),
            NO_CAP,
            move |chunk| tx.send(chunk).is_ok(),
        )
        .unwrap();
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

    /// A sink whose receiver has gone ends the thread at its next chunk, and
    /// the exit count then reads no more.
    #[test]
    fn a_refused_chunk_ends_the_thread() {
        let (reader, mut writer) = test_pipe();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let mut calls = 0;
        let pipe = CountedPipe::spawn(reader, NO_CAP, move |_| {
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
        writer.write_all(b"two").unwrap();
        assert_eq!(
            pipe.exit_count(NO_CAP).total(),
            3,
            "only the refused chunk is counted"
        );
    }

    /// The exit count, when its own hand-off is refused, stops reading.
    #[test]
    fn the_exit_count_stops_when_its_receiver_has_gone() {
        let (reader, mut writer) = test_pipe();
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        // A cap of 0 keeps the thread from reading at all.
        let pipe = CountedPipe::spawn(reader, 0, move |chunk| tx.send(chunk).is_ok()).unwrap();
        drop(rx);
        writer.write_all(&vec![b'q'; CHUNK + 10]).unwrap();
        assert_eq!(pipe.exit_count(NO_CAP).total(), CHUNK);
        assert_eq!(
            pipe.exit_count(NO_CAP).total(),
            CHUNK,
            "nothing more is read"
        );
    }

    /// A pipe whose first look reports 300 bytes and every later look 100:
    /// bytes that went away between two looks, as a killed writer's pending
    /// write does on Windows. Each read gives what it is asked for and
    /// counts the bytes it gave.
    struct Shrinking {
        looks: AtomicUsize,
        given: AtomicUsize,
    }

    impl PipeEnd for Shrinking {
        fn waiting(&self) -> std::io::Result<Waiting> {
            let look = self.looks.fetch_add(1, Ordering::SeqCst);
            let given = self.given.load(Ordering::SeqCst);
            let reported: usize = if look == 0 { 300 } else { 100 };
            Ok(Waiting::Bytes(reported.saturating_sub(given)))
        }
        fn read_waiting(&self, buf: &mut [u8]) -> std::io::Result<usize> {
            buf.fill(b's');
            self.given.fetch_add(buf.len(), Ordering::SeqCst);
            Ok(buf.len())
        }
    }

    /// The exit count looks again before each read: with 300 bytes
    /// reported at its first look and 100 at the next, it reads the 100 and
    /// stops, rather than read for bytes that went away.
    #[test]
    fn the_exit_count_reads_no_more_than_the_pipe_reports_now() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let pipe = Shrinking {
            looks: AtomicUsize::new(0),
            given: AtomicUsize::new(0),
        };
        // A cap of 0 keeps the thread from looking at the pipe at all.
        let counted = CountedPipe::spawn(pipe, 0, move |c| tx.send(c).is_ok()).unwrap();
        assert_eq!(counted.exit_count(NO_CAP).total(), 100);
        assert_eq!(queued(&rx), vec![b's'; 100]);
    }

    /// Splits at newlines, as the helper's `LineFramer` does.
    #[derive(Default)]
    struct Lines(Vec<u8>);

    impl Frame for Lines {
        fn push_chunk(&mut self, chunk: &[u8], emit: &mut dyn FnMut(String)) {
            for &b in chunk {
                if b == b'\n' {
                    emit(String::from_utf8(std::mem::take(&mut self.0)).unwrap());
                } else {
                    self.0.push(b);
                }
            }
        }
    }

    /// Runs [`take_at_exit`] over `chunks`, with counts that read their
    /// bytes and queued none, and returns what it sent and the chunks it
    /// left in the queue. With nothing queued the line cap is `minimum`.
    fn take(
        counts: [usize; 2],
        chunks: &[(usize, &str)],
        minimum: usize,
    ) -> (Vec<(String, bool)>, [Lines; 2], usize) {
        take_counted(
            counts.map(|read| ExitCount { queued: 0, read }),
            chunks,
            minimum,
        )
    }

    /// [`take`] with each count's two parts given.
    fn take_counted(
        counts: [ExitCount; 2],
        chunks: &[(usize, &str)],
        minimum: usize,
    ) -> (Vec<(String, bool)>, [Lines; 2], usize) {
        let mut queue: std::collections::VecDeque<_> = chunks
            .iter()
            .map(|(s, c)| (*s, c.as_bytes().to_vec()))
            .collect();
        let mut framers = [Lines::default(), Lines::default()];
        let mut sent = Vec::new();
        take_at_exit(
            counts,
            minimum,
            || queue.pop_front(),
            &mut framers,
            |line, late| sent.push((line.to_string(), late)),
        );
        (sent, framers, queue.len())
    }

    fn own(s: &str) -> (String, bool) {
        (s.to_string(), false)
    }

    fn late(s: &str) -> (String, bool) {
        (s.to_string(), true)
    }

    /// Each stream is framed up to its count and no further, stdout's lines
    /// as the daemon's own and stderr's as late; a part after the last
    /// counted newline stays in the framer, and chunks past both counts
    /// stay queued.
    #[test]
    fn take_at_exit_frames_each_stream_up_to_its_count() {
        let (sent, framers, left) = take(
            [6, 4],
            &[
                (STDOUT, "a\nb"),
                (STDERR, "e\nf"),
                (STDOUT, "\ncX\n"),
                (STDERR, "g\n"),
                (STDOUT, "after\n"),
            ],
            usize::MAX,
        );
        assert_eq!(sent, [own("a"), late("e"), own("b")]);
        assert_eq!(framers[STDOUT].0, b"cX");
        assert_eq!(framers[STDERR].0, b"fg");
        assert_eq!(left, 1);
    }

    /// Past the line cap no more of stdout is framed, and stderr still is.
    #[test]
    fn take_at_exit_stops_stdout_at_its_line_cap_and_reads_stderr_on() {
        let (sent, _, left) = take([8, 4], &[(STDOUT, "1\n2\n3\n4\n"), (STDERR, "e\nf\n")], 2);
        assert_eq!(sent, [own("1"), own("2"), late("e"), late("f")]);
        assert_eq!(left, 0);
    }

    /// Once the cap is reached no later stdout chunk is framed: with a cap
    /// of one line, "1\n2\n" then "3" counted on stdout and "e\n" on stderr
    /// queued after them, only `1` is sent of stdout, stderr's `e` is still
    /// sent, and "3" never reaches the framer.
    #[test]
    fn take_at_exit_frames_no_stdout_chunk_after_its_line_cap() {
        let (sent, framers, left) = take(
            [5, 2],
            &[(STDOUT, "1\n2\n"), (STDOUT, "3"), (STDERR, "e\n")],
            1,
        );
        assert_eq!(sent, [own("1"), late("e")]);
        assert!(framers[STDOUT].0.is_empty(), "{:?}", framers[STDOUT].0);
        assert_eq!(left, 0);
    }

    /// The line cap is stdout's queued bytes plus the minimum: with 4 bytes
    /// queued ("1\n2\n") and 6 read ("3\n4\n5\n") at a minimum of 0, four
    /// lines are sent and the fifth is not. A cap of the minimum alone would
    /// send none, a cap of every counted byte or no cap all five, and a cap
    /// that counted stderr's queued bytes too would send five. The count
    /// reads more than the minimum, which no real count does, since only
    /// such a count can pass the cap.
    #[test]
    fn take_at_exit_caps_stdout_at_its_queued_bytes_plus_the_minimum() {
        let (sent, _, left) = take_counted(
            [
                ExitCount { queued: 4, read: 6 },
                ExitCount { queued: 2, read: 0 },
            ],
            &[(STDOUT, "1\n2\n"), (STDERR, "e\n"), (STDOUT, "3\n4\n5\n")],
            0,
        );
        assert_eq!(sent, [own("1"), own("2"), late("e"), own("3"), own("4")]);
        assert_eq!(left, 0);
    }

    /// With the helper's minimum, every line of a full queue of short lines
    /// is sent: with 2 MiB of 10-byte lines queued on stdout and a marker
    /// deep in it, the marker is sent and no line is lost, though there are
    /// three times as many lines as the minimum.
    #[test]
    fn take_at_exit_with_the_runners_minimum_sends_every_queued_line() {
        let mut out = b"012345678\n".repeat(200_000);
        out[1_500_000..1_500_010].copy_from_slice(b"MARKER!!!\n");
        let queued = out.len();
        let mut queue: std::collections::VecDeque<_> =
            out.chunks(CHUNK).map(|c| (STDOUT, c.to_vec())).collect();
        let mut framers = [Lines::default(), Lines::default()];
        let mut sent = 0usize;
        let mut marker = false;
        take_at_exit(
            [
                ExitCount { queued, read: 0 },
                ExitCount { queued: 0, read: 0 },
            ],
            65_536,
            || queue.pop_front(),
            &mut framers,
            |line, late| {
                assert!(!late);
                sent += 1;
                marker |= line == "MARKER!!!";
            },
        );
        assert_eq!(sent, 200_000);
        assert!(marker);
    }

    /// With less queued than counted it takes what is queued and returns,
    /// without waiting; with nothing counted it takes nothing.
    #[test]
    fn take_at_exit_returns_when_the_queue_is_empty() {
        let (sent, _, _) = take([100, 100], &[(STDOUT, "a\n"), (STDERR, "b\n")], 9);
        assert_eq!(sent, [own("a"), late("b")]);
        let (sent, _, left) = take([0, 0], &[(STDOUT, "a\n")], 9);
        assert!(sent.is_empty());
        assert_eq!(left, 1);
    }

    /// The helper's exit read end to end on real pipes: two `CountedPipe`s
    /// share one queue, each exit count queues its pipe's bytes, and
    /// [`take_at_exit`] takes exactly those, without waiting: none of the
    /// output written after the counts is sent.
    #[test]
    fn the_helper_exit_read_takes_the_counted_bytes_of_both_pipes() {
        let (tx, rx) = mpsc::channel::<(usize, Vec<u8>)>();
        let (out_reader, mut out) = test_pipe();
        let (err_reader, mut err) = test_pipe();
        let tx_out = tx.clone();
        let out_count = CountedPipe::spawn(out_reader, NO_CAP, move |c| {
            tx_out.send((STDOUT, c)).is_ok()
        })
        .unwrap();
        let err_count =
            CountedPipe::spawn(err_reader, NO_CAP, move |c| tx.send((STDERR, c)).is_ok()).unwrap();
        out.write_all(b"one\ntwo\nthr").unwrap();
        err.write_all(b"warn\n").unwrap();
        let counts = [out_count.exit_count(NO_CAP), err_count.exit_count(NO_CAP)];
        assert_eq!(counts.map(|c| c.total()), [11, 5]);
        out.write_all(b"ee\nlate\n").unwrap();
        err.write_all(b"later\n").unwrap();
        let mut framers = [Lines::default(), Lines::default()];
        let mut sent = Vec::new();
        let pipes = [&out_count, &err_count];
        take_at_exit(
            counts,
            NO_CAP,
            || {
                rx.try_recv()
                    .ok()
                    .inspect(|(s, c)| pipes[*s].handed_on(c.len()))
            },
            &mut framers,
            |line, late| sent.push((line.to_string(), late)),
        );
        let mut sorted = sent.clone();
        sorted.sort();
        assert_eq!(sorted, [own("one"), own("two"), late("warn")]);
        assert_eq!(framers[STDOUT].0, b"thr");
    }
}
