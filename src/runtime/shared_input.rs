use anyhow::Result;
use std::{
    fs::File,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::FileExt,
};
use tokio::process::Command;

pub(crate) const MAPPED_FILE_MIN: usize = 256 * 1024;

fn input_store(capacity: u64) -> std::io::Result<(File, Option<memmap2::MmapMut>)> {
    #[cfg(target_os = "linux")]
    {
        let fd = unsafe { libc::memfd_create(c"interpreter-input".as_ptr(), libc::MFD_CLOEXEC) };
        if fd >= 0 {
            return Ok((unsafe { File::from_raw_fd(fd) }, None));
        }
    }
    #[cfg(target_os = "macos")]
    {
        let nonce = getrandom::u64().map_err(std::io::Error::other)?;
        let name = std::ffi::CString::new(format!("/ermcp-{nonce:016x}")).unwrap();
        let fd = unsafe {
            libc::shm_open(
                name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                0o600,
            )
        };
        if fd >= 0 {
            let file = unsafe { File::from_raw_fd(fd) };
            if unsafe { libc::shm_unlink(name.as_ptr()) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Darwin shared-memory objects can be sized only once. Pages are
            // committed on demand, up to the configured per-call input limit.
            file.set_len(capacity)?;
            let map = unsafe { memmap2::MmapMut::map_mut(&file)? };
            return Ok((file, Some(map)));
        }
    }
    let _ = capacity;
    Ok((tempfile::tempfile()?, None))
}

pub(super) fn inherited() -> Result<File> {
    // Only the supervisor supplies this inherited descriptor.
    let fd: i32 = std::env::var("ERMCP_INPUT_FD")?.parse()?;
    anyhow::ensure!(
        fd > 2 && unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0,
        "missing input descriptor"
    );
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(super) struct InputStore {
    file: File,
    mapping: Option<memmap2::MmapMut>,
}

impl InputStore {
    pub(super) fn new(cmd: &mut Command, capacity: u64) -> Result<Self> {
        let (file, mapping) = input_store(capacity)?;
        let fd = file.as_raw_fd();
        cmd.env("ERMCP_INPUT_FD", fd.to_string());
        // Only clear close-on-exec in the forked child, so parallel spawns
        // cannot inherit another slot's backing file.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(Self { file, mapping })
    }

    pub(super) fn decode(&mut self, encoded: String, len: usize, offset: u64) -> Result<()> {
        let start = usize::try_from(offset)?;
        #[cfg(target_os = "linux")]
        if self.mapping.as_ref().map_or(0, |m| m.len()) < start + len {
            // Reserve real backing before writing through a mapping. If
            // allocation is unavailable, pwrite can report ENOSPC safely.
            let end = start + len;
            if unsafe { libc::posix_fallocate(self.file.as_raw_fd(), 0, end as i64) } == 0 {
                self.mapping =
                    Some(unsafe { memmap2::MmapOptions::new().len(end).map_mut(&self.file)? });
            }
        }
        if let Some(dst) = self
            .mapping
            .as_mut()
            .and_then(|m| m.get_mut(start..start + len))
        {
            use base64_simd::AsOut;
            base64_simd::STANDARD.decode(encoded.as_bytes(), dst.as_out())?;
        } else {
            let bytes = base64_simd::STANDARD.decode_to_vec(encoded)?;
            self.file.write_all_at(&bytes, offset)?;
        }
        Ok(())
    }
}
