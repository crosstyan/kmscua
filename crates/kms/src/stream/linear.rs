use super::*;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fs::{seek, SeekFrom};
use rustix::ioctl::{ioctl, opcode, Setter};

const READ: u64 = 1;
const END: u64 = 4;

fn sync(fd: BorrowedFd<'_>, flags: u64) -> rustix::io::Result<()> {
    type DmaBufSync = Setter<{ opcode::write::<u64>(b'b', 0) }, u64>;
    let mut retries = 3;
    loop {
        match retry_on_intr(|| unsafe { ioctl(fd, DmaBufSync::new(flags)) }) {
            Err(rustix::io::Errno::AGAIN) if retries > 0 => retries -= 1,
            result => return result,
        }
    }
}

struct ReadAccess<'a>(Option<BorrowedFd<'a>>);

impl ReadAccess<'_> {
    fn finish(&mut self) -> rustix::io::Result<()> {
        self.0.take().map_or(Ok(()), |fd| sync(fd, READ | END))
    }
}

impl Drop for ReadAccess<'_> {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

impl Frame<'_> {
    pub fn with_linear<T>(&self, read: impl FnOnce(Pixels<'_>) -> T) -> Result<Option<T>> {
        let desc = self.header.desc;
        if desc.modifier != 0
            || desc.hdr_eotf != 0
            || desc.num_planes != 1
            || !matches!(&desc.format.to_le_bytes(), b"XR24" | b"AR24" | b"XB24" | b"AB24")
        {
            return Ok(None);
        }
        let len = desc.plane_bytes().map_err(anyhow::Error::msg)?;
        let fd = self.as_fd();
        let offset = u64::from(desc.offsets[0]);
        let size = seek(fd, SeekFrom::End(0))?;
        seek(fd, SeekFrom::Start(0))?;
        ensure!(offset + len as u64 <= size, "short DMA-BUF");
        let mut ready = [PollFd::new(&fd, PollFlags::IN)];
        let timeout = Timespec { tv_sec: 1, tv_nsec: 0 };
        retry_on_intr(|| poll(&mut ready, Some(&timeout)))?;
        ensure!(ready[0].revents().contains(PollFlags::IN), "DMA-BUF not ready for reading");
        let Ok(mapping) = (unsafe { memmap2::MmapOptions::new().offset(offset).len(len).map(&fd) }) else {
            return Ok(None);
        };
        sync(fd, READ).context("begin DMA-BUF read")?;
        let mut access = ReadAccess(Some(fd));
        let result = read(Pixels {
            width: desc.width,
            height: desc.height,
            stride: desc.pitches[0],
            format: desc.format,
            data: &mapping,
        });
        access.finish().context("finish DMA-BUF read")?;
        Ok(Some(result))
    }
}
