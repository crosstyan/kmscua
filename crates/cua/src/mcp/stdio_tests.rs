use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::time::Duration;

use kmscua_desktop::session::SessionPolicy;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};

use super::stdio::{
    preflight_initialize, read_preflight_line_bounded, serve_stdio_lazy_with_server, EofWatchReader,
    ReadyWaitReader, ReadyWaitWriter, StdinEnd,
};
use super::CuaServer;
use crate::lazy_private::{LazyPrivateBackend, LazyPrivateConfig};

fn make_lazy_server() -> CuaServer {
    let mut cfg = LazyPrivateConfig::from_cli(Some("640x480"), false, false, None, None).unwrap();
    cfg.launcher_override = Some(vec![std::ffi::OsString::from("/tmp/nonexistent-kmscua-stdio-helper")]);
    let lazy = Arc::new(LazyPrivateBackend::new(cfg));
    let pol = SessionPolicy::resolve(&*lazy);
    CuaServer::new_lazy(lazy, pol, 320, false)
}

fn noop_waker() -> Waker {
    unsafe fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    unsafe fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

const INIT_LINE: &str = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"t\",\"version\":\"1\"}}}\n";
const INITIALIZED_LINE: &str =
    "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n";

#[tokio::test]
async fn preflight_answers_discover_and_caps_oversized_lines() {
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"server/discover\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"initialize\",\"params\":{}}\n",
    );
    let mut reader = BufReader::new(std::io::Cursor::new(input.as_bytes()));
    let mut writer = Vec::new();
    let init = preflight_initialize(&mut reader, &mut writer).await.unwrap();
    assert_eq!(
        init.as_deref(),
        Some("{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"initialize\",\"params\":{}}\n")
    );
    let resp: Value = serde_json::from_str(String::from_utf8(writer).unwrap().trim()).unwrap();
    assert_eq!((resp["id"].as_i64(), resp["error"]["code"].as_i64()), (Some(1), Some(-32601)));

    // Oversized line returns short sentinel without corrupting the intact following line.
    let mut big = vec![b'Z'; 200];
    big.extend_from_slice(b"\n{\"ok\":true}\n");
    let mut br = BufReader::with_capacity(32, std::io::Cursor::new(big));
    assert_eq!(
        read_preflight_line_bounded(&mut br, 64).await.unwrap().as_deref(),
        Some("\x00oversized_jsonrpc_line\n")
    );
    assert_eq!(read_preflight_line_bounded(&mut br, 64).await.unwrap().as_deref(), Some("{\"ok\":true}\n"));
}

#[tokio::test]
async fn eof_watch_reader_ignores_zero_cap_and_distinguishes_eof_vs_error() {
    let events = Arc::new(Mutex::new(Vec::<StdinEnd>::new()));
    let fires = Arc::new(AtomicUsize::new(0));
    let (f_cb, e_cb) = (fires.clone(), events.clone());
    let mut reader = EofWatchReader::new(std::io::Cursor::new(b"hi".to_vec()), move |end, _| {
        f_cb.fetch_add(1, Ordering::AcqRel);
        e_cb.lock().unwrap().push(end);
    });

    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut empty = [];
    assert!(Pin::new(&mut reader).poll_read(&mut cx, &mut ReadBuf::new(&mut empty)).is_ready());
    assert_eq!(fires.load(Ordering::Acquire), 0);

    let mut two = [0u8; 2];
    reader.read_exact(&mut two).await.unwrap();
    assert_eq!(&two, b"hi");
    assert_eq!(fires.load(Ordering::Acquire), 0);

    let mut probe = [0u8; 4];
    assert_eq!(reader.read(&mut probe).await.unwrap(), 0);
    assert_eq!(reader.read(&mut probe).await.unwrap(), 0);
    assert_eq!(fires.load(Ordering::Acquire), 1);
    assert_eq!(*events.lock().unwrap(), vec![StdinEnd::Eof]);

    struct ErrReader;
    impl AsyncRead for ErrReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "boom")))
        }
    }
    let err_events = Arc::new(Mutex::new(Vec::new()));
    let ec = err_events.clone();
    let mut er = EofWatchReader::new(ErrReader, move |end, detail: Option<String>| {
        assert!(detail.is_some());
        ec.lock().unwrap().push(end);
    });
    assert!(er.read(&mut probe).await.is_err());
    assert_eq!(*err_events.lock().unwrap(), vec![StdinEnd::Error]);
}

#[tokio::test]
async fn lazy_transport_handles_backpressured_half_close_stdin_error_and_epipe() {
    // 1. Backpressured half-close flushes all pipelined responses intact.
    {
        let sv = make_lazy_server();
        let (mut cw, sr) = tokio::io::duplex(4096);
        let (sw, mut cr) = tokio::io::duplex(64);
        let srv =
            tokio::spawn(
                async move { serve_stdio_lazy_with_server(sv, sr, sw, Duration::from_secs(2)).await },
            );
        let reqs = format!(
            "{INIT_LINE}{INITIALIZED_LINE}{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{{}}}}\n{{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\",\"params\":{{}}}}\n"
        );
        cw.write_all(reqs.as_bytes()).await.unwrap();
        drop(cw);
        tokio::time::sleep(Duration::from_millis(120)).await;
        let mut out = String::new();
        cr.read_to_string(&mut out).await.unwrap();
        srv.await.unwrap().expect("backpressured half-close should succeed");
        let ids: Vec<i64> =
            out.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, vec![1, 2, 3]);
    }

    // 2. Post-init stdin read error surfaces as Err instead of being swallowed by rmcp.
    {
        struct FailAfterInit {
            buf: Vec<u8>,
            pos: usize,
        }
        impl AsyncRead for FailAfterInit {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
                out: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                if self.pos < self.buf.len() {
                    let n = out.remaining().min(self.buf.len() - self.pos);
                    out.put_slice(&self.buf[self.pos..self.pos + n]);
                    self.pos += n;
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "injected post-init stdin error",
                    )))
                }
            }
        }
        let sv = make_lazy_server();
        let rdr = FailAfterInit { buf: format!("{INIT_LINE}{INITIALIZED_LINE}").into_bytes(), pos: 0 };
        let (sw, _cr) = tokio::io::duplex(4096);
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            serve_stdio_lazy_with_server(sv, rdr, sw, Duration::from_secs(2)),
        )
        .await
        .expect("stdin error hung")
        .expect_err("stdin error must return Err");
        assert!(err.to_string().contains("injected post-init stdin error"), "{err:#}");
    }

    // 3. Stdout EPIPE with stdin open tears down promptly and returns Err.
    {
        let sv = make_lazy_server();
        let (mut cw, sr) = tokio::io::duplex(4096);
        let (sw, mut cr) = tokio::io::duplex(4096);
        let srv =
            tokio::spawn(
                async move { serve_stdio_lazy_with_server(sv, sr, sw, Duration::from_secs(2)).await },
            );
        cw.write_all(INIT_LINE.as_bytes()).await.unwrap();
        let mut b = [0u8; 1024];
        assert!(cr.read(&mut b).await.unwrap() > 0);
        drop(cr);
        cw.write_all(
            format!("{INITIALIZED_LINE}{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{{}}}}\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let err = tokio::time::timeout(Duration::from_secs(2), srv)
            .await
            .expect("EPIPE hung")
            .unwrap()
            .expect_err("stdout EPIPE must return Err");
        assert!(err.to_string().contains("MCP stdout write failed"), "{err:#}");
        drop(cw);
    }
}

#[tokio::test]
async fn lazy_transport_enforces_post_eof_drain_budget_and_forced_signal_shutdown() {
    // 1. Undrained post-init write + half-closed stdin terminates on drain_budget with Err.
    {
        let server = make_lazy_server();
        let (mut cw, sr) = tokio::io::duplex(4096);
        let (sw, mut cr) = tokio::io::duplex(24);
        let srv = tokio::spawn(async move {
            serve_stdio_lazy_with_server(server, sr, sw, Duration::from_millis(120)).await
        });
        cw.write_all(INIT_LINE.as_bytes()).await.unwrap();
        let mut one = [0u8; 1];
        tokio::time::timeout(Duration::from_secs(2), async {
            while cr.read(&mut one).await.unwrap() == 1 {
                if one[0] == b'\n' {
                    break;
                }
            }
        })
        .await
        .unwrap();
        cw.write_all(
            format!("{INITIALIZED_LINE}{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{{}}}}\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        drop(cw);
        let err = tokio::time::timeout(Duration::from_secs(2), srv)
            .await
            .expect("undrained stdout hung on EOF")
            .unwrap()
            .expect_err("drain timeout must fail");
        assert!(err.to_string().contains("incomplete output"), "{err:#}");
    }

    // 2. Forced signal shutdown while stdout reply is blocked exits promptly and cleanly.
    {
        struct BlockedAfterOne {
            seen: usize,
            blocked: Arc<tokio::sync::Notify>,
        }
        impl AsyncWrite for BlockedAfterOne {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                if self.seen == 0 {
                    self.seen += buf.iter().filter(|&&b| b == b'\n').count();
                    return Poll::Ready(Ok(buf.len()));
                }
                self.blocked.notify_one();
                Poll::Pending
            }
            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
                if self.seen <= 1 {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            }
            fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        let wb = Arc::new(tokio::sync::Notify::new());
        let sv = make_lazy_server();
        let shut_tx = sv.shutdown_tx.clone();
        let (mut cw, sr) = tokio::io::duplex(4096);
        let wb_c = wb.clone();
        let drv = tokio::spawn(async move {
            serve_stdio_lazy_with_server(
                sv,
                sr,
                BlockedAfterOne { seen: 0, blocked: wb_c },
                Duration::from_secs(5),
            )
            .await
        });
        cw.write_all(
            format!("{INIT_LINE}{INITIALIZED_LINE}{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{{}}}}\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(1), wb.notified()).await.unwrap();
        let _ = shut_tx.send(true);
        tokio::time::timeout(Duration::from_millis(800), drv)
            .await
            .expect("forced signal shutdown hung")
            .unwrap()
            .expect("forced signal shutdown should exit cleanly");
    }
}

#[tokio::test]
async fn atomic_line_reader_preserves_split_request_across_concurrent_reply() {
    // Wrap server stdin so we get an exact notification when Request B's non-newline prefix
    // has been read by `AtomicLineJsonRpcReader` (zero production test hooks needed).
    struct NotifyOnRead<R> {
        inner: R,
        bytes_read: usize,
        threshold: usize,
        notified: bool,
        notify: Arc<tokio::sync::Notify>,
    }
    impl<R: AsyncRead + Unpin> AsyncRead for NotifyOnRead<R> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let before = buf.filled().len();
            let this = self.as_mut().get_mut();
            let poll = Pin::new(&mut this.inner).poll_read(cx, buf);
            if let Poll::Ready(Ok(())) = &poll {
                this.bytes_read += buf.filled().len() - before;
            }
            if !this.notified && this.bytes_read >= this.threshold && matches!(poll, Poll::Pending) {
                this.notified = true;
                this.notify.notify_one();
            }
            poll
        }
    }

    let sv = make_lazy_server();
    // Hold `sv.dispatch` so Request A (`id: 10`) stays in flight until we release it!
    let held_dispatch = sv.dispatch.clone().lock_owned().await;

    let req_a = "{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"tools/call\",\"params\":{\"name\":\"unknown_probe\",\"arguments\":{}}}\n";
    let req_b_prefix = "{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"tools/";
    let req_b_suffix = "list\",\"params\":{}}\n";
    let prefix_threshold = INIT_LINE.len() + INITIALIZED_LINE.len() + req_a.len() + req_b_prefix.len();

    let prefix_buffered = Arc::new(tokio::sync::Notify::new());
    let (mut cw, sr_raw) = tokio::io::duplex(65536);
    let sr = NotifyOnRead {
        inner: sr_raw,
        bytes_read: 0,
        threshold: prefix_threshold,
        notified: false,
        notify: prefix_buffered.clone(),
    };
    let (sw, cr) = tokio::io::duplex(65536);
    let drv =
        tokio::spawn(async move { serve_stdio_lazy_with_server(sv, sr, sw, Duration::from_secs(3)).await });

    cw.write_all(format!("{INIT_LINE}{INITIALIZED_LINE}{req_a}").as_bytes()).await.unwrap();
    cw.flush().await.unwrap();
    let mut lines = BufReader::new(cr).lines();
    let v1: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(1), lines.next_line()).await.unwrap().unwrap().unwrap(),
    )
    .unwrap();
    assert_eq!(v1["id"], 1);

    // Send Request B's partial prefix (no `\n`) while Request A is blocked on `dispatch`.
    cw.write_all(req_b_prefix.as_bytes()).await.unwrap();
    cw.flush().await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), prefix_buffered.notified())
        .await
        .expect("partial prefix was not buffered in AtomicLineJsonRpcReader");

    // Release Request A -> `rmcp` replies to `id: 10`, cancelling its in-flight `receive()`!
    drop(held_dispatch);
    let v2: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(1), lines.next_line()).await.unwrap().unwrap().unwrap(),
    )
    .unwrap();
    assert_eq!(v2["id"], 10);

    // Complete Request B + EOF -> must succeed cleanly with zero parse error!
    cw.write_all(req_b_suffix.as_bytes()).await.unwrap();
    cw.flush().await.unwrap();
    drop(cw);
    let v3: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(1), lines.next_line()).await.unwrap().unwrap().unwrap(),
    )
    .unwrap();
    assert_eq!(v3["id"], 11, "Request B prefix was lost across cancelled receive(): {v3}");
    assert!(v3["result"]["tools"].is_array(), "{v3}");

    tokio::time::timeout(Duration::from_secs(2), drv).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn lazy_transport_custom_method_and_malformed_json_drain_cleanly_at_eof() {
    let (mut cw, sr) = tokio::io::duplex(16 * 1024);
    let (sw, cr) = tokio::io::duplex(64 * 1024);
    let sv = make_lazy_server();
    let srv =
        tokio::spawn(async move { serve_stdio_lazy_with_server(sv, sr, sw, Duration::from_secs(2)).await });
    let mut lines = BufReader::new(cr).lines();
    cw.write_all(format!("{INIT_LINE}{INITIALIZED_LINE}").as_bytes()).await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), lines.next_line()).await.unwrap().unwrap().unwrap();

    cw.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":77,\"method\":\"custom/unknown\",\"params\":{}}\n")
        .await
        .unwrap();
    let r1: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(2), lines.next_line()).await.unwrap().unwrap().unwrap(),
    )
    .unwrap();
    assert_eq!((r1["id"].as_i64(), r1["error"]["code"].as_i64()), (Some(77), Some(-32601)));

    cw.write_all(b"{malformed_json\n").await.unwrap();
    let r2: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(2), lines.next_line()).await.unwrap().unwrap().unwrap(),
    )
    .unwrap();
    assert!(r2.get("id").is_none_or(Value::is_null));
    assert_eq!(r2["error"]["code"], -32700);

    drop(cw);
    while tokio::time::timeout(Duration::from_secs(2), lines.next_line()).await.unwrap().unwrap().is_some() {}
    tokio::time::timeout(Duration::from_secs(2), srv).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn lazy_transport_enforces_eof_drain_budget_during_preflight_and_initialize() {
    // 1. Final unterminated AND newline-terminated `server/discover` with a large string ID fill
    //    the undrained duplex writer inside `preflight_initialize`; EOF must arm the drain deadline.
    for suffix in ["", "\n"] {
        let sv = make_lazy_server();
        let (mut cw, sr) = tokio::io::duplex(4096);
        let (sw, _cr) = tokio::io::duplex(24);
        let srv = tokio::spawn(async move {
            serve_stdio_lazy_with_server(sv, sr, sw, Duration::from_millis(120)).await
        });
        let big_id = "d".repeat(128);
        let req = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":\"{big_id}\",\"method\":\"server/discover\",\"params\":{{}}}}{suffix}"
        );
        cw.write_all(req.as_bytes()).await.unwrap();
        drop(cw);
        let err = tokio::time::timeout(Duration::from_secs(2), srv)
            .await
            .expect("undrained preflight reply hung after EOF")
            .unwrap()
            .expect_err("preflight drain timeout must fail");
        assert!(err.to_string().contains("incomplete output"), "{err:#}");
        drop(_cr);
    }

    // 2. Final unterminated AND newline-terminated `initialize` fill the undrained duplex writer
    //    during rmcp handshake inside `serve(...)`; EOF must still enforce the drain deadline.
    for line in [INIT_LINE.trim_end_matches('\n'), INIT_LINE] {
        let sv = make_lazy_server();
        let (mut cw, sr) = tokio::io::duplex(4096);
        let (sw, _cr) = tokio::io::duplex(24);
        let srv = tokio::spawn(async move {
            serve_stdio_lazy_with_server(sv, sr, sw, Duration::from_millis(120)).await
        });
        cw.write_all(line.as_bytes()).await.unwrap();
        drop(cw);
        let err = tokio::time::timeout(Duration::from_secs(2), srv)
            .await
            .expect("undrained initialize reply hung after EOF")
            .unwrap()
            .expect_err("initialize drain timeout must fail");
        assert!(err.to_string().contains("incomplete output"), "{err:#}");
        drop(_cr);
    }

    // 3. Full input queue behind a blocked preflight reply: 10 x 8,192 B newline-terminated
    //    `server/discover` requests exhaust the 8-slot pump channel on a 128 KiB duplex while
    //    stdout is undrained (24 B); bounded no-progress timeout must fail with incomplete output.
    {
        let sv = make_lazy_server();
        let (mut cw, sr) = tokio::io::duplex(128 * 1024);
        let (sw, _cr) = tokio::io::duplex(24);
        let srv = tokio::spawn(async move {
            serve_stdio_lazy_with_server(sv, sr, sw, Duration::from_millis(120)).await
        });
        for i in 0..10usize {
            let prefix = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":\"disc-{i}\",\"method\":\"server/discover\",\"params\":{{"
            );
            let suffix = "}}\n";
            let pad = " ".repeat(8192 - prefix.len() - suffix.len());
            let line = format!("{prefix}{pad}{suffix}");
            assert_eq!(line.len(), 8192);
            cw.write_all(line.as_bytes()).await.unwrap();
        }
        drop(cw);
        let err = tokio::time::timeout(Duration::from_secs(2), srv)
            .await
            .expect("full-queue blocked preflight reply hung after EOF")
            .unwrap()
            .expect_err("full-queue blocked preflight must fail");
        assert!(err.to_string().contains("incomplete output"), "{err:#}");
        drop(_cr);
    }
}

#[tokio::test]
async fn ready_wait_stdio_handles_inherited_nonblocking_pipes_without_mutating_flags() {
    use kmscua_desktop::private_desktop::{is_fd_nonblocking, set_fd_nonblocking};
    use std::io::{Read, Write};
    use std::os::fd::AsFd;

    let (in_r, mut in_w) = std::io::pipe().unwrap();
    let (mut out_r, mut out_w) = std::io::pipe().unwrap();
    set_fd_nonblocking(in_r.as_fd()).unwrap();
    set_fd_nonblocking(out_w.as_fd()).unwrap();
    assert!(is_fd_nonblocking(in_r.as_fd()).unwrap());
    assert!(is_fd_nonblocking(out_w.as_fd()).unwrap());

    // Fill the nonblocking output pipe to capacity so ReadyWaitWriter must wait on EAGAIN.
    let mut filler_bytes = 0usize;
    let fill_chunk = [b' '; 4096];
    loop {
        match out_w.write(&fill_chunk) {
            Ok(0) => break,
            Ok(n) => filler_bytes += n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("fill output pipe failed: {e}"),
        }
    }
    assert!(filler_bytes > 0);

    let rdr = ReadyWaitReader::from_borrowed(in_r.as_fd()).unwrap();
    let wtr = ReadyWaitWriter::from_borrowed(out_w.as_fd()).unwrap();
    let sv = make_lazy_server();
    let srv =
        tokio::spawn(async move { serve_stdio_lazy_with_server(sv, rdr, wtr, Duration::from_secs(2)).await });

    // Delay first request while nonblocking stdin is empty (must NOT disconnect on WouldBlock).
    tokio::time::sleep(Duration::from_millis(80)).await;
    in_w.write_all(format!("{INIT_LINE}{INITIALIZED_LINE}").as_bytes()).unwrap();
    drop(in_w);

    // Keep output pipe full briefly so ReadyWaitWriter hits WouldBlock, then drain filler + reply
    // while keeping `out_w` alive so we can verify both stdin and stdout keep O_NONBLOCK after exit.
    tokio::time::sleep(Duration::from_millis(60)).await;
    let out_bytes = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(move || {
            let mut all = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = out_r.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                all.extend_from_slice(&chunk[..n]);
                if all.len() > filler_bytes && all[filler_bytes..].contains(&b'\n') {
                    break;
                }
            }
            all
        }),
    )
    .await
    .expect("draining nonblocking output pipe timed out")
    .unwrap();

    tokio::time::timeout(Duration::from_secs(2), srv)
        .await
        .expect("inherited nonblocking stdio hung")
        .unwrap()
        .expect("inherited nonblocking stdio should succeed cleanly");

    assert!(out_bytes.len() > filler_bytes);
    let reply_s = std::str::from_utf8(&out_bytes[filler_bytes..]).unwrap().trim();
    let reply: Value = serde_json::from_str(reply_s).unwrap();
    assert_eq!(reply["id"], 1);
    assert!(is_fd_nonblocking(in_r.as_fd()).unwrap());
    assert!(is_fd_nonblocking(out_w.as_fd()).unwrap());
}

#[tokio::test]
async fn slowly_draining_large_blocking_reply_does_not_trip_full_queue_stall_timeout() {
    use std::future::Future;
    use std::io::{Read, Write};

    // Blocking pipe adapter mirroring `tokio::io::stdout()`'s single-`write_all` worker semantics.
    struct BlockingPipeOut {
        writer: Option<std::io::PipeWriter>,
        in_flight: Option<tokio::task::JoinHandle<(std::io::PipeWriter, std::io::Result<usize>)>>,
    }
    impl AsyncWrite for BlockingPipeOut {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let this = self.as_mut().get_mut();
            if this.in_flight.is_none() {
                let Some(mut w) = this.writer.take() else {
                    return Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "closed")));
                };
                let chunk = buf.to_vec();
                this.in_flight = Some(tokio::task::spawn_blocking(move || {
                    let res = w.write_all(&chunk).map(|()| chunk.len());
                    (w, res)
                }));
            }
            let h = this.in_flight.as_mut().unwrap();
            match Pin::new(h).poll(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Ok((w, res))) => {
                    this.in_flight = None;
                    this.writer = Some(w);
                    Poll::Ready(res)
                }
                Poll::Ready(Err(e)) => {
                    this.in_flight = None;
                    Poll::Ready(Err(std::io::Error::other(e)))
                }
            }
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    let (mut out_r, out_w) = std::io::pipe().unwrap();
    let (mut cw, sr) = tokio::io::duplex(256 * 1024);
    let sv = make_lazy_server();
    // Drain budget is 120 ms, while slow draining of the ~160 KiB reply spans ~600 ms.
    let srv = tokio::spawn(async move {
        serve_stdio_lazy_with_server(
            sv,
            sr,
            BlockingPipeOut { writer: Some(out_w), in_flight: None },
            Duration::from_millis(120),
        )
        .await
    });

    // Request 0 has a 160 KiB ID (> 64 KiB Linux pipe buffer); requests 1..=9 fill the 8-slot pump.
    let big_id = "x".repeat(160 * 1024);
    let first = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":\"{big_id}\",\"method\":\"server/discover\",\"params\":{{}}}}\n"
    );
    cw.write_all(first.as_bytes()).await.unwrap();
    for i in 1..10usize {
        let prefix =
            format!("{{\"jsonrpc\":\"2.0\",\"id\":\"slow-{i}\",\"method\":\"server/discover\",\"params\":{{");
        let suffix = "}}\n";
        let pad = " ".repeat(8192 - prefix.len() - suffix.len());
        cw.write_all(format!("{prefix}{pad}{suffix}").as_bytes()).await.unwrap();
    }
    drop(cw);

    // Drain 8 KiB every 25 ms (~500+ ms total, well past the 120 ms stall budget).
    let reader = tokio::task::spawn_blocking(move || {
        let mut all = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            std::thread::sleep(Duration::from_millis(25));
            let n = out_r.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            all.extend_from_slice(&buf[..n]);
        }
        all
    });

    let out_bytes =
        tokio::time::timeout(Duration::from_secs(5), reader).await.expect("slow reader timed out").unwrap();
    tokio::time::timeout(Duration::from_secs(2), srv)
        .await
        .expect("slowly draining server timed out")
        .unwrap()
        .expect("slowly draining large blocking reply must NOT trip stall timeout");

    let text = String::from_utf8(out_bytes).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 10, "expected all 10 discover replies");
    assert_eq!(serde_json::from_str::<Value>(lines[0]).unwrap()["id"], big_id);
}
