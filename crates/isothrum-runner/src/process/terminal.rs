//! A tool's input as a terminal of its own (a pseudo-terminal), for a tool that reads its input
//! from a terminal only: the given text is typed into it, and it stays open until the tool exits
//! (its other end closed then, not before: a tool reading it would see its input end).
//!
//! The terminal is raw (no line editing, no echo), so the text reaches the tool as it is, however
//! long its lines. It is typed from a thread of its own: a terminal holds little, and the tool
//! takes it as it reads.

use std::io::Write as _;
use std::os::fd::OwnedFd;
use std::process::Stdio;

use nix::sys::termios::{SetArg, cfmakeraw, tcgetattr, tcsetattr};
use process_wrap::tokio::ChildWrapper;

/// A terminal's end this side keeps: what is typed in, until the tool exits.
#[derive(Debug)]
pub(super) struct Terminal {
    /// The terminal's controlling end.
    master: OwnedFd,
}

impl Terminal {
    /// A raw terminal, and its other end as a tool's input.
    ///
    /// # Errors
    ///
    /// As opening the terminal or setting it raw fails.
    pub(super) fn open() -> std::io::Result<(Terminal, Stdio)> {
        let pty = nix::pty::openpty(None, None)?;
        let mut mode = tcgetattr(&pty.slave)?;
        cfmakeraw(&mut mode);
        tcsetattr(&pty.slave, SetArg::TCSANOW, &mode)?;
        Ok((Terminal { master: pty.master }, Stdio::from(pty.slave)))
    }

    /// `child`, started with this terminal as its input, with `text` typed into it: the
    /// terminal stays open as long as the child is held.
    ///
    /// # Errors
    ///
    /// As the terminal's end can't be shared with the thread that types.
    pub(super) fn typed(self, child: Box<dyn ChildWrapper>, text: String) -> std::io::Result<Box<dyn ChildWrapper>> {
        let mut typing = std::fs::File::from(self.master.try_clone()?);
        std::thread::spawn(move || {
            if let Err(e) = typing.write_all(text.as_bytes()) {
                tracing::debug!(error = %e, "a tool's terminal closed before its input was typed");
            }
        });
        Ok(Box::new(WithTerminal { child, _terminal: self }))
    }
}

/// A child holding its terminal open: the terminal closes when the child is dropped.
#[derive(Debug)]
struct WithTerminal {
    /// The child.
    child: Box<dyn ChildWrapper>,
    /// Its terminal, held.
    _terminal: Terminal,
}

impl ChildWrapper for WithTerminal {
    fn inner(&self) -> &dyn ChildWrapper {
        &*self.child
    }

    fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
        &mut *self.child
    }

    fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
        self.child
    }
}
