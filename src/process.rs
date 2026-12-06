use std::{
    io::{self, PipeReader, Read},
    process::{Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

const STDERR_LIMIT: usize = 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(1);

pub(crate) struct CapturedOutput {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) stdout_exceeded: bool,
    pub(crate) timed_out: bool,
    pub(crate) cancelled: bool,
}

pub(crate) fn capture(
    command: &mut Command,
    timeout: Duration,
    max_stdout: usize,
) -> io::Result<CapturedOutput> {
    capture_cancellable(command, timeout, max_stdout, None)
}

pub(crate) fn capture_cancellable(
    command: &mut Command,
    timeout: Duration,
    max_stdout: usize,
    cancellation: Option<&AtomicBool>,
) -> io::Result<CapturedOutput> {
    let Some(timeout) = crate::deadline::effective(timeout) else {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "execution deadline exceeded",
        ));
    };
    let started = Instant::now();
    let (stdout, stdout_writer) = io::pipe()?;
    let (stderr, stderr_writer) = io::pipe()?;
    command.stdout(stdout_writer).stderr(stderr_writer);
    configure_process_group(command);
    let child = command.spawn();
    // Drop the parent's write handles so only the child and its descendants
    // can keep the pipes open.
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = child?;
    let stop = Arc::new(AtomicBool::new(false));
    let (reader_done, completed) = mpsc::channel();
    let stdout_reader = spawn_reader(stdout, max_stdout, Arc::clone(&stop), reader_done.clone());
    let stderr_reader = spawn_reader(stderr, STDERR_LIMIT, Arc::clone(&stop), reader_done);
    let mut readers_remaining = 2;
    let mut cancelled;
    let outcome = loop {
        cancelled = cancellation.is_some_and(|signal| signal.load(Ordering::Acquire));
        if cancelled || started.elapsed() >= timeout {
            break Ok(None);
        }
        // Keep the process-group leader unreaped while a descendant can still
        // hold a pipe open. Its PID then remains reserved until cleanup.
        if readers_remaining == 0 {
            match child.try_wait() {
                Ok(None) => {}
                outcome => break outcome,
            }
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if readers_remaining == 0 {
            thread::sleep(EXIT_POLL_INTERVAL.min(remaining));
        } else {
            match completed.recv_timeout(POLL_INTERVAL.min(remaining)) {
                Ok(()) => readers_remaining -= 1,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    break Err(io::Error::other("process output reader did not complete"));
                }
            }
        }
    };
    let timed_out = matches!(outcome, Ok(None)) && !cancelled;
    let status = match outcome {
        Ok(Some(status)) => Ok(status),
        outcome => {
            stop.store(true, Ordering::Release);
            kill_process_tree(&mut child);
            let status = child.wait();
            outcome.and(status)
        }
    };
    let stdout = stdout_reader.join();
    let stderr = stderr_reader.join();
    let status = status?;
    if timed_out || cancelled {
        return Ok(CapturedOutput {
            status,
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_exceeded: false,
            timed_out,
            cancelled,
        });
    }
    let (stdout, stdout_exceeded) =
        stdout.map_err(|_| io::Error::other("stdout reader thread panicked"))??;
    let (stderr, _) = stderr.map_err(|_| io::Error::other("stderr reader thread panicked"))??;
    Ok(CapturedOutput {
        status,
        stdout,
        stderr,
        stdout_exceeded,
        timed_out: false,
        cancelled: false,
    })
}

#[cfg(unix)]
fn configure_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // A separate group lets cancellation terminate grandchildren as well as the
    // shell/immediate child returned by Command::spawn.
    command.process_group(0);
}

#[cfg(not(unix))]
fn configure_process_group(_command: &mut Command) {}

#[cfg(unix)]
fn kill_process_tree(child: &mut std::process::Child) {
    if unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) } != 0 {
        let _ = child.kill();
    }
}

#[cfg(not(unix))]
fn kill_process_tree(child: &mut std::process::Child) {
    let _ = child.kill();
}

fn spawn_reader(
    pipe: PipeReader,
    limit: usize,
    stop: Arc<AtomicBool>,
    done: Sender<()>,
) -> thread::JoinHandle<io::Result<(Vec<u8>, bool)>> {
    thread::spawn(move || {
        let result = read_capped(pipe, limit, &stop);
        let _ = done.send(());
        result
    })
}

#[cfg(unix)]
fn read_pipe(pipe: &mut PipeReader, buffer: &mut [u8]) -> io::Result<usize> {
    use std::os::fd::AsRawFd;

    let mut descriptor = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // The descriptor remains open during poll. This thread is its only reader.
    match unsafe { libc::poll(&mut descriptor, 1, POLL_INTERVAL.as_millis() as libc::c_int) } {
        -1 => Err(io::Error::last_os_error()),
        0 => Err(io::ErrorKind::WouldBlock.into()),
        _ => pipe.read(buffer),
    }
}

#[cfg(not(any(unix, windows)))]
fn read_pipe(pipe: &mut PipeReader, buffer: &mut [u8]) -> io::Result<usize> {
    pipe.read(buffer)
}

#[cfg(windows)]
fn read_pipe(pipe: &mut PipeReader, buffer: &mut [u8]) -> io::Result<usize> {
    use std::{os::windows::io::AsRawHandle, ptr};
    use windows_sys::Win32::{Foundation::ERROR_BROKEN_PIPE, System::Pipes::PeekNamedPipe};

    // This thread is the pipe's only reader. Read at most the bytes already
    // available so a descendant holding the write handle cannot block us.
    let mut available = 0;
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            &mut available,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
            Ok(0)
        } else {
            Err(error)
        };
    }
    if available == 0 {
        thread::sleep(EXIT_POLL_INTERVAL);
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let count = buffer.len().min(available as usize);
    pipe.read(&mut buffer[..count])
}

fn read_capped(
    mut reader: PipeReader,
    limit: usize,
    stop: &AtomicBool,
) -> io::Result<(Vec<u8>, bool)> {
    let mut kept = Vec::new();
    let mut buffer = [0_u8; 8192];
    let mut exceeded = false;
    while !stop.load(Ordering::Acquire) {
        let count = match read_pipe(&mut reader, &mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error),
        };
        let remaining = limit.saturating_sub(kept.len());
        let retain = count.min(remaining);
        kept.extend_from_slice(&buffer[..retain]);
        exceeded |= retain < count;
    }
    Ok((kept, exceeded))
}
