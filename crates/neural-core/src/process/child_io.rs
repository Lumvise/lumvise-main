//! Owns child lifetime and pipe threads. Callers supervise channel results under
//! their own deadline; no pipe read, write, or thread join may block the caller.
use std::io::{self, Read, Write};
use std::ops::{Deref, DerefMut};
use std::process::{Child, ChildStdin, Command};
use std::sync::mpsc::{self, Receiver};

pub(crate) struct SupervisedChild {
    child: Child,
    terminated: bool,
}

impl SupervisedChild {
    pub(crate) fn spawn(mut command: Command) -> io::Result<Self> {
        super::hide_console_window(&mut command);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        command.spawn().map(|child| Self {
            child,
            terminated: false,
        })
    }

    pub(crate) fn terminate(&mut self) {
        if self.terminated {
            return;
        }
        self.terminated = true;
        #[cfg(unix)]
        // #105: descendants can retain pipes after their parent exits.
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Deref for SupervisedChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.child
    }
}

impl DerefMut for SupervisedChild {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for SupervisedChild {
    fn drop(&mut self) {
        self.terminate();
    }
}

pub(crate) fn read_pipe(mut pipe: impl Read + Send + 'static) -> Receiver<io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
        let _ = sender.send(result);
    });
    receiver
}

pub(crate) fn write_stdin(
    mut pipe: ChildStdin,
    bytes: Vec<u8>,
) -> Receiver<io::Result<ChildStdin>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let result = pipe
            .write_all(&bytes)
            .and_then(|()| pipe.flush())
            .map(|()| pipe);
        let _ = sender.send(result);
    });
    receiver
}

/// Polls pipe completion without letting I/O outlive the caller's supervision.
pub(crate) fn await_pipe<T>(
    receiver: &Receiver<io::Result<T>>,
    command: &str,
    expected: &str,
    next_wait: impl Fn() -> crate::error::Result<std::time::Duration>,
) -> crate::error::Result<T> {
    loop {
        let result = match receiver.recv_timeout(next_wait()?) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(io::Error::other("pipe thread closed without a result"))
            }
        };
        return result.map_err(|source| crate::error::NeuralError::Io {
            value: command.into(),
            expected: expected.into(),
            source,
        });
    }
}
