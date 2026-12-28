use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use kmscua_desktop::{session::SessionPolicy, Backend};
use rmcp::{ErrorData, ServiceExt};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use super::pin::cleanup_left_button;
use super::{err, CuaServer, MAX_IMAGE_SIDE};

pub(super) const MAX_JSONRPC_INPUT_LINE_BYTES: usize = 8 << 20;
const POST_EOF_RESPONSE_DRAIN_BUDGET: Duration = Duration::from_secs(2);

pub(super) enum LazySignalState {
    Unarmed,
    Running { stop_tx: tokio::sync::watch::Sender<bool>, handle: std::thread::JoinHandle<()>, armed: bool },
}

async fn stop_signal_thread(state: &mut LazySignalState) {
    if let LazySignalState::Running { stop_tx, handle, .. } =
        std::mem::replace(state, LazySignalState::Unarmed)
    {
        let _ = stop_tx.send(true);
        let _ = tokio::task::spawn_blocking(move || {
            let _ = handle.join();
        })
        .await;
    }
}

impl CuaServer {
    pub(super) async fn ensure_lazy_signals_armed(&self) -> Result<(), ErrorData> {
        let Some(sig_mutex) = &self.lazy_signals else {
            return Ok(());
        };
        let mut guard = sig_mutex.lock().await;
        match &*guard {
            LazySignalState::Running { armed: true, .. } => return Ok(()),
            LazySignalState::Running { armed: false, .. } => stop_signal_thread(&mut guard).await,
            LazySignalState::Unarmed => {}
        }
        let Some(lazy) = self.lazy.clone() else {
            return Ok(());
        };
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<anyhow::Result<()>>();
        let (shutdown_tx, shutdown_signaled) = (self.shutdown_tx.clone(), self.shutdown_signaled.clone());
        let handle = std::thread::Builder::new()
            .name("kmscua-lazy-sig".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_io().build() {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = ack_tx.send(Err(anyhow::anyhow!("create lazy signal runtime: {e}")));
                        return;
                    }
                };
                rt.block_on(async move {
                    use tokio::signal::unix::{signal, SignalKind};
                    let signals = (|| -> anyhow::Result<_> {
                        Ok((
                            signal(SignalKind::terminate())?,
                            signal(SignalKind::hangup())?,
                            signal(SignalKind::interrupt())?,
                        ))
                    })();
                    let (mut term, mut hup, mut int) = match signals {
                        Ok(s) => s,
                        Err(e) => {
                            let _ = ack_tx.send(Err(e.context("register lazy signal handlers")));
                            return;
                        }
                    };
                    if ack_tx.send(Ok(())).is_err() {
                        return;
                    }
                    let fired = tokio::select! {
                        _ = term.recv() => true,
                        _ = hup.recv() => true,
                        _ = int.recv() => true,
                        _ = wait_watch_true(&mut stop_rx) => false,
                    };
                    if fired {
                        shutdown_signaled.store(true, Ordering::Release);
                        let _ = shutdown_tx.send(true);
                        lazy.begin_shutdown();
                    }
                });
            })
            .map_err(|e| ErrorData::internal_error(format!("spawn lazy signal thread: {e}"), None))?;

        *guard = LazySignalState::Running { stop_tx, handle, armed: false };
        match ack_rx.await {
            Ok(Ok(())) => {
                if let LazySignalState::Running { armed, .. } = &mut *guard {
                    *armed = true;
                }
                Ok(())
            }
            res => {
                stop_signal_thread(&mut guard).await;
                match res {
                    Ok(Err(e)) => Err(err(e)),
                    _ => Err(ErrorData::internal_error("lazy signal thread exited before arming", None)),
                }
            }
        }
    }

    pub(super) async fn stop_lazy_signals(&self) {
        if let Some(sig_mutex) = &self.lazy_signals {
            let mut guard = sig_mutex.lock().await;
            stop_signal_thread(&mut guard).await;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StdinEnd {
    Eof,
    Error,
}

pub(super) struct EofWatchReader<R, F> {
    inner: R,
    on_eof: Option<F>,
}

impl<R, F> EofWatchReader<R, F> {
    pub(super) fn new(inner: R, on_eof: F) -> Self {
        Self { inner, on_eof: Some(on_eof) }
    }
}

impl<R, F> AsyncRead for EofWatchReader<R, F>
where
    R: AsyncRead + Unpin,
    F: FnOnce(StdinEnd, Option<String>) + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        let this = self.as_mut().get_mut();
        let poll = Pin::new(&mut this.inner).poll_read(cx, buf);
        match &poll {
            Poll::Ready(Ok(())) if buf.filled().len() == before => {
                if let Some(cb) = this.on_eof.take() {
                    cb(StdinEnd::Eof, None);
                }
            }
            Poll::Ready(Err(e)) => {
                if let Some(cb) = this.on_eof.take() {
                    cb(StdinEnd::Error, Some(e.to_string()));
                }
            }
            _ => {}
        }
        poll
    }
}

/// Line-atomic JSON-RPC reader: holds partial non-`\n`-terminated bytes until a complete line
/// (or EOF) arrives so `rmcp 1.8.0` never discards an in-flight prefix on cancelled `receive()`.
struct AtomicLineJsonRpcReader<R> {
    inner: R,
    ready: VecDeque<u8>,
    pending_line: Vec<u8>,
    discarding_oversized: bool,
    eof_seen: bool,
}

impl<R> AtomicLineJsonRpcReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            ready: VecDeque::new(),
            pending_line: Vec::new(),
            discarding_oversized: false,
            eof_seen: false,
        }
    }

    fn drain_ready(&mut self, buf: &mut ReadBuf<'_>) -> usize {
        let take = self.ready.len().min(buf.remaining());
        if take == 0 {
            return 0;
        }
        let (front, back) = self.ready.as_slices();
        if take <= front.len() {
            buf.put_slice(&front[..take]);
        } else {
            buf.put_slice(front);
            buf.put_slice(&back[..take - front.len()]);
        }
        self.ready.drain(..take);
        take
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for AtomicLineJsonRpcReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = self.as_mut().get_mut();
        if this.drain_ready(buf) > 0 || this.eof_seen {
            return Poll::Ready(Ok(()));
        }
        let mut scratch = [0u8; 8192];
        loop {
            let mut rbuf = ReadBuf::new(&mut scratch);
            match Pin::new(&mut this.inner).poll_read(cx, &mut rbuf) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {
                    let chunk = rbuf.filled();
                    if chunk.is_empty() {
                        this.eof_seen = true;
                        if this.discarding_oversized {
                            this.discarding_oversized = false;
                            this.pending_line.clear();
                            this.ready.extend(b"\x00oversized_jsonrpc_line");
                        } else {
                            this.ready.extend(this.pending_line.drain(..));
                        }
                        let _ = this.drain_ready(buf);
                        return Poll::Ready(Ok(()));
                    }
                    for &b in chunk {
                        if b == b'\n' {
                            if this.discarding_oversized {
                                this.discarding_oversized = false;
                                this.pending_line.clear();
                                this.ready.extend(b"\x00oversized_jsonrpc_line\n");
                            } else {
                                this.ready.extend(this.pending_line.drain(..));
                                this.ready.push_back(b'\n');
                            }
                        } else if !this.discarding_oversized {
                            if this.pending_line.len() < MAX_JSONRPC_INPUT_LINE_BYTES {
                                this.pending_line.push(b);
                            } else {
                                this.pending_line.clear();
                                this.discarding_oversized = true;
                            }
                        }
                    }
                    if this.drain_ready(buf) > 0 {
                        return Poll::Ready(Ok(()));
                    }
                }
            }
        }
    }
}

struct LazyTransportState {
    shutdown_signaled: Arc<AtomicBool>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    eof_tx: tokio::sync::watch::Sender<bool>,
    eof_rx: tokio::sync::watch::Receiver<bool>,
    lazy: Arc<crate::lazy_private::LazyPrivateBackend>,
    backend: Arc<dyn Backend>,
    first_error: Mutex<Option<String>>,
}

impl LazyTransportState {
    fn new(server: &CuaServer, lazy: Arc<crate::lazy_private::LazyPrivateBackend>) -> Self {
        let (eof_tx, eof_rx) = tokio::sync::watch::channel(false);
        Self {
            shutdown_signaled: server.shutdown_signaled.clone(),
            shutdown_tx: server.shutdown_tx.clone(),
            eof_tx,
            eof_rx,
            backend: lazy.clone(),
            lazy,
            first_error: Mutex::new(None),
        }
    }

    fn record_error(&self, msg: String) {
        let mut slot = self.first_error.lock().unwrap();
        if slot.is_none() {
            *slot = Some(msg);
        }
    }

    fn close_admission(&self) {
        self.shutdown_signaled.store(true, Ordering::Release);
        self.lazy.begin_shutdown();
        self.backend.interrupt_active();
    }
}

struct ErrorWatchWriter<W> {
    inner: W,
    state: Arc<LazyTransportState>,
    err_fired: bool,
}

impl<W> ErrorWatchWriter<W> {
    fn observe<T>(&mut self, poll: &Poll<std::io::Result<T>>) {
        if let Poll::Ready(Err(e)) = poll {
            if !self.err_fired {
                self.err_fired = true;
                self.state.record_error(format!("MCP stdout write failed: {e}"));
                self.state.close_admission();
                let _ = self.state.shutdown_tx.send(true);
            }
        }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ErrorWatchWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.as_mut().get_mut();
        let p = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.observe(&p);
        p
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.as_mut().get_mut();
        let p = Pin::new(&mut this.inner).poll_flush(cx);
        this.observe(&p);
        p
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.as_mut().get_mut();
        let p = Pin::new(&mut this.inner).poll_shutdown(cx);
        this.observe(&p);
        p
    }
}

pub async fn serve_stdio(
    backend: Arc<dyn Backend>,
    policy: SessionPolicy,
    max_side: Option<u32>,
) -> anyhow::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let (mut term, mut hup, mut int) =
        (signal(SignalKind::terminate())?, signal(SignalKind::hangup())?, signal(SignalKind::interrupt())?);
    let server = CuaServer::new_with_policy(backend.clone(), policy, max_side.unwrap_or(MAX_IMAGE_SIDE));
    let (left_button, shutdown_signaled) = (server.left_button.clone(), server.shutdown_signaled.clone());
    let result = tokio::select! {
        r = serve_plain(server) => r,
        _ = term.recv() => Ok(()),
        _ = hup.recv() => Ok(()),
        _ = int.recv() => Ok(()),
    };
    shutdown_signaled.store(true, Ordering::Release);
    backend.interrupt_active();
    let cleanup = cleanup_left_button(&left_button).await;
    backend.shutdown();
    match (result, cleanup) {
        (Ok(()), c) => c,
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(c)) => {
            log::error!("shutdown left-button cleanup failed: {c:#}");
            Err(e)
        }
    }
}

async fn serve_plain(server: CuaServer) -> anyhow::Result<()> {
    let (mut stdin, mut stdout) = (tokio::io::BufReader::new(tokio::io::stdin()), tokio::io::stdout());
    let Some(first_line) = preflight_initialize(&mut stdin, &mut stdout).await? else {
        return Ok(());
    };
    let reader = AtomicLineJsonRpcReader::new(std::io::Cursor::new(first_line.into_bytes()).chain(stdin));
    server.serve((reader, stdout)).await?.waiting().await?;
    Ok(())
}

struct LazyStdioReader {
    fd: kmscua_desktop::private_desktop::RestoringNonBlockingFd,
    retry: Option<Pin<Box<tokio::time::Sleep>>>,
    idle_ms: u64,
}

impl LazyStdioReader {
    fn stdin() -> std::io::Result<Self> {
        Ok(Self {
            fd: kmscua_desktop::private_desktop::RestoringNonBlockingFd::from_stdio(0)?,
            retry: None,
            idle_ms: 1,
        })
    }
}

impl AsyncRead for LazyStdioReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = self.as_mut().get_mut();
        if let Some(sleep) = this.retry.as_mut() {
            if sleep.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            this.retry = None;
        }
        let mut scratch = [0u8; 8192];
        let want = buf.remaining().min(scratch.len());
        loop {
            match this.fd.read_nonblocking(&mut scratch[..want]) {
                Ok(n) => {
                    this.idle_ms = 1;
                    buf.put_slice(&scratch[..n]);
                    return Poll::Ready(Ok(()));
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let delay = Duration::from_millis(this.idle_ms);
                    this.idle_ms = (this.idle_ms * 2).min(8);
                    let mut sleep = Box::pin(tokio::time::sleep(delay));
                    if sleep.as_mut().poll(cx).is_pending() {
                        this.retry = Some(sleep);
                        return Poll::Pending;
                    }
                }
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }
}

struct LazyStdioWriter {
    fd: kmscua_desktop::private_desktop::RestoringNonBlockingFd,
    retry: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl LazyStdioWriter {
    fn stdout() -> std::io::Result<Self> {
        Ok(Self { fd: kmscua_desktop::private_desktop::RestoringNonBlockingFd::from_stdio(1)?, retry: None })
    }
}

impl AsyncWrite for LazyStdioWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let this = self.as_mut().get_mut();
        if let Some(sleep) = this.retry.as_mut() {
            if sleep.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            this.retry = None;
        }
        loop {
            match this.fd.write_nonblocking(buf) {
                Ok(n) => return Poll::Ready(Ok(n)),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let mut sleep = Box::pin(tokio::time::sleep(Duration::from_millis(2)));
                    if sleep.as_mut().poll(cx).is_pending() {
                        this.retry = Some(sleep);
                        return Poll::Pending;
                    }
                }
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

pub async fn serve_stdio_lazy(
    lazy: Arc<crate::lazy_private::LazyPrivateBackend>,
    policy: SessionPolicy,
    max_side: Option<u32>,
) -> anyhow::Result<()> {
    let server = CuaServer::new_lazy(lazy, policy, max_side.unwrap_or(MAX_IMAGE_SIDE), true);
    let stdin = LazyStdioReader::stdin()?;
    let stdout = LazyStdioWriter::stdout()?;
    serve_stdio_lazy_with_server(server, stdin, stdout, POST_EOF_RESPONSE_DRAIN_BUDGET).await
}

pub(crate) async fn serve_stdio_lazy_with_server<R, W>(
    server: CuaServer,
    raw_in: R,
    raw_out: W,
    drain_budget: Duration,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let lazy = server.lazy.clone().expect("lazy server requires LazyPrivateBackend");
    let backend: Arc<dyn Backend> = lazy.clone();
    let (left_button, shutdown_signaled, shutdown_tx) =
        (server.left_button.clone(), server.shutdown_signaled.clone(), server.shutdown_tx.clone());
    let mut shutdown_rx = server.shutdown_rx.clone();
    let state = Arc::new(LazyTransportState::new(&server, lazy.clone()));

    let result = {
        let (ct_tx, mut ct_rx) = tokio::sync::oneshot::channel();
        let serve_fut = async {
            let s_in = state.clone();
            let watched = EofWatchReader::new(raw_in, move |end, detail| match end {
                StdinEnd::Eof => {
                    s_in.close_admission();
                    let _ = s_in.eof_tx.send(true);
                }
                StdinEnd::Error => {
                    if let Some(msg) = detail {
                        s_in.record_error(format!("MCP stdin read failed: {msg}"));
                    }
                    s_in.close_admission();
                    let _ = s_in.eof_tx.send(true);
                    let _ = s_in.shutdown_tx.send(true);
                }
            });
            let mut stdin = tokio::io::BufReader::new(watched);
            let mut stdout = ErrorWatchWriter { inner: raw_out, state: state.clone(), err_fired: false };
            let Some(first_line) = preflight_initialize(&mut stdin, &mut stdout).await? else {
                return Ok::<(), anyhow::Error>(());
            };
            let reader =
                AtomicLineJsonRpcReader::new(std::io::Cursor::new(first_line.into_bytes()).chain(stdin));
            let running = server.clone().serve((reader, stdout)).await?;
            let _ = ct_tx.send(running.cancellation_token());
            running.waiting().await?;
            Ok(())
        };
        tokio::pin!(serve_fut);

        let mut eof_rx = state.eof_rx.clone();
        let eof_expired = async {
            wait_watch_true(&mut eof_rx).await;
            tokio::time::sleep(drain_budget).await;
        };
        tokio::pin!(eof_expired);

        tokio::select! {
            biased;
            r = &mut serve_fut => r,
            _ = &mut eof_expired => {
                state.record_error(
                    "MCP stdout response drain timed out after stdin EOF (incomplete output)".into(),
                );
                if let Ok(ct) = ct_rx.try_recv() {
                    ct.cancel();
                    let _ = tokio::time::timeout(Duration::from_millis(120), &mut serve_fut).await;
                }
                Ok(())
            }
            _ = wait_watch_true(&mut shutdown_rx) => {
                if let Ok(ct) = ct_rx.try_recv() {
                    ct.cancel();
                    tokio::time::timeout(Duration::from_millis(120), &mut serve_fut).await.unwrap_or(Ok(()))
                } else {
                    Ok(())
                }
            }
        }
    };

    shutdown_signaled.store(true, Ordering::Release);
    let _ = shutdown_tx.send(true);
    backend.interrupt_active();
    let button_cleanup = cleanup_left_button(&left_button).await;
    backend.shutdown();
    let lazy_cleanup = lazy.finish_shutdown().await;
    server.stop_lazy_signals().await;

    let first_err = state.first_error.lock().unwrap().take();
    let effective = first_err.map(|m| Err(anyhow::anyhow!("{m}"))).unwrap_or(result);
    match (effective, button_cleanup, lazy_cleanup) {
        (Err(e), _, lazy_res) => {
            if let Err(le) = lazy_res {
                log::error!("lazy shutdown error: {le:#}");
            }
            Err(e)
        }
        (Ok(()), Err(be), Err(le)) => {
            log::error!("shutdown left-button cleanup failed: {be:#}");
            Err(le)
        }
        (Ok(()), Err(be), Ok(())) => Err(be),
        (Ok(()), Ok(()), lazy_res) => lazy_res,
    }
}

pub(super) async fn read_preflight_line_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let mut oversized = false;
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            return Ok(if oversized {
                Some("\x00oversized_jsonrpc_line".into())
            } else if buf.is_empty() {
                None
            } else {
                Some(String::from_utf8(buf).unwrap_or_else(|_| "\x00invalid_utf8_jsonrpc_line".into()))
            });
        }
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            if !oversized && buf.len() + nl <= max_bytes {
                buf.extend_from_slice(&avail[..=nl]);
            } else {
                buf.clear();
                oversized = true;
            }
            reader.consume(nl + 1);
            return Ok(Some(if oversized {
                "\x00oversized_jsonrpc_line\n".into()
            } else {
                String::from_utf8(buf).unwrap_or_else(|_| "\x00invalid_utf8_jsonrpc_line\n".into())
            }));
        }
        let len = avail.len();
        if !oversized && buf.len() + len <= max_bytes {
            buf.extend_from_slice(avail);
        } else {
            buf.clear();
            oversized = true;
        }
        reader.consume(len);
    }
}

pub(super) async fn preflight_initialize<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut R,
    writer: &mut W,
) -> anyhow::Result<Option<String>> {
    loop {
        let Some(line) = read_preflight_line_bounded(reader, MAX_JSONRPC_INPUT_LINE_BYTES).await? else {
            return Ok(None);
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            return Ok(Some(line));
        };
        if val.get("method").and_then(|m| m.as_str()) == Some("initialize") {
            return Ok(Some(line));
        }
        if let Some(id) = val.get("id").filter(|id| !id.is_null()) {
            let mut bytes = serde_json::to_vec(&serde_json::json!({
                "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "Method not found" }
            }))?;
            bytes.push(b'\n');
            writer.write_all(&bytes).await?;
            writer.flush().await?;
        }
    }
}

async fn wait_watch_true(rx: &mut tokio::sync::watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}
