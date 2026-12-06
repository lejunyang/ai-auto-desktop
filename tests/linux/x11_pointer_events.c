#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <X11/Xlib.h>
#include <X11/Xproto.h>
#include <X11/extensions/record.h>

/* One release ends a normal drag sample. Interruption samples need the stream
 * to stay open after that release so the parent can prove nothing else was
 * sent once the action returned. */
static int continuous = 0;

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
    for (int i = 1; i < argc; ++i)
        if (strcmp(argv[i], "--continuous") == 0) continuous = 1;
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
