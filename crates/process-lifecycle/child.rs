//! Owns termination of isolated child process groups. Both process supervisors
//! include this private module; callers use only `terminate_child`.
use std::process::Child;

/// Terminates a live child's group and reaps the child.
/// Example: `terminate_child(&mut child)` before releasing its pipe readers.
pub(crate) fn terminate_child(child: &mut Child) {
    terminate_child_with_signal(child, signal_process_group);
}

fn terminate_child_with_signal(child: &mut Child, signal_group: impl FnOnce(u32)) {
    // f434c98: a reaped child's PID may already name an unrelated process group.
    // Exclusive Child access keeps other waiters from reaping between poll and signal.
    if matches!(child.try_wait(), Ok(None)) {
        signal_group(child.id());
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn signal_process_group(process_id: u32) {
    #[cfg(unix)]
    // #105: descendants can retain pipes while their parent is still alive.
    unsafe {
        libc::kill(-(process_id as i32), libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = process_id;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{os::unix::process::CommandExt, process::Command};

    #[derive(Default)]
    struct RecordingGroupSignal {
        process_ids: Vec<u32>,
    }

    impl RecordingGroupSignal {
        fn send(&mut self, process_id: u32) {
            self.process_ids.push(process_id);
        }
    }

    #[test]
    fn reaped_child_never_signals_a_process_group() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .process_group(0)
            .spawn()
            .unwrap();
        assert!(child.wait().unwrap().success());
        let mut signal = RecordingGroupSignal::default();
        terminate_child_with_signal(&mut child, |pid| signal.send(pid));
        assert!(
            signal.process_ids.is_empty(),
            "reaped child signalled {:?}",
            signal.process_ids
        );
    }

    #[test]
    fn live_child_signals_its_process_group_and_is_reaped() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exec sleep 30"])
            .process_group(0)
            .spawn()
            .unwrap();
        let expected_pid = child.id();
        let mut signal = RecordingGroupSignal::default();
        terminate_child_with_signal(&mut child, |pid| signal.send(pid));
        assert_eq!(signal.process_ids, [expected_pid]);
        assert!(!child.try_wait().unwrap().unwrap().success());
    }

    #[test]
    fn live_child_termination_closes_descendant_stdout() {
        use std::{
            io::{BufRead, BufReader, Read},
            process::Stdio,
            sync::mpsc,
            time::Duration,
        };
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 30 & echo ready; wait"])
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        stdout.read_line(&mut ready).unwrap();
        assert_eq!(ready, "ready\n");
        terminate_child(&mut child);
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut remaining = String::new();
            sender.send(stdout.read_to_string(&mut remaining)).unwrap();
        });
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .unwrap(),
            0
        );
    }
}
