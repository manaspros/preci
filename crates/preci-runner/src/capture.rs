//! Output capture: a check's stdout and stderr share one OS pipe, so the log holds them in the
//! order the tool wrote them. A reader thread copies the pipe to the log file in fixed-size
//! chunks and hands each chunk to the async side through a bounded channel. Memory use stays
//! at a few chunks however much a check prints.

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::mpsc;

const CHUNK: usize = 64 * 1024;
/// Chunks in flight between the reader thread and the event emitter.
const QUEUE: usize = 8;
/// A line longer than this is split, so one huge unterminated line cannot grow without bound.
const MAX_LINE: usize = 64 * 1024;
/// So much of the output is kept when the log can't take it.
const MOST_LOST: usize = 4 * 1024 * 1024;

/// The output from the moment on at which the disk was too full for the log. `None`: the log has
/// all of it.
#[derive(Clone, Default)]
pub(crate) struct Lost(Arc<Mutex<Option<Vec<u8>>>>);

impl Lost {
    fn has_begun(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn add(&self, bytes: &[u8]) {
        let mut lost = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let lost = lost.get_or_insert_default();
        lost.extend_from_slice(bytes);
        if lost.len() > MOST_LOST {
            // The end is what says why a check failed.
            lost.drain(..lost.len() - MOST_LOST / 2);
        }
    }

    pub fn take(&self) -> Option<Vec<u8>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

pub(crate) fn create(log: &Path) -> std::io::Result<File> {
    #[cfg(debug_assertions)]
    if std::env::var("PRECI_TEST_LOG_BYTES").is_ok_and(|v| v == "none") {
        return Err(ErrorKind::StorageFull.into());
    }
    File::create(log)
}

/// Test hook (debug builds only): a disk that has room for so many bytes of each log, or for no
/// log at all (`none`).
#[cfg(debug_assertions)]
pub(crate) struct Log {
    file: File,
    room: Option<usize>,
}

#[cfg(debug_assertions)]
pub(crate) fn on_its_disk(file: File) -> Log {
    let room = std::env::var("PRECI_TEST_LOG_BYTES");
    let room = room.ok().and_then(|v| v.parse().ok());
    Log { file, room }
}

#[cfg(not(debug_assertions))]
pub(crate) fn on_its_disk(file: File) -> File {
    file
}

#[cfg(debug_assertions)]
impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Some(room) = &mut self.room {
            *room = room
                .checked_sub(bytes.len())
                .ok_or(ErrorKind::StorageFull)?;
        }
        self.file.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// Start copying `pipe` to `log`. The receiver yields each chunk as read, then closes at EOF.
/// The log gets the raw bytes; the chunks are for line events. What the log
/// can't take for want of space goes to `lost`.
pub(crate) fn start(
    mut pipe: os_pipe::PipeReader,
    mut log: impl Write + Send + 'static,
    lost: Lost,
) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel(QUEUE);
    std::thread::spawn(move || {
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            // When the log is gone (disk full, dir removed), keep draining so the tool is never
            // blocked on a full pipe; events still flow.
            if lost.has_begun() {
                lost.add(&buf[..n]);
            } else if let Err(e) = log.write_all(&buf[..n])
                && no_space(&e)
            {
                lost.add(&buf[..n]);
            }
            if tx.blocking_send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
        let _ = log.flush();
    });
    rx
}

pub(crate) fn no_space(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded)
}

/// Splits a byte stream into lines for [`RunEvent::Line`](crate::RunEvent). Decoding is lossy;
/// the log file keeps the raw bytes.
#[derive(Default)]
pub(crate) struct LineSplitter {
    buf: Vec<u8>,
}

impl LineSplitter {
    pub fn push(&mut self, chunk: &[u8], emit: &mut impl FnMut(String)) {
        let mut rest = chunk;
        while !rest.is_empty() {
            if let Some(i) = rest.iter().position(|&b| b == b'\n') {
                self.buf.extend_from_slice(&rest[..i]);
                self.flush(emit);
                rest = &rest[i + 1..];
            } else {
                let take = rest.len().min(MAX_LINE - self.buf.len());
                self.buf.extend_from_slice(&rest[..take]);
                rest = &rest[take..];
                if self.buf.len() >= MAX_LINE {
                    self.flush(emit);
                }
            }
        }
    }

    /// True when bytes of an unterminated line are waiting.
    pub fn pending(&self) -> bool {
        !self.buf.is_empty()
    }

    /// Emit whatever is left as a final line.
    pub fn finish(&mut self, emit: &mut impl FnMut(String)) {
        if !self.buf.is_empty() {
            self.flush(emit);
        }
    }

    fn flush(&mut self, emit: &mut impl FnMut(String)) {
        if self.buf.last() == Some(&b'\r') {
            self.buf.pop();
        }
        emit(String::from_utf8_lossy(&self.buf).into_owned());
        self.buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(chunks: &[&[u8]]) -> Vec<String> {
        let mut s = LineSplitter::default();
        let mut out = Vec::new();
        for c in chunks {
            s.push(c, &mut |l| out.push(l));
        }
        s.finish(&mut |l| out.push(l));
        out
    }

    struct Full;

    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(ErrorKind::StorageFull.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_log_on_a_full_disk_is_noticed_and_the_output_still_arrives() {
        for (full, words) in [(true, &b"No space left on device\n"[..]), (false, b"x\n")] {
            let (pipe, mut writer) = os_pipe::pipe().unwrap();
            let lost = Lost::default();
            let mut chunks = match full {
                true => start(pipe, Full, lost.clone()),
                false => start(pipe, Vec::new(), lost.clone()),
            };
            writer.write_all(words).unwrap();
            drop(writer);
            assert_eq!(chunks.blocking_recv().unwrap(), words);
            assert!(chunks.blocking_recv().is_none());
            assert_eq!(lost.take(), full.then(|| words.to_vec()));
        }
    }

    #[test]
    fn lines_split_across_chunks_and_crlf() {
        assert_eq!(split(&[b"ab", b"c\r\nd\n", b"\ne"]), ["abc", "d", "", "e"]);
    }

    #[test]
    fn invalid_utf8_is_replaced() {
        assert_eq!(split(&[b"a\xffb\n"]), ["a\u{FFFD}b"]);
    }

    #[test]
    fn overlong_lines_are_cut() {
        let big = vec![b'x'; MAX_LINE * 2 + 5];
        let lines = split(&[&big]);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].len(), MAX_LINE);
        assert_eq!(lines[2].len(), 5);
    }
}
