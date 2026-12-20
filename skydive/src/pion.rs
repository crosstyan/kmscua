//! Optional media peer. Only the Rust parent holds the ChatGPT sign-in and
//! proxy configuration. KSP2 adds H.264 samples and typed events after setup.
use crate::{Config, exit::Exit, loopback, relay, session_created, signaling};
use anyhow::{Context, Result, ensure};
use opendyv_protocol::{MAX_EVENT_BYTES, MAX_OFFER_BYTES, ServerEvent};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, ChildStdout, Command},
    time::timeout,
};

const SYSTEM_LIBEXEC_DIRS: &[&str] = &["/usr/local/libexec/kmscua", "/usr/libexec/kmscua"];

pub(crate) fn resolve_helper(name: &str) -> Result<PathBuf> {
    let exe = std::env::current_exe().context("locate current executable")?;
    let env_dir = std::env::var_os("KMSCUA_LIBEXEC_DIR").filter(|dir| !dir.is_empty());
    Ok(resolve_helper_with(
        name,
        env_dir.as_deref(),
        &exe,
        SYSTEM_LIBEXEC_DIRS,
    ))
}

fn resolve_helper_with(
    name: &str,
    env_dir: Option<&OsStr>,
    current_exe: &Path,
    system_dirs: &[&str],
) -> PathBuf {
    if let Some(dir) = env_dir {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    let sibling = current_exe.with_file_name(name);
    if sibling.is_file() {
        return sibling;
    }
    for dir in system_dirs {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    sibling
}

async fn read_frame(output: &mut ChildStdout, limit: usize) -> Result<Vec<u8>> {
    let size = output.read_u32_le().await.context("Pion peer stopped")? as usize;
    ensure!((1..=limit).contains(&size), "invalid Pion message size");
    let mut buf = vec![0; size];
    output.read_exact(&mut buf).await?;
    Ok(buf)
}

pub async fn write_frame(input: &mut ChildStdin, tag: u8, data: &[u8]) -> Result<()> {
    timeout(Duration::from_secs(4), async {
        input.write_u8(tag).await?;
        input.write_u32_le(data.len().try_into()?).await?;
        input.write_all(data).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("Pion writer stalled")?
}

type Preview = (crate::video::Video, String);

async fn session(
    input: &mut ChildStdin,
    output: &mut ChildStdout,
    answer: &str,
    id: &str,
    config: &Config,
    preview: Option<Preview>,
) -> Result<()> {
    ensure!(answer.len() <= MAX_OFFER_BYTES, "oversize Pion answer");
    input.write_u32_le(answer.len() as u32).await?;
    input.write_all(answer.as_bytes()).await?;
    let mut rejected = 0;
    let mut other = 0;
    timeout(Duration::from_secs(28), async {
        loop {
            let data = read_frame(output, MAX_EVENT_BYTES).await?;
            match ServerEvent::parse_wire(&data) {
                Ok(event) => {
                    if session_created(event, id)? {
                        eprintln!("Pion confirmed session.created.");
                        return Ok::<_, anyhow::Error>(());
                    }
                    other += 1;
                }
                Err(_) => rejected += 1,
            }
        }
    })
    .await
    .with_context(|| {
        format!("no session.created with Pion (other events = {other}, parse errors = {rejected})")
    })??;
    let Some((video, prompt)) = preview else {
        eprintln!("Setup only. No prompt or media sent.");
        return Ok(());
    };
    input.write_u8(config.fps).await?;
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    // Keep reading each complete frame across ticker wakeups. Cancelling a
    // partial length-prefixed read would corrupt the next event.
    let receive = async {
        loop {
            let data = read_frame(output, MAX_EVENT_BYTES).await?;
            let event = ServerEvent::parse_wire(&data)
                .map_err(|_| anyhow::anyhow!("malformed Pion event"))?;
            tx.send(event).await.context("preview receiver closed")?;
        }
    };
    tokio::select! {
        result=crate::stream(config,video,prompt,rx,crate::Sender::Pion(input))=> result,
        result=receive=> result,
    }
}

pub async fn run(config: &Config, preview: Option<Preview>) -> Result<()> {
    let exit = config.exit.as_deref().map(Exit::load).transpose()?;
    let mut cmd = match &exit {
        Some(remote) => {
            relay::proxy()?;
            remote.launcher()?
        }
        None => Command::new(resolve_helper("cua-pion")?),
    };
    let mut child = cmd
        .env_clear()
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context(
            "start Pion peer (install cua-pion or cua-pion-ssh in KMSCUA_LIBEXEC_DIR, beside cua-skydive, or in /usr/local/libexec/kmscua)",
        )?;
    let mut input = child.stdin.take().context("missing Pion input")?;
    let mut output = child.stdout.take().context("missing Pion output")?;
    input
        .write_all(if preview.is_some() { b"KSP2" } else { b"KSP1" })
        .await?;
    let offer = String::from_utf8(read_frame(&mut output, MAX_OFFER_BYTES).await?)?;
    let mut offline = None;
    let result = if let Some(remote) = &exit {
        let offer = remote.offer(&offer)?;
        eprintln!("Pinned exit mapping verified.");
        if config.check_proxy {
            Ok(())
        } else {
            let response = signaling::exchange(
                offer,
                signaling::Transport::Proxy(relay::proxy()?),
                config,
            )
            .await?;
            let answer = Exit::answer(&response.transport.sdp)?;
            session(
                &mut input,
                &mut output,
                &answer,
                &response.session.id,
                config,
                preview,
            )
            .await
        }
    } else if config.connect || config.check_proxy {
        let (mut relay, offer, transport) = if let Some(iface) = config.netns_tun.as_deref() {
            let stun = relay::stun()?
                .context("set KMSCUA_SKYDIVE_STUN to a public IPv4:port for --netns-tun")?;
            let (relay, offer, iface_ip) =
                relay::Relay::start_netns_tun(iface, stun, &offer).await?;
            let transport = match relay::optional_proxy()? {
                Some(proxy) => signaling::Transport::Proxy(proxy),
                None => signaling::Transport::Direct(iface_ip),
            };
            (relay, offer, transport)
        } else {
            let proxy = relay::proxy()?;
            let (relay, offer) = relay::Relay::start(proxy, relay::stun()?, &offer).await?;
            (relay, offer, signaling::Transport::Proxy(proxy))
        };
        if config.check_proxy {
            if config.netns_tun.is_some() {
                eprintln!("Pion offer passed TUN and address checks.");
            } else {
                eprintln!("Pion offer passed proxy and address checks.");
            }
            Ok(())
        } else {
            let response = signaling::exchange(offer, transport, config).await?;
            let answer = relay.route(&response.transport.sdp).await?;
            tokio::select! {
                result = session(&mut input,&mut output,&answer,&response.session.id,config,preview) => result,
                failure = relay.failure() => failure,
            }
        }
    } else {
        let scenario = if preview.is_some() {
            loopback::scenario(config)
        } else {
            loopback::Scenario::SetupOnly
        };
        let (answer, server) = loopback::answer(&offer, scenario).await?;
        offline = Some(server);
        session(&mut input, &mut output, &answer, "offline", config, preview).await
    };
    drop(input);
    let status = timeout(
        Duration::from_secs(if exit.is_some() { 8 } else { 2 }),
        child.wait(),
    )
    .await;
    result?;
    ensure!(
        status.context("Pion peer shutdown timed out")??.success(),
        "Pion peer exited unsuccessfully"
    );
    if let Some(server) = offline {
        timeout(Duration::from_secs(3), server)
            .await
            .context("loopback close timed out")???;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cua-skydive-libexec-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolve_helper_follows_libexec_precedence() {
        let root = temp_dir("order");
        let env_dir = root.join("env");
        let exe_dir = root.join("bin");
        let local_libexec = root.join("usr-local-libexec");
        let sys_libexec = root.join("usr-libexec");
        for dir in [&env_dir, &exe_dir, &local_libexec, &sys_libexec] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let exe = exe_dir.join("cua-skydive");
        let sys_dirs = [
            local_libexec.to_str().unwrap(),
            sys_libexec.to_str().unwrap(),
        ];

        // Fallback to sibling when nothing exists yet.
        assert_eq!(
            resolve_helper_with("cua-pion", Some(env_dir.as_os_str()), &exe, &sys_dirs),
            exe_dir.join("cua-pion")
        );

        // /usr/libexec fallback when only that exists.
        std::fs::write(sys_libexec.join("cua-pion"), b"sys").unwrap();
        assert_eq!(
            resolve_helper_with("cua-pion", Some(env_dir.as_os_str()), &exe, &sys_dirs),
            sys_libexec.join("cua-pion")
        );

        // /usr/local/libexec beats /usr/libexec.
        std::fs::write(local_libexec.join("cua-pion"), b"local").unwrap();
        assert_eq!(
            resolve_helper_with("cua-pion", Some(env_dir.as_os_str()), &exe, &sys_dirs),
            local_libexec.join("cua-pion")
        );

        // Sibling of current_exe beats system libexec dirs.
        std::fs::write(exe_dir.join("cua-pion"), b"sibling").unwrap();
        assert_eq!(
            resolve_helper_with("cua-pion", Some(env_dir.as_os_str()), &exe, &sys_dirs),
            exe_dir.join("cua-pion")
        );

        // KMSCUA_LIBEXEC_DIR beats everything else.
        std::fs::write(env_dir.join("cua-pion"), b"env").unwrap();
        assert_eq!(
            resolve_helper_with("cua-pion", Some(env_dir.as_os_str()), &exe, &sys_dirs),
            env_dir.join("cua-pion")
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
