use std::os::fd::{AsFd, AsRawFd};

fn main() -> anyhow::Result<()> {
    let mut stream = kmscua::Client::from_env().stream(12)?;
    for _ in 0..3 {
        let frame = stream.next_frame()?;
        let h = &frame.header;
        let fourcc = h.desc.format.to_le_bytes();
        println!(
            "#{} {}×{} {} fd={} layout={} t={}µs",
            h.seq,
            h.desc.width,
            h.desc.height,
            String::from_utf8_lossy(&fourcc),
            frame.as_fd().as_raw_fd(),
            h.layout_rev,
            h.captured_us,
        );
        frame.ack()?;
    }
    Ok(())
}
