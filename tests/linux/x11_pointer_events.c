#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <X11/Xproto.h>
#include <X11/extensions/record.h>

/* One release ends a normal drag sample. Interruption samples need the stream
 * to stay open after that release so the parent can prove nothing else was
 * sent once the action returned. */
static int continuous = 0;
static int print_time = 0;

/* Sample the current X server time. A PropertyNotify carries the server time
 * the request was processed, which is the same clock as the recorded events.
 * The parent uses this right after a reply to separate pre-reply input from
 * anything sent once the action had returned. */
static unsigned long server_time(Display *display) {
    Window window = XCreateSimpleWindow(display, DefaultRootWindow(display),
                                        0, 0, 1, 1, 0, 0, 0);
    Atom property = XInternAtom(display, "AAD_DRAG_REPLY_TIME", False);
    XSelectInput(display, window, PropertyChangeMask);
    XChangeProperty(display, window, property, XA_STRING, 8, PropModeReplace,
                    (const unsigned char *)"t", 1);
    XEvent event;
    for (;;) {
        XNextEvent(display, &event);
        if (event.type == PropertyNotify) {
            unsigned long time = event.xproperty.time;
            XDestroyWindow(display, window);
            XCloseDisplay(display);
            return time;
        }
    }
}

static void receive(XPointer unused, XRecordInterceptData *record) {
    (void)unused;
    if (record->category == XRecordStartOfData) {
        puts("ready");
    } else if (record->category == XRecordFromServer && !record->client_swapped) {
        for (unsigned long i = 0; i + sizeof(xEvent) <= record->data_len * 4; i += sizeof(xEvent)) {
            const xEvent *event = (const xEvent *)(record->data + i);
            const int type = event->u.u.type & 0x7f;
            printf("%d %d %d %u %u %u\n", type, event->u.keyButtonPointer.rootX,
                   event->u.keyButtonPointer.rootY, event->u.u.detail,
                   event->u.keyButtonPointer.state, event->u.keyButtonPointer.time);
            if (!continuous && type == ButtonRelease && event->u.u.detail == 1) exit(0);
        }
    }
    XRecordFreeData(record);
}

int main(int argc, char **argv) {
    for (int i = 1; i < argc; ++i) {
        if (strcmp(argv[i], "--continuous") == 0) continuous = 1;
        if (strcmp(argv[i], "--time") == 0) print_time = 1;
    }
    if (print_time) {
        Display *display = XOpenDisplay(NULL);
        if (!display) return 1;
        printf("%lu\n", server_time(display));
        return 0;
    }
    setvbuf(stdout, NULL, _IOLBF, 0);
    Display *control = XOpenDisplay(NULL);
    Display *data = XOpenDisplay(NULL);
    int major, minor;
    if (!control || !data || !XRecordQueryVersion(control, &major, &minor)) return 1;
    XRecordRange *range = XRecordAllocRange();
    if (!range) return 1;
    range->device_events.first = ButtonPress;
    range->device_events.last = MotionNotify;
    XRecordClientSpec clients = XRecordAllClients;
    XRecordContext context = XRecordCreateContext(control, 0, &clients, 1, &range, 1);
    XSync(control, False);
    XFree(range);
    return context && XRecordEnableContext(data, context, receive, NULL) ? 0 : 1;
}
