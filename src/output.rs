//! Standard output for commands whose reader may stop early.
//!
//! Rust ignores SIGPIPE, so `print!` panics when a reader such as `head -n1` closes the
//! pipe. `claudectl status` writes through [`print`] and ends through [`finish`]: a closed
//! reader ends the command as a success, and every other write failure stays an error.
//! Other commands still use `print!`; move one here when its output is read by scripts.

use std::fmt;
use std::io::{self, Write};

/// The reader closed its end of stdout. It has taken all the output it wants.
#[derive(Debug)]
pub struct ReaderClosed;

impl fmt::Display for ReaderClosed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the stdout reader closed the pipe")
    }
}

impl std::error::Error for ReaderClosed {}

/// Write `text` to stdout and flush it, so a failure surfaces here and not at exit.
pub fn print(text: &str) -> anyhow::Result<()> {
    write_to(&mut io::stdout().lock(), text)
}

fn write_to(out: &mut impl Write, text: &str) -> anyhow::Result<()> {
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Err(ReaderClosed.into()),
        Err(error) => Err(anyhow::Error::new(error).context("cannot write to stdout")),
    }
}

/// End a command: a closed stdout reader is early completion, not a failure.
pub fn finish(result: anyhow::Result<()>) -> anyhow::Result<()> {
    match result {
        Err(error) if error.is::<ReaderClosed>() => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Failing(io::ErrorKind);

    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(self.0.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_reader_finishes_as_success() {
        let result = write_to(&mut Failing(io::ErrorKind::BrokenPipe), "line\n");
        assert!(result.as_ref().unwrap_err().is::<ReaderClosed>());
        assert!(finish(result).is_ok());
    }

    #[test]
    fn other_write_failures_stay_errors() {
        let result = write_to(&mut Failing(io::ErrorKind::StorageFull), "line\n");
        let error = finish(result).unwrap_err();
        assert!(
            error.to_string().starts_with("cannot write to stdout"),
            "{error:#}"
        );
    }

    #[test]
    fn a_broken_pipe_outside_stdout_stays_an_error() {
        let socket = anyhow::Error::new(io::Error::from(io::ErrorKind::BrokenPipe));
        assert!(finish(Err(socket)).is_err());
    }

    #[test]
    fn full_output_reaches_the_reader() {
        let mut out = Vec::new();
        write_to(&mut out, "one\ntwo\n").unwrap();
        assert_eq!(out, b"one\ntwo\n");
    }
}
