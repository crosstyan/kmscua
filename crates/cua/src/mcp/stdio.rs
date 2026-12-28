use std::collections::VecDeque;
use std::future::Future;
use std::os::fd::{AsFd, BorrowedFd};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use kmscua_desktop::{
    private_desktop::{is_fd_nonblocking, ReadyWaitCancel, ReadyWaitFd},
    session::SessionPolicy,
    Backend,
};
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

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StdinEnd {
    Eof,
    Error,
}

#[cfg(test)]
pub(super) struct EofWatchReader<R, F> {
    inner: R,
    on_eof: Option<F>,
}

#[cfg(test)]
impl<R, F> EofWatchReader<R, F> {
    pub(super) fn new(inner: R, on_eof: F) -> Self {
        Self { inner, on_eof: Some(on_eof) }
    }
}

#[cfg(test)]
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

/// Bounded channel-backed `AsyncRead` fed by an independent stdin reader task so EOF and read
/// errors are detected immediately even while preflight or serve is blocked writing to stdout.
struct BoundedStdinReader {
    rx: tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    current: Vec<u8>,
    pos: usize,
    done: bool,
}

impl BoundedStdinReader {
    fn new(rx: tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>) -> Self {
        Self { rx, current: Vec::new(), pos: 0, done: false }
    }
}

impl AsyncRead for BoundedStdinReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = self.as_mut().get_mut();
        loop {
            if this.pos < this.current.len() {
                let take = (this.current.len() - this.pos).min(buf.remaining());
                buf.put_slice(&this.current[this.pos..this.pos + take]);
                this.pos += take;
                if this.pos == this.current.len() {
                    this.current.clear();
                    this.pos = 0;
                }
                return Poll::Ready(Ok(()));
            }
            if this.done {
                return Poll::Ready(Ok(()));
            }
            match this.rx.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    this.done = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    this.current = chunk;
                    this.pos = 0;
                }
                Poll::Ready(Some(Err(e))) => {
                    this.done = true;
                    return Poll::Ready(Err(e));
                }
            }
        }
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
    stdout_blocked: AtomicBool,
    stdout_progress: AtomicU64,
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
            stdout_blocked: AtomicBool::new(false),
            stdout_progress: AtomicU64::new(0),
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
        // Cap each write submission to 4 KiB (PIPE_BUF) so a slowly draining client reading
        // a large response through Tokio's blocking stdout refreshes `stdout_progress` on
        // every drained chunk instead of tripping the stall timeout.
        let slice = &buf[..buf.len().min(4096)];
        let p = Pin::new(&mut this.inner).poll_write(cx, slice);
        match &p {
            Poll::Pending => this.state.stdout_blocked.store(true, Ordering::Release),
            Poll::Ready(Ok(n)) => {
                this.state.stdout_blocked.store(false, Ordering::Release);
                if *n > 0 {
                    this.state.stdout_progress.fetch_add(1, Ordering::AcqRel);
                }
            }
            Poll::Ready(Err(_)) => this.state.stdout_blocked.store(false, Ordering::Release),
        }
        this.observe(&p);
        p
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.as_mut().get_mut();
        let p = Pin::new(&mut this.inner).poll_flush(cx);
        match &p {
            Poll::Pending => this.state.stdout_blocked.store(true, Ordering::Release),
            Poll::Ready(Ok(())) => {
                this.state.stdout_blocked.store(false, Ordering::Release);
                this.state.stdout_progress.fetch_add(1, Ordering::AcqRel);
            }
            Poll::Ready(Err(_)) => this.state.stdout_blocked.store(false, Ordering::Release),
        }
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

/// `AsyncRead` wrapper for an inherited `O_NONBLOCK` stdin descriptor that waits for kernel
/// readiness on `WouldBlock` without mutating shared `F_SETFL` flags.
pub(super) struct ReadyWaitReader {
    fd: Option<ReadyWaitFd>,
    in_flight: Option<tokio::task::JoinHandle<(ReadyWaitFd, std::io::Result<Vec<u8>>)>>,
    cancel: ReadyWaitCancel,
}

impl ReadyWaitReader {
    pub(super) fn from_borrowed(fd: BorrowedFd<'_>) -> std::io::Result<Self> {
        let (rw, cancel) = ReadyWaitFd::dup_borrowed(fd)?;
        Ok(Self { fd: Some(rw), in_flight: None, cancel })
    }
}

impl Drop for ReadyWaitReader {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl AsyncRead for ReadyWaitReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = self.as_mut().get_mut();
        if this.in_flight.is_none() {
            let Some(fd) = this.fd.take() else {
                return Poll::Ready(Ok(()));
            };
            let want = buf.remaining().min(8192);
            this.in_flight = Some(tokio::task::spawn_blocking(move || {
                let mut tmp = vec![0u8; want];
                let res = fd.read_waiting(&mut tmp).map(|n| {
                    tmp.truncate(n);
                    tmp
                });
                (fd, res)
            }));
        }
        let handle = this.in_flight.as_mut().expect("in_flight set");
        match Pin::new(handle).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(join_res) => {
                this.in_flight = None;
                match join_res {
                    Ok((fd, Ok(bytes))) => {
                        this.fd = Some(fd);
                        buf.put_slice(&bytes);
                        Poll::Ready(Ok(()))
                    }
                    Ok((fd, Err(e))) => {
                        this.fd = Some(fd);
                        Poll::Ready(Err(e))
                    }
                    Err(e) => Poll::Ready(Err(std::io::Error::other(e))),
                }
            }
        }
    }
}

/// `AsyncWrite` wrapper for an inherited `O_NONBLOCK` stdout descriptor that waits for kernel
/// writability on `WouldBlock` without mutating shared `F_SETFL` flags and reports exact partial
/// write counts so callers advance offsets cleanly.
pub(super) struct ReadyWaitWriter {
    fd: Option<ReadyWaitFd>,
    in_flight: Option<tokio::task::JoinHandle<(ReadyWaitFd, std::io::Result<usize>)>>,
    cancel: ReadyWaitCancel,
}

impl ReadyWaitWriter {
    pub(super) fn from_borrowed(fd: BorrowedFd<'_>) -> std::io::Result<Self> {
        let (rw, cancel) = ReadyWaitFd::dup_borrowed(fd)?;
        Ok(Self { fd: Some(rw), in_flight: None, cancel })
    }
}

impl Drop for ReadyWaitWriter {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl AsyncWrite for ReadyWaitWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let this = self.as_mut().get_mut();
        if this.in_flight.is_none() {
            let Some(fd) = this.fd.take() else {
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "stdout writer closed",
                )));
            };
            let chunk = buf[..buf.len().min(65536)].to_vec();
            this.in_flight = Some(tokio::task::spawn_blocking(move || {
                let res = fd.write_waiting(&chunk);
                (fd, res)
            }));
        }
        let handle = this.in_flight.as_mut().expect("in_flight set");
        match Pin::new(handle).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(join_res) => {
                this.in_flight = None;
                match join_res {
                    Ok((fd, res)) => {
                        this.fd = Some(fd);
                        Poll::Ready(res)
                    }
                    Err(e) => Poll::Ready(Err(std::io::Error::other(e))),
                }
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.as_mut().get_mut();
        if let Some(handle) = this.in_flight.as_mut() {
            match Pin::new(handle).poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(join_res) => {
                    this.in_flight = None;
                    match join_res {
                        Ok((fd, Ok(_))) => this.fd = Some(fd),
                        Ok((fd, Err(e))) => {
                            this.fd = Some(fd);
                            return Poll::Ready(Err(e));
                        }
                        Err(e) => return Poll::Ready(Err(std::io::Error::other(e))),
                    }
                }
            }
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.poll_flush(cx)
    }
}

enum LazyStdioIn {
    Blocking(tokio::io::Stdin),
    NonBlocking(ReadyWaitReader),
}

impl AsyncRead for LazyStdioIn {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Blocking(inner) => Pin::new(inner).poll_read(cx, buf),
            Self::NonBlocking(inner) => Pin::new(inner).poll_read(cx, buf),
        }
    }
}

enum LazyStdioOut {
    Blocking(tokio::io::Stdout),
    NonBlocking(ReadyWaitWriter),
}

impl AsyncWrite for LazyStdioOut {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Blocking(inner) => Pin::new(inner).poll_write(cx, buf),
            Self::NonBlocking(inner) => Pin::new(inner).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Blocking(inner) => Pin::new(inner).poll_flush(cx),
            Self::NonBlocking(inner) => Pin::new(inner).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Blocking(inner) => Pin::new(inner).poll_shutdown(cx),
            Self::NonBlocking(inner) => Pin::new(inner).poll_shutdown(cx),
        }
    }
}

pub async fn serve_stdio_lazy(
    lazy: Arc<crate::lazy_private::LazyPrivateBackend>,
    policy: SessionPolicy,
    max_side: Option<u32>,
) -> anyhow::Result<()> {
    let server = CuaServer::new_lazy(lazy, policy, max_side.unwrap_or(MAX_IMAGE_SIDE), true);
    let stdin = if is_fd_nonblocking(std::io::stdin().as_fd()).unwrap_or(false) {
        LazyStdioIn::NonBlocking(ReadyWaitReader::from_borrowed(std::io::stdin().as_fd())?)
    } else {
        LazyStdioIn::Blocking(tokio::io::stdin())
    };
    let stdout = if is_fd_nonblocking(std::io::stdout().as_fd()).unwrap_or(false) {
        LazyStdioOut::NonBlocking(ReadyWaitWriter::from_borrowed(std::io::stdout().as_fd())?)
    } else {
        LazyStdioOut::Blocking(tokio::io::stdout())
    };
    serve_stdio_lazy_with_server(server, stdin, stdout, POST_EOF_RESPONSE_DRAIN_BUDGET).await
}

pub(crate) async fn serve_stdio_lazy_with_server<R, W>(
    server: CuaServer,
    mut raw_in: R,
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

    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::channel::<std::io::Result<Vec<u8>>>(8);
    let pump_state = state.clone();
    let pump_task = tokio::spawn(async move {
        let mut scratch = vec![0u8; 8192];
        loop {
            match raw_in.read(&mut scratch).await {
                Ok(0) => {
                    pump_state.close_admission();
                    let _ = pump_state.eof_tx.send(true);
                    break;
                }
                Ok(n) => {
                    let mut pending = Some(Ok(scratch[..n].to_vec()));
                    let mut stall_start: Option<tokio::time::Instant> = None;
                    let mut stall_prog = 0u64;
                    let check_step =
                        (drain_budget / 4).clamp(Duration::from_millis(10), Duration::from_millis(50));
                    while let Some(item) = pending.take() {
                        match stdin_tx.try_send(item) {
                            Ok(()) => break,
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return,
                            Err(tokio::sync::mpsc::error::TrySendError::Full(item)) => {
                                match tokio::time::timeout(check_step, stdin_tx.reserve()).await {
                                    Ok(Ok(permit)) => {
                                        permit.send(item);
                                        break;
                                    }
                                    Ok(Err(_)) => return,
                                    Err(_) => {
                                        let blocked = pump_state.stdout_blocked.load(Ordering::Acquire);
                                        let prog = pump_state.stdout_progress.load(Ordering::Acquire);
                                        if blocked {
                                            match stall_start {
                                                Some(since)
                                                    if prog == stall_prog
                                                        && since.elapsed() >= drain_budget =>
                                                {
                                                    pump_state.record_error(
                                                        "MCP stdout response drain timed out with full input queue (incomplete output)".into(),
                                                    );
                                                    pump_state.close_admission();
                                                    let _ = pump_state.eof_tx.send(true);
                                                    let _ = pump_state.shutdown_tx.send(true);
                                                    return;
                                                }
                                                Some(_) if prog != stall_prog => {
                                                    stall_start = Some(tokio::time::Instant::now());
                                                    stall_prog = prog;
                                                }
                                                None => {
                                                    stall_start = Some(tokio::time::Instant::now());
                                                    stall_prog = prog;
                                                }
                                                _ => {}
                                            }
                                        } else {
                                            stall_start = None;
                                        }
                                        pending = Some(item);
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    pump_state.record_error(format!("MCP stdin read failed: {e}"));
                    pump_state.close_admission();
                    let _ = pump_state.eof_tx.send(true);
                    let _ = pump_state.shutdown_tx.send(true);
                    let _ = stdin_tx.try_send(Err(e));
                    break;
                }
            }
        }
    });

    let result = {
        let (ct_tx, mut ct_rx) = tokio::sync::oneshot::channel();
        let serve_fut = async {
            let mut stdin = tokio::io::BufReader::new(BoundedStdinReader::new(stdin_rx));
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

    pump_task.abort();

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
