#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/shape.h>
#include <cairo/cairo-xlib.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

enum { popup_width = 2276, popup_height = 4098 };
static XRectangle pet = {1358, 1738, 226, 246};

static void draw_pet(Display *display, Window window, Visual *visual) {
    cairo_surface_t *surface = cairo_xlib_surface_create(display, window, visual, popup_width, popup_height);
    cairo_t *context = cairo_create(surface);
    cairo_set_operator(context, CAIRO_OPERATOR_SOURCE);
    cairo_set_source_rgba(context, 0, 0, 0, 0);
    cairo_paint(context);
    cairo_set_source_rgb(context, 1, 0.52, 0);
    cairo_rectangle(context, pet.x, pet.y, pet.width, pet.height);
    cairo_fill(context);
    cairo_destroy(context);
    cairo_surface_finish(surface);
    cairo_surface_destroy(surface);
}

int main(void) {
    setvbuf(stdout, NULL, _IOLBF, 0);
    Display *display = XOpenDisplay(NULL);
    if (!display) return 1;
    int screen = DefaultScreen(display);
    Window root = RootWindow(display, screen);
    Window parent = XCreateSimpleWindow(display, root, 0, 0, 1536, 960, 0, 0, 0x234863);
    XClassHint class_hint = {"chatgpt", "Chatgpt"};
    XSetClassHint(display, parent, &class_hint);
    XStoreName(display, parent, "Mini drag fixture background");
    XSelectInput(display, parent, ButtonPressMask | StructureNotifyMask);
    XMapWindow(display, parent);
    XFlush(display);
    printf("parent=%lu\n", parent);
    bool ready = false;
    while (!ready) {
        XEvent event;
        XNextEvent(display, &event);
        ready = event.type == MapNotify;
    }
    sleep(1);

    XVisualInfo format;
    if (!XMatchVisualInfo(display, screen, 32, TrueColor, &format)) return 2;
    XSetWindowAttributes attrs = {
        .background_pixel = 0,
        .border_pixel = 0,
        .colormap = XCreateColormap(display, root, format.visual, AllocNone),
        .override_redirect = True,
        .event_mask = ExposureMask | StructureNotifyMask | ButtonPressMask | ButtonReleaseMask | PointerMotionMask,
    };
    int x = 92, y = -224;
    Window popup = XCreateWindow(display, root, x, y, popup_width, popup_height, 0, format.depth,
        InputOutput, format.visual, CWBackPixel | CWBorderPixel | CWColormap | CWOverrideRedirect | CWEventMask, &attrs);
    XClassHint popup_class = { "chatgpt", getenv("MINI_TEST_OTHER_CLASS") ? "Unrelated" : "Chatgpt" };
    XSetClassHint(display, popup, &popup_class);
    XStoreName(display, popup, "ChatGPT");
    Atom normal = XInternAtom(display, "_NET_WM_WINDOW_TYPE_NORMAL", False);
    Atom property = XInternAtom(display, "_NET_WM_WINDOW_TYPE", False);
    XChangeProperty(display, popup, property, XA_ATOM, 32, PropModeReplace, (unsigned char *)&normal, 1);
    XSizeHints size = {.flags = PMinSize | PMaxSize, .min_width = popup_width, .max_width = popup_width,
        .min_height = popup_height, .max_height = popup_height};
    XSetWMNormalHints(display, popup, &size);
    XShapeCombineRectangles(display, popup, ShapeInput, 0, 0, &pet, 1, ShapeSet, Unsorted);
    XMapWindow(display, popup);
    XFlush(display);
    printf("popup=%lu\n", popup);

    bool dragging = false;
    int press_x = 0, press_y = 0, original_x = x, original_y = y;
    while (true) {
        XEvent event;
        XNextEvent(display, &event);
        switch (event.type) {
        case Expose:
            if (event.xexpose.count == 0 && event.xexpose.window == popup) draw_pet(display, popup, format.visual);
            break;
        case ConfigureNotify:
            if (event.xconfigure.window == popup) {
                x = event.xconfigure.x;
                y = event.xconfigure.y;
                if (!dragging) printf("configure=%d,%d\n", x, y);
            }
            break;
        case ButtonPress:
            if (event.xbutton.window == parent) {
                puts("background click");
                break;
            }
            if (event.xbutton.button != Button1) break;
            dragging = true;
            press_x = event.xbutton.x_root;
            press_y = event.xbutton.y_root;
            original_x = x;
            original_y = y;
            printf("press=%d,%d at %d,%d\n", press_x, press_y, x, y);
            break;
        case MotionNotify:
            if (dragging) {
                int target_x = original_x + event.xmotion.x_root - press_x;
                int target_y = original_y + event.xmotion.y_root - press_y;
                XMoveWindow(display, popup, target_x, target_y);
                XFlush(display);
            }
            break;
        case ButtonRelease:
            if (dragging) {
                dragging = false;
                printf("release=%d,%d\n", x, y);
            }
            break;
        }
    }
}
