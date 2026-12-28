use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kmscua::{Button, Request};
use kmscua_desktop::{
    backend::{inspect_private_socket_pin, open_cuad_socket_pin, Endpoint, PrivatePinStatus},
    private_desktop::PrivateDesktop,
    session::SessionPolicy,
    Backend,
};
use rmcp::{
    model::{CallToolResult, Content},
    ErrorData,
};

use super::{bad, err, CuaServer, DisplayTarget, Screen, TurnCancel};

const BUTTON_CALL_TIMEOUT: Duration = Duration::from_secs(1);
const CLEANUP_BUTTON_TIMEOUT: Duration = Duration::from_millis(500);
const PRIVATE_REPLACED_NOTICE: &str = "Private desktop replaced. Reconnect MCP to the intended session.";
const CUAD_REPLACED_NEEDS_SHOT_NOTICE: &str = "cuad socket replaced. Use a fresh screenshot before input.";
const CUAD_REPLACED_NEW_SHOT_NOTICE: &str = "cuad socket replaced. Use the new screenshot for input.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PinCheck {
    Matching,
    Missing,
    Replaced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PendingNotice {
    CuadReplaced,
    PrivateReplaced,
}

pub(super) struct EndpointState {
    pub(super) endpoint: Endpoint,
    pub(super) pin: Option<(Arc<std::fs::File>, (u64, u64))>,
    pub(super) reset_complete_for: Option<(u64, u64)>,
    pub(super) private_notified: bool,
    pub(super) pending_notice: Option<PendingNotice>,
    pub(super) needs_frame_after_turnover: bool,
}

impl EndpointState {
    pub(super) fn new(endpoint: Endpoint) -> Self {
        use std::os::unix::fs::MetadataExt;
        let pin = match &endpoint {
            Endpoint::Untracked => None,
            Endpoint::Private { original_pin, .. } => {
                original_pin.metadata().ok().map(|m| (original_pin.clone(), (m.dev(), m.ino())))
            }
            Endpoint::Cuad { path } => open_cuad_socket_pin(path).ok(),
        };
        let reset_complete_for = pin.as_ref().map(|(_, id)| *id);
        Self {
            endpoint,
            pin,
            reset_complete_for,
            private_notified: false,
            pending_notice: None,
            needs_frame_after_turnover: false,
        }
    }

    pub(super) fn from_pinned_private(endpoint: Endpoint, pin_id: (u64, u64)) -> anyhow::Result<Self> {
        let Endpoint::Private { original_pin, .. } = &endpoint else {
            anyhow::bail!("expected private endpoint at lazy commit");
        };
        Ok(Self {
            pin: Some((original_pin.clone(), pin_id)),
            endpoint,
            reset_complete_for: Some(pin_id),
            private_notified: false,
            pending_notice: None,
            needs_frame_after_turnover: false,
        })
    }

    /// Record an observed `cuad` socket pin; returns `true` when turnover reset is required.
    fn observe_cuad_pin(&mut self, file: &Arc<std::fs::File>, id: (u64, u64)) -> bool {
        match &self.pin {
            None => {
                self.pin = Some((file.clone(), id));
                self.reset_complete_for = Some(id);
                false
            }
            Some((_, old)) if *old == id && self.reset_complete_for == Some(id) => false,
            Some(_) => {
                self.pending_notice = Some(PendingNotice::CuadReplaced);
                self.needs_frame_after_turnover = true;
                true
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct HeldButton {
    pub(super) button: Button,
    pub(super) backend: Arc<dyn Backend>,
    pub(super) pin_id: Option<(u64, u64)>,
    pub(super) press_id: u64,
}

#[derive(Default)]
pub(super) struct LeftButtonState {
    pub(super) closing: bool,
    pub(super) held: Option<HeldButton>,
    pub(super) stale_after_turnover: bool,
    pub(super) next_press_id: u64,
}

impl CuaServer {
    pub(super) fn commit_lazy_endpoint(&self, desktop: &PrivateDesktop) -> anyhow::Result<(u64, u64)> {
        let pin_id = desktop.socket_pin_id();
        let next_ep = EndpointState::from_pinned_private(desktop.endpoint(), pin_id)?;
        let mut ep = self.endpoint_state.lock().unwrap();
        if matches!(ep.endpoint, Endpoint::Untracked) {
            *ep = next_ep;
        }
        drop(ep);
        *self.screen.lock().unwrap() = Screen::AwaitingFrame(DisplayTarget::All);
        Ok(pin_id)
    }

    async fn reset_after_cuad_turnover(&self, new_file: Arc<std::fs::File>, new_pin_id: (u64, u64)) {
        self.invalidate_screen();
        *self.policy.lock().unwrap() = SessionPolicy::from_status(None);
        *self.hand.lock().await = None;
        #[cfg(feature = "atspi")]
        {
            *self.ui.lock().await = None;
        }
        let mut lb = self.left_button.lock().await;
        if let Some(held) = &lb.held {
            if held.pin_id != Some(new_pin_id) {
                log::warn!("cuad socket replaced while {:?} was held; retiring hold", held.button);
                lb.held = None;
            }
        }
        lb.stale_after_turnover = true;
        drop(lb);
        let mut ep = self.endpoint_state.lock().unwrap();
        ep.pin = Some((new_file, new_pin_id));
        ep.reset_complete_for = Some(new_pin_id);
    }

    fn note_private_replaced(&self) {
        self.invalidate_screen();
        let mut ep = self.endpoint_state.lock().unwrap();
        if !ep.private_notified {
            ep.private_notified = true;
            ep.pending_notice = Some(PendingNotice::PrivateReplaced);
        }
        drop(ep);
        if let Some(lazy) = &self.lazy {
            lazy.retire_failed("private desktop session replaced");
        }
    }

    fn note_private_missing(&self) {
        self.invalidate_screen();
        if let Some(lazy) = &self.lazy {
            lazy.retire_failed("private desktop control socket disappeared");
        }
    }

    pub(super) async fn prepare_turn(
        &self,
        tool_name: &str,
        frame_flag: Arc<std::sync::atomic::AtomicBool>,
        turn_cancel: TurnCancel,
    ) -> (Self, Option<(u64, u64)>) {
        let mut turn = self.clone();
        turn.active_pin_id = None;
        turn.missing_cuad_error = None;
        turn.indeterminate_private_error = None;
        turn.batch_failure_meta = Arc::new(Mutex::new(None));
        turn.frame_published_in_turn = Some(frame_flag);
        turn.turn_cancel = Some(turn_cancel);

        let endpoint = self.endpoint_state.lock().unwrap().endpoint.clone();
        match endpoint {
            Endpoint::Untracked => (turn, None),
            Endpoint::Private { dir, dir_pin, .. } => {
                let orig_id = self.endpoint_state.lock().unwrap().pin.as_ref().map(|(_, id)| *id);
                match inspect_private_socket_pin(&dir, &dir_pin, orig_id) {
                    PrivatePinStatus::Matching(cur_id) => {
                        turn.active_pin_id = Some(cur_id);
                        (turn, Some(cur_id))
                    }
                    PrivatePinStatus::Replaced => {
                        self.note_private_replaced();
                        (turn, orig_id)
                    }
                    PrivatePinStatus::Missing => {
                        self.note_private_missing();
                        (turn, orig_id)
                    }
                    PrivatePinStatus::Indeterminate(detail) => {
                        let msg = format!("cannot verify private desktop socket pin: {detail}");
                        if tool_name == "doctor" {
                            turn.indeterminate_private_error = Some((dir, msg));
                        } else {
                            turn.missing_cuad_error = Some(msg);
                        }
                        (turn, orig_id)
                    }
                }
            }
            Endpoint::Cuad { path } => match open_cuad_socket_pin(&path) {
                Ok((new_file, new_id)) => {
                    if self.endpoint_state.lock().unwrap().observe_cuad_pin(&new_file, new_id) {
                        self.reset_after_cuad_turnover(new_file.clone(), new_id).await;
                    }
                    if let Some(pinned) = self.backend.pinned_for_tool(&new_file) {
                        turn.backend = pinned;
                    }
                    turn.active_pin_id = Some(new_id);
                    (turn, Some(new_id))
                }
                Err(open_err) => {
                    self.invalidate_screen();
                    let prev_pin = self.endpoint_state.lock().unwrap().pin.clone();
                    if tool_name != "doctor" {
                        if let Some((old_file, old_id)) = &prev_pin {
                            if let Some(pinned) = self.backend.pinned_for_tool(old_file) {
                                turn.backend = pinned;
                            }
                            turn.active_pin_id = Some(*old_id);
                        } else {
                            turn.missing_cuad_error = Some(format!("{open_err:#}"));
                        }
                    }
                    (turn, prev_pin.map(|(_, id)| id))
                }
            },
        }
    }

    pub(super) async fn finish_turn_observation(&self, entry_pin_id: Option<(u64, u64)>) -> Option<String> {
        use crate::lazy_private::CommittedPinObservation;

        let endpoint = self.endpoint_state.lock().unwrap().endpoint.clone();
        match endpoint {
            Endpoint::Untracked => None,
            Endpoint::Private { dir, dir_pin, .. } => {
                let orig_id = self.endpoint_state.lock().unwrap().pin.as_ref().map(|(_, id)| *id);
                match inspect_private_socket_pin(&dir, &dir_pin, orig_id) {
                    PrivatePinStatus::Matching(cur_id) => {
                        if let Some(lazy) = &self.lazy {
                            let lazy_ref = lazy.clone();
                            let obs =
                                tokio::task::spawn_blocking(move || lazy_ref.observe_committed_pin(cur_id))
                                    .await
                                    .unwrap_or_else(|e| {
                                        CommittedPinObservation::Indeterminate(format!("join failed: {e}"))
                                    });
                            match obs {
                                CommittedPinObservation::Live => {}
                                CommittedPinObservation::Replaced => {
                                    self.note_private_replaced();
                                    return Some("private session replaced".into());
                                }
                                CommittedPinObservation::Missing => {
                                    self.note_private_missing();
                                    return Some("private desktop control socket disappeared".into());
                                }
                                CommittedPinObservation::Exited(reason) => {
                                    self.invalidate_screen();
                                    lazy.retire_failed(reason.clone());
                                    return Some(reason);
                                }
                                CommittedPinObservation::Indeterminate(detail) => {
                                    self.invalidate_screen();
                                    return Some(format!(
                                        "cannot verify private desktop socket pin: {detail}"
                                    ));
                                }
                            }
                        }
                        if entry_pin_id.is_some() && entry_pin_id != Some(cur_id) {
                            self.note_private_replaced();
                            return Some("private session replaced".into());
                        }
                        None
                    }
                    PrivatePinStatus::Replaced => {
                        self.note_private_replaced();
                        Some("private session replaced".into())
                    }
                    PrivatePinStatus::Missing => {
                        self.note_private_missing();
                        Some("private desktop control socket disappeared".into())
                    }
                    PrivatePinStatus::Indeterminate(detail) => {
                        self.invalidate_screen();
                        Some(format!("cannot verify private desktop socket pin: {detail}"))
                    }
                }
            }
            Endpoint::Cuad { path } => {
                match open_cuad_socket_pin(&path) {
                    Ok((post_file, post_id)) if entry_pin_id != Some(post_id) => {
                        self.invalidate_screen();
                        if self.endpoint_state.lock().unwrap().observe_cuad_pin(&post_file, post_id) {
                            self.reset_after_cuad_turnover(post_file, post_id).await;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => self.invalidate_screen(),
                }
                None
            }
        }
    }

    pub(super) async fn scrub_pin_loss_result(
        &self,
        tool_name: &str,
        raw_result: Result<CallToolResult, ErrorData>,
        loss_msg: String,
        batch_idx: Option<usize>,
    ) -> Result<CallToolResult, ErrorData> {
        if tool_name == "doctor" {
            let buttons = self.hand.lock().await.as_ref().map(|(_, h)| h.clone());
            let diag = match &self.lazy {
                Some(lazy) => lazy.current_failed_doctor(buttons),
                None => self.backend.doctor(buttons),
            };
            return Ok(CallToolResult::success(vec![Content::text(diag)]));
        }
        match raw_result {
            Ok(mut ok_res) if ok_res.is_error == Some(true) => {
                let idx = batch_idx.unwrap_or(0);
                ok_res.content = vec![Content::text(format!(
                    "actions[{idx}] failed: {loss_msg}. Stopped after {idx} completed actions."
                ))];
                Ok(ok_res)
            }
            _ => Err(ErrorData::internal_error(loss_msg, None)),
        }
    }

    pub(super) fn drain_notice_into(
        &self,
        res: Result<CallToolResult, ErrorData>,
    ) -> Result<CallToolResult, ErrorData> {
        let Some(kind) = self.endpoint_state.lock().unwrap().pending_notice.take() else {
            return res;
        };
        let screen_ready = matches!(&*self.screen.lock().unwrap(), Screen::Ready { .. });
        let text = match kind {
            PendingNotice::PrivateReplaced => PRIVATE_REPLACED_NOTICE,
            PendingNotice::CuadReplaced => match &res {
                Ok(ok_res) if ok_res.is_error != Some(true) && screen_ready => CUAD_REPLACED_NEW_SHOT_NOTICE,
                _ => CUAD_REPLACED_NEEDS_SHOT_NOTICE,
            },
        };
        match res {
            Ok(mut call_res) => {
                call_res.content.push(Content::text(text));
                Ok(call_res)
            }
            Err(mut err_data) => {
                err_data.message = format!("{}\n{text}", err_data.message).into();
                Err(err_data)
            }
        }
    }

    fn inspect_endpoint_pin(ep_state: &Mutex<EndpointState>, expected_pin: Option<(u64, u64)>) -> PinCheck {
        let Some(want) = expected_pin else {
            return PinCheck::Matching;
        };
        let (recorded, endpoint) = {
            let ep = ep_state.lock().unwrap();
            (ep.pin.as_ref().map(|(_, id)| *id), ep.endpoint.clone())
        };
        if recorded.is_some() && recorded != Some(want) {
            return PinCheck::Replaced;
        }
        match endpoint {
            Endpoint::Cuad { path } => match open_cuad_socket_pin(&path) {
                Ok((_, cur)) if cur == want => PinCheck::Matching,
                Ok(_) => PinCheck::Replaced,
                Err(_) => PinCheck::Missing,
            },
            Endpoint::Private { dir, dir_pin, .. } => {
                match inspect_private_socket_pin(&dir, &dir_pin, Some(want)) {
                    PrivatePinStatus::Matching(cur) if cur == want => PinCheck::Matching,
                    PrivatePinStatus::Matching(_) | PrivatePinStatus::Replaced => PinCheck::Replaced,
                    PrivatePinStatus::Missing | PrivatePinStatus::Indeterminate(_) => PinCheck::Missing,
                }
            }
            Endpoint::Untracked => PinCheck::Matching,
        }
    }

    pub(super) async fn do_button(&self, button: Button, down: bool) -> Result<(), ErrorData> {
        self.check_not_cancelled()?;
        self.check_cuad_available()?;
        if button != Button::Left {
            if self.endpoint_state.lock().unwrap().needs_frame_after_turnover {
                return Err(bad("take a screenshot before sending input"));
            }
            let physical = self.physical(button).await;
            self.check_not_cancelled()?;
            return self
                .blocking(move |c| c.call(&Request::PointerButton { button: physical, down }))
                .await
                .map(|_| ());
        }
        if down {
            self.do_left_button_down().await
        } else {
            self.do_left_button_up().await
        }
    }

    async fn do_left_button_down(&self) -> Result<(), ErrorData> {
        if self.endpoint_state.lock().unwrap().needs_frame_after_turnover {
            return Err(bad("take a screenshot before sending input"));
        }
        {
            let st = self.left_button.lock().await;
            if st.closing {
                return Err(ErrorData::internal_error("server shutting down", None));
            }
            if st.held.is_some() {
                return Err(bad("left mouse button is already held; call left_mouse_up first"));
            }
        }
        let phys = self.physical(Button::Left).await;
        let mut st = self.left_button.clone().lock_owned().await;
        self.check_not_cancelled()?;
        if st.closing {
            return Err(ErrorData::internal_error("server shutting down", None));
        }
        if self.endpoint_state.lock().unwrap().needs_frame_after_turnover {
            return Err(bad("take a screenshot before sending input"));
        }
        let pin_id = self.active_pin_id;
        check_button_pin(&mut st, &self.endpoint_state, pin_id, "press")?;
        if st.held.is_some() {
            return Err(bad("left mouse button is already held; call left_mouse_up first"));
        }
        st.next_press_id += 1;
        let press_id = st.next_press_id;
        let (ep_state, shut_flag, backend, cancel) = (
            self.endpoint_state.clone(),
            self.shutdown_signaled.clone(),
            self.backend.clone(),
            self.turn_cancel.clone(),
        );
        st.held = Some(HeldButton { button: phys, backend: backend.clone(), pin_id, press_id });

        tokio::spawn(async move {
            if st.closing {
                clear_press(&mut st, press_id);
                if Self::inspect_endpoint_pin(&ep_state, pin_id) == PinCheck::Replaced {
                    st.stale_after_turnover = true;
                }
                return Err(ErrorData::internal_error("server shutting down", None));
            }
            if cancel.as_ref().is_some_and(TurnCancel::is_cancelled) {
                clear_press(&mut st, press_id);
                return Err(ErrorData::internal_error("request cancelled", None));
            }
            match send_button_blocking(backend.clone(), phys, true, cancel).await? {
                Ok(()) => {
                    if Self::inspect_endpoint_pin(&ep_state, pin_id) == PinCheck::Replaced {
                        clear_press(&mut st, press_id);
                        st.stale_after_turnover = true;
                    } else {
                        st.stale_after_turnover = false;
                    }
                    Ok(())
                }
                Err(e) => {
                    if shut_flag.load(Ordering::Acquire) {
                        retire_if_replaced(&mut st, &ep_state, pin_id, press_id);
                        return Err(err(e));
                    }
                    let up = tokio::task::spawn_blocking(move || {
                        backend.call_timeout(
                            &Request::PointerButton { button: phys, down: false },
                            BUTTON_CALL_TIMEOUT,
                        )
                    })
                    .await
                    .map_err(|je| anyhow::anyhow!("join compensating button up: {je}"))
                    .and_then(|r| r);
                    match up {
                        Ok(_) => {
                            clear_press(&mut st, press_id);
                            Err(err(e))
                        }
                        Err(up_err) => {
                            retire_if_replaced(&mut st, &ep_state, pin_id, press_id);
                            Err(err(e.context(format!(
                                "button press failed and compensating release failed: {up_err:#}"
                            ))))
                        }
                    }
                }
            }
        })
        .await
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
    }

    async fn do_left_button_up(&self) -> Result<(), ErrorData> {
        let need_fallback = {
            let st = self.left_button.lock().await;
            check_up_preconditions(&st)?;
            st.held.is_none()
        };
        let fallback = if need_fallback {
            if self.endpoint_state.lock().unwrap().needs_frame_after_turnover {
                return Err(bad("take a screenshot before sending input"));
            }
            Some(self.physical(Button::Left).await)
        } else {
            None
        };
        let mut st = self.left_button.clone().lock_owned().await;
        self.check_not_cancelled()?;
        check_up_preconditions(&st)?;
        let pin_id = self.active_pin_id;
        let (expected_press_id, expected_pin, phys, backend) = match &st.held {
            Some(held) => {
                if Self::inspect_endpoint_pin(&self.endpoint_state, held.pin_id) == PinCheck::Replaced {
                    st.held = None;
                    st.stale_after_turnover = true;
                    return Err(ErrorData::internal_error(
                        "daemon socket replaced before button release",
                        None,
                    ));
                }
                (Some(held.press_id), held.pin_id, held.button, held.backend.clone())
            }
            None => {
                if self.endpoint_state.lock().unwrap().needs_frame_after_turnover {
                    return Err(bad("take a screenshot before sending input"));
                }
                check_button_pin(&mut st, &self.endpoint_state, pin_id, "release")?;
                (None, pin_id, fallback.unwrap_or(Button::Left), self.backend.clone())
            }
        };
        let (ep_state, cancel) = (self.endpoint_state.clone(), self.turn_cancel.clone());

        tokio::spawn(async move {
            if st.closing {
                return Err(ErrorData::internal_error("server shutting down", None));
            }
            if cancel.as_ref().is_some_and(TurnCancel::is_cancelled) {
                return Err(ErrorData::internal_error("request cancelled", None));
            }
            if let Some(want_id) = expected_press_id {
                if !st.held.as_ref().is_some_and(|h| h.press_id == want_id && h.pin_id == expected_pin) {
                    return Err(ErrorData::internal_error("held button state changed before release", None));
                }
                if Self::inspect_endpoint_pin(&ep_state, expected_pin) == PinCheck::Replaced {
                    st.held = None;
                    st.stale_after_turnover = true;
                    return Err(ErrorData::internal_error(
                        "daemon socket replaced before button release",
                        None,
                    ));
                }
            } else if st.held.is_some()
                || st.stale_after_turnover
                || Self::inspect_endpoint_pin(&ep_state, expected_pin) != PinCheck::Matching
            {
                return Err(ErrorData::internal_error("button session state changed before release", None));
            }
            match send_button_blocking(backend, phys, false, cancel).await? {
                Ok(()) => {
                    if let Some(want_id) = expected_press_id {
                        clear_press(&mut st, want_id);
                    }
                    Ok(())
                }
                Err(e) => {
                    if let Some(want_id) = expected_press_id {
                        retire_if_replaced(&mut st, &ep_state, expected_pin, want_id);
                    }
                    Err(err(e))
                }
            }
        })
        .await
        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
    }
}

fn check_up_preconditions(st: &LeftButtonState) -> Result<(), ErrorData> {
    if st.closing {
        return Err(ErrorData::internal_error("server shutting down", None));
    }
    if st.held.is_none() && st.stale_after_turnover {
        return Err(bad(
            "no left mouse button is held on the replacement daemon session; call left_mouse_down after taking a fresh screenshot",
        ));
    }
    Ok(())
}

fn check_button_pin(
    st: &mut LeftButtonState,
    ep_state: &Mutex<EndpointState>,
    pin_id: Option<(u64, u64)>,
    action: &str,
) -> Result<(), ErrorData> {
    match CuaServer::inspect_endpoint_pin(ep_state, pin_id) {
        PinCheck::Matching => Ok(()),
        PinCheck::Missing => {
            Err(ErrorData::internal_error(format!("daemon socket unavailable before button {action}"), None))
        }
        PinCheck::Replaced => {
            st.stale_after_turnover = true;
            Err(ErrorData::internal_error(format!("daemon socket replaced before button {action}"), None))
        }
    }
}

fn clear_press(st: &mut LeftButtonState, press_id: u64) {
    if st.held.as_ref().is_some_and(|h| h.press_id == press_id) {
        st.held = None;
    }
}

fn retire_if_replaced(
    st: &mut LeftButtonState,
    ep: &Mutex<EndpointState>,
    pin_id: Option<(u64, u64)>,
    press_id: u64,
) {
    if CuaServer::inspect_endpoint_pin(ep, pin_id) == PinCheck::Replaced {
        clear_press(st, press_id);
        st.stale_after_turnover = true;
    }
}

async fn send_button_blocking(
    backend: Arc<dyn Backend>,
    button: Button,
    down: bool,
    cancel: Option<TurnCancel>,
) -> Result<anyhow::Result<()>, ErrorData> {
    match tokio::task::spawn_blocking(move || {
        if cancel.as_ref().is_some_and(TurnCancel::is_cancelled) {
            return None;
        }
        Some(backend.call_timeout(&Request::PointerButton { button, down }, BUTTON_CALL_TIMEOUT).map(drop))
    })
    .await
    {
        Ok(None) => Err(ErrorData::internal_error("request cancelled", None)),
        Ok(Some(res)) => Ok(res),
        Err(e) => Ok(Err(anyhow::anyhow!("join button call: {e}"))),
    }
}

pub(super) async fn cleanup_left_button(
    left_button: &Arc<tokio::sync::Mutex<LeftButtonState>>,
) -> anyhow::Result<()> {
    let mut st = tokio::time::timeout(BUTTON_CALL_TIMEOUT + Duration::from_millis(500), left_button.lock())
        .await
        .map_err(|_| anyhow::anyhow!("timed out waiting for in-flight left mouse button press during shutdown; release unconfirmed"))?;
    st.closing = true;
    let Some(held) = st.held.clone() else {
        return Ok(());
    };
    let (button, b) = (held.button, held.backend);
    let res = tokio::time::timeout(
        CLEANUP_BUTTON_TIMEOUT + Duration::from_millis(250),
        tokio::task::spawn_blocking(move || {
            b.call_timeout(&Request::PointerButton { button, down: false }, CLEANUP_BUTTON_TIMEOUT)
        }),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timed out releasing held {button:?} button during shutdown"))?
    .map_err(|e| anyhow::anyhow!("join left button cleanup: {e}"))?;
    res.map(|_| st.held = None)
        .map_err(|e| e.context(format!("failed to release held {button:?} button during shutdown")))
}
