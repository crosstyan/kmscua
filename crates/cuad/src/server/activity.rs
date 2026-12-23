//! A one-shot seat0 activity alarm. Only the opt-in worker opens evdev.
//! It never grabs a device, logs events, or sends their content to a peer.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::thread::{Builder, JoinHandle};

use anyhow::{bail, ensure, Context, Result};
use evdev::{raw_stream::RawDevice, EventType, InputEvent, SynchronizationCode};
use kmscua_proto::{write_frame, Header};
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};

use super::reply_err;
use crate::input::{KEYBOARD_NAME, PEN_NAME, POINTER_NAME};

pub(super) enum Watch {
    Unsupported,
    Idle,
    Active(JoinHandle<()>),
}

impl Watch {
    pub(super) fn new(seat: Option<&str>) -> Self {
        match seat {
            None | Some("seat0") => Self::Idle,
            _ => Self::Unsupported,
        }
    }

    pub(super) fn start(&mut self, mut socket: UnixStream) -> Result<()> {
        match self {
            Self::Unsupported => return reply_err(&mut socket, "activity watch requires seat0".into()),
            Self::Active(w) if !w.is_finished() => return reply_err(&mut socket, "activity watch already in use".into()),
            _ => {}
        }
        *self = Self::Active(Builder::new().name("activity".into()).spawn(move || {
            let result = match discover() {
                Ok((changes, mut devices)) => serve(&mut socket, &changes, &mut devices),
                Err(e) => reply_err(&mut socket, format!("cannot arm activity watch: {e:#}")),
            };
            if let Err(e) = result {
                log::debug!("activity watch ended: {e:#}");
            }
        })?);
        Ok(())
    }
}

fn own_device(name: &str) -> bool {
    matches!(name, POINTER_NAME | KEYBOARD_NAME | PEN_NAME)
        || name.strip_prefix("kmscua@").is_some_and(|rest| {
            rest.split_once(' ').is_some_and(|(seat, kind)| {
                !seat.is_empty() && matches!(kind, "keyboard" | "absolute pointer" | "pen")
            })
        })
}

#[derive(Debug, PartialEq)]
enum Role {
    Ignore,
    Auxiliary,
    Primary,
}

// A lid switch or power key alone cannot establish a healthy watch. Ignore
// unrelated sensors and gamepad axis drift. udev defaults ID_SEAT to seat0.
fn role(properties: &str) -> Role {
    let mut role = Role::Ignore;
    for line in properties.lines() {
        if let Some(seat) = line.strip_prefix("E:ID_SEAT=") {
            if seat != "seat0" {
                return Role::Ignore;
            }
        }
        match line {
            "E:ID_INPUT_MOUSE=1"
            | "E:ID_INPUT_KEYBOARD=1"
            | "E:ID_INPUT_TOUCHPAD=1"
            | "E:ID_INPUT_TABLET=1"
            | "E:ID_INPUT_TOUCHSCREEN=1"
            | "E:ID_INPUT_POINTINGSTICK=1"
            | "E:ID_INPUT_TRACKBALL=1" => role = Role::Primary,
            "E:ID_INPUT_KEY=1" | "E:ID_INPUT_TABLET_PAD=1" if role == Role::Ignore => {
                role = Role::Auxiliary
            }
            _ => {}
        }
    }
    role
}

fn discover() -> Result<(OwnedFd, Vec<RawDevice>)> {
    const DIR: &str = "/dev/input";
    // Install before enumeration so a hotplug during setup also invalidates
    // the watch. Any topology change, including queue overflow, forces a
    // fresh scan on re-arm instead of silently missing the new device.
    let changes = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    inotify::add_watch(
        &changes,
        DIR,
        WatchFlags::CREATE
            | WatchFlags::DELETE
            | WatchFlags::MOVE
            | WatchFlags::ATTRIB
            | WatchFlags::DELETE_SELF
            | WatchFlags::MOVE_SELF,
    )?;
    let mut devices = Vec::new();
    let mut primary = false;
    for entry in fs::read_dir(DIR)? {
        let entry = entry?;
        if !entry.file_name().as_encoded_bytes().starts_with(b"event") {
            continue;
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(entry.path())
            .context("open input device read-only")?;
        let metadata = file.metadata()?;
        ensure!(metadata.file_type().is_char_device(), "invalid input node");
        let dev = metadata.rdev();
        let id = format!("{}:{}", libc::major(dev), libc::minor(dev));
        let device = RawDevice::from_fd(file.into()).context("inspect input device")?;
        let virtual_input = fs::canonicalize(format!("/sys/dev/char/{id}"))?
            .starts_with("/sys/devices/virtual/input");
        // A USB device with the same name must still be monitored.
        if virtual_input && device.name().is_some_and(own_device) {
            continue;
        }
        // Seat assignment and device classification can change in place.
        // Watch ignored devices too, in case one moves onto seat0.
        let path = format!("/run/udev/data/c{id}");
        inotify::add_watch(
            &changes,
            path.as_str(),
            WatchFlags::DELETE_SELF | WatchFlags::MOVE_SELF | WatchFlags::MODIFY,
        )
        .context("monitor udev input properties")?;
        let properties = fs::read_to_string(path).context("read udev input properties")?;
        match role(&properties) {
            Role::Ignore => continue,
            Role::Auxiliary => {}
            Role::Primary => primary |= !virtual_input,
        }
        if device.supported_keys().is_some() {
            ensure!(
                device.get_key_state()?.iter().next().is_none(),
                "physical key, button or touch already active"
            );
        }
        devices.push(device);
    }
    ensure!(primary, "no physical seat0 keyboard or pointing device");
    Ok((changes, devices))
}

fn activity(event: InputEvent) -> bool {
    match event.event_type() {
        EventType::KEY | EventType::RELATIVE | EventType::ABSOLUTE => true,
        // Never continue across a kernel ring buffer overrun.
        EventType::SYNCHRONIZATION => event.code() == SynchronizationCode::SYN_DROPPED.0,
        _ => false,
    }
}

trait Source: AsFd {
    fn active(&mut self) -> Result<bool>;
}

impl Source for RawDevice {
    fn active(&mut self) -> Result<bool> {
        let mut events = self.fetch_events()?;
        let first = events.next().context("input device stopped")?;
        Ok(activity(first) || events.any(activity))
    }
}

fn serve(socket: &mut UnixStream, changes: &impl AsFd, devices: &mut [impl Source]) -> Result<()> {
    match wait(socket, changes, devices, true) {
        Ok(true) => return reply_err(socket, "physical input during activity watch setup".into()),
        Err(e) => return reply_err(socket, format!("cannot arm activity watch: {e:#}")),
        Ok(false) => {}
    }
    let ready = Header {
        ok: true,
        error: None,
        data: serde_json::Value::Null,
        bytes: 1,
    };
    write_frame(socket, &serde_json::to_vec(&ready)?, &[0])?;
    if wait(socket, changes, devices, false)? {
        socket.write_all(&[1]).context("signal activity")?;
    }
    Ok(())
}

// Probe immediately before declaring readiness, then block for the lifetime
// of the watch. A lost source invalidates the watch even after readiness.
fn wait(
    socket: &UnixStream,
    changes: &impl AsFd,
    devices: &mut [impl Source],
    probe: bool,
) -> Result<bool> {
    let timeout = probe.then_some(Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    });
    loop {
        let mut fds = vec![
            PollFd::new(socket, PollFlags::empty()),
            PollFd::new(changes, PollFlags::IN),
        ];
        fds.extend(devices.iter().map(|d| PollFd::new(d, PollFlags::IN)));
        match poll(&mut fds, timeout.as_ref()) {
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
            Ok(0) => return Ok(false),
            Ok(_) => {}
        }
        if !fds[0].revents().is_empty() {
            return Ok(false);
        }
        if !fds[1].revents().is_empty() {
            bail!("input device topology changed");
        }
        let ready = fds[2..].iter().map(PollFd::revents).collect::<Vec<_>>();
        for (device, flags) in devices.iter_mut().zip(ready) {
            if !flags.is_empty() {
                ensure!(flags == PollFlags::IN, "input device lost");
                if device.active()? {
                    return Ok(true);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kmscua_proto::{read_json_frame, Client, Request};
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    // Fake evdev readiness, hotplug and peer shutdown with socket pairs.
    impl Source for UnixStream {
        fn active(&mut self) -> Result<bool> {
            let mut byte = [0];
            self.read_exact(&mut byte)?;
            Ok(byte != [0])
        }
    }

    fn header(socket: &mut UnixStream) -> Header {
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        serde_json::from_slice(&read_json_frame(socket).unwrap()).unwrap()
    }

    fn armed() -> (UnixStream, UnixStream, UnixStream, JoinHandle<Result<()>>) {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let (hotplug, changes) = UnixStream::pair().unwrap();
        let (input, source) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || serve(&mut server, &changes, &mut [source]));
        let reply = header(&mut client);
        assert!(reply.ok);
        assert_eq!(reply.bytes, 1);
        let mut ready = [255];
        client.read_exact(&mut ready).unwrap();
        assert_eq!(ready, [0]);
        (client, hotplug, input, worker)
    }

    #[test]
    fn client_consumes_only_the_ready_frame() {
        let path = std::env::temp_dir().join(format!("kmscua-watch-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let (_hotplug, changes) = UnixStream::pair().unwrap();
        let (mut input, source) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let bytes = read_json_frame(&mut socket).unwrap();
            let request: Request = serde_json::from_slice(&bytes).unwrap();
            assert!(matches!(request, Request::ActivityWatch));
            serve(&mut socket, &changes, &mut [source])
        });
        let watch = Client::new(&path)
            .with_timeout(Duration::from_secs(2))
            .activity_watch();
        fs::remove_file(path).unwrap();
        let mut watch = watch.unwrap();
        assert_eq!(watch.read_timeout().unwrap(), None);
        watch
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        input.write_all(&[42]).unwrap();
        let mut flag = [0];
        watch.read_exact(&mut flag).unwrap();
        assert_eq!(flag, [1]);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn only_an_activity_bit_crosses_the_connection() {
        let (mut client, _hotplug, mut input, worker) = armed();
        input.write_all(&[0, 42, 58]).unwrap();
        let mut data = Vec::new();
        client.read_to_end(&mut data).unwrap();
        assert_eq!(data, [1]);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn device_loss_and_hotplug_close_the_watch() {
        for unplug in [false, true] {
            let (mut client, mut hotplug, input, worker) = armed();
            if unplug {
                drop(input);
            } else {
                hotplug.write_all(&[1]).unwrap();
            }
            assert_eq!(client.read(&mut [0]).unwrap(), 0);
            assert!(worker.join().unwrap().is_err());
        }
    }

    #[test]
    fn closing_the_peer_stops_the_worker() {
        let (client, _hotplug, _input, worker) = armed();
        drop(client);
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn no_ready_reply_if_hotplug_raced_discovery() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let (mut hotplug, changes) = UnixStream::pair().unwrap();
        let (_input, source) = UnixStream::pair().unwrap();
        hotplug.write_all(&[1]).unwrap();
        serve(&mut server, &changes, &mut [source]).unwrap();
        assert!(!header(&mut client).ok);
    }

    #[test]
    fn virtual_daemon_refuses_even_before_enumeration() {
        let (mut client, server) = UnixStream::pair().unwrap();
        Watch::new(Some("seat-kmscua")).start(server).unwrap();
        assert!(!header(&mut client).ok);
    }

    #[test]
    fn seat_and_device_filters() {
        assert!(own_device("kmscua absolute pointer"));
        assert!(own_device("kmscua pen"));
        assert!(own_device("kmscua@seat-kmscua pen"));
        assert!(own_device("kmscua@seat-kmscua keyboard"));
        assert!(!own_device("kmscua testing keyboard"));
        assert!(!own_device("USB Keyboard"));
        assert_eq!(
            role("E:ID_INPUT_KEYBOARD=1\nE:ID_INPUT_KEY=1"),
            Role::Primary
        );
        assert_eq!(role("E:ID_INPUT_KEY=1"), Role::Auxiliary);
        assert_eq!(role("E:ID_INPUT_MOUSE=1\nE:ID_SEAT=seat1"), Role::Ignore);
        assert_eq!(
            role("E:ID_SEAT=seat0\nE:ID_INPUT_TOUCHPAD=1"),
            Role::Primary
        );
        assert_eq!(role("E:ID_INPUT_ACCELEROMETER=1"), Role::Ignore);
    }

    #[test]
    fn evdev_buttons_axes_and_dropped_events_stop_automation() {
        for event in [EventType::KEY, EventType::RELATIVE, EventType::ABSOLUTE] {
            assert!(activity(InputEvent::new(event.0, 0, 0)));
        }
        assert!(activity(InputEvent::new(
            EventType::SYNCHRONIZATION.0,
            SynchronizationCode::SYN_DROPPED.0,
            0
        )));
        assert!(!activity(InputEvent::new(
            EventType::SYNCHRONIZATION.0,
            0,
            0
        )));
        assert!(!activity(InputEvent::new(EventType::LED.0, 0, 1)));
    }
}
