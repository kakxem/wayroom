// Fixed-size four-seat Wayland input probe. Usage: seat-lab TITLE EVENTS.log
#define _GNU_SOURCE
#include "xdg.h"
#include <cairo.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <wayland-client.h>
#include <xkbcommon/xkbcommon.h>

enum { W = 640, H = 360, SIZE = W * H * 4 };
static struct wl_compositor *compositor;
static struct wl_shm *shm;
static struct wl_surface *surface;
static struct xdg_wm_base *wm;
static struct xkb_context *ctx;
static const char *title;
static FILE *events;
static int configured, dirty;
static const unsigned colors[] = {0xffcf38, 0x3995ff, 0xb179ff, 0x36d68a};

struct input {
    struct xkb_state *state;
    struct wl_pointer *pointer;
    struct wl_keyboard *keyboard;
    int id, x, y, inside, focus, clicks, keys;
    char text[24];
};
static struct input *seats[32];
static void color(cairo_t *cr, unsigned rgb) {
    cairo_set_source_rgb(cr, (rgb >> 16) / 255., ((rgb >> 8) & 255) / 255., (rgb & 255) / 255.);
}
static void label(cairo_t *cr, int x, int y, int size, unsigned c, const char *s) {
    color(cr, c);
    cairo_set_font_size(cr, size);
    cairo_move_to(cr, x, y);
    cairo_show_text(cr, s);
}
static void render(cairo_t *cr) {
    color(cr, 0x101521);
    cairo_paint(cr);
    cairo_select_font_face(cr, "DejaVu Sans", CAIRO_FONT_SLANT_NORMAL, CAIRO_FONT_WEIGHT_BOLD);
    label(cr, 22, 37, 22, 0xffffff, title);
    label(cr, 466, 34, 13, 0x91a7bc, "WAYROOM    /    LAB");
    cairo_select_font_face(cr, "DejaVu Sans Mono", CAIRO_FONT_SLANT_NORMAL,
                           CAIRO_FONT_WEIGHT_NORMAL);
    label(cr, 34, 75, 13, 0x99aabc, "SEAT       FOCUS    CLICKS    KEYS    INPUT");
    for (int i = 0; i < 4; i++) {
        struct input *s = seats[i];
        int y = 86 + i * 64;
        unsigned c = colors[i % 4];
        color(cr, s && s->focus ? 0x233145 : 0x18202e);
        cairo_rectangle(cr, 20, y, 600, 56);
        cairo_fill(cr);
        color(cr, c);
        cairo_rectangle(cr, 20, y, 4, 56);
        cairo_fill(cr);
        char line[80];
        snprintf(line, sizeof(line), "seat%d", i);
        label(cr, 34, y + 33, 16, c, line);
        label(cr, 121, y + 33, 15, s && s->focus ? c : 0x99aabc,
              !s         ? "N/A"
              : s->focus ? "ON"
                         : "OFF");
        if (s) {
            snprintf(line, sizeof(line), "%4d    %4d", s->clicks, s->keys);
            label(cr, 191, y + 33, 16, 0xffffff, line);
            label(cr, 331, y + 33, 17, c, s->text);
        }
    }
    for (int i = 0; i < 32; i++) {
        struct input *s = seats[i];
        if (!s || !s->inside)
            continue;
        color(cr, colors[i % 4]);
        cairo_arc(cr, s->x, s->y, 7, 0, 6.29);
        cairo_fill(cr);
        cairo_arc(cr, s->x, s->y, 11, 0, 6.29);
        cairo_stroke(cr);
    }
}
static void draw(void) {
    int fd = memfd_create("lab", MFD_CLOEXEC);
    if (fd < 0 || ftruncate(fd, SIZE))
        abort();
    void *data = mmap(NULL, SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (data == MAP_FAILED)
        abort();
    struct wl_shm_pool *pool = wl_shm_create_pool(shm, fd, SIZE);
    close(fd);
    struct wl_buffer *b = wl_shm_pool_create_buffer(pool, 0, W, H, W * 4, WL_SHM_FORMAT_XRGB8888);
    wl_shm_pool_destroy(pool);
    cairo_surface_t *img =
        cairo_image_surface_create_for_data(data, CAIRO_FORMAT_RGB24, W, H, W * 4);
    cairo_t *cr = cairo_create(img);
    render(cr);
    cairo_destroy(cr);
    cairo_surface_destroy(img);
    munmap(data, SIZE);
    wl_surface_attach(surface, b, 0, 0);
    wl_surface_damage(surface, 0, 0, W, H);
    wl_surface_commit(surface);
    wl_buffer_destroy(b);
    dirty = 0;
}

static void log_event(struct input *s, const char *event, int value) {
    fprintf(events, "seat%d %s %d x=%d y=%d clicks=%d keys=%d text=%s\n", s->id, event, value, s->x,
            s->y, s->clicks, s->keys, s->text);
    dirty = 1;
}
static void motion(void *d, struct wl_pointer *p, uint32_t t, wl_fixed_t x, wl_fixed_t y) {
    struct input *s = d;
    s->x = wl_fixed_to_int(x);
    s->y = wl_fixed_to_int(y);
    s->inside = 1;
    log_event(s, "motion", 1);
}
static void enter(void *d, struct wl_pointer *p, uint32_t serial, struct wl_surface *surf,
                  wl_fixed_t x, wl_fixed_t y) {
    motion(d, p, 0, x, y);
}
static void leave(void *d, struct wl_pointer *p, uint32_t serial, struct wl_surface *surf) {
    struct input *s = d;
    s->inside = 0;
    log_event(s, "leave", 0);
}
static void button(void *d, struct wl_pointer *p, uint32_t serial, uint32_t t, uint32_t b,
                   uint32_t state) {
    struct input *s = d;
    s->clicks += state;
    log_event(s, state ? "press" : "release", b);
}
static void axis(void *d, struct wl_pointer *p, uint32_t t, uint32_t a, wl_fixed_t v) {
    log_event(d, "scroll", v);
}
static const struct wl_pointer_listener pointer = {
    .enter = enter, .leave = leave, .motion = motion, .button = button, .axis = axis};

static void keymap(void *d, struct wl_keyboard *k, uint32_t fmt, int fd, uint32_t size) {
    struct input *s = d;
    char *buf = mmap(NULL, size, PROT_READ, MAP_PRIVATE, fd, 0);
    close(fd);
    if (buf == MAP_FAILED)
        return;
    struct xkb_keymap *map = xkb_keymap_new_from_string(ctx, buf, fmt, 0);
    munmap(buf, size);
    if (!map)
        return;
    xkb_state_unref(s->state);
    s->state = xkb_state_new(map);
    xkb_keymap_unref(map);
}
static void focus(void *d, struct wl_keyboard *k, uint32_t serial, struct wl_surface *surf,
                  struct wl_array *keys) {
    struct input *s = d;
    s->focus = 1;
    log_event(s, "focus", 1);
}
static void blur(void *d, struct wl_keyboard *k, uint32_t serial, struct wl_surface *surf) {
    struct input *s = d;
    s->focus = 0;
    log_event(s, "focus", 0);
}
static void key(void *d, struct wl_keyboard *k, uint32_t serial, uint32_t t, uint32_t code,
                uint32_t state) {
    struct input *s = d;
    if (state) {
        s->keys++;
        uint32_t c = s->state ? xkb_state_key_get_utf32(s->state, code + 8) : 0;
        size_t n = strlen(s->text);
        if (c == 8 && n)
            s->text[n - 1] = 0;
        if (c >= 32 && c <= 126) {
            if (n == sizeof(s->text) - 1) {
                memmove(s->text, s->text + 1, n);
                n--;
            }
            s->text[n] = c;
        }
    }
    log_event(s, state ? "keydown" : "keyup", code);
}
static void mods(void *d, struct wl_keyboard *k, uint32_t serial, uint32_t dep, uint32_t lat,
                 uint32_t lock, uint32_t group) {
    struct input *s = d;
    if (s->state)
        xkb_state_update_mask(s->state, dep, lat, lock, 0, 0, group);
}
static const struct wl_keyboard_listener keyboard = {
    .keymap = keymap, .enter = focus, .leave = blur, .key = key, .modifiers = mods};
static void capabilities(void *d, struct wl_seat *seat, uint32_t caps) {
    struct input *s = d;
    if ((caps & WL_SEAT_CAPABILITY_POINTER) && !s->pointer) {
        s->pointer = wl_seat_get_pointer(seat);
        wl_pointer_add_listener(s->pointer, &pointer, s);
    } else if (!(caps & WL_SEAT_CAPABILITY_POINTER) && s->pointer) {
        wl_pointer_release(s->pointer);
        s->pointer = NULL;
        s->inside = 0;
    }
    if ((caps & WL_SEAT_CAPABILITY_KEYBOARD) && !s->keyboard) {
        s->keyboard = wl_seat_get_keyboard(seat);
        wl_keyboard_add_listener(s->keyboard, &keyboard, s);
    } else if (!(caps & WL_SEAT_CAPABILITY_KEYBOARD) && s->keyboard) {
        wl_keyboard_release(s->keyboard);
        s->keyboard = NULL;
        s->focus = 0;
    }
    dirty = 1;
}
static void name(void *d, struct wl_seat *seat, const char *name) {
    struct input *s = d;
    if (sscanf(name, "seat%d", &s->id) == 1 && s->id >= 0 && s->id < 32) {
        seats[s->id] = s;
        log_event(s, "bound", 1);
    }
}
static const struct wl_seat_listener seat_listener = {capabilities, name};
static void global(void *d, struct wl_registry *r, uint32_t id, const char *iface, uint32_t ver) {
    if (!strcmp(iface, "wl_compositor"))
        compositor = wl_registry_bind(r, id, &wl_compositor_interface, 1);
    if (!strcmp(iface, "wl_shm"))
        shm = wl_registry_bind(r, id, &wl_shm_interface, 1);
    if (!strcmp(iface, "xdg_wm_base"))
        wm = wl_registry_bind(r, id, &xdg_wm_base_interface, 1);
    if (!strcmp(iface, "wl_seat") && ver >= 3) {
        struct wl_seat *seat = wl_registry_bind(r, id, &wl_seat_interface, 3);
        wl_seat_add_listener(seat, &seat_listener, calloc(1, sizeof(struct input)));
    }
}
static void removed(void *d, struct wl_registry *r, uint32_t id) {}
static void ping(void *d, struct xdg_wm_base *w, uint32_t serial) { xdg_wm_base_pong(w, serial); }
static void configure(void *d, struct xdg_surface *x, uint32_t serial) {
    xdg_surface_ack_configure(x, serial);
    configured = dirty = 1;
}
static void resize(void *d, struct xdg_toplevel *t, int32_t w, int32_t h, struct wl_array *states) {
}
static void quit(void *d, struct xdg_toplevel *t) { exit(0); }
int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: seat-lab TITLE EVENTS.log\n");
        return 2;
    }
    title = argv[1];
    events = fopen(argv[2], "w");
    if (!events) {
        perror(argv[2]);
        return 1;
    }
    setvbuf(events, NULL, _IOLBF, 0);
    ctx = xkb_context_new(0);
    struct wl_display *display = wl_display_connect(NULL);
    if (!display)
        return 1;
    struct wl_registry *registry = wl_display_get_registry(display);
    const struct wl_registry_listener reg = {global, removed};
    wl_registry_add_listener(registry, &reg, NULL);
    // Discover globals, then request input devices before advertising the window.
    if (wl_display_roundtrip(display) < 0 || wl_display_roundtrip(display) < 0 ||
        !wm || !compositor || !shm)
        return 1;
    const struct xdg_wm_base_listener base = {ping};
    xdg_wm_base_add_listener(wm, &base, NULL);
    surface = wl_compositor_create_surface(compositor);
    struct xdg_surface *x = xdg_wm_base_get_xdg_surface(wm, surface);
    const struct xdg_surface_listener xs = {configure};
    xdg_surface_add_listener(x, &xs, NULL);
    struct xdg_toplevel *t = xdg_surface_get_toplevel(x);
    const struct xdg_toplevel_listener top = {.configure = resize, .close = quit};
    xdg_toplevel_add_listener(t, &top, NULL);
    xdg_toplevel_set_title(t, title);
    xdg_toplevel_set_app_id(t, "seat-lab");
    xdg_toplevel_set_min_size(t, W, H);
    xdg_toplevel_set_max_size(t, W, H);
    wl_surface_commit(surface);
    while (wl_display_dispatch(display) >= 0)
        if (configured && dirty)
            draw();
    return 1;
}
