/* libSDL2-2.0.so.0 for a guest without a screen: only what DXVK's SDL2 window backend looks up. Debian's SDL2 gives no Vulkan
 * through its "offscreen" and "dummy" video drivers. One 640x480 display, no window, no surface: enough for off-screen rendering. */
#include <SDL.h>
#include <SDL_vulkan.h>
static int mode(SDL_DisplayMode *m) { *m = (SDL_DisplayMode){SDL_PIXELFORMAT_RGB888, 640, 480, 60, 0}; return 0; }
SDL_DisplayMode *SDL_GetClosestDisplayMode(int d, const SDL_DisplayMode *w, SDL_DisplayMode *c) { mode(c); return c; }
int SDL_GetCurrentDisplayMode(int d, SDL_DisplayMode *m) { return mode(m); }
int SDL_GetDesktopDisplayMode(int d, SDL_DisplayMode *m) { return mode(m); }
int SDL_GetDisplayMode(int d, int i, SDL_DisplayMode *m) { return mode(m); }
int SDL_GetDisplayBounds(int d, SDL_Rect *r) { *r = (SDL_Rect){0, 0, 640, 480}; return 0; }
const char *SDL_GetError(void) { return "sdl2-stub"; }
int SDL_GetNumVideoDisplays(void) { return 1; }
int SDL_GetWindowDisplayIndex(SDL_Window *w) { return 0; }
int SDL_SetWindowDisplayMode(SDL_Window *w, const SDL_DisplayMode *m) { return -1; }
int SDL_SetWindowFullscreen(SDL_Window *w, Uint32 f) { return -1; }
Uint32 SDL_GetWindowFlags(SDL_Window *w) { return 0; }
void SDL_GetWindowSize(SDL_Window *w, int *x, int *y) { *x = 640; *y = 480; }
void SDL_SetWindowSize(SDL_Window *w, int x, int y) {}
SDL_bool SDL_Vulkan_CreateSurface(SDL_Window *w, VkInstance i, VkSurfaceKHR *s) { return SDL_FALSE; }
SDL_bool SDL_Vulkan_GetInstanceExtensions(SDL_Window *w, unsigned *n, const char **e) { *n = 0; return SDL_TRUE; }
int SDL_Vulkan_LoadLibrary(const char *p) { return 0; }
