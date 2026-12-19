# Skydive on Linux

The most useful next demo is **“Show me where to click, then watch me do
it.”** Keep a session open, draw a hint over a real application and wait
for the person to change the screen. Let them ask a follow-up without
reconnecting. This works as a teaching mode even when desktop input is
disabled. [OpenAI's product description](https://openai.com/index/meet-skydive/)
describes typed interaction, on-screen drawings and immediate interruption.
It does not specify the widget rendering technology.

## What worked on this machine

On GNOME Wayland, a [temporary test adapter](live-session.md#gnome-browser-experiment)
opened Activities, launched a signed-out Firefox profile and searched
YouTube. The model chose the query and correctly identified the title
and channel from the changing video. The browser started on YouTube,
and the adapter limited input to that task. No microphone or local
inference was involved.

The checked-in client streams video and previews proposals. Two pieces
of the test still need production implementations. The WebRTC peer ran
on a trusted proxy exit, and an experimental local program converted the
model's gestures into input. Neither is installed by the preview.

## Build order

### 1. Make the working connection repeatable

Keep signaling, credentials, display selection, H.264 encoding and all
input decisions on the workstation. Run the [Pion peer](../skydive/pion)
on a trusted exit through an authenticated relay. Reuse the private
[KSP2 pipes](../skydive/src/pion.rs). The exit can see video, typed
instructions and events, so name the exit in the sharing indicator.

Make the remote peer an explicit deployment target. Check its version
and public mapping against a configured pin before signaling. A failed
relay, unexpected candidate or pin mismatch must end the check. Preserve
the local client's loopback-only networking. Test with a mock exit and
socket tracing, including failure before the first frame request.

### 2. Let the user guide a running task

The current [session loop](../skydive/src/main.rs) submits one prompt
after the first frame. Add a separate local control channel so follow-ups
can arrive while capture continues. Correlate each `input.accepted` with
its originating event ID. The existing log treats every acknowledgement
as a prompt, including acknowledgements after command results.

Offer **Pause**, **Stop** and **Send correction** in a small local bar.
Pause stops new media and input. Stop closes the session. A correction
invalidates pending gestures. Keep local stop independent of the worker,
transport and model. Test by changing “open the first result” to “show
me the second one” during a delayed reply. No old click may land.

### 3. Render live hints on GNOME

The [event handler](../skydive/src/events.rs) already recognizes labels
and the controller can send the final one to `notify-send`. Start by
forwarding updated labels to a local renderer while the session is open.
Then add rectangles, arrows, ink and clearing. Advertise only the shapes
the renderer supports in the [offer](../skydive/src/signaling.rs).
Report a drawing as displayed only after the renderer accepts it.

On this GNOME Shell 51.2 desktop, a read-only Wayland registry probe found
fractional scaling and viewporter support. It found no
`zwlr_layer_shell_v1`. A thin GNOME Shell extension with a non-reactive
drawing surface is a good fit. [Freefall's GNOME renderer](https://github.com/colonelpanic8/freefall/blob/9480a079783b88e1848c282bd1639d90db494374/contrib/gnome-extension/extension.js)
uses GJS, St and Cairo. Keep parsing, layout and network access in the
user process. Send bounded drawing data to the extension. Clear it on
disconnect, lock or monitor changes.

**Capture feedback is the main risk.** KMS can include the overlay in
the outgoing picture. A click-through surface still has visible pixels.
Start with an unshared display or a window-only
[ScreenCast portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html)
stream. Draw a bright test marker and check the actual encoded frames
for it. Verify placement at fractional scale and after moving the window.
If clean capture cannot be established, offer post-session feedback.

### 4. Turn gestures into verified Linux actions

Share the [coordinate mapper](../crates/cua/src/live/action.rs), seat and
focus checks with the API controller. Keep the helper unable to inject
input. Only the controller can approve and submit a bounded gesture.
Map symbolic launcher requests such as `spotlight` to Super in GNOME.
In [cuad's key names](../crates/cuad/src/keymap.rs), `super` and `win`
send the Windows key while `meta` means Alt. Test both a named shortcut
and an ordinary key chord.

After a focus-changing click, wait for a fresh observation and check
the target before typing. Cancel queued work on human input and release
only held controls owned by that session. This desktop advertises
[GlobalShortcuts v2](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html),
ScreenCast v5 and RemoteDesktop v2. A registered stop shortcut and a
physical activity monitor serve different purposes. The portal versions
were queried locally. Grants and delivery under load still need testing.

### 5. Give background tasks their own desktop

Start a browser inside a private Wayland compositor while the user keeps
working on the physical seat. [Waywire's input receipts](https://github.com/joshuadavidthomas/waywire/blob/main/docs/input-delivery.md)
can identify the receiving window and dropped events. Follow
`WaitSettled` with a new frame to check the application result. Isolate
files, credentials, network and session bus separately. Test a modal
dialog stealing focus and a human taking over mid-drag.

## Linux demos worth trying

| Request | What would make the demo convincing |
|---|---|
| “Teach me how to route a microphone in qpwgraph.” | Point to the two ports, let the person connect them, then recognize the new link. No speech or mic capture is needed. |
| “Watch this build and catch the first error even if it scrolls away.” | Retain a short burst around visual changes in the [frame history](../crates/cua/src/live/feed/timeline.rs). Show the actual error frame and discard it when the task ends. |
| “Check my GTK app at 100% and 150% scaling.” | Run a repeatable interaction in a private session, show clipped controls side by side and attach the frame where the layout broke. |
| “Find a reference video while I keep coding.” | Search in a separate browser session and return the title and link without moving the host pointer or taking keyboard focus. |
| “Watch me do this once, then draft a shortcut.” | Capture an explicitly recorded demonstration, propose a readable sequence of typed actions and replay it only after review against a disposable fixture. |

These are proposed acceptance tests. The hosted browser experiment
verified only the foreground search on one display.
