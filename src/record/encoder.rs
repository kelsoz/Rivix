//! Keep the child handle on a thread which never blocks writing video or audio.
use std::{
    io::Read,
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const POLL: Duration = Duration::from_millis(20);
pub(super) const FLUSH: Duration = Duration::from_secs(5);

fn terminate(mut child: Child) {
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        thread::sleep(POLL);
    }
    // Don't hold the HUD open even if the OS hasn't completed termination.
    // The reaper retains ownership of this process, never a recycled PID.
    thread::spawn(move || {
        let _ = child.wait();
    });
}

pub(super) fn supervise(
    mut child: Child,
    stop: &AtomicBool,
    video: &JoinHandle<u64>,
    grace: Duration,
) -> Result<ExitStatus, String> {
    let mut deadline = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                stop.store(true, Ordering::Release);
                return Ok(status);
            }
            Err(e) => {
                stop.store(true, Ordering::Release);
                terminate(child);
                return Err(e.to_string());
            }
            Ok(None) => {}
        }
        if video.is_finished() || stop.load(Ordering::Acquire) {
            stop.store(true, Ordering::Release);
            if Instant::now() >= *deadline.get_or_insert_with(|| Instant::now() + grace) {
                terminate(child);
                return Err("FFmpeg shutdown timed out".into());
            }
        }
        thread::sleep(POLL);
    }
}

// A named-pipe server can still be waiting in ConnectNamedPipe even after
// FFmpeg has exited. Retry cancellation across the stop-check/syscall race.
pub(super) fn finish<T>(worker: JoinHandle<T>, deadline: Instant) -> Option<T> {
    #[cfg(windows)]
    let cancel_after = Instant::now() + Duration::from_millis(50);
    while !worker.is_finished() {
        if Instant::now() >= deadline {
            return None;
        }
        #[cfg(windows)]
        if Instant::now() >= cancel_after {
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::{Foundation::HANDLE, System::IO::CancelSynchronousIo};
            // SAFETY: worker owns the thread handle for the entire call.
            unsafe {
                let _ = CancelSynchronousIo(HANDLE(worker.as_raw_handle()));
            }
        }
        thread::sleep(POLL);
    }
    worker.join().ok()
}

// Bound memory even for a long recording; drain to EOF to avoid backpressure.
pub(super) fn tail(mut reader: impl Read) -> String {
    let mut bytes = Vec::new();
    let mut buf = [0; 8192];
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
        if bytes.len() > 65536 {
            bytes.drain(..bytes.len() - 65536);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

pub(super) fn probe(mut cmd: Command, stop: &AtomicBool) -> bool {
    let Ok(mut child) = cmd
        .args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let stdout = child.stdout.take().expect("piped stdout");
    let reader = thread::spawn(move || tail(stdout));
    let deadline = Instant::now() + Duration::from_secs(3);
    let success = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if !stop.load(Ordering::Acquire) && Instant::now() < deadline => {
                thread::sleep(POLL)
            }
            _ => {
                terminate(child);
                break false;
            }
        }
    };
    let text = finish(reader, Instant::now() + Duration::from_millis(300));
    success && text.is_some_and(|s| s.contains("h264_nvenc"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn encoder_fixture_for_teardown() {
        match std::env::var("RIVIX_FAKE_ENCODER").as_deref() {
            Ok("hang") => thread::sleep(Duration::from_secs(15)),
            Ok("flush") => {
                let mut bytes = Vec::new();
                std::io::stdin().read_to_end(&mut bytes).unwrap();
                assert_eq!(bytes, b"frame");
            }
            _ => {}
        }
    }

    fn fixture(mode: &str) -> Child {
        Command::new(std::env::current_exe().unwrap())
            .arg("encoder_fixture_for_teardown")
            .env("RIVIX_FAKE_ENCODER", mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    fn normal_stop_allows_encoder_to_flush_after_eof() {
        let mut child = fixture("flush");
        let mut stdin = child.stdin.take().unwrap();
        let video = thread::spawn(move || {
            stdin.write_all(b"frame").unwrap();
            1
        });
        assert!(
            supervise(child, &AtomicBool::new(true), &video, FLUSH)
                .unwrap()
                .success()
        );
        assert_eq!(video.join().unwrap(), 1);
    }

    #[test]
    fn stuck_stdin_cannot_prevent_stop() {
        let mut child = fixture("hang");
        let mut stdin = child.stdin.take().unwrap();
        let video = thread::spawn(move || {
            let frame = [0; 65536];
            while stdin.write_all(&frame).is_ok() {}
            0
        });
        let start = Instant::now();
        let result = supervise(
            child,
            &AtomicBool::new(true),
            &video,
            Duration::from_millis(150),
        );
        assert!(result.unwrap_err().contains("timed out"));
        assert_eq!(
            finish(video, Instant::now() + Duration::from_secs(1)),
            Some(0)
        );
        assert!(start.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn encoder_exit_while_paused_signals_workers() {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let video = thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                thread::sleep(POLL);
            }
            0
        });
        assert!(
            supervise(fixture("exit"), &stop, &video, FLUSH)
                .unwrap()
                .success()
        );
        assert!(stop.load(Ordering::Acquire));
        assert_eq!(
            finish(video, Instant::now() + Duration::from_secs(1)),
            Some(0)
        );
    }
    #[test]
    fn diagnostic_tail_is_bounded() {
        let data = format!("{}last", "x".repeat(200_000));
        let text = tail(data.as_bytes());
        assert_eq!(text.len(), 65536);
        assert!(text.ends_with("last"));
    }
}
