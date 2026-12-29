//! What `main.rs` prints goes through here: `println!` and `eprintln!` panic
//! when the write fails, and a reader may leave at any time
//! (`theca status | head`). `login`'s two questions write to stdout
//! themselves, ignoring a failed write.

use std::io::{ErrorKind, Write};
use std::sync::OnceLock;

/// The first failure to write standard output that wasn't its reader leaving.
static FAILED: OnceLock<std::io::Error> = OnceLock::new();

/// A line on standard output.
macro_rules! say {
    () => {
        say!("")
    };
    ($($line:tt)*) => {
        $crate::output::stdout(format_args!($($line)*))
    };
}

/// A line on standard error.
macro_rules! complain {
    ($($line:tt)*) => {
        $crate::output::stderr(format_args!($($line)*))
    };
}

/// The command goes on either way: its work isn't its output. A reader that
/// left wants no more; any other failure (a full disk) is kept for the end.
pub fn stdout(line: std::fmt::Arguments<'_>) {
    if let Err(e) = writeln!(std::io::stdout(), "{line}")
        && e.kind() != ErrorKind::BrokenPipe
    {
        let _ = FAILED.set(e);
    }
}

/// A failure is ignored: there is nowhere left to say it.
pub fn stderr(line: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// What kept standard output from being written, if anything did.
pub fn failure() -> Option<&'static std::io::Error> {
    FAILED.get()
}
