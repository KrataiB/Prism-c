use std::io::Write as _;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const PIPE_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

pub struct FfmpegChild(Child);

impl FfmpegChild {
    pub fn spawn(command: &mut Command) -> Result<Self, String> {
        command.spawn().map(Self).map_err(|e| {
            format!(
                "failed to start {}: {e}",
                command.get_program().to_string_lossy()
            )
        })
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.0.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.0.stdout.take()
    }

    pub fn finish(&mut self, stop: impl Fn() -> bool, timeout: Duration) -> Result<(), String> {
        drop(self.take_stdin());
        drop(self.take_stdout());
        let deadline = Instant::now() + timeout;
        loop {
            match self.0.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(status)) => return Err(format!("ffmpeg exited with {status}")),
                Ok(None) if stop() => {
                    self.0.kill().map_err(|e| format!("stopping ffmpeg: {e}"))?;
                    self.0.wait().map_err(|e| format!("reaping ffmpeg: {e}"))?;
                    return Ok(());
                }
                Ok(None) if Instant::now() >= deadline => {
                    return Err(format!("ffmpeg did not exit within {timeout:?}"));
                }
                Ok(None) => thread::sleep(POLL_INTERVAL),
                Err(e) => return Err(format!("waiting for ffmpeg: {e}")),
            }
        }
    }
}

impl Drop for FfmpegChild {
    fn drop(&mut self) {
        drop(self.take_stdin());
        drop(self.take_stdout());
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct FfmpegWriter {
    child: Option<FfmpegChild>,
    pipe: Option<mpsc::SyncSender<Vec<u8>>>,
    completed: mpsc::Receiver<(Vec<u8>, std::io::Result<()>)>,
    worker: Option<JoinHandle<()>>,
    buffer: Vec<u8>,
}

impl FfmpegWriter {
    pub fn spawn(command: &mut Command) -> Result<Self, String> {
        let mut child = FfmpegChild::spawn(command.stdin(Stdio::piped()))?;
        let mut input = child.take_stdin().ok_or("ffmpeg stdin unavailable")?;
        let (pipe, writes) = mpsc::sync_channel::<Vec<u8>>(1);
        let (written, completed) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            for data in writes {
                let result = input.write_all(&data);
                let failed = result.is_err();
                if written.try_send((data, result)).is_err() || failed {
                    break;
                }
            }
        });
        Ok(Self {
            child: Some(child),
            pipe: Some(pipe),
            completed,
            worker: Some(worker),
            buffer: Vec::new(),
        })
    }

    pub fn write(&mut self, parts: &[&[u8]], cancelled: &AtomicBool) -> Result<(), String> {
        if cancelled.load(Ordering::Relaxed) {
            return Err("ffmpeg pipe interrupted".to_owned());
        }
        self.buffer.clear();
        for part in parts {
            self.buffer.extend_from_slice(part);
        }
        self.pipe
            .as_ref()
            .ok_or("ffmpeg pipe closed")?
            .try_send(std::mem::take(&mut self.buffer))
            .map_err(|e| format!("ffmpeg pipe unavailable: {e}"))?;
        let deadline = Instant::now() + PIPE_TIMEOUT;
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Err("ffmpeg pipe interrupted".to_owned());
            }
            match self.completed.recv_timeout(POLL_INTERVAL) {
                Ok((buffer, result)) => {
                    self.buffer = buffer;
                    return result.map_err(|e| format!("ffmpeg stopped reading: {e}"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    return Err(format!("ffmpeg did not read video within {PIPE_TIMEOUT:?}"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("ffmpeg pipe closed".to_owned());
                }
            }
        }
    }

    pub fn finish(mut self, cancelled: &AtomicBool) -> Result<(), String> {
        drop(self.pipe.take());
        self.child
            .as_mut()
            .expect("owned FFmpeg child")
            .finish(|| cancelled.load(Ordering::Relaxed), PIPE_TIMEOUT)
    }
}

impl Drop for FfmpegWriter {
    fn drop(&mut self) {
        drop(self.pipe.take());
        // Killing the child releases a writer blocked inside the OS pipe.
        drop(self.child.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub type Check = (&'static str, bool, String);

fn check(name: &'static str, ok: bool, available: &str, required: &str) -> Check {
    (name, ok, if ok { available } else { required }.to_owned())
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

async fn probe(executable: &str, option: &str, timeout: Duration) -> Result<String, String> {
    use tokio::io::AsyncReadExt as _;

    const MAX_OUTPUT: u64 = 256 * 1024;
    let mut child = tokio::process::Command::new(executable)
        .args(["-hide_banner", option])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("'{executable}' not runnable: {e}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or("ffmpeg stdout unavailable")?
        .take(MAX_OUTPUT + 1);
    let result = tokio::time::timeout(timeout, async {
        let mut output = Vec::new();
        let length = stdout
            .read_to_end(&mut output)
            .await
            .map_err(|e| e.to_string())?;
        if length as u64 > MAX_OUTPUT {
            return Err(format!(
                "'{executable}' {option} exceeded {MAX_OUTPUT} output bytes"
            ));
        }
        let status = child.wait().await.map_err(|e| e.to_string())?;
        if !status.success() {
            return Err(format!("'{executable}' {option} failed: {status}"));
        }
        Ok(String::from_utf8_lossy(&output).into_owned())
    })
    .await;
    match result {
        Ok(Ok(output)) => Ok(output),
        failed => {
            drop(stdout);
            let _ = child.kill().await;
            failed.unwrap_or_else(|_| {
                Err(format!(
                    "'{executable}' {option} timed out after {timeout:?}"
                ))
            })
        }
    }
}

fn listed_format(list: &str, name: &str, flags: &str) -> bool {
    list.lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields
            .next()
            .is_some_and(|modes| flags.chars().all(|mode| modes.contains(mode)))
            && fields
                .next()
                .is_some_and(|names| names.split(',').any(|value| value == name))
    })
}

fn listed_protocol(list: &str, section: &str, name: &str) -> bool {
    list.lines()
        .skip_while(|line| line.trim() != section)
        .skip(1)
        .take_while(|line| !line.trim().ends_with(':'))
        .any(|line| line.trim() == name)
}

pub fn bridge_checks(executable: &str) -> Result<Vec<Check>, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|e| format!("starting ffmpeg probes: {e}"))?;
    let (protocols, formats, filters) = runtime.block_on(async {
        tokio::join!(
            probe(executable, "-protocols", PROBE_TIMEOUT),
            probe(executable, "-formats", PROBE_TIMEOUT),
            probe(executable, "-bsfs", PROBE_TIMEOUT),
        )
    });
    let protocols_list = protocols.as_deref().unwrap_or("");
    let formats_list = formats.as_deref().unwrap_or("");
    let h264 = filters
        .as_ref()
        .is_ok_and(|list| list.lines().any(|line| line.trim() == "h264_metadata"));
    let mpegts = listed_format(formats_list, "mpegts", "DE");
    let rtp = listed_protocol(protocols_list, "Output:", "rtp")
        && listed_protocol(protocols_list, "Output:", "udp")
        && listed_format(formats_list, "rtp", "E");
    let srt = listed_protocol(protocols_list, "Input:", "srt")
        && listed_protocol(protocols_list, "Output:", "srt")
        && listed_format(formats_list, "data", "DE");
    let pipe = listed_protocol(protocols_list, "Input:", "pipe")
        && listed_protocol(protocols_list, "Output:", "pipe");
    let ready = h264 && mpegts && pipe;
    let error = [protocols, formats, filters]
        .into_iter()
        .find_map(Result::err);
    let succeeded = error.is_none();
    Ok(vec![
        (
            "ffmpeg",
            succeeded,
            error.unwrap_or_else(|| executable.to_owned()),
        ),
        check(
            "H.264",
            h264,
            "h264_metadata available",
            "requires the h264_metadata bitstream filter",
        ),
        check(
            "MPEG-TS",
            mpegts && pipe,
            "MPEG-TS demuxing and muxing over pipe available",
            "requires MPEG-TS demuxing and muxing over pipe",
        ),
        check(
            "RTP",
            ready && rtp,
            "H.264 over RTP available",
            "requires H.264, MPEG-TS, RTP muxing, and RTP/UDP output",
        ),
        check(
            "SRT",
            ready && srt,
            "H.264 MPEG-TS over SRT available",
            "requires H.264, MPEG-TS, raw data format, and libsrt input/output (e.g. ffmpeg-full)",
        ),
    ])
}
