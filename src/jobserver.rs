use crate::core::{compute_jobserver_delta, compute_leaked_tokens};
use crate::paths::ensure_runtime_dir;
use crate::protocol::JobserverStatus;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use nix::unistd::mkfifo;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// GNU Make 4.4 FIFO jobserver (`--jobserver-auth=fifo:<path>`) with dynamic token sizing
/// and dead-holder token recovery.
pub struct FifoJobserver {
    path: PathBuf,
    read_fd: OwnedFd,
    write_fd: OwnedFd,
    pool_size: usize,
    target: usize,
    leak_observed_since: Option<Instant>,
    leak_grace: Duration,
}

impl FifoJobserver {
    pub fn create(path: PathBuf, initial_tokens: usize) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            ensure_runtime_dir(parent)?;
        }
        if path.exists() {
            fs::remove_file(&path)?;
        }
        mkfifo(&path, Mode::from_bits_truncate(0o600)).map_err(io::Error::from)?;

        // Open O_RDONLY | O_NONBLOCK first, then O_WRONLY | O_NONBLOCK so both ends stay open
        // (POSIX-compliant on macOS and Linux; avoids O_RDWR FIFO quirks with FIONREAD).
        let raw_read_fd = open(
            &path,
            OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let read_fd = unsafe { OwnedFd::from_raw_fd(raw_read_fd) };

        let raw_write_fd = open(
            &path,
            OFlag::O_WRONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let write_fd = unsafe { OwnedFd::from_raw_fd(raw_write_fd) };

        let target = initial_tokens.max(1);
        let mut js = Self {
            path,
            read_fd,
            write_fd,
            pool_size: 0,
            target,
            leak_observed_since: None,
            leak_grace: Duration::from_secs(3),
        };
        js.resize(target)?;
        Ok(js)
    }

    pub fn with_leak_grace(mut self, grace: Duration) -> Self {
        self.leak_grace = grace;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Adjust the token pool toward `new_target` without ever blocking.
    /// When shrinking while tokens are checked out, drains whatever is currently available
    /// and continues draining on subsequent ticks as tokens are returned.
    pub fn resize(&mut self, new_target: usize) -> io::Result<()> {
        let target = new_target.max(1);
        self.target = target;
        let delta = compute_jobserver_delta(self.pool_size, target);

        if delta > 0 {
            let written = self.write_tokens(delta as usize)?;
            self.pool_size += written;
        } else if delta < 0 {
            let drained = self.drain_tokens((-delta) as usize)?;
            self.pool_size = self.pool_size.saturating_sub(drained);
        }
        Ok(())
    }

    /// Recover leaked tokens if no build processes are alive for at least `leak_grace`.
    pub fn check_and_recover_leaks(
        &mut self,
        active_build_processes: usize,
        now: Instant,
    ) -> io::Result<usize> {
        let readable = self.readable_tokens();
        let leaked = compute_leaked_tokens(self.pool_size, readable, active_build_processes);

        if leaked == 0 {
            self.leak_observed_since = None;
            return Ok(0);
        }

        match self.leak_observed_since {
            None => {
                self.leak_observed_since = Some(now);
                Ok(0)
            }
            Some(since) if now.duration_since(since) >= self.leak_grace => {
                let written = self.write_tokens(leaked)?;
                self.leak_observed_since = None;
                Ok(written)
            }
            Some(_) => Ok(0),
        }
    }

    pub fn readable_tokens(&self) -> usize {
        let mut bytes: libc::c_int = 0;
        let rc = unsafe { libc::ioctl(self.read_fd.as_raw_fd(), libc::FIONREAD, &mut bytes) };
        if rc == 0 && bytes >= 0 {
            return bytes as usize;
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let fstat_rc = unsafe { libc::fstat(self.read_fd.as_raw_fd(), &mut st) };
        if fstat_rc == 0 && st.st_size >= 0 {
            st.st_size as usize
        } else {
            0
        }
    }

    pub fn status(&self, cap_override: Option<usize>) -> JobserverStatus {
        let available = self.readable_tokens().min(self.pool_size);
        let in_use = self.pool_size.saturating_sub(available);
        JobserverStatus {
            in_use,
            available,
            target: self.target,
            pool_size: self.pool_size,
            cap_override,
        }
    }

    fn write_tokens(&self, count: usize) -> io::Result<usize> {
        if count == 0 {
            return Ok(0);
        }
        let buf = vec![b'+'; count];
        let mut total = 0;
        while total < count {
            let n = unsafe {
                libc::write(
                    self.write_fd.as_raw_fd(),
                    buf[total..].as_ptr().cast(),
                    count - total,
                )
            };
            if n > 0 {
                total += n as usize;
            } else if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                return Err(err);
            } else {
                break;
            }
        }
        Ok(total)
    }

    fn drain_tokens(&self, count: usize) -> io::Result<usize> {
        if count == 0 {
            return Ok(0);
        }
        let mut buf = vec![0u8; count];
        let mut total = 0;
        while total < count {
            let n = unsafe {
                libc::read(
                    self.read_fd.as_raw_fd(),
                    buf[total..].as_mut_ptr().cast(),
                    count - total,
                )
            };
            if n > 0 {
                total += n as usize;
            } else if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                return Err(err);
            } else {
                break;
            }
        }
        Ok(total)
    }
}

impl Drop for FifoJobserver {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
