//! Check the seat that drives the physical scanout, even when cua runs over SSH.
//! LockedHint is the desktop's report to logind. Recheck before sharing a frame
//! and before executing an action, since a session can change during inference.

use std::process::Command;

use anyhow::{ensure, Context, Result};

pub(super) fn active() -> Result<String> {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    let seat = loginctl(&["show-seat", "seat0", "-p", "ActiveSession"])?;
    let id = property(&seat, "ActiveSession")?;
    let session = loginctl(&[
        "show-session",
        "-p",
        "Id",
        "-p",
        "Seat",
        "-p",
        "User",
        "-p",
        "Class",
        "-p",
        "Remote",
        "-p",
        "Type",
        "-p",
        "Active",
        "-p",
        "State",
        "-p",
        "LockedHint",
        "--",
        id,
    ])?;
    // SAFETY: getuid has no arguments or preconditions on Linux.
    verify(&session, id, unsafe { getuid() })?;
    Ok(id.to_owned())
}

fn loginctl(args: &[&str]) -> Result<String> {
    // Use the system bus even if the launching shell overrides its address.
    let out = Command::new("/usr/bin/loginctl")
        .env_clear()
        .arg("--no-pager")
        .args(args)
        .output()
        .context("cua live needs loginctl to check seat0")?;
    ensure!(out.status.success(), "cannot establish seat0 session state");
    String::from_utf8(out.stdout).context("invalid loginctl output")
}

fn property<'a>(text: &'a str, key: &str) -> Result<&'a str> {
    let mut values = text
        .lines()
        .filter_map(|line| line.strip_prefix(key)?.strip_prefix('='));
    let value = values.next().unwrap_or_default();
    ensure!(
        !value.is_empty() && values.next().is_none(),
        "unknown seat0 session property {key}"
    );
    Ok(value)
}

fn verify(session: &str, id: &str, uid: u32) -> Result<()> {
    ensure!(
        property(session, "Id")? == id
            && property(session, "Seat")? == "seat0"
            && property(session, "Active")? == "yes"
            && property(session, "State")? == "active",
        "seat0 session changed or is no longer active"
    );
    ensure!(
        property(session, "User")? == uid.to_string()
            && property(session, "Class")? == "user"
            && property(session, "Remote")? == "no"
            && matches!(property(session, "Type")?, "wayland" | "x11"),
        "seat0 must be a local graphical session owned by the current user"
    );
    ensure!(
        property(session, "LockedHint")? == "no",
        "seat0 is locked or its lock state is unknown"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "Id=3\nUser=1000\nSeat=seat0\nRemote=no\nType=wayland\nClass=user\nActive=yes\nState=active\nLockedHint=no\n";

    #[test]
    fn accepts_only_the_selected_local_graphical_session() {
        verify(SESSION, "3", 1000).unwrap();
        verify(&SESSION.replace("wayland", "x11"), "3", 1000).unwrap();
        assert!(verify(SESSION, "4", 1000).is_err());
        assert!(verify(SESSION, "3", 1001).is_err());
        for (field, other) in [
            ("Seat=seat0", "Seat=seat1"),
            ("Class=user", "Class=greeter"),
            ("Type=wayland", "Type=tty"),
            ("Active=yes", "Active=no"),
            ("State=active", "State=closing"),
            ("Remote=no", "Remote=yes"),
            ("LockedHint=no", "LockedHint=yes"),
            ("LockedHint=no", "LockedHint=unknown"),
        ] {
            assert!(
                verify(&SESSION.replace(field, other), "3", 1000).is_err(),
                "{other}"
            );
        }
    }

    #[test]
    fn denies_missing_or_ambiguous_properties() {
        assert!(property("ActiveSession=\n", "ActiveSession").is_err());
        for line in SESSION.lines() {
            assert!(
                verify(&SESSION.replace(line, ""), "3", 1000).is_err(),
                "{line}"
            );
            assert!(
                verify(&format!("{SESSION}{line}"), "3", 1000).is_err(),
                "{line}"
            );
        }
    }
}
