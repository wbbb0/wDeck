#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <stdio.h>
#include <string.h>

int main(int argc, char **argv) {
    Display *display = XOpenDisplay(NULL);
    if (argc != 2 || !display) {
        return 1;
    }
    Window window = XCreateSimpleWindow(display, DefaultRootWindow(display), 0, 0, 1, 1, 0, 0, 0);
    Atom clipboard = XInternAtom(display, "CLIPBOARD", False);
    Atom utf8 = XInternAtom(display, "UTF8_STRING", False);
    Atom targets = XInternAtom(display, "TARGETS", False);
    XSetSelectionOwner(display, clipboard, window, CurrentTime);
    XSetSelectionOwner(display, XA_PRIMARY, window, CurrentTime);
    XSync(display, False);
    puts("ready");
    fflush(stdout);
    for (;;) {
        XEvent event;
        XNextEvent(display, &event);
        if (event.type != SelectionRequest) {
            continue;
        }
        XSelectionRequestEvent *request = &event.xselectionrequest;
        Atom property = request->property ? request->property : request->target;
        Atom offered[] = {targets, utf8, XA_STRING};
        if (request->target == targets) {
            XChangeProperty(display, request->requestor, property, XA_ATOM, 32,
                            PropModeReplace, (unsigned char *)offered, 3);
        } else if (request->target == utf8 || request->target == XA_STRING) {
            XChangeProperty(display, request->requestor, property, request->target, 8,
                            PropModeReplace, (unsigned char *)argv[1], strlen(argv[1]));
            puts("read");
            fflush(stdout);
        } else {
            property = None;
        }
        XEvent reply = {0};
        reply.xselection.type = SelectionNotify;
        reply.xselection.display = display;
        reply.xselection.requestor = request->requestor;
        reply.xselection.selection = request->selection;
        reply.xselection.target = request->target;
        reply.xselection.property = property;
        reply.xselection.time = request->time;
        XSendEvent(display, request->requestor, False, 0, &reply);
        XFlush(display);
    }
}
