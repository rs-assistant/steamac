//! Host → guest root jobs the session agent cannot do itself:
//! - `compact-disk <id>`: fstrim /home so virtio-blk DISCARD punches holes in the Mac's sparse
//!   steamos.img (`fx-compact-disk.path` → `fx-compact-disk.service` → `/usr/lib/steamac/compact-disk`);
//! - `reclaim-memory <id>`: drop the clean page cache and compact memory so free page reporting
//!   gives whole 2 MiB blocks back to the Mac (`fx-reclaim-memory.path` → `.service` →
//!   `/usr/lib/steamac/reclaim-memory`).
//!
//! The agent drops a request file; systemd's path unit starts the root oneshot, which writes a
//! result file this module polls. One worker runs the jobs in order.
//!
//! Replies on fx.progress: `<job>-ok <id> <detail>` / `<job>-failed <id> <reason>`.

use std::fs;
use std::io::{self, Write};
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::port::Port;

/// A root job: its host command (the reply prefix), the files its path unit watches and writes,
/// how long to wait, how long it may wait in the queue behind another job (`None`: no limit),
/// and the details of a result without one.
struct Job {
    name: &'static str,
    request: &'static str,
    result: &'static str,
    timeout: Duration,
    max_queued: Option<Duration>,
    ok: &'static str,
    failed: &'static str,
}

static JOBS: [Job; 2] = [
    Job {
        name: "compact-disk",
        request: "compact-request",
        result: "compact-result",
        timeout: Duration::from_secs(15 * 60),
        max_queued: None,
        ok: "trimmed",
        failed: "fstrim failed",
    },
    Job {
        name: "reclaim-memory",
        request: "reclaim-request",
        result: "reclaim-result",
        timeout: Duration::from_secs(2 * 60),
        // Asked while no game ran: behind a long fstrim, a game may have started since.
        max_queued: Some(Duration::from_secs(30)),
        ok: "reclaimed",
        failed: "reclaim failed",
    },
];

pub struct Compact {
    tx: mpsc::Sender<(&'static Job, String, Instant)>,
    replies: mpsc::Receiver<String>,
    wake_r: RawFd,
}

impl Compact {
    pub fn new() -> Self {
        let (tx, requests) = mpsc::channel::<(&'static Job, String, Instant)>();
        let (reply, replies) = mpsc::channel();
        let mut fds = [-1; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } < 0 {
            fds = [-1; 2];
        }
        let wake = fds[1];
        std::thread::spawn(move || {
            for (job, id, queued) in requests {
                let outcome = if expired(job, queued, Instant::now()) {
                    Err(io::Error::new(io::ErrorKind::TimedOut, "expired in the queue"))
                } else {
                    run(job, &id)
                };
                let line = match outcome {
                    Ok(detail) => format!("{}-ok {id} {detail}", job.name),
                    Err(error) => {
                        let reason = error.to_string().replace('\n', " ");
                        eprintln!("fx-progress: {} {id}: {reason}", job.name);
                        format!("{}-failed {id} {reason}", job.name)
                    }
                };
                let _ = reply.send(line);
                unsafe { libc::write(wake, b"x".as_ptr().cast(), 1) };
            }
            unsafe { libc::close(wake) };
        });
        Self { tx, replies, wake_r: fds[0] }
    }

    /// `cmd` is a job's host command (`compact-disk`, `reclaim-memory`).
    pub fn request(&self, cmd: &str, id: &str) {
        let Some(job) = JOBS.iter().find(|j| j.name == cmd) else { return };
        if id.is_empty() || id.len() > 32 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            eprintln!("fx-progress: ignoring malformed {cmd} request");
            return;
        }
        let _ = self.tx.send((job, id.into(), Instant::now()));
    }

    pub fn wake_fd(&self) -> RawFd {
        self.wake_r
    }

    pub fn pump(&self, port: &mut Port) {
        let mut bytes = [0u8; 64];
        while unsafe { libc::read(self.wake_r, bytes.as_mut_ptr().cast(), bytes.len()) } > 0 {}
        for reply in self.replies.try_iter() {
            port.send(&reply);
        }
    }
}

impl Drop for Compact {
    fn drop(&mut self) {
        unsafe { libc::close(self.wake_r) };
    }
}

fn runtime_dir() -> PathBuf {
    PathBuf::from("/home/steamos/.local/share/steamac")
}

/// The job waited in the queue longer than it may.
fn expired(job: &Job, queued: Instant, now: Instant) -> bool {
    job.max_queued.is_some_and(|max| now.saturating_duration_since(queued) > max)
}

fn run(job: &Job, id: &str) -> io::Result<String> {
    let dir = runtime_dir();
    fs::create_dir_all(&dir)?;
    let req = dir.join(job.request);
    let res = dir.join(job.result);
    let _ = fs::remove_file(&res);
    clear_non_file(&req)?;
    // The path unit fires on the request's existence (PathExists=): publish it complete, by
    // renaming a written and closed file in the same directory.
    let tmp = dir.join(format!("{}.tmp", job.request));
    clear_non_file(&tmp)?;
    {
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).open(&tmp)?;
        f.write_all(id.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &req)?;

    let deadline = Instant::now() + job.timeout;
    loop {
        if let Ok(text) = fs::read_to_string(&res) {
            let _ = fs::remove_file(&res);
            if let Some(result) = parse_result(job, id, text.trim()) {
                return result;
            }
        }
        if Instant::now() >= deadline {
            let _ = fs::remove_file(&req);
            return Err(io::Error::new(io::ErrorKind::TimedOut, format!("timed out waiting for {}", job.name)));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Anything but a regular file at the request path (a directory, symlink or FIFO another session
/// process left there) is removed first: the root helper refuses such a request, and before it
/// also removed it a leftover directory kept fx-compact-disk.path re-triggering a failing
/// service until systemd's start limit stopped Reclaim Disk Space until the next boot. A
/// directory at the request path would also make the rename below fail.
fn clear_non_file(path: &std::path::Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(path),
        Ok(m) if !m.is_file() => fs::remove_file(path),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn parse_result(job: &Job, id: &str, text: &str) -> Option<io::Result<String>> {
    let mut parts = text.splitn(3, ' ');
    let status = parts.next().unwrap_or_default();
    let got_id = parts.next().unwrap_or_default();
    let detail = parts.next().unwrap_or_default();
    if got_id != id {
        return None;
    }
    Some(match status {
        "ok" => Ok(if detail.is_empty() { job.ok.into() } else { detail.into() }),
        "failed" => Err(io::Error::new(
            io::ErrorKind::Other,
            if detail.is_empty() { job.failed } else { detail },
        )),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, format!("bad result {text:?}"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    static DISK: &Job = &JOBS[0];
    static MEMORY: &Job = &JOBS[1];

    #[test]
    fn parse_ok() {
        assert_eq!(parse_result(DISK, "abc", "ok abc /home: 1.2 GiB").unwrap().unwrap(), "/home: 1.2 GiB");
        assert_eq!(parse_result(DISK, "abc", "ok abc").unwrap().unwrap(), "trimmed");
        assert_eq!(parse_result(MEMORY, "abc", "ok abc MemFree 812 -> 4120 MiB").unwrap().unwrap(),
                   "MemFree 812 -> 4120 MiB");
    }

    #[test]
    fn parse_failed() {
        assert!(parse_result(DISK, "abc", "failed abc permission denied").unwrap().is_err());
        assert_eq!(parse_result(MEMORY, "abc", "failed abc").unwrap().unwrap_err().to_string(), "reclaim failed");
    }

    #[test]
    fn non_file_request_paths_are_cleared() {
        let base = std::env::temp_dir().join(format!("fx-compact-clear-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let dir = base.join("req-dir");
        fs::create_dir_all(dir.join("nested")).unwrap();
        clear_non_file(&dir).unwrap();
        assert!(fs::symlink_metadata(&dir).is_err());
        let link = base.join("req-link");
        let target = base.join("target");
        fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        clear_non_file(&link).unwrap();
        assert!(fs::symlink_metadata(&link).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        let file = base.join("req-file");
        fs::write(&file, b"id\n").unwrap();
        clear_non_file(&file).unwrap();
        assert!(file.is_file());
        clear_non_file(&base.join("missing")).unwrap();
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn stale_result_keeps_waiting() {
        assert!(parse_result(DISK, "new", "ok old trimmed").is_none());
        assert!(parse_result(DISK, "new", "failed old fstrim-failed").is_none());
        assert!(parse_result(DISK, "new", "ok new trimmed").unwrap().is_ok());
    }

    #[test]
    fn queued_reclaim_expires() {
        let t = Instant::now();
        assert!(!expired(MEMORY, t, t + Duration::from_secs(30)));
        assert!(expired(MEMORY, t, t + Duration::from_secs(31)));
        assert!(!expired(DISK, t, t + Duration::from_secs(3600)));
    }

    #[test]
    fn request_is_published_by_rename() {
        let dir = std::env::temp_dir().join(format!("fx-compact-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join(format!("{}.tmp", MEMORY.request));
        let req = dir.join(MEMORY.request);
        fs::write(&tmp, "abc\n").unwrap();
        assert!(!req.exists());
        fs::rename(&tmp, &req).unwrap();
        assert_eq!(fs::read_to_string(&req).unwrap(), "abc\n");
        assert!(!tmp.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn jobs_by_command() {
        assert!(JOBS.iter().any(|j| j.name == "compact-disk" && j.request == "compact-request"));
        assert!(JOBS.iter().any(|j| j.name == "reclaim-memory" && j.request == "reclaim-request"
                                && j.result == "reclaim-result"));
    }
}
