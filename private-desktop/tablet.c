// Private Sway only. Wayland tablet-v2 delivers events to clients but has no
// virtual tablet input protocol, so add one input backend at wlroots startup.
#define _GNU_SOURCE
#define WLR_USE_UNSTABLE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>
#include <wlr/backend/interface.h>
#include <wlr/backend/multi.h>
#include <wlr/interfaces/wlr_tablet_tool.h>

static int channel = -1;
static struct wl_event_source *source;
static struct wlr_backend backend;
static struct wlr_tablet tablet;
static struct wlr_tablet_tool pen, eraser;
static struct wlr_tablet_tool_axis_event sample;
static enum { OUTSIDE, HOVER, CONTACT } phase;

static uint32_t now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void proximity(enum wlr_tablet_tool_proximity_state state) {
    struct wlr_tablet_tool_proximity_event event = {
        .tablet = &tablet, .tool = sample.tool, .time_msec = now_ms(),
        .x = sample.x, .y = sample.y, .state = state,
    };
    wl_signal_emit_mutable(&tablet.events.proximity, &event);
}

static void axes(void) {
    sample.time_msec = now_ms();
    wl_signal_emit_mutable(&tablet.events.axis, &sample);
}

static void tip(bool pressed, double pressure) {
    sample.pressure = pressure;
    axes();
    struct wlr_tablet_tool_tip_event event = {
        .tablet = &tablet, .tool = sample.tool, .time_msec = now_ms(),
        .x = sample.x, .y = sample.y,
        .state = pressed ? WLR_TABLET_TOOL_TIP_DOWN : WLR_TABLET_TOOL_TIP_UP,
    };
    wl_signal_emit_mutable(&tablet.events.tip, &event);
    phase = pressed ? CONTACT : HOVER;
}

static void cancel(void) {
    if (phase == CONTACT)
        tip(false, 0);
    if (phase == HOVER) {
        proximity(WLR_TABLET_TOOL_PROXIMITY_OUT);
        sample.tool = NULL;
        phase = OUTSIDE;
    }
}

static bool position(double x, double y, double tx, double ty) {
    return x >= 0 && x <= 1 && y >= 0 && y <= 1 &&
           tx >= -90 && tx <= 90 && ty >= -90 && ty <= 90;
}

// tablet.py paces the packets. X, Y and pressure are normalized, tilt is
// in degrees. A malformed packet or lost channel ends the current stroke.
static bool event(const char *packet) {
    char name[7], extra;
    double x, y, p, tx, ty;
    if (!strcmp(packet, "cancel")) {
        cancel();
    } else if (phase == OUTSIDE) {
        if (sscanf(packet, "in %6s %lf %lf %lf %lf%c", name, &x, &y, &tx, &ty, &extra) != 5 ||
            (strcmp(name, "pen") && strcmp(name, "eraser")) || !position(x, y, tx, ty))
            return false;
        sample = (struct wlr_tablet_tool_axis_event){
            .tablet = &tablet, .tool = !strcmp(name, "pen") ? &pen : &eraser,
            .updated_axes = WLR_TABLET_TOOL_AXIS_X | WLR_TABLET_TOOL_AXIS_Y |
                            WLR_TABLET_TOOL_AXIS_PRESSURE | WLR_TABLET_TOOL_AXIS_TILT_X |
                            WLR_TABLET_TOOL_AXIS_TILT_Y,
            .x = x, .y = y, .tilt_x = tx, .tilt_y = ty,
        };
        phase = HOVER;
        proximity(WLR_TABLET_TOOL_PROXIMITY_IN);
        axes();
    } else if (sscanf(packet, "move %lf %lf %lf %lf %lf%c", &x, &y, &p, &tx, &ty, &extra) == 5 &&
               position(x, y, tx, ty) && p >= 0 && p <= 1 && (phase == CONTACT || p == 0)) {
        sample.x = x;
        sample.y = y;
        sample.pressure = p;
        sample.tilt_x = tx;
        sample.tilt_y = ty;
        axes();
    } else if (phase == HOVER && sscanf(packet, "down %lf%c", &p, &extra) == 1 && p >= 0 && p <= 1) {
        tip(true, p);
    } else if (phase == CONTACT && !strcmp(packet, "up")) {
        tip(false, 0);
    } else if (phase == HOVER && !strcmp(packet, "out")) {
        cancel();
    } else {
        return false;
    }
    return true;
}

static bool reply(const char *text) {
    return send(channel, text, strlen(text), MSG_NOSIGNAL | MSG_DONTWAIT) > 0;
}

static void disconnect(void) {
    cancel();
    if (source)
        wl_event_source_remove(source);
    source = NULL;
    if (channel >= 0)
        close(channel);
    channel = -1;
}

static int receive(int fd, uint32_t mask, void *data) {
    (void)mask;
    (void)data;
    char packet[256];
    ssize_t n = recv(fd, packet, sizeof(packet), MSG_DONTWAIT);
    if (n < 0 && (errno == EAGAIN || errno == EINTR))
        return 0;
    bool ok = n > 0 && n < (ssize_t)sizeof(packet) && !memchr(packet, 0, n);
    if (ok) {
        packet[n] = 0;
        ok = event(packet);
    }
    if (!ok)
        cancel();
    if (n <= 0 || !reply(ok ? "ok" : "error"))
        disconnect();
    return 0;
}

static bool start(struct wlr_backend *base) {
    wl_signal_emit_mutable(&base->events.new_input, &tablet.base);
    return reply("ready");
}

static void destroy(struct wlr_backend *base) {
    disconnect();
    wl_signal_emit_mutable(&pen.events.destroy, NULL);
    wl_signal_emit_mutable(&eraser.events.destroy, NULL);
    wlr_tablet_finish(&tablet);
    wlr_backend_finish(base);
}

static void tool_init(struct wlr_tablet_tool *tool, enum wlr_tablet_tool_type type) {
    tool->type = type;
    tool->hardware_serial = type;
    tool->pressure = tool->tilt = true;
    wl_signal_init(&tool->events.destroy);
}

// Consume the launcher-only environment before Sway can start any children.
__attribute__((constructor)) static void take_channel(void) {
    const char *value = getenv("KMSCUA_TABLET_FD");
    if (!value)
        return;
    char *end;
    long fd = strtol(value, &end, 10);
    bool valid = !*end && fd > STDERR_FILENO && fd <= INT_MAX;
    unsetenv("KMSCUA_TABLET_FD");
    unsetenv("LD_PRELOAD");
    int type;
    socklen_t len = sizeof(type);
    struct sockaddr_storage peer;
    socklen_t size = sizeof(peer);
    if (!valid || getsockopt(fd, SOL_SOCKET, SO_TYPE, &type, &len))
        return;
    const char *backends = getenv("WLR_BACKENDS");
    if (fcntl(fd, F_SETFD, FD_CLOEXEC) < 0 || type != SOCK_SEQPACKET ||
        getpeername(fd, (struct sockaddr *)&peer, &size) || peer.ss_family != AF_UNIX ||
        strcmp(program_invocation_short_name, "sway") || !backends || strcmp(backends, "headless")) {
        close(fd);
        return;
    }
    channel = fd;
}

struct wlr_backend *wlr_backend_autocreate(struct wl_event_loop *loop, struct wlr_session **session) {
    typeof(wlr_backend_autocreate) *real = dlsym(RTLD_NEXT, "wlr_backend_autocreate");
    struct wlr_backend *multi = real(loop, session);
    if (!multi || channel < 0)
        return multi;

    static const struct wlr_backend_impl impl = {.start = start, .destroy = destroy};
    static const struct wlr_tablet_impl device = {.name = "kmscua"};
    wlr_backend_init(&backend, &impl);
    wlr_tablet_init(&tablet, &device, "kmscua pen");
    tool_init(&pen, WLR_TABLET_TOOL_TYPE_PEN);
    tool_init(&eraser, WLR_TABLET_TOOL_TYPE_ERASER);
    source = wl_event_loop_add_fd(loop, channel, WL_EVENT_READABLE, receive, NULL);
    if (!source || !wlr_multi_backend_add(multi, &backend))
        destroy(&backend);
    return multi;
}
