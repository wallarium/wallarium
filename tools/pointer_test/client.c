/* First-party, explicit private-compositor test input. Never connects by environment. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>
#include "virtual-pointer-client.h"
#include "xdg-output-client.h"

enum { MAX_ACTIONS = 64, MAX_EXTENT = 16384, MAX_GLOBALS = 512 };
struct action { char kind; uint32_t x, y; };
struct options {
    const char *socket, *exe;
    pid_t pid;
    uint64_t start;
    uint32_t width, height, deadline_ms;
    struct action actions[MAX_ACTIONS];
    size_t count;
};
struct state {
    struct wl_display *display;
    struct wl_registry *registry;
    struct wl_seat *seat;
    struct wl_output *output;
    struct zwlr_virtual_pointer_manager_v1 *manager;
    struct zxdg_output_manager_v1 *xdg_manager;
    struct zxdg_output_v1 *xdg;
    uint32_t ids[4], globals, seats, outputs, managers, xdg_managers;
    int32_t width, height, x, y;
    bool size_seen, position_seen, size_done, name_seen, pointer_capability, failed;
    char name[129];
    int pidfd;
    uint64_t deadline;
    const struct options *options;
};
static int fail(const char *reason) { fprintf(stderr, "pointer_test: %s\n", reason); return -1; }
static uint64_t now_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) _exit(125);
    return (uint64_t)ts.tv_sec * 1000 + (uint64_t)ts.tv_nsec / 1000000;
}
static void expired(int sig) { (void)sig; _exit(124); }
static bool number(const char *s, uint64_t max, uint64_t *out) {
    if (!s || !*s || strlen(s) > 20) return false;
    uint64_t n = 0;
    for (; *s; ++s) {
        if (*s < '0' || *s > '9') return false;
        unsigned digit = (unsigned)(*s - '0');
        if (digit > max || n > (max - digit) / 10) return false;
        n = n * 10 + (unsigned)(*s - '0');
    }
    *out = n; return true;
}
static int parse(int argc, char **argv, struct options *o) {
    /* Fixed order deliberately rejects duplicate options and unknown fallback modes. */
    const char *keys[] = {"--socket", "--pid", "--start", "--exe", "--width", "--height", "--deadline-ms", "--events"};
    if (argc != 17) return fail("eight explicit ordered options required");
    for (size_t i = 0; i < 8; ++i) if (strcmp(argv[1 + i * 2], keys[i])) return fail("invalid option order");
    uint64_t pid, start, width, height, deadline;
    if (!number(argv[4], INT_MAX, &pid) || !pid ||
        !number(argv[6], UINT64_MAX, &start) || !start ||
        !number(argv[10], MAX_EXTENT, &width) || width < 2 ||
        !number(argv[12], MAX_EXTENT, &height) || height < 2 ||
        !number(argv[14], 5000, &deadline) || deadline < 100)
        return fail("invalid numeric option");
    o->socket = argv[2]; o->pid = (pid_t)pid; o->start = start; o->exe = argv[8];
    o->width = (uint32_t)width; o->height = (uint32_t)height; o->deadline_ms = (uint32_t)deadline;
    if (o->socket[0] != '/' || strlen(o->socket) >= sizeof(((struct sockaddr_un *)0)->sun_path) || o->exe[0] != '/')
        return fail("absolute bounded socket and executable required");
    const char *events = argv[16];
    if (!*events || strlen(events) > 4096) return fail("invalid action bytes");
    char copy[4097]; strcpy(copy, events);
    bool inside = false, down = false;
    char *cursor = copy;
    while (cursor) {
        char *item = cursor, *comma = strchr(cursor, ',');
        if (comma) { *comma = 0; cursor = comma + 1; } else cursor = NULL;
        if (o->count == MAX_ACTIONS || !*item) return fail("invalid action count");
        struct action action = {0};
        if (!strncmp(item, "move:", 5)) {
            char *x = item + 5, *y = strchr(x, ':'); uint64_t nx, ny;
            if (!y) return fail("invalid move");
            *y++ = 0;
            if (!number(x, o->width - 1, &nx) || !nx || !number(y, o->height - 1, &ny) || !ny)
                return fail("move must be strictly inside logical extent");
            action = (struct action){'M', (uint32_t)nx, (uint32_t)ny}; inside = true;
        } else if (!strcmp(item, "down") && inside && !down) { action.kind = 'D'; down = true;
        } else if (!strcmp(item, "up") && down) { action.kind = 'U'; down = false;
        } else return fail("only ordered move/down/up actions accepted");
        o->actions[o->count++] = action;
    }
    if (down || !inside) return fail("batch must finish released and contain a move");
    return 0;
}
static bool process_matches(const struct options *o) {
    char path[64], buffer[4096], actual[PATH_MAX], expected[PATH_MAX];
    snprintf(path, sizeof(path), "/proc/%d/stat", o->pid);
    int fd = open(path, O_RDONLY | O_CLOEXEC); if (fd < 0) return false;
    ssize_t n = read(fd, buffer, sizeof(buffer) - 1); close(fd);
    if (n <= 0 || n == (ssize_t)sizeof(buffer) - 1) return false;
    buffer[n] = 0; char *end = strrchr(buffer, ')'); if (!end || end[1] != ' ') return false;
    char *save = NULL, *field = strtok_r(end + 2, " ", &save); uint64_t start = 0;
    for (int index = 3; index < 22 && field; ++index) field = strtok_r(NULL, " ", &save);
    if (!field || !number(field, UINT64_MAX, &start) || start != o->start) return false;
    snprintf(path, sizeof(path), "/proc/%d/exe", o->pid);
    n = readlink(path, actual, sizeof(actual) - 1); if (n <= 0 || n == (ssize_t)sizeof(actual) - 1) return false;
    actual[n] = 0;
    if (!realpath(o->exe, expected) || strcmp(expected, o->exe) || strcmp(actual, expected)) return false;
    struct stat a, b;
    return stat(path, &a) == 0 && stat(expected, &b) == 0 && S_ISREG(b.st_mode) && a.st_dev == b.st_dev && a.st_ino == b.st_ino;
}
static bool live(struct state *s) {
    struct pollfd p = {.fd = s->pidfd, .events = POLLIN};
    return now_ms() < s->deadline && poll(&p, 1, 0) == 0 && process_matches(s->options) && !s->failed;
}
static int wait_fd(struct state *s, int fd, short events) {
    for (;;) {
        if (!live(s)) return fail("deadline, identity or registry changed");
        uint64_t now = now_ms();
        if (now >= s->deadline) return fail("deadline expired before poll");
        uint64_t left = s->deadline - now;
        struct pollfd fds[2] = {{fd, events, 0}, {s->pidfd, POLLIN, 0}};
        int result = poll(fds, 2, (int)left);
        if (result < 0 && errno == EINTR) continue;
        if (result <= 0 || fds[1].revents || (fds[0].revents & (POLLERR | POLLHUP | POLLNVAL)))
            return fail("peer stalled or disconnected");
        if (fds[0].revents & events) return fds[0].revents;
    }
}
static int connect_owned(struct state *s) {
    const struct options *o = s->options;
    char canonical[PATH_MAX], parent[PATH_MAX];
    if (!realpath(o->socket, canonical) || strcmp(canonical, o->socket)) return fail("socket path not canonical");
    strcpy(parent, canonical); char *slash = strrchr(parent, '/'); if (!slash || slash == parent) return fail("private parent required"); *slash = 0;
    struct stat directory, directory_after, before, after;
    if (lstat(parent, &directory) || !S_ISDIR(directory.st_mode) || directory.st_uid != getuid() ||
        (directory.st_mode & 0777) != 0700 || lstat(canonical, &before) || !S_ISSOCK(before.st_mode) || before.st_uid != getuid())
        return fail("socket must belong to caller in private 0700 parent");
    if (!live(s)) return fail("server identity mismatch before connect");
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) return fail("socket failed");
    struct sockaddr_un address = {.sun_family = AF_UNIX}; strcpy(address.sun_path, canonical);
    if (connect(fd, (struct sockaddr *)&address, sizeof(address)) < 0) {
        if (errno != EINPROGRESS && errno != EAGAIN && errno != EINTR) goto reject;
        if (wait_fd(s, fd, POLLOUT) < 0) goto reject;
        int error = 0; socklen_t len = sizeof(error);
        if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &len) || error) goto reject;
    }
    struct ucred peer; socklen_t len = sizeof(peer);
    if (getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &peer, &len) || len != sizeof(peer) ||
        peer.pid != o->pid || peer.uid != getuid() || !live(s) || lstat(parent, &directory_after) ||
        directory.st_dev != directory_after.st_dev || directory.st_ino != directory_after.st_ino ||
        directory_after.st_uid != getuid() || (directory_after.st_mode & 0777) != 0700 ||
        !S_ISDIR(directory_after.st_mode) || lstat(canonical, &after) ||
        before.st_dev != after.st_dev || before.st_ino != after.st_ino || before.st_uid != after.st_uid || !S_ISSOCK(after.st_mode)) goto reject;
    /* libwayland takes ownership of this exact connected FD, including failure. */
    s->display = wl_display_connect_to_fd(fd);
    if (!s->display) return fail("connect_to_fd failed");
    wl_display_set_max_buffer_size(s->display, 65536);
    int flags = fcntl(wl_display_get_fd(s->display), F_GETFL);
    if (flags < 0 || fcntl(wl_display_get_fd(s->display), F_SETFL, flags | O_NONBLOCK)) return fail("nonblocking display failed");
    return 0;
reject:
    close(fd); return fail("connected peer/socket identity mismatch");
}
static void sync_done(void *data, struct wl_callback *callback, uint32_t serial) {
    (void)serial; *(bool *)data = true; wl_callback_destroy(callback);
}
static const struct wl_callback_listener sync_listener = {.done = sync_done};
static int sync_bounded(struct state *s) {
    bool done = false;
    struct wl_callback *callback = wl_display_sync(s->display);
    if (!callback || wl_callback_add_listener(callback, &sync_listener, &done)) return fail("sync allocation failed");
    while (!done) {
        if (!live(s)) return fail("deadline or identity failed");
        if (wl_display_dispatch_pending(s->display) < 0) return fail("dispatch failed");
        if (done) break;
        if (wl_display_prepare_read(s->display) < 0) continue;
        int flush;
        do { flush = wl_display_flush(s->display); } while (flush < 0 && errno == EINTR && live(s));
        if (flush < 0 && errno != EAGAIN) { wl_display_cancel_read(s->display); return fail("flush failed"); }
        short events = POLLIN | (flush < 0 ? POLLOUT : 0);
        int ready = wait_fd(s, wl_display_get_fd(s->display), events);
        if (ready < 0) { wl_display_cancel_read(s->display); return -1; }
        if (!(ready & POLLIN)) { wl_display_cancel_read(s->display); continue; }
        if (wl_display_read_events(s->display) < 0 && errno != EAGAIN && errno != EINTR) return fail("read failed");
    }
    return live(s) ? 0 : fail("deadline/identity changed after sync");
}
static void seat_caps(void *d, struct wl_seat *seat, uint32_t caps) {
    (void)seat; ((struct state *)d)->pointer_capability = (caps & WL_SEAT_CAPABILITY_POINTER) != 0;
}
static const struct wl_seat_listener seat_listener = {.capabilities = seat_caps};
static void output_geometry(void *d, struct wl_output *o, int32_t x, int32_t y, int32_t pw, int32_t ph,
                            int32_t sub, const char *make, const char *model, int32_t transform) {
    (void)o; (void)x; (void)y; (void)pw; (void)ph; (void)sub; (void)transform;
    if (strnlen(make, 257) > 256 || strnlen(model, 257) > 256) ((struct state *)d)->failed = true;
}
static void output_mode(void *d, struct wl_output *o, uint32_t flags, int32_t w, int32_t h, int32_t refresh) {
    (void)d; (void)o; (void)flags; (void)w; (void)h; (void)refresh;
}
static const struct wl_output_listener output_listener = {.geometry = output_geometry, .mode = output_mode};
static void global(void *data, struct wl_registry *r, uint32_t name, const char *interface, uint32_t version) {
    struct state *s = data;
    if (++s->globals > MAX_GLOBALS || strnlen(interface, 129) > 128 || !live(s)) { s->failed = true; return; }
    if (!strcmp(interface, "wl_seat")) {
        if (++s->seats != 1 || version < 1) { s->failed = true; return; }
        s->ids[0] = name; s->seat = wl_registry_bind(r, name, &wl_seat_interface, 1);
        if (!s->seat || wl_seat_add_listener(s->seat, &seat_listener, s)) s->failed = true;
    } else if (!strcmp(interface, "wl_output")) {
        if (++s->outputs != 1 || version < 1) { s->failed = true; return; }
        s->ids[1] = name; s->output = wl_registry_bind(r, name, &wl_output_interface, 1);
        if (!s->output || wl_output_add_listener(s->output, &output_listener, s)) s->failed = true;
    } else if (!strcmp(interface, "zwlr_virtual_pointer_manager_v1")) {
        if (++s->managers != 1 || version < 2) { s->failed = true; return; }
        s->ids[2] = name; s->manager = wl_registry_bind(r, name, &zwlr_virtual_pointer_manager_v1_interface, 2);
        if (!s->manager) s->failed = true;
    } else if (!strcmp(interface, "zxdg_output_manager_v1")) {
        if (++s->xdg_managers != 1 || version < 2) { s->failed = true; return; }
        s->ids[3] = name; s->xdg_manager = wl_registry_bind(r, name, &zxdg_output_manager_v1_interface, 2);
        if (!s->xdg_manager) s->failed = true;
    }
}
static void global_remove(void *data, struct wl_registry *r, uint32_t name) {
    (void)r; struct state *s = data;
    for (size_t i = 0; i < 4; ++i) if (s->ids[i] == name) s->failed = true;
}
static const struct wl_registry_listener registry_listener = {.global = global, .global_remove = global_remove};
static void logical_position(void *d, struct zxdg_output_v1 *o, int32_t x, int32_t y) {
    (void)o; struct state *s = d;
    if ((s->position_seen && (x != s->x || y != s->y)) || x || y) s->failed = true;
    s->x = x; s->y = y; s->position_seen = true;
}
static void logical_size(void *d, struct zxdg_output_v1 *o, int32_t w, int32_t h) {
    (void)o; struct state *s = d;
    if ((s->size_seen && (w != s->width || h != s->height)) || w != (int32_t)s->options->width || h != (int32_t)s->options->height) s->failed = true;
    s->width = w; s->height = h; s->size_seen = true;
}
static void logical_done(void *d, struct zxdg_output_v1 *o) { (void)o; ((struct state *)d)->size_done = true; }
static void logical_name(void *d, struct zxdg_output_v1 *o, const char *name) {
    (void)o; struct state *s = d; size_t length = strnlen(name, sizeof(s->name));
    if (!length || length >= sizeof(s->name) || (s->name_seen && strcmp(s->name, name))) { s->failed = true; return; }
    memcpy(s->name, name, length + 1); s->name_seen = true;
}
static void logical_description(void *d, struct zxdg_output_v1 *o, const char *description) {
    (void)o; if (strnlen(description, 257) > 256) ((struct state *)d)->failed = true;
}
static const struct zxdg_output_v1_listener xdg_listener = {
    .logical_position = logical_position, .logical_size = logical_size, .done = logical_done,
    .name = logical_name, .description = logical_description,
};
int main(int argc, char **argv) {
    struct options options = {0}; if (parse(argc, argv, &options)) return 2;
    /* A hard wall deadline also covers any unexpected blocking library call. */
    struct sigaction alarm_action = {.sa_handler = expired}; sigemptyset(&alarm_action.sa_mask);
    if (sigaction(SIGALRM, &alarm_action, NULL)) return 2;
    struct itimerval timer = {.it_value = {(time_t)(options.deadline_ms / 1000), (suseconds_t)(options.deadline_ms % 1000) * 1000}};
    if (setitimer(ITIMER_REAL, &timer, NULL)) return 2;
    struct state s = {.options = &options, .deadline = now_ms() + options.deadline_ms, .pidfd = -1};
    s.pidfd = (int)syscall(SYS_pidfd_open, options.pid, 0);
    int result = 1; size_t marshaled = 0, synced = 0; struct zwlr_virtual_pointer_v1 *pointer = NULL;
    if (s.pidfd < 0 || connect_owned(&s)) goto cleanup;
    s.registry = wl_display_get_registry(s.display);
    if (!s.registry || wl_registry_add_listener(s.registry, &registry_listener, &s) || sync_bounded(&s)) goto cleanup;
    if (s.seats != 1 || s.outputs != 1 || s.managers != 1 || s.xdg_managers != 1) { fail("required unique registry globals absent"); goto cleanup; }
    s.xdg = zxdg_output_manager_v1_get_xdg_output(s.xdg_manager, s.output);
    if (!s.xdg || zxdg_output_v1_add_listener(s.xdg, &xdg_listener, &s) || sync_bounded(&s)) goto cleanup;
    if (!s.size_seen || !s.position_seen || !s.size_done || !s.name_seen || !live(&s)) { fail("logical output not complete/current"); goto cleanup; }
    /* Deliberately no output association: nested winit's render transform is not pointer geometry. */
    pointer = zwlr_virtual_pointer_manager_v1_create_virtual_pointer_with_output(s.manager, s.seat, NULL);
    if (!pointer || sync_bounded(&s) || !s.pointer_capability) { fail("virtual pointer/seat capability unavailable"); goto cleanup; }
    for (size_t i = 0; i < options.count; ++i) {
        /* Dispatch already-arrived removals/size changes before enqueueing any input. */
        if (sync_bounded(&s) || !live(&s) || !s.pointer_capability) goto cleanup;
        struct action a = options.actions[i]; uint32_t time = (uint32_t)now_ms();
        if (a.kind == 'M') zwlr_virtual_pointer_v1_motion_absolute(pointer, time, a.x, a.y, options.width, options.height);
        else zwlr_virtual_pointer_v1_button(pointer, time, 0x110, a.kind == 'D' ? WL_POINTER_BUTTON_STATE_PRESSED : WL_POINTER_BUTTON_STATE_RELEASED);
        zwlr_virtual_pointer_v1_frame(pointer);
        ++marshaled;
        if (sync_bounded(&s)) goto cleanup;
        ++synced;
    }
    if (!live(&s)) goto cleanup;
    result = 0;
cleanup:
    /* Disconnect on every path. Device destruction is NOT a release guarantee after partial Down. */
    if (s.display) wl_display_disconnect(s.display);
    if (s.pidfd >= 0) close(s.pidfd);
    printf("{\"actions_marshaled\":%zu,\"actions_sync_completed\":%zu,\"requested_actions\":%zu,\"completed_sync\":%s,\"dom_verified\":false,\"pixels_verified\":false}\n", marshaled, synced, options.count, result == 0 ? "true" : "false");
    return result;
}
