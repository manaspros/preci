//! What preci's own stdin, stdout and stderr are, which a typed command gets as they are.

use std::fs::File;
use std::io::{IsTerminal, Seek, stderr, stdin, stdout};

#[cfg(unix)]
use std::os::fd::AsFd as AsStream;
#[cfg(windows)]
use std::os::windows::io::AsHandle as AsStream;

/// Whether a second try reads the same input as the first: there is none, or a person types it. What
/// came through a pipe or from a file has been read.
pub(crate) fn input_can_be_read_again() -> bool {
    stdin().is_terminal() || is_closed(&stdin()) || is_null(&stdin())
}

/// stdout and stderr before a try.
pub(crate) struct Output([Kind; 2]);

#[derive(PartialEq)]
enum Kind {
    /// A terminal, or nothing that keeps the output.
    Shown,
    /// Its length, and where the next output goes.
    File(u64, u64),
    /// A pipe. Nobody can tell what went through it.
    Unknown,
}

impl Kind {
    fn of(stream: &(impl AsStream + IsTerminal)) -> Kind {
        if stream.is_terminal() || is_closed(stream) || is_null(stream) {
            return Kind::Shown;
        }
        // Windows describes a pipe as if it were an empty file.
        if pipe_of(stream).is_some() {
            return Kind::Unknown;
        }
        // The copy shares its place in the file with the original.
        let file = copy(stream).filter(|f| f.metadata().is_ok_and(|m| m.is_file()));
        let state =
            file.and_then(|mut f| Some((f.metadata().ok()?.len(), f.stream_position().ok()?)));
        state.map_or(Kind::Unknown, |(length, place)| Kind::File(length, place))
    }
}

impl Output {
    pub(crate) fn now() -> Output {
        Output([Kind::of(&stdout()), Kind::of(&stderr())])
    }

    /// Whether nothing of a try can be left in either.
    pub(crate) fn is_untouched(&self) -> bool {
        !self.0.contains(&Kind::Unknown) && Output::now().0 == self.0
    }
}

/// The pipes behind stdin and stdout, see [`crate::budget::Typed`].
pub(crate) fn pipes() -> (Option<String>, Option<String>) {
    (pipe_of(&stdin()), pipe_of(&stdout()))
}

#[cfg(unix)]
fn copy(stream: &impl AsStream) -> Option<File> {
    stream.as_fd().try_clone_to_owned().ok().map(File::from)
}

#[cfg(windows)]
fn copy(stream: &impl AsStream) -> Option<File> {
    stream.as_handle().try_clone_to_owned().ok().map(File::from)
}

#[cfg(unix)]
fn is_closed(stream: &impl AsStream) -> bool {
    rustix::fs::fstat(stream.as_fd()).is_err()
}

#[cfg(windows)]
fn is_closed(stream: &impl AsStream) -> bool {
    use std::os::windows::io::AsRawHandle;
    stream.as_handle().as_raw_handle().is_null()
}

#[cfg(unix)]
fn is_null(stream: &impl AsStream) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let null = std::fs::metadata("/dev/null").map(|m| m.rdev());
    let this = copy(stream).and_then(|f| f.metadata().ok());
    this.is_some_and(|m| m.file_type().is_char_device() && null.is_ok_and(|n| n == m.rdev()))
}

/// A console and a port are such devices too, and keep nothing either.
#[cfg(windows)]
fn is_null(stream: &impl AsStream) -> bool {
    crate::win32::is_character_device(stream)
}

#[cfg(unix)]
fn pipe_of(stream: &impl AsStream) -> Option<String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let about = copy(stream)?.metadata().ok()?;
    let kind = about.file_type();
    (kind.is_fifo() || kind.is_socket()).then(|| match about.ino() {
        0 => String::new(),
        id => format!("{:x}:{id:x}", about.dev()),
    })
}

#[cfg(windows)]
fn pipe_of(stream: &impl AsStream) -> Option<String> {
    crate::win32::pipe_of(stream)
}
