// quads: a Wayland window of 320 x 320 pixels in four flat colours, drawn with OpenGL ES in every frame (tests/graphics/desktop_guest.py has the same
// colours and looks for them in the picture of the screen). Prints WESTON-CLIENT and its renderer, and WESTON-READY after 60 frames.
#include <EGL/egl.h>
#include <GLES2/gl2.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wayland-client.h>
#include <wayland-egl.h>

#include "xdg-shell.h"

enum { SIDE = 320 };
static const float COLOURS[4][3] = {{230, 40, 20}, {20, 200, 60}, {40, 80, 220}, {240, 220, 30}};    // top left, top right, bottom left, bottom right
static struct wl_compositor *compositor;
static struct xdg_wm_base *shell;
static int configured;

static void die(const char *what) { printf("WESTON-FAIL %s\n", what); exit(1); }
static void global(void *d, struct wl_registry *r, uint32_t name, const char *kind, uint32_t version) {
    (void)d, (void)version;
    if (!strcmp(kind, "wl_compositor")) compositor = wl_registry_bind(r, name, &wl_compositor_interface, 4);
    if (!strcmp(kind, "xdg_wm_base")) shell = wl_registry_bind(r, name, &xdg_wm_base_interface, 1);
}
static void gone(void *d, struct wl_registry *r, uint32_t name) { (void)d, (void)r, (void)name; }
static void ping(void *d, struct xdg_wm_base *b, uint32_t serial) { (void)d; xdg_wm_base_pong(b, serial); }
static void configure(void *d, struct xdg_surface *s, uint32_t serial) { (void)d; xdg_surface_ack_configure(s, serial); configured = 1; }
static void size(void *d, struct xdg_toplevel *t, int32_t w, int32_t h, struct wl_array *s) { (void)d, (void)t, (void)w, (void)h, (void)s; }
static void closed(void *d, struct xdg_toplevel *t) { (void)d, (void)t; die("the window was closed"); }

static GLuint shader(GLenum kind, const char *text) {
    GLuint s = glCreateShader(kind); GLint ok;
    glShaderSource(s, 1, &text, NULL); glCompileShader(s); glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
    if (!ok) die("shader");
    return s;
}

int main(void) {
    setvbuf(stdout, NULL, _IOLBF, 0);
    struct wl_display *display = wl_display_connect(NULL);
    if (!display) die("no Wayland display");
    struct wl_registry *registry = wl_display_get_registry(display);
    wl_registry_add_listener(registry, &(struct wl_registry_listener){global, gone}, NULL); wl_display_roundtrip(display);
    if (!compositor || !shell) die("no wl_compositor or xdg_wm_base");
    xdg_wm_base_add_listener(shell, &(struct xdg_wm_base_listener){ping}, NULL);
    struct wl_surface *surface = wl_compositor_create_surface(compositor);
    struct xdg_surface *xs = xdg_wm_base_get_xdg_surface(shell, surface);
    xdg_surface_add_listener(xs, &(struct xdg_surface_listener){configure}, NULL);
    struct xdg_toplevel *top = xdg_surface_get_toplevel(xs);
    xdg_toplevel_add_listener(top, &(struct xdg_toplevel_listener){.configure = size, .close = closed}, NULL);
    wl_surface_commit(surface);
    while (!configured) if (wl_display_dispatch(display) < 0) die("the compositor hung up");

    EGLDisplay egl = eglGetDisplay((EGLNativeDisplayType)display); EGLConfig config; EGLint n;
    if (!eglInitialize(egl, NULL, NULL) || !eglBindAPI(EGL_OPENGL_ES_API)) die("EGL");
    const EGLint want[] = {EGL_SURFACE_TYPE, EGL_WINDOW_BIT, EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT, EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_NONE};
    if (!eglChooseConfig(egl, want, &config, 1, &n) || n != 1) die("no EGL configuration");
    EGLContext context = eglCreateContext(egl, config, EGL_NO_CONTEXT, (EGLint[]){EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE});
    EGLSurface window = eglCreateWindowSurface(egl, config, (EGLNativeWindowType)wl_egl_window_create(surface, SIDE, SIDE), NULL);
    if (!eglMakeCurrent(egl, window, window, context)) die("eglMakeCurrent");
    printf("WESTON-CLIENT %s\n", glGetString(GL_RENDERER));

    GLuint program = glCreateProgram();
    glAttachShader(program, shader(GL_VERTEX_SHADER, "attribute vec2 p; void main() { gl_Position = vec4(p, 0, 1); }"));
    glAttachShader(program, shader(GL_FRAGMENT_SHADER, "precision mediump float; uniform vec3 c; void main() { gl_FragColor = vec4(c, 1); }"));
    glBindAttribLocation(program, 0, "p"); glLinkProgram(program); glUseProgram(program); glEnableVertexAttribArray(0);
    GLint c = glGetUniformLocation(program, "c");
    for (int frame = 1;; frame++) {
        for (int i = 0; i < 4; i++) {
            float x = i % 2 ? 0 : -1, y = i / 2 ? -1 : 0, quad[] = {x, y, x + 1, y, x, y + 1, x + 1, y + 1};
            glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 0, quad);
            glUniform3f(c, COLOURS[i][0] / 255, COLOURS[i][1] / 255, COLOURS[i][2] / 255); glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
        }
        if (glGetError() || !eglSwapBuffers(egl, window)) die("drawing");
        if (frame == 60) printf("WESTON-READY\n");
    }
}
