#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <X11/Xlibint.h>
#include <X11/Xutil.h>
#include <X11/keysym.h>
#include <X11/XKBlib.h>
#include <X11/Xproto.h>
#include <X11/extensions/XTest.h>
#include <X11/extensions/XResproto.h>
#include <X11/extensions/record.h>
#include <X11/extensions/shape.h>

#undef min
#undef max

#include <algorithm>
#include <array>
#include <bitset>
#include <cctype>
#include <cerrno>
#include <chrono>
#include <csignal>
#include <climits>
#include <clocale>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <iostream>
#include <limits>
#include <functional>
#include <optional>
#include <poll.h>
#include <sstream>
#include <string>
#include <string_view>
#include <unordered_set>
#include <fcntl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>
#include <vector>

namespace {

constexpr std::size_t kMaxInputBytes = 4096;
constexpr std::size_t kMaxCodepoints = 1024;
constexpr useconds_t kTextStrokeGapUs = 2000;
constexpr auto kTextEventWait = std::chrono::milliseconds(250);
constexpr int kExitInvalid = 64;
constexpr int kExitUnavailable = 69;
constexpr int kExitUnknownEffect = 70;
constexpr int kExitTargetMismatch = 73;
constexpr int kExitUnsupportedText = 74;
constexpr int kExitTimeoutBeforeDispatch = 75;

bool g_x_error = false;
volatile std::sig_atomic_t g_input_cancelled = 0;

void CancelInput(int) { g_input_cancelled = 1; }

struct InputCancellation {
    using Handler = void (*)(int);
    Handler term;
    Handler interrupt;
    InputCancellation() : term(std::signal(SIGTERM, CancelInput)), interrupt(std::signal(SIGINT, CancelInput)) {
        g_input_cancelled = 0;
    }
    ~InputCancellation() {
        std::signal(SIGTERM, term);
        std::signal(SIGINT, interrupt);
        g_input_cancelled = 0;
    }
};

int HandleXError(Display *, XErrorEvent *) {
    g_x_error = true;
    return 0;
}

void EmitError(std::string_view code, std::string_view phase, bool dispatched,
               std::string_view restored = {}) {
    std::cout << "{\"ok\":false,\"code\":\"" << code
              << "\",\"phase\":\"" << phase
              << "\",\"dispatch_started\":"
              << (dispatched ? "true" : "false");
    if (!restored.empty()) std::cout << ",\"restored\":\"" << restored << '"';
    std::cout << "}" << std::endl;
}

bool DeadlineExpired(std::uint64_t deadline_ns) {
    const auto now = std::chrono::steady_clock::now().time_since_epoch();
    const auto now_ns =
        std::chrono::duration_cast<std::chrono::nanoseconds>(now).count();
    return g_input_cancelled != 0 || now_ns < 0 || static_cast<std::uint64_t>(now_ns) >= deadline_ns;
}

// Other clients cannot change focus between the proof and XTest processing.
// Callbacks may query this connection, but must not wait for another client.
template <typename Verify, typename Emit, typename Release>
std::string_view AtomicBurst(Display *display, Verify verify, Emit emit, Release release) {
    g_x_error = false;
    XGrabServer(display);
    XSync(display, False);
    std::string_view problem;
    if (g_x_error) {
        problem = "server_grab_failed";
    } else {
        problem = verify();
        if (problem.empty()) {
            if (g_x_error) {
                problem = "x11_error";
            } else {
                const bool submitted = emit();
                XSync(display, False);
                if (!submitted || g_x_error) {
                    release();
                    XSync(display, False);
                    problem = "x11_error";
                }
            }
        }
    }
    XUngrabServer(display);
    XSync(display, False);
    return problem;
}

std::optional<std::uint64_t> ParseUnsigned(std::string_view value) {
    if (value.empty()) {
        return std::nullopt;
    }
    std::uint64_t parsed = 0;
    for (const char item : value) {
        if (item < '0' || item > '9') {
            return std::nullopt;
        }
        const unsigned digit = static_cast<unsigned>(item - '0');
        if (parsed > (std::numeric_limits<std::uint64_t>::max() - digit) / 10) {
            return std::nullopt;
        }
        parsed = parsed * 10 + digit;
    }
    return parsed;
}

bool SessionIsQualified() {
    const char *session_type = std::getenv("XDG_SESSION_TYPE");
    const char *display = std::getenv("DISPLAY");
    // XTest/root capture are X11 protocols, independent of desktop branding.
    // XWayland under a Wayland session is not a qualified native desktop.
    return session_type != nullptr && std::strcmp(session_type, "x11") == 0 &&
           display != nullptr && *display != '\0';
}

std::optional<std::vector<std::uint32_t>> DecodeUtf8(const std::string &input) {
    std::vector<std::uint32_t> result;
    result.reserve(input.size());
    std::size_t index = 0;
    while (index < input.size()) {
        const auto first = static_cast<unsigned char>(input[index]);
        std::uint32_t codepoint = 0;
        std::size_t width = 0;
        if (first <= 0x7f) {
            codepoint = first;
            width = 1;
        } else if (first >= 0xc2 && first <= 0xdf) {
            codepoint = first & 0x1f;
            width = 2;
        } else if (first >= 0xe0 && first <= 0xef) {
            codepoint = first & 0x0f;
            width = 3;
        } else if (first >= 0xf0 && first <= 0xf4) {
            codepoint = first & 0x07;
            width = 4;
        } else {
            return std::nullopt;
        }
        if (index + width > input.size()) {
            return std::nullopt;
        }
        for (std::size_t offset = 1; offset < width; ++offset) {
            const auto continuation =
                static_cast<unsigned char>(input[index + offset]);
            if ((continuation & 0xc0) != 0x80) {
                return std::nullopt;
            }
            codepoint = (codepoint << 6) | (continuation & 0x3f);
        }
        const bool overlong = (width == 2 && codepoint < 0x80) ||
                              (width == 3 && codepoint < 0x800) ||
                              (width == 4 && codepoint < 0x10000);
        const bool surrogate = codepoint >= 0xd800 && codepoint <= 0xdfff;
        const bool noncharacter =
            (codepoint >= 0xfdd0 && codepoint <= 0xfdef) ||
            ((codepoint & 0xffff) == 0xfffe) ||
            ((codepoint & 0xffff) == 0xffff);
        const bool forbidden_control =
            (codepoint < 0x20 && codepoint != '\n') ||
            (codepoint >= 0x7f && codepoint <= 0x9f);
        if (overlong || surrogate || codepoint > 0x10ffff || noncharacter ||
            forbidden_control) {
            return std::nullopt;
        }
        result.push_back(codepoint);
        if (result.size() > kMaxCodepoints) {
            return std::nullopt;
        }
        index += width;
    }
    return result;
}

std::optional<unsigned long> WindowPid(Display *display, Window window,
                                       Atom pid_atom) {
    Window current = window;
    for (int depth = 0; depth < 64 && current != None; ++depth) {
        Atom actual_type = None;
        int actual_format = 0;
        unsigned long count = 0;
        unsigned long bytes_after = 0;
        unsigned char *data = nullptr;
        g_x_error = false;
        const int property_status = XGetWindowProperty(
            display, current, pid_atom, 0, 1, False, XA_CARDINAL, &actual_type,
            &actual_format, &count, &bytes_after, &data);
        XSync(display, False);
        if (!g_x_error && property_status == Success && actual_type == XA_CARDINAL &&
            actual_format == 32 && count == 1 && data != nullptr) {
            const auto pid = *reinterpret_cast<unsigned long *>(data);
            XFree(data);
            return pid;
        }
        if (data != nullptr) {
            XFree(data);
        }
        Window root = None;
        Window parent = None;
        Window *children = nullptr;
        unsigned int child_count = 0;
        g_x_error = false;
        const Status tree_status =
            XQueryTree(display, current, &root, &parent, &children, &child_count);
        XSync(display, False);
        if (children != nullptr) {
            XFree(children);
        }
        if (!tree_status || g_x_error || parent == None || parent == current ||
            current == root) {
            return std::nullopt;
        }
        current = parent;
    }
    return std::nullopt;
}

bool PidBelongsToCurrentUser(unsigned long pid) {
    if (pid == 0 || pid > static_cast<unsigned long>(INT_MAX)) {
        return false;
    }
    struct stat details {};
    const std::string path = "/proc/" + std::to_string(pid);
    return stat(path.c_str(), &details) == 0 && details.st_uid == geteuid();
}

struct Geometry {
    int x = 0, y = 0, width = 0, height = 0;
};
struct WindowBinding {
    Window id = None;
    Geometry bounds;
    bool request_proof = false;
    std::string proof{};
};
bool FocusMatchesWindow(Display *, unsigned long, Atom, const std::optional<WindowBinding> &);
bool PointMatchesWindow(Display *, int, int, unsigned long, Atom, const std::optional<WindowBinding> &);

std::string_view KeyboardFocusProblem(Display *display, unsigned long pid, Atom pid_atom,
                                      const std::optional<WindowBinding> &binding,
                                      std::uint64_t deadline_ns) {
    if (DeadlineExpired(deadline_ns)) return "deadline_exceeded";
    if (!FocusMatchesWindow(display, pid, pid_atom, binding)) return "focus_owner_changed";
    if (DeadlineExpired(deadline_ns)) return "deadline_exceeded";
    return {};
}

// An XSync round-trip only proves server processing. Put an EWMH ping in the
// same client event queue after key-up and wait for the client to echo it.
struct KeyboardEventBarrier {
    Display *display;
    Window root, target, clock;
    Atom protocols, ping, stamp;

    static std::optional<KeyboardEventBarrier> Open(Display *display, Window target) {
        const Atom ping = XInternAtom(display, "_NET_WM_PING", True);
        Atom *supported = nullptr;
        int count = 0;
        if (ping == None || !XGetWMProtocols(display, target, &supported, &count)) return std::nullopt;
        const bool enabled = count > 0 && std::find(supported, supported + count, ping) != supported + count;
        XFree(supported);
        if (!enabled) return std::nullopt;
        const Window root = DefaultRootWindow(display);
        const Window clock = XCreateSimpleWindow(display, root, 0, 0, 1, 1, 0, 0, 0);
        XSelectInput(display, clock, PropertyChangeMask);
        // Qt/XCB echoes with StructureNotifyMask, GTK uses SubstructureNotifyMask.
        XSelectInput(display, root, StructureNotifyMask | SubstructureNotifyMask);
        return KeyboardEventBarrier{display, root, target, clock,
                                    XInternAtom(display, "WM_PROTOCOLS", False), ping,
                                    XInternAtom(display, "AAD_TIMESTAMP", False)};
    }

    bool MatchesReply(const XEvent &event, const XClientMessageEvent &sent, unsigned long request) const {
        const auto &reply = event.xclient;
        // Xlib can sign-extend these 32-bit wire values when decoding into long.
        return event.type == ClientMessage && reply.send_event && reply.serial >= request &&
               reply.window == root && reply.message_type == protocols && reply.format == 32 &&
               std::equal(reply.data.l, reply.data.l + 5, sent.data.l, [](long actual, long expected) {
                   return static_cast<std::uint32_t>(actual) == static_cast<std::uint32_t>(expected);
               });
    }

    std::string_view Wait(std::uint64_t deadline_ns, std::chrono::milliseconds timeout) const {
        const auto until = std::chrono::steady_clock::now() + timeout;
        const auto wait_for = [&](auto matches) {
            while (!DeadlineExpired(deadline_ns) && std::chrono::steady_clock::now() < until) {
                if (XPending(display)) {
                    XEvent event{};
                    XNextEvent(display, &event);
                    if (matches(event)) return true;
                } else {
                    pollfd input{ConnectionNumber(display), POLLIN, 0};
                    if (poll(&input, 1, 1) < 0 && errno != EINTR) break;
                }
            }
            return false;
        };

        // Obtain a real server timestamp after the stroke. This identifies
        // the reply together with the exact target window from the ping.
        XChangeProperty(display, clock, stamp, XA_STRING, 8, PropModeAppend, nullptr, 0);
        XFlush(display);
        Time time = CurrentTime;
        if (wait_for([&](const XEvent &event) {
            if (event.type != PropertyNotify || event.xproperty.window != clock ||
                event.xproperty.atom != stamp || event.xproperty.send_event) return false;
            time = event.xproperty.time;
            return time != CurrentTime;
        })) {
            XEvent ping_event{};
            ping_event.xclient.type = ClientMessage;
            ping_event.xclient.window = target;
            ping_event.xclient.message_type = protocols;
            ping_event.xclient.format = 32;
            ping_event.xclient.data.l[0] = static_cast<long>(ping);
            ping_event.xclient.data.l[1] = static_cast<long>(time);
            ping_event.xclient.data.l[2] = static_cast<long>(target);
            const unsigned long request = NextRequest(display);
            if (XSendEvent(display, target, False, NoEventMask, &ping_event)) {
                XFlush(display);
                if (wait_for([&](const XEvent &event) {
                    return MatchesReply(event, ping_event.xclient, request);
                })) return {};
            }
        }
        return DeadlineExpired(deadline_ns) ? "deadline_exceeded" : "text_stroke_unconfirmed";
    }
};

std::string_view FinishTextStroke(const std::optional<KeyboardEventBarrier> &barrier, bool wait_for_client,
                                  Display *display, unsigned long pid, Atom pid_atom,
                                  const std::optional<WindowBinding> &binding, std::uint64_t deadline_ns,
                                  std::chrono::milliseconds confirmation_timeout) {
    if (!wait_for_client) return DeadlineExpired(deadline_ns) ? "deadline_exceeded" : "";
    if (!barrier) {
        usleep(kTextStrokeGapUs);
        return {};
    }
    const auto problem = barrier->Wait(deadline_ns, confirmation_timeout);
    if (!problem.empty()) {
        if (const auto focus = KeyboardFocusProblem(display, pid, pid_atom, binding, deadline_ns);
            !focus.empty()) return focus;
    }
    return problem;
}

bool KeyIsDown(const char (&keys)[32], KeyCode code) {
    return (static_cast<unsigned char>(keys[code / 8]) & (1U << (code % 8))) != 0;
}

std::string_view VerifyStrokeKeys(Display *display, KeyCode key, KeyCode modifier = 0) {
    char keys[32]{};
    if (!XQueryKeymap(display, keys)) return "x11_error";
    if (KeyIsDown(keys, key) || (modifier && KeyIsDown(keys, modifier))) return "input_already_held";
    return {};
}

bool SubmitKeystroke(Display *display, KeyCode key, KeyCode modifier) {
    return (!modifier || XTestFakeKeyEvent(display, modifier, True, 1)) &&
           XTestFakeKeyEvent(display, key, True, 1) &&
           XTestFakeKeyEvent(display, key, False, 1) &&
           (!modifier || XTestFakeKeyEvent(display, modifier, False, 1));
}

void ReleaseKeystroke(Display *display, KeyCode key, KeyCode modifier = 0) {
    char keys[32]{};
    const bool known = XQueryKeymap(display, keys) != 0;
    if (!known || KeyIsDown(keys, key)) XTestFakeKeyEvent(display, key, False, 0);
    if (modifier && (!known || KeyIsDown(keys, modifier))) XTestFakeKeyEvent(display, modifier, False, 0);
}

void MarkDispatchStarted(bool &dispatched) {
    if (!dispatched) {
        std::cout << "{\"event\":\"dispatch_started\"}" << std::endl;
        dispatched = true;
    }
}

struct TimedClickProgress {
    std::size_t moves = 0;
    std::uint64_t press_check_ms = 0;
    std::uint64_t release_check_ms = 0;
    bool down_attempted = false;
    bool up_confirmed = false;
    bool cleanup_motion = false;
};

struct TimedScrollProgress {
    bool pointer_moved = false;
    std::size_t attempted = 0;
    bool release_confirmed = true;
    std::vector<std::uint64_t> dispatch_ms;
    std::vector<std::uint64_t> check_ms;
    // One entry per delivered detent; zero when no group barrier was needed.
    std::vector<std::uint64_t> barrier_wait_ms;
};

struct InputProgress {
    std::string_view unit;
    std::size_t total;
    std::size_t delivered = 0;
    Window proven_window = None;
    std::bitset<256> attempted_keys;
    unsigned attempted_buttons = 0;
    std::string_view keyboard_mapping;

    InputProgress(std::string_view unit, std::size_t total) : unit(unit), total(total) {}

    void RecordKey(KeyCode code, const std::optional<WindowBinding> &binding,
                   KeyCode modifier = 0) {
        attempted_keys.set(code);
        if (modifier) attempted_keys.set(modifier);
        if (binding) proven_window = binding->id;
    }

    void Emit(Display *display = nullptr, const TimedClickProgress *timed_click = nullptr,
              const TimedScrollProgress *scroll = nullptr) const {
        bool released = true;
        if (attempted_keys.any()) {
            char keys[32]{};
            released = XQueryKeymap(display, keys) != 0;
            for (unsigned code = 0; code < attempted_keys.size() && released; ++code) {
                released = !attempted_keys.test(code) || !KeyIsDown(keys, static_cast<KeyCode>(code));
            }
        }
        if (attempted_buttons != 0) {
            Window root = None, child = None;
            int rx = 0, ry = 0, wx = 0, wy = 0;
            unsigned mask = 0;
            released = XQueryPointer(display, DefaultRootWindow(display), &root, &child,
                                     &rx, &ry, &wx, &wy, &mask) &&
                       (mask & attempted_buttons) == 0 && released;
        }
        if (scroll) released = released && scroll->release_confirmed;
        std::cout << "{\"event\":\"input_progress\",\"unit\":\"" << unit
                  << "\",\"delivered\":" << delivered << ",\"total\":" << total
                  << ",\"proven_window\":" << proven_window << ",\"released\":"
                  << (released ? "true" : "false");
        if (!keyboard_mapping.empty()) {
            std::cout << ",\"keyboard_mapping\":\"" << keyboard_mapping << '"';
        }
        if (timed_click) {
            std::cout << ",\"moves\":" << timed_click->moves
                      << ",\"press_check_ms\":" << timed_click->press_check_ms
                      << ",\"release_check_ms\":" << timed_click->release_check_ms
                      << ",\"down_attempted\":" << (timed_click->down_attempted ? "true" : "false")
                      << ",\"up_confirmed\":" << (timed_click->up_confirmed ? "true" : "false")
                      << ",\"cleanup_motion\":" << (timed_click->cleanup_motion ? "true" : "false");
        }
        if (scroll) {
            std::cout << ",\"pointer_moved\":" << (scroll->pointer_moved ? "true" : "false")
                      << ",\"attempted\":" << scroll->attempted << ",\"dispatch_ms\":[";
            for (std::size_t i = 0; i < scroll->dispatch_ms.size(); ++i) {
                if (i) std::cout << ',';
                std::cout << scroll->dispatch_ms[i];
            }
            std::cout << "],\"check_ms\":[";
            for (std::size_t i = 0; i < scroll->check_ms.size(); ++i) {
                if (i) std::cout << ',';
                std::cout << scroll->check_ms[i];
            }
            std::cout << "],\"barrier_wait_ms\":[";
            for (std::size_t i = 0; i < scroll->barrier_wait_ms.size(); ++i) {
                if (i) std::cout << ',';
                std::cout << scroll->barrier_wait_ms[i];
            }
            std::cout << ']';
        }
        std::cout << "}" << std::endl;
    }
};

struct WindowGeometryProof;
enum class DragPhase { Source, Transit, Destination };

struct DragHit {
    std::vector<Window> path;
    bool matches = false;
    std::optional<unsigned long> client_pid;
};

class DragHitTest {
public:
    explicit DragHitTest(Display *display) : display_(display), root_(DefaultRootWindow(display)) {}
    bool Watch(Window source);
    void MarkPress() { press_serial_ = NextRequest(display_); }
    std::optional<DragHit> At(int x, int y, const WindowGeometryProof &source,
                              const WindowGeometryProof &destination, DragPhase phase);

private:
    bool UpdateWindows();
    // Count the same-client, post-press DND windows that can still receive the
    // drop (nonempty input shape). None of them is trusted as feedback when
    // more than one exists. std::nullopt means a query failed and the caller
    // must reject rather than guess.
    std::optional<std::size_t> CountInputCapableDnd() const;
    bool IsDragIcon(Window window, const XWindowAttributes &attributes,
                    std::size_t input_capable_dnd) const;
    std::optional<Window> UnderDragIcons(int x, int y, std::size_t input_capable_dnd) const;

    Display *display_;
    Window root_;
    XID source_owner_ = 0, resource_mask_ = 0;
    Atom window_type_ = None, dnd_type_ = None, dnd_selection_ = None;
    unsigned long press_serial_ = 0;
    bool shape_bounding_ = false;
    bool shape_input_ = false;
    std::unordered_set<Window> created_, mapped_;
};

bool StraightDragPointMatches(Display *, unsigned long, Atom, const WindowBinding &, const WindowBinding &,
                              DragHitTest &, int, int, DragPhase);

bool FocusBelongsToPid(Display *display, unsigned long expected_pid, Atom pid_atom) {
    Window focus = None;
    int revert_to = 0;
    g_x_error = false;
    XGetInputFocus(display, &focus, &revert_to);
    XSync(display, False);
    if (g_x_error || focus == None || focus == PointerRoot) {
        return false;
    }
    const auto owner = WindowPid(display, focus, pid_atom);
    return owner.has_value() && owner.value() == expected_pid;
}

bool ParseInt(std::string_view value, int *out) {
    if (value.empty() || out == nullptr) {
        return false;
    }
    int sign = 1;
    std::size_t index = 0;
    if (value[0] == '-') {
        sign = -1;
        index = 1;
    }
    if (index >= value.size()) {
        return false;
    }
    long long parsed = 0;
    for (; index < value.size(); ++index) {
        const char item = value[index];
        if (item < '0' || item > '9') {
            return false;
        }
        parsed = parsed * 10 + static_cast<long long>(item - '0');
        if (parsed > std::numeric_limits<int>::max()) {
            return false;
        }
    }
    parsed *= sign;
    if (parsed < std::numeric_limits<int>::min() ||
        parsed > std::numeric_limits<int>::max()) {
        return false;
    }
    *out = static_cast<int>(parsed);
    return true;
}

bool WindowAtPointBelongsToPid(Display *display, int x, int y, unsigned long expected_pid,
                               Atom pid_atom) {
    Window root = DefaultRootWindow(display);
    Window target = None;
    Window parent = root;
    while (true) {
        Window child_return = None;
        int child_x = 0;
        int child_y = 0;
        g_x_error = false;
        const Bool translated = XTranslateCoordinates(
            display, root, parent, x, y, &child_x, &child_y, &child_return);
        XSync(display, False);
        if (!translated || g_x_error) {
            return false;
        }
        if (child_return == None) {
            target = parent;
            break;
        }
        target = child_return;
        parent = child_return;
    }
    if (target == None) {
        return false;
    }
    const auto owner = WindowPid(display, target, pid_atom);
    return owner.has_value() && owner.value() == expected_pid;
}

struct DynamicMapping {
    KeyCode keycode = 0;
    KeySym keysym = NoSymbol;
};

struct PhysicalStroke {
    KeyCode code = 0;
    bool shift = false;
    KeySym symbol = NoSymbol;
};

struct PhysicalMap {
    XkbDescPtr value;
    explicit PhysicalMap(Display *display, unsigned parts = XkbAllClientInfoMask)
        : value(XkbGetMap(display, parts, XkbUseCoreKbd)) {}
    ~PhysicalMap() { if (value) XkbFreeKeyboard(value, XkbAllComponentsMask, True); }
    PhysicalMap(const PhysicalMap &) = delete;
    PhysicalMap &operator=(const PhysicalMap &) = delete;
};

bool PhysicalKeyInMap(XkbDescPtr map, KeyCode code) {
    return map && map->map && map->map->modmap &&
           code >= map->min_key_code && code <= map->max_key_code;
}

// Real modifiers a key sets when down; 0 for ordinary keys and invalid codes.
unsigned ModifierBits(XkbDescPtr map, KeyCode code) {
    return PhysicalKeyInMap(map, code) ? map->map->modmap[code] : 0;
}

// The symbol a key produces in this group and modifier state, or NoSymbol.
KeySym TranslatedSymbol(XkbDescPtr map, KeyCode code, unsigned group, unsigned modifiers) {
    unsigned consumed = 0;
    KeySym actual = NoSymbol;
    if (!PhysicalKeyInMap(map, code) ||
        !XkbTranslateKeyCode(map, code, XkbBuildCoreState(modifiers, group), &consumed, &actual)) {
        return NoSymbol;
    }
    return actual;
}

bool PhysicalSymbol(XkbDescPtr map, KeyCode code, unsigned group, unsigned modifiers,
                    KeySym expected) {
    return PhysicalKeyInMap(map, code) && map->map->modmap[code] == 0 &&
           TranslatedSymbol(map, code, group, modifiers) == expected;
}

bool PhysicalShift(XkbDescPtr map, KeyCode code) {
    return ModifierBits(map, code) == ShiftMask;
}

KeySym SymbolOf(std::uint32_t codepoint) {
    if (codepoint == '\n') return XK_Return;
    if (codepoint == 8) return XK_BackSpace;
    return codepoint <= 0xff ? static_cast<KeySym>(codepoint)
                             : static_cast<KeySym>(0x01000000U | codepoint);
}

// The key that acts as Shift in this group and lock state, or 0.
KeyCode ShiftKey(XkbDescPtr map, const XkbStateRec &state) {
    for (int code = map->min_key_code; code <= map->max_key_code; ++code) {
        if (!PhysicalShift(map, static_cast<KeyCode>(code))) continue;
        const KeySym symbol = TranslatedSymbol(map, static_cast<KeyCode>(code), state.group,
                                               state.locked_mods);
        if (symbol == XK_Shift_L || symbol == XK_Shift_R) return static_cast<KeyCode>(code);
    }
    return 0;
}

// Whether a key types `wanted` as the layout and locks stand, without Shift if
// possible: Caps Lock and a second layout group both change what a key types.
std::optional<PhysicalStroke> StrokeOn(XkbDescPtr map, const XkbStateRec &state, KeyCode shift,
                                       KeyCode code, KeySym wanted) {
    for (const bool shifted : {false, true}) {
        if (shifted && !shift) break;
        if (PhysicalSymbol(map, code, state.group, state.locked_mods | (shifted ? ShiftMask : 0),
                           wanted)) {
            return PhysicalStroke{code, shifted, wanted};
        }
    }
    return std::nullopt;
}

std::optional<PhysicalStroke> ExistingStroke(XkbDescPtr map, const XkbStateRec &state,
                                             KeyCode shift, KeySym wanted) {
    std::optional<PhysicalStroke> with_shift;
    for (int code = map->min_key_code; code <= map->max_key_code; ++code) {
        const auto stroke = StrokeOn(map, state, shift, static_cast<KeyCode>(code), wanted);
        if (stroke && !stroke->shift) return stroke;
        if (stroke && !with_shift) with_shift = stroke;
    }
    return with_shift;
}

// The state a plan was made in, and what its key types, still hold.
std::string_view PlannedKeyProblem(Display *display, const XkbStateRec &planned,
                                   const PhysicalStroke &stroke, KeyCode shift) {
    XkbStateRec state{};
    if (XkbGetState(display, XkbUseCoreKbd, &state) != Success) return "keyboard_map_unavailable";
    if (state.group != planned.group || state.locked_mods != planned.locked_mods ||
        state.latched_mods != 0 || state.base_mods != 0) {
        return "keyboard_state_changed";
    }
    char down[32]{};
    if (!XQueryKeymap(display, down)) return "x11_error";
    if (std::any_of(std::begin(down), std::end(down), [](char keys) { return keys != 0; })) {
        return "input_already_held";
    }
    PhysicalMap current(display);
    if (!PhysicalSymbol(current.value, stroke.code, state.group,
                        state.locked_mods | (stroke.shift ? ShiftMask : 0), stroke.symbol) ||
        (stroke.shift && !PhysicalShift(current.value, shift))) {
        return "keyboard_mapping_changed";
    }
    return {};
}

// Unused keycodes lent to characters the layout cannot type. The keyboard map
// belongs to every client, so a guard process outside this one's group gives
// them back if this process is killed.
class LentKeys {
    Display *display_;
    std::vector<DynamicMapping> lent_;
    bool timed_;
    int guard_ = -1;

    // One group with the requested symbol and, for some letters, a second
    // level supplied by the server. The core map repeats these across groups.
    struct Installed {
        KeySym shifted;
        unsigned short device;
        unsigned char width;
        unsigned char type;
        bool repeats;
    };
    std::vector<Installed> installed_;

    static bool PlainKey(XkbDescPtr map, KeyCode code) {
        return PhysicalKeyInMap(map, code) && map->map->key_sym_map && !ModifierBits(map, code) &&
               map->server && map->server->vmodmap && !map->server->vmodmap[code] &&
               map->server->c_explicit && !map->server->c_explicit[code] &&
               map->server->key_acts && !XkbKeyHasActions(map, code) &&
               map->server->behaviors && !map->server->behaviors[code].type;
    }

    static bool Repeats(XkbDescPtr map, KeyCode code) {
        return (map->ctrls->per_key_repeat[code / 8] & (1 << (code % 8))) != 0;
    }

    // Clearing a symbol recomputes repeat. A client can disable it with
    // XkbSetControls even when the key has no explicit XKB components.
    static bool Spare(XkbDescPtr map, KeyCode code) {
        return PlainKey(map, code) && XkbKeyGroupInfo(map, code) == 0 && Repeats(map, code);
    }

    static std::optional<Installed> Read(XkbDescPtr map, const DynamicMapping &entry) {
        const KeyCode code = entry.keycode;
        if (!PlainKey(map, code) || XkbKeyGroupInfo(map, code) != 1) return std::nullopt;
        const auto width = XkbKeyGroupsWidth(map, code);
        if ((width != 1 && width != 2) || XkbKeySym(map, code, 0) != entry.keysym) return std::nullopt;
        return Installed{width == 2 ? XkbKeySym(map, code, 1) : NoSymbol,
                         map->device_spec, width, XkbKeyKeyTypeIndex(map, code, 0), Repeats(map, code)};
    }

    static void Clear(Display *display, KeyCode code) {
        KeySym empty = NoSymbol;
        XChangeKeyboardMapping(display, code, 1, &empty, 1);
    }

    // Do the install in the guard. Even if the caller dies between the write
    // and the readback, the guard has the exact rows to compare at cleanup.
    bool Borrow(Display *display, int peer) {
        installed_.reserve(lent_.size());
        return AtomicBurst(display, [&]() -> std::string_view {
            PhysicalMap before(display, XkbAllMapComponentsMask);
            char down[32]{};
            if (!before.value || XkbGetControls(display, XkbPerKeyRepeatMask, before.value) != Success ||
                !XQueryKeymap(display, down)) return "keyboard_map_unavailable";
            for (const auto &entry : lent_) {
                if (!Spare(before.value, entry.keycode)) return "keyboard_mapping_changed";
                if (KeyIsDown(down, entry.keycode)) return "input_already_held";
            }
            // The requester may have gone away while the server was busy.
            pollfd request{peer, POLLIN, 0};
            if (poll(&request, 1, 0) != 0) return "request_closed";
            return {};
        }, [&] {
            for (auto &entry : lent_) {
                XChangeKeyboardMapping(display, entry.keycode, 1, &entry.keysym, 1);
            }
            PhysicalMap after(display, XkbAllMapComponentsMask);
            if (!after.value || XkbGetControls(display, XkbPerKeyRepeatMask, after.value) != Success) return false;
            // Timed strokes hold keys down. The core repeat toggle leaves
            // XkbExplicitAutoRepeatMask set even after turning repeat back on.
            // Use the current XKB controls under this grab instead, so giving
            // back the key also restores its computed repeat behavior.
            if (timed_) {
                for (const auto &entry : lent_) {
                    const auto code = entry.keycode;
                    after.value->ctrls->per_key_repeat[code / 8] &= ~(1 << (code % 8));
                }
                if (!XkbSetControls(display, XkbPerKeyRepeatMask, after.value)) return false;
            }
            for (const auto &entry : lent_) {
                const auto row = Read(after.value, entry);
                if (!row) return false;
                installed_.push_back(*row);
            }
            return true;
        }, [&] {
            // Still under the same server grab: nobody else could edit them.
            for (const auto &entry : lent_) Clear(display, entry.keycode);
        }).empty();
    }

    char Return(Display *display) const {
        bool conflict = false;
        const auto problem = AtomicBurst(display, []() -> std::string_view { return {}; }, [&] {
            PhysicalMap current(display, XkbAllMapComponentsMask);
            if (!current.value || XkbGetControls(display, XkbPerKeyRepeatMask, current.value) != Success ||
                g_x_error) return false;
            std::bitset<256> cleared;
            for (std::size_t i = 0; i < lent_.size(); ++i) {
                const auto row = Read(current.value, lent_[i]);
                const auto &was = installed_[i];
                if (row && row->device == was.device && row->width == was.width &&
                    row->type == was.type && row->shifted == was.shifted && row->repeats == was.repeats) {
                    Clear(display, lent_[i].keycode);
                    cleared.set(lent_[i].keycode);
                } else {
                    conflict = true;
                }
            }
            // A successful change request alone does not prove the original
            // spare is back. Check only our rows, still under the same grab.
            if (cleared.none()) return true;
            PhysicalMap after(display, XkbAllMapComponentsMask);
            if (!after.value || XkbGetControls(display, XkbPerKeyRepeatMask, after.value) != Success ||
                after.value->device_spec != current.value->device_spec) return false;
            for (const auto &entry : lent_) {
                if (cleared.test(entry.keycode) && !Spare(after.value, entry.keycode)) return false;
            }
            return true;
        }, [] {});
        if (!problem.empty()) return 'f';
        return conflict ? 'c' : 'd';
    }

    static bool Signal(int peer, char mark) {
        ssize_t n = 0;
        do { n = send(peer, &mark, 1, MSG_NOSIGNAL); } while (n < 0 && errno == EINTR);
        return n == 1;
    }

    // EOF before acceptance lets the caller take over. A timeout does not:
    // the guard may just be waiting for the X server.
    static int Reply(int peer) {
        pollfd ready{peer, POLLIN, 0};
        if (poll(&ready, 1, 2000) != 1) return -1;
        char mark = 0;
        const auto count = recv(peer, &mark, 1, MSG_DONTWAIT);
        if (count == 1) return mark;
        return count == 0 || errno == ECONNRESET ? 0 : -1;
    }

    [[noreturn]] void Guard(int peer) {
        if (setsid() < 0) _exit(1);
        // The caller reads our output to its end, and Xlib's connection is the
        // parent's to use.
        const int null = open("/dev/null", O_RDWR);
        for (int stream = 0; null >= 0 && stream < 3; ++stream) dup2(null, stream);
        Display *own = XOpenDisplay(DisplayString(display_));
        // Do not install on a restarted server if the original connection
        // disappeared before this one opened. Never read the parent's socket.
        pollfd original{ConnectionNumber(display_), POLLRDHUP, 0};
        if (null < 0 || !own || poll(&original, 1, 0) != 0) _exit(1);
        close(original.fd);
        if (!Borrow(own, peer)) _exit(1);
        const auto bytes = installed_.size() * sizeof(Installed);
        char request = 0;
        ssize_t count = 0;
        if (send(peer, installed_.data(), bytes, MSG_NOSIGNAL) == static_cast<ssize_t>(bytes)) {
            while ((count = read(peer, &request, 1)) < 0 && errno == EINTR) {}
        }
        if (count == 1 && request == 'r') {
            Signal(peer, 'a');
            Signal(peer, Return(own));
        } else {
            // The last key's client may still have to look it up.
            usleep(200'000);
            Return(own);
        }
        XCloseDisplay(own);
        _exit(0);
    }

public:
    LentKeys(Display *display, std::vector<DynamicMapping> lent, bool timed = false)
        : display_(display), lent_(std::move(lent)), timed_(timed) {}
    ~LentKeys() { if (guard_ >= 0) close(guard_); }
    LentKeys(const LentKeys &) = delete;
    LentKeys &operator=(const LentKeys &) = delete;

    static std::vector<KeyCode> Available(Display *display) {
        PhysicalMap map(display, XkbAllMapComponentsMask);
        std::vector<KeyCode> result;
        if (!map.value || XkbGetControls(display, XkbPerKeyRepeatMask, map.value) != Success) return result;
        for (int i = map.value->max_key_code; i >= map.value->min_key_code; --i) {
            const auto code = static_cast<KeyCode>(i);
            if (Spare(map.value, code)) result.push_back(code);
        }
        return result;
    }

    bool Has(KeyCode code) const {
        return std::any_of(lent_.begin(), lent_.end(),
                           [code](const DynamicMapping &entry) { return entry.keycode == code; });
    }

    bool Install() {
        if (lent_.empty()) return true;
        int ends[2];
        if (socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0, ends) != 0) return false;
        const pid_t child = fork();
        if (child == 0) {
            close(ends[0]);
            Guard(ends[1]);
        }
        close(ends[1]);
        pollfd ready{ends[0], POLLIN, 0};
        // The helper also needs the exact rows so it can still clean up if
        // the guard dies after the handoff. Receive them as a single packet.
        installed_.resize(lent_.size());
        const auto bytes = installed_.size() * sizeof(Installed);
        if (child < 0 || poll(&ready, 1, 2000) != 1 ||
            read(ends[0], installed_.data(), bytes) != static_cast<ssize_t>(bytes)) {
            close(ends[0]);
            return false;
        }
        guard_ = ends[0];
        // Older clients reject unknown events. Report the loan only when
        // requested, before the first focus proof and without claiming input.
        const char *notice = std::getenv("AAD_X11_KEYBOARD_MAPPING_V1");
        if (notice && std::strcmp(notice, "1") == 0) {
            std::cout << R"({"event":"keyboard_mapping","state":"borrowed"})" << std::endl;
        }
        // Let GTK/Qt consume the MappingNotify events before the first key.
        usleep(50'000);
        return true;
    }

    bool Restore(std::string_view *receipt = nullptr) {
        if (guard_ < 0) return true;
        // Only one process may return a key: immediately after it is freed a
        // second action can borrow the very same key for the very same symbol.
        // Never replay a cleanup the guard accepted, even if its reply is lost.
        const int accepted = Signal(guard_, 'r') ? Reply(guard_) :
            (errno == EPIPE || errno == ECONNRESET ? 0 : -1);
        const int result = accepted == 0 ? Return(display_) : accepted == 'a' ? Reply(guard_) : -1;
        close(guard_);
        guard_ = -1;
        if (receipt) {
            switch (result) {
                case 'd': *receipt = "restored"; break;
                case 'c': *receipt = "conflict"; break;
                case 'f': *receipt = "failed"; break;
                default: *receipt = "unknown";
            }
        }
        return result == 'd' || result == 'c';
    }
};

struct KeyPlan {
    std::vector<PhysicalStroke> strokes;
    std::vector<DynamicMapping> lent;

    // The server keeps a lone letter as its lower and upper case pair, so only
    // the installed map says whether a lent key needs Shift.
    bool Settle(Display *display, const XkbStateRec &state, KeyCode shift) {
        PhysicalMap map(display);
        if (!map.value) return false;
        for (auto &stroke : strokes) {
            const auto settled = StrokeOn(map.value, state, shift, stroke.code, stroke.symbol);
            if (!settled) return false;
            stroke = *settled;
        }
        return true;
    }
};

std::optional<KeyPlan> BuildKeyPlan(Display *display, const std::vector<std::uint32_t> &codepoints,
                                    XkbDescPtr map, const XkbStateRec &state, KeyCode shift) {
    const auto spares = LentKeys::Available(display);
    const auto lower_case = [](KeySym symbol) {
        KeySym lower = NoSymbol, upper = NoSymbol;
        XConvertCase(symbol, &lower, &upper);
        return lower;
    };
    KeyPlan plan;
    plan.strokes.reserve(codepoints.size());
    for (const auto codepoint : codepoints) {
        const KeySym wanted = SymbolOf(codepoint);
        if (const auto stroke = ExistingStroke(map, state, shift, wanted)) {
            plan.strokes.push_back(*stroke);
            continue;
        }
        // One lent key types a letter in both cases.
        auto lent = std::find_if(plan.lent.begin(), plan.lent.end(), [&](const DynamicMapping &entry) {
            return lower_case(entry.keysym) == lower_case(wanted);
        });
        if (lent == plan.lent.end()) {
            if (wanted == NoSymbol || plan.lent.size() >= spares.size()) return std::nullopt;
            lent = plan.lent.insert(lent, {spares[plan.lent.size()], lower_case(wanted)});
        }
        plan.strokes.push_back({lent->keycode, false, wanted});
    }
    return plan;
}

// Private, single-request protocol. AX work happens in Rust; this process
// continues checking cancellation/ownership while the read-only worker waits.
std::string_view ValidateSegment(std::string_view token, std::size_t index,
                                    std::uint64_t deadline_ns,
                                    const std::function<std::string_view()> &verify, int poll_ms, bool recheck_on_eof = false,
                                    std::chrono::milliseconds *confirmation = nullptr, char *decision = nullptr) {
    std::cout << "{\"event\":\"validate_segment\",\"token\":\"" << token
              << "\",\"index\":" << index << "}" << std::endl;
    std::size_t received = 0;
    char bytes[96];
    const std::string expected = "ack " + std::string(token) + " " + std::to_string(index) +
                                 (confirmation || decision ? " " : "\n");
    const std::size_t size = expected.size() + (confirmation ? 3 : 0)
        + (confirmation && decision ? 1 : 0) + (decision ? 1 : 0) + (confirmation || decision ? 1 : 0);
    if (size > sizeof(bytes)) return "path_ack_invalid";
    for (;;) {
        if (DeadlineExpired(deadline_ns)) return "deadline_exceeded";
        if (const auto problem = verify(); !problem.empty()) return problem;
        pollfd input{STDIN_FILENO, POLLIN, 0};
        const int ready = poll(&input, 1, poll_ms);
        if (ready < 0) { if (errno == EINTR) continue; return "path_ack_failed"; }
        if (ready == 0) continue;
        if ((input.revents & (POLLERR | POLLNVAL)) != 0) return "path_ack_failed";
        // The caller writes one short, atomic ACK. Check native focus once per
        // poll/read, rather than querying X11 separately for every byte.
        const auto count = read(STDIN_FILENO, bytes + received, size - received);
        if (count < 0 && (errno == EINTR || errno == EAGAIN)) continue;
        if (count <= 0) {
            if (recheck_on_eof) {
                if (const auto problem = verify(); !problem.empty()) return problem;
            }
            return "path_ack_eof";
        }
        if (received < expected.size() &&
            !std::equal(bytes + received, bytes + std::min(expected.size(), received + count),
                        expected.begin() + received)) return "path_ack_invalid";
        received += static_cast<std::size_t>(count);
        if (received == size) {
            std::size_t offset = expected.size();
            if (confirmation) {
                const auto value = ParseUnsigned(std::string_view(bytes + expected.size(), 3));
                if (bytes[size - 1] != '\n' || !value || *value == 0 ||
                    *value > static_cast<std::uint64_t>(kTextEventWait.count())) return "path_ack_invalid";
                *confirmation = std::chrono::milliseconds(*value);
                offset += 3;
            }
            if (decision) {
                if (confirmation && bytes[offset++] != ' ') return "path_ack_invalid";
                if ((bytes[offset] != 'g' && bytes[offset] != 'x') || bytes[size - 1] != '\n') return "path_ack_invalid";
                *decision = bytes[offset];
            }
            if (DeadlineExpired(deadline_ns)) return "deadline_exceeded";
            return verify();
        }
    }
}

// Run before grabbing the server, with no injected keys held.
std::string_view ValidateKeyboardAnchor(std::string_view token, std::size_t index,
                                       Display *display, unsigned long pid, Atom pid_atom,
                                       const std::optional<WindowBinding> &binding,
                                       std::uint64_t deadline_ns, std::chrono::milliseconds *confirmation = nullptr) {
    if (token.empty()) return {};
    const auto verify = [&] { return KeyboardFocusProblem(display, pid, pid_atom, binding, deadline_ns); };
    if (const auto problem = verify(); !problem.empty()) return problem;
    return ValidateSegment(token, index, deadline_ns, verify, 1, true, index == 0 ? confirmation : nullptr);
}

// Explicit physical typing lets the target's existing IME compose keystrokes.
// It never installs Unicode mappings or changes the selected input method.
int RunPhysicalText(Display *display, const std::vector<std::uint32_t> &codepoints,
                    std::uint64_t expected_pid, std::uint64_t deadline_ns, Atom pid_atom,
                    const std::optional<WindowBinding> &binding, InputProgress &progress,
                    std::string_view anchor_token, const std::optional<KeyboardEventBarrier> &barrier,
                    bool confirmation_in_ack) {
    bool dispatched = false;
    auto intermediate_confirmation = kTextEventWait;
    unsigned long events = 0;
    auto fail = [&](std::string_view code, int exit_code) {
        progress.Emit(display);
        XCloseDisplay(display);
        EmitError(code, dispatched ? "keyboard_dispatch" : "text_preflight", dispatched);
        return dispatched ? kExitUnknownEffect : exit_code;
    };
    // Unlike the legacy low-level helper mode, this new entry requires the
    // exact observed window even when called outside the Rust provider.
    if (!binding || binding->id == None) return fail("invalid_window_binding", kExitInvalid);
    XkbStateRec initial{};
    PhysicalMap initial_map(display);
    if (!initial_map.value || !initial_map.value->map || !initial_map.value->map->modmap ||
        XkbGetState(display, XkbUseCoreKbd, &initial) != Success) {
        return fail("keyboard_map_unavailable", kExitUnavailable);
    }
    if (initial.base_mods != 0 || initial.latched_mods != 0) {
        return fail("input_already_held", kExitTargetMismatch);
    }
    const KeyCode shift = ShiftKey(initial_map.value, initial);
    std::vector<PhysicalStroke> plan;
    for (const auto cp : codepoints) {
        // Prefer an unshifted existing key. Never substitute an unmapped code.
        const auto stroke = ExistingStroke(initial_map.value, initial, shift, SymbolOf(cp));
        if (!stroke) return fail("unsupported_keyboard_mapping", kExitUnsupportedText);
        plan.push_back(*stroke);
    }
    auto verify = [&](const PhysicalStroke &stroke) -> std::string_view {
        if (!PidBelongsToCurrentUser(static_cast<unsigned long>(expected_pid))) return "untrusted_process";
        if (const auto problem = KeyboardFocusProblem(display, expected_pid, pid_atom, binding, deadline_ns);
            !problem.empty()) return problem;
        if (const auto problem = PlannedKeyProblem(display, initial, stroke, shift); !problem.empty()) return problem;
        return DeadlineExpired(deadline_ns) ? "deadline_exceeded" : "";
    };
    for (std::size_t index = 0; index < plan.size(); ++index) {
        if (const auto problem = ValidateKeyboardAnchor(anchor_token, index, display, expected_pid,
                                                        pid_atom, binding, deadline_ns,
                                                        confirmation_in_ack ? &intermediate_confirmation : nullptr);
            !problem.empty()) {
            return fail(problem, problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitTargetMismatch);
        }
        const auto &stroke = plan[index];
        const KeyCode stroke_shift = stroke.shift ? shift : 0;
        bool attempted = false;
        const auto problem = AtomicBurst(display, [&] { return verify(stroke); }, [&] {
            attempted = true;
            return SubmitKeystroke(display, stroke.code, stroke_shift);
        }, [&] { ReleaseKeystroke(display, stroke.code, stroke_shift); });
        if (attempted) {
            MarkDispatchStarted(dispatched);
            progress.RecordKey(stroke.code, binding, stroke_shift);
        }
        if (!problem.empty()) {
            return fail(problem, problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitTargetMismatch);
        }
        events += stroke_shift ? 4 : 2;
        ++progress.delivered;
        if (const auto wait = FinishTextStroke(barrier, index + 1 < plan.size(), display, expected_pid,
                                              pid_atom, binding, deadline_ns, intermediate_confirmation); !wait.empty()) {
            return fail(wait, kExitTargetMismatch);
        }
    }
    progress.Emit(display);
    XCloseDisplay(display);
    std::cout << "{\"ok\":true,\"dispatch_started\":true,\"mode\":\"keys\",\"events\":"
              << events << ",\"codepoints\":" << codepoints.size() << "}" << std::endl;
    return 0;
}

// Gestures, drags and key chords. Each runs after the shared preflight in
// main: the session qualifies, pointer hits belong to the target process, and
// keyboard input (including pointer modifiers) also has same-process focus.
struct GestureRequest {
    std::string mode;  // click, wheel or hover
    int x = 0;
    int y = 0;
    int to_x = 0;
    int to_y = 0;
    unsigned button = 1;
    unsigned count = 1;
    unsigned notches = 3;
    unsigned hover_ms = 500;
    unsigned hold_ms = 0;
    std::vector<std::string> keys;
    std::vector<std::string> modifiers;
    std::vector<std::pair<int, int>> path;
    std::string path_token;
};

// `--name value` pairs. Every name must be expected and appear once; the
// caller checks which ones are required.
std::optional<std::vector<std::pair<std::string, std::string>>> ParsePairs(
    int argc, char **argv, const std::vector<std::string_view> &allowed) {
    std::vector<std::pair<std::string, std::string>> pairs;
    for (int index = 2; index < argc; index += 2) {
        if (index + 1 >= argc) {
            return std::nullopt;
        }
        const std::string_view name(argv[index]);
        if (name.size() < 3 || name.substr(0, 2) != "--" ||
            std::find(allowed.begin(), allowed.end(), name.substr(2)) == allowed.end()) {
            return std::nullopt;
        }
        for (const auto &seen : pairs) {
            if (seen.first == name.substr(2)) {
                return std::nullopt;
            }
        }
        pairs.emplace_back(std::string(name.substr(2)), std::string(argv[index + 1]));
    }
    return pairs;
}

std::optional<std::string> Pair(const std::vector<std::pair<std::string, std::string>> &pairs,
                                std::string_view name) {
    for (const auto &pair : pairs) {
        if (pair.first == name) {
            return pair.second;
        }
    }
    return std::nullopt;
}

std::optional<unsigned> BoundedUnsigned(const std::optional<std::string> &value, unsigned low,
                                        unsigned high) {
    if (!value.has_value()) {
        return std::nullopt;
    }
    const auto parsed = ParseUnsigned(value.value());
    if (!parsed.has_value() || parsed.value() < low || parsed.value() > high) {
        return std::nullopt;
    }
    return static_cast<unsigned>(parsed.value());
}

// A key name as the control protocol spells it, to an X keysym.
KeySym KeyNamed(const std::string &raw) {
    std::string name = raw;
    for (char &item : name) {
        item = static_cast<char>(std::tolower(static_cast<unsigned char>(item)));
    }
    static const std::vector<std::pair<std::string_view, KeySym>> named = {
        {"ctrl", XK_Control_L},  {"control", XK_Control_L}, {"shift", XK_Shift_L},
        {"alt", XK_Alt_L},       {"win", XK_Super_L},       {"super", XK_Super_L},
        {"meta", XK_Super_L},    {"enter", XK_Return},      {"return", XK_Return},
        {"tab", XK_Tab},         {"escape", XK_Escape},     {"esc", XK_Escape},
        {"backspace", XK_BackSpace}, {"delete", XK_Delete}, {"insert", XK_Insert},
        {"home", XK_Home},       {"end", XK_End},           {"pageup", XK_Prior},
        {"pagedown", XK_Next},   {"left", XK_Left},         {"right", XK_Right},
        {"up", XK_Up},           {"down", XK_Down},         {"space", XK_space},
    };
    for (const auto &entry : named) {
        if (entry.first == name) {
            return entry.second;
        }
    }
    if (name.size() >= 2 && name.size() <= 3 && name[0] == 'f') {
        const auto number = ParseUnsigned(std::string_view(name).substr(1));
        if (number.has_value() && number.value() >= 1 && number.value() <= 24) {
            return XK_F1 + static_cast<KeySym>(number.value() - 1);
        }
    }
    if (name.size() == 1 && std::isalnum(static_cast<unsigned char>(name[0]))) {
        return XStringToKeysym(name.c_str());
    }
    return NoSymbol;
}

bool IsModifier(KeySym symbol) {
    return symbol == XK_Control_L || symbol == XK_Shift_L || symbol == XK_Alt_L ||
           symbol == XK_Super_L;
}

// One key of a chord as resolved against the keyboard state at preflight.
// A modifier is proven by the real modifier its key sets in the modifier map;
// the main key twice. Its name picks the key by the symbol it produces with
// the lock state and the chord's modifiers other than Shift, since Shift
// selects the level of the named key ("shift,1" is the key that types "1",
// "shift,tab" the Tab key). The symbol it produces with the full state, Shift
// included, is what the application reads; it is recorded and must still be
// produced at every press and through a hold. A letter must produce that
// letter in either case in both states: Caps Lock or Shift may raise it, but
// a level holding another symbol would turn the chord into another shortcut.
struct ChordKey {
    KeyCode code = 0;
    KeySym symbol = NoSymbol;
    unsigned mask = 0;          // real modifier set by a modifier key; 0 for the main key
    KeySym produced = NoSymbol; // main key: symbol with the full chord state
};

bool ChordModifierBit(KeySym symbol, unsigned bits) {
    if (symbol == XK_Control_L) return bits == ControlMask;
    if (symbol == XK_Shift_L) return bits == ShiftMask;
    // Alt and Super sit on whichever Mod1..Mod5 the keymap gives them.
    return bits >= Mod1Mask && bits <= Mod5Mask && (bits & (bits - 1)) == 0;
}

bool ChordLetter(KeySym symbol) {
    KeySym lower = NoSymbol, upper = NoSymbol;
    XConvertCase(symbol, &lower, &upper);
    return lower != upper;
}

bool ChordMainSymbol(KeySym actual, KeySym wanted) {
    if (actual == NoSymbol) return false;
    if (actual == wanted) return true;
    KeySym actual_lower = NoSymbol, actual_upper = NoSymbol;
    KeySym wanted_lower = NoSymbol, wanted_upper = NoSymbol;
    XConvertCase(actual, &actual_lower, &actual_upper);
    XConvertCase(wanted, &wanted_lower, &wanted_upper);
    return wanted_lower != wanted_upper && actual_lower == wanted_lower;
}

// `locks` is the locked modifier state; `chord` the real modifiers set by the
// chord's modifier keys. One check for preflight, every press and the hold.
bool ChordKeyHolds(XkbDescPtr map, const ChordKey &key, unsigned group, unsigned locks, unsigned chord) {
    if (key.mask != 0) {
        return ModifierBits(map, key.code) == key.mask &&
               TranslatedSymbol(map, key.code, group, locks) == key.symbol;
    }
    return PhysicalKeyInMap(map, key.code) && ModifierBits(map, key.code) == 0 &&
           ChordMainSymbol(TranslatedSymbol(map, key.code, group, locks | (chord & ~ShiftMask)), key.symbol) &&
           key.produced != NoSymbol &&
           TranslatedSymbol(map, key.code, group, locks | chord) == key.produced;
}

// The key producing `symbol` now. The core mapping's choice is tried first so
// the usual key is kept where it is right; a scan covers keys that only carry
// the symbol in another group or column.
std::optional<ChordKey> ResolveChordKey(Display *display, XkbDescPtr map, KeySym symbol,
                                        bool modifier, unsigned group, unsigned locks, unsigned chord) {
    auto proven = [&](KeyCode code) -> std::optional<ChordKey> {
        ChordKey key{code, symbol, modifier ? ModifierBits(map, code) : 0, NoSymbol};
        if (modifier && !ChordModifierBit(symbol, key.mask)) return std::nullopt;
        if (!modifier) {
            key.produced = TranslatedSymbol(map, code, group, locks | chord);
            if (ChordLetter(symbol) && !ChordMainSymbol(key.produced, symbol)) return std::nullopt;
        }
        if (!ChordKeyHolds(map, key, group, locks, chord)) return std::nullopt;
        return key;
    };
    if (const KeyCode core = XKeysymToKeycode(display, symbol); core != 0) {
        if (auto key = proven(core)) return key;
    }
    if (!map) return std::nullopt;
    for (int code = map->min_key_code; code <= map->max_key_code; ++code) {
        if (auto key = proven(static_cast<KeyCode>(code))) return key;
    }
    return std::nullopt;
}

void SleepUntilOrDeadline(unsigned milliseconds, std::uint64_t deadline_ns) {
    const auto until = std::chrono::steady_clock::now() + std::chrono::milliseconds(milliseconds);
    while (std::chrono::steady_clock::now() < until && !DeadlineExpired(deadline_ns)) {
        usleep(5000);
    }
}

int RunGesture(Display *display, std::string_view command, const GestureRequest &request,
               std::uint64_t expected_pid, std::uint64_t deadline_ns, Atom pid_atom,
               const std::optional<WindowBinding> &binding,
               const std::optional<WindowBinding> &destination_binding, InputProgress &progress,
               std::string_view anchor_token) {
    auto refuse = [&](std::string_view code, std::string_view phase, int exit_code) {
        progress.Emit(display);
        XCloseDisplay(display);
        EmitError(code, phase, false);
        return exit_code;
    };
    std::vector<KeyCode> chord;
    std::vector<KeyCode> modifiers;
    std::vector<KeyCode> pressed_modifiers;
    std::vector<KeyCode> pressed_chord;
    bool button_pressed = false;
    const bool requires_focus = command == "key-chord" || !request.modifiers.empty();
    auto focus_matches = [&]() {
        return !requires_focus || FocusMatchesWindow(display, expected_pid, pid_atom, binding);
    };
    const auto &end_binding = destination_binding ? destination_binding : binding;
    // An explicit path carries one observed surface and its geometry proof. Use
    // that binding as both ends of the drag hit test so a GTK drag-feedback
    // window is skipped only when the chain underneath still reaches the
    // bound client. Native protocol callers without a proof keep the strict
    // top-level hit test.
    const bool proven_path = command == "drag" && !request.path.empty() &&
        binding && !binding->proof.empty();
    DragHitTest drag_hit(display);
    auto point_matches = [&](int x, int y, const std::optional<WindowBinding> &window) {
        return WindowAtPointBelongsToPid(display, x, y, expected_pid, pid_atom) &&
            (!window || PointMatchesWindow(display, x, y, expected_pid, pid_atom, window));
    };
    auto endpoints_match = [&]() {
        return point_matches(request.x, request.y, binding) &&
            (command != "drag" || point_matches(request.to_x, request.to_y, end_binding));
    };
    auto pointer_at = [&](int x, int y) {
        Window root = None, child = None;
        int rx = 0, ry = 0, wx = 0, wy = 0;
        unsigned mask = 0;
        return XQueryPointer(display, DefaultRootWindow(display), &root, &child, &rx, &ry, &wx, &wy, &mask)
            && rx == x && ry == y;
    };
    char held_keys[32]{};
    XQueryKeymap(display, held_keys);
    for (const auto &name : request.modifiers) {
        const KeySym symbol = name == "meta" ? XK_Super_L : KeyNamed(name);
        const KeyCode code = symbol == NoSymbol ? 0 : XKeysymToKeycode(display, symbol);
        if (code == 0 || (held_keys[code / 8] & (1 << (code % 8))) != 0) {
            return refuse("modifier_unavailable_or_held", "key_preflight", kExitTargetMismatch);
        }
        modifiers.push_back(code);
    }
    std::vector<ChordKey> chord_plan;
    XkbStateRec chord_state{};
    unsigned chord_modifiers = 0;  // real modifiers the chord's modifier keys set
    if (command == "key-chord") {
        // Modifiers first, then exactly one main key, as the protocol requires.
        std::vector<KeySym> symbols;
        for (std::size_t index = 0; index < request.keys.size(); ++index) {
            const KeySym symbol = KeyNamed(request.keys[index]);
            const bool last = index + 1 == request.keys.size();
            if (symbol == NoSymbol || IsModifier(symbol) == last ||
                std::find(symbols.begin(), symbols.end(), symbol) != symbols.end()) {
                return refuse("unsupported_key", "key_preflight", kExitInvalid);
            }
            symbols.push_back(symbol);
        }
        PhysicalMap map(display);
        if (!map.value || !map.value->map || !map.value->map->modmap ||
            XkbGetState(display, XkbUseCoreKbd, &chord_state) != Success) {
            return refuse("keyboard_map_unavailable", "key_preflight", kExitUnavailable);
        }
        // A modifier held or latched outside this action would change the chord.
        if (chord_state.base_mods != 0 || chord_state.latched_mods != 0) {
            return refuse("input_already_held", "key_preflight", kExitTargetMismatch);
        }
        // Never switch the group, clear a lock or remap a key to fit the chord:
        // a key the current state cannot produce is refused before any input.
        for (std::size_t index = 0; index < symbols.size(); ++index) {
            const bool modifier = index + 1 < symbols.size();
            const auto key = ResolveChordKey(display, map.value, symbols[index], modifier, chord_state.group,
                                             chord_state.locked_mods, chord_modifiers);
            if (!key) return refuse("unsupported_keyboard_mapping", "key_preflight", kExitUnsupportedText);
            if (std::find(chord.begin(), chord.end(), key->code) != chord.end()) {
                return refuse("unsupported_key", "key_preflight", kExitInvalid);
            }
            if ((held_keys[key->code / 8] & (1 << (key->code % 8))) != 0) {
                return refuse("input_already_held", "key_preflight", kExitTargetMismatch);
            }
            chord_modifiers |= key->mask;
            chord_plan.push_back(*key);
            chord.push_back(key->code);
        }
    }
    if (request.hold_ms != 0 || !request.path.empty() || destination_binding) {
        Window root = None, child = None;
        int rx = 0, ry = 0, wx = 0, wy = 0;
        unsigned mask = 0;
        const bool pointer_known = XQueryPointer(display, DefaultRootWindow(display), &root,
                                                 &child, &rx, &ry, &wx, &wy, &mask) != 0;
        const bool key_held = std::any_of(std::begin(held_keys), std::end(held_keys),
                                          [](char keys) { return keys != 0; });
        if (!pointer_known || key_held ||
            (mask & (Button1Mask | Button2Mask | Button3Mask | Button4Mask | Button5Mask)) != 0) {
            return refuse("input_already_held", "input_preflight", kExitTargetMismatch);
        }
    }
    bool dispatch_started = false;
    auto finish_failure = [&](std::string_view code, std::string_view phase, int pre_dispatch_exit) {
        // Never leave a button or a modifier held down.
        if (dispatch_started) {
            if (button_pressed) {
                XTestFakeButtonEvent(display, request.button, False, 1);
            }
            for (auto code_it = pressed_chord.rbegin(); code_it != pressed_chord.rend(); ++code_it) {
                XTestFakeKeyEvent(display, *code_it, False, 1);
            }
            for (auto code_it = pressed_modifiers.rbegin(); code_it != pressed_modifiers.rend(); ++code_it) {
                XTestFakeKeyEvent(display, *code_it, False, 1);
            }
        }
        XSync(display, False);
        progress.Emit(display);
        XCloseDisplay(display);
        EmitError(code, phase, dispatch_started);
        return dispatch_started ? kExitUnknownEffect : pre_dispatch_exit;
    };
    if (DeadlineExpired(deadline_ns)) {
        return finish_failure("deadline_exceeded", "pre_dispatch", kExitTimeoutBeforeDispatch);
    }
    if (!focus_matches()) {
        return finish_failure("focus_owner_changed", "target_preflight", kExitTargetMismatch);
    }
    if (command != "key-chord" && (!endpoints_match() ||
        std::any_of(request.path.begin(), request.path.end(), [&](const auto &point) {
            return !point_matches(point.first, point.second, binding);
        }))) {
        return finish_failure("target_point_mismatch", "target_preflight", kExitTargetMismatch);
    }
    int path_x = request.x, path_y = request.y;
    auto path_problem = [&]() -> std::string_view {
        if (DeadlineExpired(deadline_ns)) return "deadline_exceeded";
        if (!PidBelongsToCurrentUser(static_cast<unsigned long>(expected_pid))) return "untrusted_process";
        if (!modifiers.empty() && !FocusMatchesWindow(display, expected_pid, pid_atom, binding)) return "focus_owner_changed";
        const bool matched = proven_path
            ? StraightDragPointMatches(display, expected_pid, pid_atom, *binding, *binding,
                                       drag_hit, path_x, path_y, DragPhase::Transit)
            : PointMatchesWindow(display, path_x, path_y, expected_pid, pid_atom, binding);
        if (!matched) return "target_point_mismatch";
        if (button_pressed && !pointer_at(path_x, path_y)) return "pointer_position_changed";
        if (g_x_error) return "x11_error";
        return {};
    };
    if (!request.path.empty()) {
        if (const auto problem = ValidateSegment(request.path_token, 0, deadline_ns, path_problem, 5); !problem.empty()) {
            return finish_failure(problem, "path_preflight", kExitTargetMismatch);
        }
        if (!endpoints_match()) {
            return finish_failure("target_point_mismatch", "path_preflight", kExitTargetMismatch);
        }
    }
    if (const auto problem = ValidateKeyboardAnchor(anchor_token, 0, display, expected_pid,
                                                    pid_atom, binding, deadline_ns); !problem.empty()) {
        return finish_failure(problem, "keyboard_preflight",
                              problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitTargetMismatch);
    }
    g_x_error = false;
    bool submitted = true;
    unsigned long event_count = 0;
    auto submit = [&](bool ok) {
        submitted = ok && submitted;
        ++event_count;
    };
    auto straight_drag_problem = [&](int x, int y, DragPhase phase) -> std::string_view {
        if (DeadlineExpired(deadline_ns)) return "deadline_exceeded";
        if (!destination_binding) return {};
        if (!submitted || g_x_error) return "x11_error";
        if (!StraightDragPointMatches(display, expected_pid, pid_atom, *binding, *destination_binding,
                                      drag_hit, x, y, phase)) return "drag_endpoint_changed";
        if (!focus_matches()) return "focus_owner_changed";
        return {};
    };
    auto press_button = [&] {
        progress.attempted_buttons |= Button1Mask << (request.button - 1);
        submit(XTestFakeButtonEvent(display, request.button, True, 1) != 0);
        XSync(display, False);
        if (submitted && !g_x_error) ++progress.delivered;
    };
    // The group, locks, keymap and the chord's own held modifiers must still be
    // what preflight proved; any change could turn the chord into another
    // shortcut. Only keys this chord pressed may be down as modifiers.
    auto chord_problem = [&]() -> std::string_view {
        XkbStateRec state{};
        if (XkbGetState(display, XkbUseCoreKbd, &state) != Success) return "keyboard_map_unavailable";
        unsigned held = 0;
        for (std::size_t index = 0; index < pressed_chord.size(); ++index) held |= chord_plan[index].mask;
        if (state.group != chord_state.group || state.locked_mods != chord_state.locked_mods ||
            state.latched_mods != 0 || state.base_mods != held) {
            return "keyboard_state_changed";
        }
        PhysicalMap current(display);
        for (const auto &key : chord_plan) {
            if (!ChordKeyHolds(current.value, key, state.group, state.locked_mods, chord_modifiers)) {
                return "keyboard_mapping_changed";
            }
        }
        return {};
    };
    // A hold is one bounded transaction. Recheck live ownership while down;
    // cleanup releases only inputs this transaction pressed, even after loss.
    auto hold_problem = [&]() -> std::string_view {
        if (DeadlineExpired(deadline_ns)) return "deadline_exceeded";
        if (!submitted || g_x_error) return "x11_error";
        if (!PidBelongsToCurrentUser(static_cast<unsigned long>(expected_pid))) return "untrusted_process";
        if (command == "key-chord") {
            if (const auto problem = chord_problem(); !problem.empty()) return problem;
        } else {
            if (destination_binding) {
                const auto problem = straight_drag_problem(request.x, request.y, DragPhase::Source);
                if (!problem.empty()) return problem;
            } else if (proven_path) {
                // A hold parks the pointer on the source, where the toolkit's
                // drag feedback window can appear. Both ends still have to
                // resolve to the bound client underneath it.
                if (!StraightDragPointMatches(display, expected_pid, pid_atom, *binding, *binding,
                                              drag_hit, request.x, request.y, DragPhase::Source) ||
                    !StraightDragPointMatches(display, expected_pid, pid_atom, *binding, *binding,
                                              drag_hit, request.to_x, request.to_y,
                                              DragPhase::Destination)) {
                    return "target_point_mismatch";
                }
            } else if (!endpoints_match()) {
                return "target_point_mismatch";
            }
            if (!pointer_at(request.x, request.y)) return "pointer_position_changed";
        }
        if (!focus_matches()) return "focus_owner_changed";
        if (!submitted || g_x_error) return "x11_error";
        return {};
    };
    auto hold = [&]() -> std::string_view {
        if (request.hold_ms == 0) return {};
        XSync(display, False);
        const auto until = std::chrono::steady_clock::now() + std::chrono::milliseconds(request.hold_ms);
        for (;;) {
            const auto problem = hold_problem();
            if (!problem.empty()) return problem;
            if (std::chrono::steady_clock::now() >= until) return {};
            usleep(5000);
        }
    };
    auto press = [&](KeyCode code, std::vector<KeyCode> &pressed) -> std::string_view {
        bool attempted = false;
        const auto problem = AtomicBurst(display, [&]() -> std::string_view {
            if (const auto focus = KeyboardFocusProblem(display, expected_pid, pid_atom, binding, deadline_ns);
                !focus.empty()) return focus;
            if (command != "key-chord" && !endpoints_match()) return "target_point_mismatch";
            if (command == "key-chord") {
                if (const auto chord_state_problem = chord_problem(); !chord_state_problem.empty()) {
                    return chord_state_problem;
                }
            }
            if (const auto keys = VerifyStrokeKeys(display, code); !keys.empty()) return keys;
            return DeadlineExpired(deadline_ns) ? "deadline_exceeded" : "";
        }, [&] {
            attempted = true;
            return XTestFakeKeyEvent(display, code, True, 1) != 0;
        }, [&] { ReleaseKeystroke(display, code); });
        if (attempted) {
            MarkDispatchStarted(dispatch_started);
            pressed.push_back(code);
            progress.RecordKey(code, binding);
            ++event_count;
        }
        return problem;
    };
    auto press_failed = [&](std::string_view problem) {
        return finish_failure(problem, "input_dispatch",
                              problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitTargetMismatch);
    };
    for (const auto code : modifiers) {
        if (const auto problem = press(code, pressed_modifiers); !problem.empty()) return press_failed(problem);
    }
    if (command == "key-chord") {
        for (const KeyCode code : chord) {
            if (const auto problem = press(code, pressed_chord); !problem.empty()) return press_failed(problem);
        }
        progress.delivered = 1;
        if (const auto problem = hold(); !problem.empty()) {
            return finish_failure(problem, "input_hold", kExitUnknownEffect);
        }
        for (auto code_it = chord.rbegin(); code_it != chord.rend(); ++code_it) {
            submit(XTestFakeKeyEvent(display, *code_it, False, 1) != 0);
        }
        XSync(display, False);
        if (submitted && !g_x_error) pressed_chord.clear();
    } else {
        if (DeadlineExpired(deadline_ns)) {
            return finish_failure("deadline_exceeded", "input_dispatch", kExitTimeoutBeforeDispatch);
        }
        if (binding && !endpoints_match()) {
            return finish_failure("target_point_mismatch", "pointer_dispatch", kExitTargetMismatch);
        }
        if (!focus_matches()) {
            return finish_failure("focus_owner_changed", "pointer_dispatch", kExitTargetMismatch);
        }
        MarkDispatchStarted(dispatch_started);
        submit(XTestFakeMotionEvent(display, -1, request.x, request.y, 1) != 0);
        if (command == "drag") {
            XSync(display, False);
            if (DeadlineExpired(deadline_ns)) {
                return finish_failure("deadline_exceeded", "input_dispatch", kExitUnknownEffect);
            }
            if ((destination_binding || proven_path) && !drag_hit.Watch(binding->id)) {
                return finish_failure("x11_error", "button_dispatch", kExitTargetMismatch);
            }
            if (binding && (!endpoints_match() || !pointer_at(request.x, request.y))) {
                return finish_failure("target_point_mismatch", "button_dispatch", kExitTargetMismatch);
            }
            if (!focus_matches()) {
                return finish_failure("focus_owner_changed", "button_dispatch", kExitTargetMismatch);
            }
            if (destination_binding || proven_path) drag_hit.MarkPress();
            button_pressed = true;
            press_button();
            if (const auto problem = hold(); !problem.empty()) {
                return finish_failure(problem, "input_hold", kExitUnknownEffect);
            }
            if (!request.path.empty()) {
                auto route = request.path;
                route.emplace_back(request.to_x, request.to_y);
                for (std::size_t index = 0; index < route.size(); ++index) {
                    if (const auto problem = ValidateSegment(request.path_token, index + 1, deadline_ns, path_problem, 5); !problem.empty()) {
                        return finish_failure(problem, "path_validation", kExitUnknownEffect);
                    }
                    const auto next = route[index];
                    const bool next_matched = proven_path
                        ? StraightDragPointMatches(display, expected_pid, pid_atom, *binding, *binding,
                                                   drag_hit, next.first, next.second, DragPhase::Transit)
                        : PointMatchesWindow(display, next.first, next.second, expected_pid, pid_atom, binding);
                    if (!next_matched) {
                        return finish_failure("target_point_mismatch", "path_dispatch", kExitUnknownEffect);
                    }
                    if (DeadlineExpired(deadline_ns)) return finish_failure("deadline_exceeded", "path_dispatch", kExitUnknownEffect);
                    submit(XTestFakeMotionEvent(display, -1, next.first, next.second, 1) != 0);
                    XSync(display, False);
                    path_x = next.first; path_y = next.second;
                    if (!submitted || g_x_error) return finish_failure("x11_error", "path_dispatch", kExitUnknownEffect);
                    SleepUntilOrDeadline(15, deadline_ns);
                }
                if (const auto problem = ValidateSegment(request.path_token, route.size() + 1, deadline_ns, path_problem, 5); !problem.empty()) {
                    return finish_failure(problem, "path_release", kExitUnknownEffect);
                }
            } else {
                // Glide in steps: many toolkits only start a drag after the
                // pointer has moved a few pixels with the button held.
                constexpr int kSteps = 12;
                for (int step = 1; step <= kSteps; ++step) {
                    const int x = request.x + (request.to_x - request.x) * step / kSteps;
                    const int y = request.y + (request.to_y - request.y) * step / kSteps;
                    const auto phase = step == kSteps ? DragPhase::Destination : DragPhase::Transit;
                    if (const auto problem = straight_drag_problem(x, y, phase); !problem.empty()) {
                        return finish_failure(problem, "input_dispatch", kExitUnknownEffect);
                    }
                    if (!destination_binding && request.hold_ms != 0 &&
                        (!PidBelongsToCurrentUser(static_cast<unsigned long>(expected_pid)) ||
                         !focus_matches() ||
                         !WindowAtPointBelongsToPid(display, x, y, expected_pid, pid_atom))) {
                        return finish_failure("target_changed", "input_dispatch", kExitUnknownEffect);
                    }
                    submit(XTestFakeMotionEvent(display, -1, x, y, 1) != 0);
                    XSync(display, False);
                    SleepUntilOrDeadline(15, deadline_ns);
                }
                if (destination_binding) {
                    const auto problem = straight_drag_problem(request.to_x, request.to_y,
                                                               DragPhase::Destination);
                    if (!problem.empty()) {
                        return finish_failure(problem, "drag_release", kExitUnknownEffect);
                    }
                    if (!pointer_at(request.to_x, request.to_y)) {
                        return finish_failure("pointer_position_changed", "drag_release", kExitUnknownEffect);
                    }
                }
            }
            submit(XTestFakeButtonEvent(display, request.button, False, 1) != 0);
            XSync(display, False);
            if (submitted && !g_x_error) button_pressed = false;
        } else if (request.mode == "click") {
            if (binding) XSync(display, False);
            for (unsigned click = 0; click < request.count; ++click) {
                if (DeadlineExpired(deadline_ns)) {
                    return finish_failure("deadline_exceeded", "input_dispatch", kExitUnknownEffect);
                }
                if (binding && (!endpoints_match() || !pointer_at(request.x, request.y))) {
                    return finish_failure("target_point_mismatch", "button_dispatch", kExitTargetMismatch);
                }
                button_pressed = true;
                press_button();
                if (const auto problem = hold(); !problem.empty()) {
                    return finish_failure(problem, "input_hold", kExitUnknownEffect);
                }
                submit(XTestFakeButtonEvent(display, request.button, False, 1) != 0);
                XSync(display, False);
                if (submitted && !g_x_error) button_pressed = false;
            }
        } else if (request.mode == "wheel") {
            for (unsigned notch = 0; notch < request.notches; ++notch) {
                if (DeadlineExpired(deadline_ns)) {
                    return finish_failure("deadline_exceeded", "input_dispatch", kExitUnknownEffect);
                }
                press_button();
                submit(XTestFakeButtonEvent(display, request.button, False, 1) != 0);
                XSync(display, False);
            }
        } else {
            XSync(display, False);
            SleepUntilOrDeadline(request.hover_ms, deadline_ns);
        }
    }
    for (auto code_it = pressed_modifiers.rbegin(); code_it != pressed_modifiers.rend(); ++code_it) {
        submit(XTestFakeKeyEvent(display, *code_it, False, 1) != 0);
    }
    XSync(display, False);
    if (submitted && !g_x_error) pressed_modifiers.clear();
    if (DeadlineExpired(deadline_ns)) {
        return finish_failure("deadline_exceeded", "input_dispatch", kExitUnknownEffect);
    }
    if (!submitted || g_x_error) {
        return finish_failure("x11_error", "input_dispatch", kExitUnknownEffect);
    }
    progress.Emit(display);
    XCloseDisplay(display);
    std::cout << "{\"ok\":true,\"dispatch_started\":true,\"events\":" << event_count << "}"
              << std::endl;
    return 0;
}

// Parse a gesture command's arguments; nullopt is a usage error.
std::optional<GestureRequest> ParseGesture(std::string_view command, int argc, char **argv,
                                           std::optional<std::uint64_t> *expected_pid,
                                           std::optional<std::uint64_t> *deadline_ns) {
    std::vector<std::string_view> allowed = {"expected-pid", "deadline-monotonic-ns", "hold-ms"};
    if (command == "pointer-gesture") {
        allowed.insert(allowed.end(), {"mode", "x", "y", "button", "count", "notches", "hover-ms"});
        allowed.push_back("modifiers");
    } else if (command == "drag") {
        allowed.insert(allowed.end(), {"x", "y", "to-x", "to-y", "button"});
        allowed.insert(allowed.end(), {"path", "path-token"});
        allowed.push_back("modifiers");
    } else {
        allowed.push_back("keys");
    }
    const auto pairs = ParsePairs(argc, argv, allowed);
    if (!pairs.has_value()) {
        return std::nullopt;
    }
    const auto pid = Pair(*pairs, "expected-pid");
    const auto deadline = Pair(*pairs, "deadline-monotonic-ns");
    if (!pid.has_value() || !deadline.has_value()) {
        return std::nullopt;
    }
    *expected_pid = ParseUnsigned(*pid);
    *deadline_ns = ParseUnsigned(*deadline);
    GestureRequest request;
    if (const auto hold = Pair(*pairs, "hold-ms")) {
        const auto parsed = BoundedUnsigned(hold, 1, 5000);
        if (!parsed.has_value()) return std::nullopt;
        request.hold_ms = parsed.value();
    }
    if (const auto modifiers = Pair(*pairs, "modifiers")) {
        if (modifiers->empty() || modifiers->size() > 32) return std::nullopt;
        std::size_t start = 0;
        while (start <= modifiers->size()) {
            const auto end = std::min(modifiers->find(',', start), modifiers->size());
            const auto name = modifiers->substr(start, end - start);
            if ((name != "ctrl" && name != "shift" && name != "alt" && name != "meta") ||
                std::find(request.modifiers.begin(), request.modifiers.end(), name) != request.modifiers.end()) {
                return std::nullopt;
            }
            request.modifiers.push_back(name);
            start = end + 1;
        }
        if (request.modifiers.size() > 4) return std::nullopt;
    }
    auto coordinate = [&](std::string_view name, int *out) {
        const auto value = Pair(*pairs, name);
        return value.has_value() && ParseInt(*value, out);
    };
    if (command == "key-chord") {
        const auto keys = Pair(*pairs, "keys");
        if (!keys.has_value() || keys->empty() || keys->size() > 256) {
            return std::nullopt;
        }
        std::size_t start = 0;
        while (start <= keys->size()) {
            const std::size_t end = std::min(keys->find(',', start), keys->size());
            request.keys.push_back(keys->substr(start, end - start));
            start = end + 1;
        }
        if (request.keys.empty() || request.keys.size() > 6) {
            return std::nullopt;
        }
        return request;
    }
    if (!coordinate("x", &request.x) || !coordinate("y", &request.y)) {
        return std::nullopt;
    }
    const auto button = Pair(*pairs, "button");
    if (command == "drag") {
        const auto parsed = button.has_value() ? BoundedUnsigned(button, 1, 3) : 1u;
        if (!parsed.has_value() || !coordinate("to-x", &request.to_x) ||
            !coordinate("to-y", &request.to_y)) {
            return std::nullopt;
        }
        request.button = parsed.value();
        const auto path = Pair(*pairs, "path");
        const auto token = Pair(*pairs, "path-token");
        if (path.has_value() != token.has_value()) return std::nullopt;
        if (path.has_value()) {
            if (path->empty() || path->size() > 2048 || token->size() != 32 ||
                !std::all_of(token->begin(), token->end(), [](char c) { return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f'); })) return std::nullopt;
            request.path_token = *token;
            std::size_t start = 0;
            while (start <= path->size()) {
                const auto end = std::min(path->find(';', start), path->size());
                const auto item = path->substr(start, end - start);
                const auto comma = item.find(',');
                int x = 0, y = 0;
                if (comma == std::string::npos || !ParseInt(item.substr(0, comma), &x) ||
                    !ParseInt(item.substr(comma + 1), &y) || request.path.size() >= 32) return std::nullopt;
                request.path.emplace_back(x, y);
                start = end + 1;
            }
        }
        return request;
    }
    const auto mode = Pair(*pairs, "mode");
    if (!mode.has_value()) {
        return std::nullopt;
    }
    request.mode = *mode;
    if (request.mode != "click" && !request.modifiers.empty()) return std::nullopt;
    if (request.mode != "click" && request.hold_ms != 0) return std::nullopt;
    if (request.mode == "click") {
        const auto parsed = BoundedUnsigned(button, 1, 3);
        const auto count = BoundedUnsigned(Pair(*pairs, "count"), 1, 2);
        if (!parsed.has_value() || !count.has_value() || Pair(*pairs, "notches").has_value() ||
            Pair(*pairs, "hover-ms").has_value()) {
            return std::nullopt;
        }
        request.button = parsed.value();
        request.count = count.value();
        if (request.hold_ms != 0 && request.count != 1) return std::nullopt;
    } else if (request.mode == "wheel") {
        // X11 reports the wheel as buttons 4 (up) to 7 (right).
        const auto parsed = BoundedUnsigned(button, 4, 7);
        const auto notches = BoundedUnsigned(Pair(*pairs, "notches"), 1, 30);
        if (!parsed.has_value() || !notches.has_value() || Pair(*pairs, "count").has_value() ||
            Pair(*pairs, "hover-ms").has_value()) {
            return std::nullopt;
        }
        request.button = parsed.value();
        request.notches = notches.value();
    } else if (request.mode == "hover") {
        const auto dwell = BoundedUnsigned(Pair(*pairs, "hover-ms"), 1, 5000);
        if (!dwell.has_value() || button.has_value() || Pair(*pairs, "count").has_value() ||
            Pair(*pairs, "notches").has_value()) {
            return std::nullopt;
        }
        request.hover_ms = dwell.value();
    } else {
        return std::nullopt;
    }
    return request;
}

// Watching: report the person's clicks, wheel turns and key presses on the
// expected process, one JSON line each, until stdin closes or the deadline.
// Read-only: nothing is injected, and input elsewhere is not reported.
struct RecordState {
    Display *control = nullptr;
    unsigned long pid = 0;
    Atom pid_atom = None;
};
RecordState g_record;

std::uint64_t NowMs() {
    return static_cast<std::uint64_t>(std::chrono::duration_cast<std::chrono::milliseconds>(
                                          std::chrono::steady_clock::now().time_since_epoch())
                                          .count());
}

bool IsModifierKeysym(KeySym symbol) {
    return symbol == XK_Shift_L || symbol == XK_Shift_R || symbol == XK_Control_L ||
           symbol == XK_Control_R || symbol == XK_Alt_L || symbol == XK_Alt_R ||
           symbol == XK_Super_L || symbol == XK_Super_R || symbol == XK_Meta_L ||
           symbol == XK_Meta_R || symbol == XK_ISO_Level3_Shift || symbol == XK_Caps_Lock;
}

void OnRecorded(XPointer, XRecordInterceptData *data) {
    if (data->category == XRecordFromServer && data->data_len * 4 >= sizeof(xEvent)) {
        const auto *event = reinterpret_cast<const xEvent *>(data->data);
        const int type = event->u.u.type & 0x7f;
        const unsigned detail = event->u.u.detail;
        const int x = event->u.keyButtonPointer.rootX;
        const int y = event->u.keyButtonPointer.rootY;
        const unsigned state = event->u.keyButtonPointer.state;
        if (type == ButtonPress && detail >= 1 && detail <= 7 &&
            WindowAtPointBelongsToPid(g_record.control, x, y, g_record.pid, g_record.pid_atom)) {
            std::cout << "{\"event\":\"button\",\"button\":" << detail << ",\"x\":" << x
                      << ",\"y\":" << y << ",\"at_ms\":" << NowMs() << "}" << std::endl;
        } else if (type == KeyPress &&
                   FocusBelongsToPid(g_record.control, g_record.pid, g_record.pid_atom)) {
            const KeySym symbol =
                XkbKeycodeToKeysym(g_record.control, static_cast<KeyCode>(detail), 0, 0);
            const char *name = symbol == NoSymbol ? nullptr : XKeysymToString(symbol);
            bool plain = name != nullptr && name[0] != '\0' && std::strlen(name) <= 32;
            for (const char *c = name; plain && *c; ++c) {
                plain = std::isalnum(static_cast<unsigned char>(*c)) || *c == '_';
            }
            if (plain && !IsModifierKeysym(symbol)) {
                std::cout << "{\"event\":\"key\",\"key\":\"" << name
                          << "\",\"ctrl\":" << ((state & ControlMask) ? "true" : "false")
                          << ",\"shift\":" << ((state & ShiftMask) ? "true" : "false")
                          << ",\"alt\":" << ((state & Mod1Mask) ? "true" : "false")
                          << ",\"super\":" << ((state & Mod4Mask) ? "true" : "false")
                          << ",\"at_ms\":" << NowMs() << "}" << std::endl;
            }
        }
    }
    XRecordFreeData(data);
}

int RunRecordInput(int argc, char **argv) {
    const auto pairs = ParsePairs(argc, argv, {"expected-pid", "deadline-monotonic-ns"});
    if (!pairs.has_value()) {
        EmitError("invalid_arguments", "arguments", false);
        return kExitInvalid;
    }
    const auto pid = ParseUnsigned(Pair(*pairs, "expected-pid").value_or(""));
    const auto deadline = ParseUnsigned(Pair(*pairs, "deadline-monotonic-ns").value_or(""));
    if (!pid.has_value() || pid.value() == 0 ||
        pid.value() > static_cast<std::uint64_t>(INT_MAX) || !deadline.has_value()) {
        EmitError("invalid_arguments", "arguments", false);
        return kExitInvalid;
    }
    if (!SessionIsQualified()) {
        EmitError("unsupported_session", "session_preflight", false);
        return kExitUnavailable;
    }
    if (!PidBelongsToCurrentUser(static_cast<unsigned long>(pid.value()))) {
        EmitError("untrusted_process", "target_preflight", false);
        return kExitTargetMismatch;
    }
    XSetErrorHandler(HandleXError);
    Display *control = XOpenDisplay(nullptr);
    Display *data = XOpenDisplay(nullptr);
    if (control == nullptr || data == nullptr) {
        if (control != nullptr) XCloseDisplay(control);
        if (data != nullptr) XCloseDisplay(data);
        EmitError("display_unavailable", "x11_preflight", false);
        return kExitUnavailable;
    }
    int major = 0;
    int minor = 0;
    const Atom pid_atom = XInternAtom(control, "_NET_WM_PID", True);
    if (!XRecordQueryVersion(control, &major, &minor) || pid_atom == None) {
        XCloseDisplay(control);
        XCloseDisplay(data);
        EmitError("xrecord_unavailable", "x11_preflight", false);
        return kExitUnavailable;
    }
    g_record = {control, static_cast<unsigned long>(pid.value()), pid_atom};
    XRecordRange *range = XRecordAllocRange();
    if (range == nullptr) {
        XCloseDisplay(control);
        XCloseDisplay(data);
        EmitError("xrecord_unavailable", "x11_preflight", false);
        return kExitUnavailable;
    }
    range->device_events.first = KeyPress;
    range->device_events.last = ButtonPress;
    XRecordClientSpec clients = XRecordAllClients;
    const XRecordContext context = XRecordCreateContext(control, 0, &clients, 1, &range, 1);
    XSync(control, False);
    if (context == 0 || !XRecordEnableContextAsync(data, context, OnRecorded, nullptr)) {
        XFree(range);
        XCloseDisplay(control);
        XCloseDisplay(data);
        EmitError("xrecord_unavailable", "x11_preflight", false);
        return kExitUnavailable;
    }
    std::cout << "{\"event\":\"ready\"}" << std::endl;
    while (!DeadlineExpired(deadline.value())) {
        pollfd fds[2] = {{ConnectionNumber(data), POLLIN, 0}, {0, POLLIN, 0}};
        poll(fds, 2, 100);
        if (fds[1].revents & (POLLIN | POLLHUP | POLLERR)) {
            char ignored = 0;
            if (read(0, &ignored, 1) <= 0) break;
        }
        XRecordProcessReplies(data);
    }
    XRecordDisableContext(control, context);
    XRecordFreeContext(control, context);
    XSync(control, False);
    XFree(range);
    XCloseDisplay(data);
    XCloseDisplay(control);
    std::cout << "{\"event\":\"stopped\"}" << std::endl;
    return 0;
}

// ---------------------------------------------------------------------------
// Windows, the clipboard and global keys.
//
// window-info / window-action find the one top-level client window of the
// expected process whose root geometry is the observed AT-SPI frame, and use
// EWMH/ICCCM requests to the window manager; an action waits (bounded) until
// the window manager reports the state it asked for. clipboard-read reads the
// CLIPBOARD selection's text. paste owns CLIPBOARD with the given text, serves
// it only to the expected process after Ctrl+V, then hands the previous
// contents to a short-lived restorer. global-key presses a chord on whatever
// has focus, anchored on nothing.
// ---------------------------------------------------------------------------

constexpr int kExitTooLarge = 76;
constexpr int kExitProtected = 77;
constexpr std::size_t kMaxPasteBytes = 16 * 1024;
constexpr std::size_t kMaxSavedClipboardBytes = 32 * 1024 * 1024;

std::string JsonString(const std::string &raw) {
    // Invalid UTF-8 becomes U+FFFD so the reader always gets valid JSON.
    std::string out = "\"";
    std::size_t index = 0;
    while (index < raw.size()) {
        const auto first = static_cast<unsigned char>(raw[index]);
        std::size_t width = first < 0x80 ? 1
                            : (first >= 0xc2 && first <= 0xdf) ? 2
                            : (first >= 0xe0 && first <= 0xef) ? 3
                            : (first >= 0xf0 && first <= 0xf4) ? 4
                                                               : 0;
        bool valid = width != 0 && index + width <= raw.size();
        for (std::size_t offset = 1; valid && offset < width; ++offset) {
            valid = (static_cast<unsigned char>(raw[index + offset]) & 0xc0) == 0x80;
        }
        if (!valid) {
            out += "\\ufffd";
            ++index;
            continue;
        }
        if (width == 1) {
            const char item = raw[index];
            if (item == '"' || item == '\\') {
                out += '\\';
                out += item;
            } else if (first < 0x20 || first == 0x7f) {
                static const char *hex = "0123456789abcdef";
                out += "\\u00";
                out += hex[first >> 4];
                out += hex[first & 0xf];
            } else {
                out += item;
            }
        } else {
            out.append(raw, index, width);
        }
        index += width;
    }
    out += "\"";
    return out;
}

std::optional<std::string> ReadStdin(std::size_t limit) {
    std::string input;
    char buffer[1024];
    while (std::cin.good()) {
        std::cin.read(buffer, sizeof(buffer));
        const std::streamsize count = std::cin.gcount();
        if (count > 0) {
            input.append(buffer, static_cast<std::size_t>(count));
            if (input.size() > limit) {
                return std::nullopt;
            }
        }
    }
    return input;
}

// The same pipe carries subsequent ACKs. Read exactly the payload bytes
// without a buffered stream that could consume the next frame.
std::string_view ReadTextFrame(std::size_t limit, std::uint64_t deadline, std::string *text,
                              std::string_view kind = "text") {
    auto read_bytes = [&](char *out, std::size_t length) -> std::string_view {
        while (length != 0) {
            if (DeadlineExpired(deadline)) return "deadline_exceeded";
            pollfd input{STDIN_FILENO, POLLIN, 0};
            const int ready = poll(&input, 1, 5);
            if (ready == 0 || (ready < 0 && errno == EINTR)) continue;
            if (ready < 0) return "unsupported_text";
            const auto count = read(STDIN_FILENO, out, length);
            if (count < 0 && (errno == EINTR || errno == EAGAIN)) continue;
            if (count <= 0) return "unsupported_text";
            out += count;
            length -= static_cast<std::size_t>(count);
        }
        return {};
    };
    std::string header;
    char byte = 0;
    while (byte != '\n') {
        if (const auto problem = read_bytes(&byte, 1); !problem.empty()) return problem;
        if (byte == '\n') break;
        if (header.size() == 25) return "input_too_large";
        header.push_back(byte);
    }
    const std::string prefix = std::string(kind) + " ";
    if (header.compare(0, prefix.size(), prefix) != 0) return "unsupported_text";
    const auto size = ParseUnsigned(std::string_view(header).substr(prefix.size()));
    if (!size || *size == 0) return "unsupported_text";
    if (*size > limit) return "input_too_large";
    text->resize(static_cast<std::size_t>(*size));
    return read_bytes(text->data(), text->size());
}

std::vector<Atom> AtomList(Display *display, Window window, Atom property) {
    std::vector<Atom> result;
    Atom actual_type = None;
    int actual_format = 0;
    unsigned long count = 0;
    unsigned long bytes_after = 0;
    unsigned char *data = nullptr;
    g_x_error = false;
    const int status = XGetWindowProperty(display, window, property, 0, 4096, False, XA_ATOM,
                                          &actual_type, &actual_format, &count, &bytes_after,
                                          &data);
    XSync(display, False);
    if (!g_x_error && status == Success && actual_type == XA_ATOM && actual_format == 32 &&
        data != nullptr) {
        const auto *atoms = reinterpret_cast<Atom *>(data);
        result.assign(atoms, atoms + count);
    }
    if (data != nullptr) {
        XFree(data);
    }
    return result;
}

std::optional<Window> WindowProperty(Display *display, Window window, Atom property) {
    Atom actual_type = None;
    int actual_format = 0;
    unsigned long count = 0;
    unsigned long bytes_after = 0;
    unsigned char *data = nullptr;
    g_x_error = false;
    const int status = XGetWindowProperty(display, window, property, 0, 1, False, XA_WINDOW,
                                          &actual_type, &actual_format, &count, &bytes_after,
                                          &data);
    XSync(display, False);
    std::optional<Window> result;
    if (!g_x_error && status == Success && actual_type == XA_WINDOW && actual_format == 32 &&
        count == 1 && data != nullptr) {
        result = *reinterpret_cast<Window *>(data);
    }
    if (data != nullptr) {
        XFree(data);
    }
    return result;
}

bool Contains(const std::vector<Atom> &atoms, Atom wanted) {
    return wanted != None && std::find(atoms.begin(), atoms.end(), wanted) != atoms.end();
}

struct Ewmh {
    Display *display = nullptr;
    Window root = None;
    bool present = false;
    std::vector<Atom> supported;
    Atom pid = None, wm_state = None, net_wm_state = None, hidden = None, max_vert = None,
         max_horz = None, active = None, close = None, client_list = None, wm_change_state = None;
};

Ewmh LoadEwmh(Display *display) {
    Ewmh ewmh;
    ewmh.display = display;
    ewmh.root = DefaultRootWindow(display);
    auto atom = [&](const char *name) { return XInternAtom(display, name, False); };
    ewmh.pid = atom("_NET_WM_PID");
    ewmh.wm_state = atom("WM_STATE");
    ewmh.net_wm_state = atom("_NET_WM_STATE");
    ewmh.hidden = atom("_NET_WM_STATE_HIDDEN");
    ewmh.max_vert = atom("_NET_WM_STATE_MAXIMIZED_VERT");
    ewmh.max_horz = atom("_NET_WM_STATE_MAXIMIZED_HORZ");
    ewmh.active = atom("_NET_ACTIVE_WINDOW");
    ewmh.close = atom("_NET_CLOSE_WINDOW");
    ewmh.client_list = atom("_NET_CLIENT_LIST");
    ewmh.wm_change_state = atom("WM_CHANGE_STATE");
    // A compliant window manager names a child window that repeats the property.
    const Atom check = atom("_NET_SUPPORTING_WM_CHECK");
    const auto wm = WindowProperty(display, ewmh.root, check);
    if (wm.has_value()) {
        const auto again = WindowProperty(display, wm.value(), check);
        ewmh.present = again.has_value() && again.value() == wm.value();
    }
    if (ewmh.present) {
        ewmh.supported = AtomList(display, ewmh.root, atom("_NET_SUPPORTED"));
    }
    return ewmh;
}

std::optional<unsigned long> OwnPid(Display *display, Window window, Atom pid_atom) {
    Atom actual_type = None;
    int actual_format = 0;
    unsigned long count = 0;
    unsigned long bytes_after = 0;
    unsigned char *data = nullptr;
    g_x_error = false;
    const int status = XGetWindowProperty(display, window, pid_atom, 0, 1, False, XA_CARDINAL,
                                          &actual_type, &actual_format, &count, &bytes_after,
                                          &data);
    XSync(display, False);
    std::optional<unsigned long> result;
    if (!g_x_error && status == Success && actual_type == XA_CARDINAL && actual_format == 32 &&
        count == 1 && data != nullptr) {
        result = *reinterpret_cast<unsigned long *>(data);
    }
    if (data != nullptr) {
        XFree(data);
    }
    return result;
}

// ICCCM WM_STATE: 1 normal, 3 iconic; nullopt when the window is unmanaged.
std::optional<long> IcccmState(const Ewmh &ewmh, Window window) {
    Atom actual_type = None;
    int actual_format = 0;
    unsigned long count = 0;
    unsigned long bytes_after = 0;
    unsigned char *data = nullptr;
    g_x_error = false;
    const int status = XGetWindowProperty(ewmh.display, window, ewmh.wm_state, 0, 2, False,
                                          ewmh.wm_state, &actual_type, &actual_format, &count,
                                          &bytes_after, &data);
    XSync(ewmh.display, False);
    std::optional<long> result;
    if (!g_x_error && status == Success && actual_format == 32 && count >= 1 && data != nullptr) {
        result = *reinterpret_cast<long *>(data);
    }
    if (data != nullptr) {
        XFree(data);
    }
    return result;
}

std::optional<Geometry> RootGeometry(Display *display, Window window) {
    XWindowAttributes attributes{};
    g_x_error = false;
    if (!XGetWindowAttributes(display, window, &attributes) || g_x_error) {
        return std::nullopt;
    }
    int x = 0;
    int y = 0;
    Window child = None;
    if (!XTranslateCoordinates(display, window, DefaultRootWindow(display), 0, 0, &x, &y,
                               &child)) {
        return std::nullopt;
    }
    XSync(display, False);
    if (g_x_error) {
        return std::nullopt;
    }
    return Geometry{x, y, attributes.width, attributes.height};
}

bool Exists(Display *display, Window window) {
    XWindowAttributes attributes{};
    g_x_error = false;
    const Status status = XGetWindowAttributes(display, window, &attributes);
    XSync(display, False);
    return status && !g_x_error;
}

#include "x11_window_geometry.hpp"

bool BoundClientViewable(Display *display, unsigned long pid, Atom pid_atom, Window id) {
    XWindowAttributes attributes{};
    return ValidXid(id) && OwnPid(display, id, pid_atom) == pid &&
        XGetWindowAttributes(display, id, &attributes) && !g_x_error &&
        attributes.map_state == IsViewable && !attributes.override_redirect &&
        attributes.c_class == InputOutput;
}

bool WindowBindingMatches(Display *display, unsigned long pid, Atom pid_atom,
                          const WindowBinding &binding, int legacy_tolerance) {
    if (!BoundClientViewable(display, pid, pid_atom, binding.id)) return false;
    if (!binding.proof.empty()) return RecheckGeometryProof(LoadEwmh(display), pid, binding).has_value();
    const auto bounds = RootGeometry(display, binding.id);
    return bounds && GeometryMatches(*bounds, binding.bounds, legacy_tolerance);
}

bool FocusInClient(Display *display, Window client) {
    Window current = None; int revert = 0;
    g_x_error = false;
    XGetInputFocus(display, &current, &revert); XSync(display, False);
    if (g_x_error) return false;
    for (int depth = 0; depth < 64 && current != None && current != PointerRoot; ++depth) {
        if (current == client) return true;
        Window root = None, parent = None, *children = nullptr; unsigned count = 0;
        g_x_error = false;
        const Status found = XQueryTree(display, current, &root, &parent, &children, &count);
        XSync(display, False);
        if (children) XFree(children);
        if (!found || g_x_error || current == root || current == parent) return false;
        current = parent;
    }
    return false;
}

// Keyboard focus must be in the observed client, including its children.
bool FocusMatchesWindow(Display *display, unsigned long pid, Atom pid_atom,
                        const std::optional<WindowBinding> &binding) {
    return FocusBelongsToPid(display, pid, pid_atom) &&
        (!binding || (WindowBindingMatches(display, pid, pid_atom, *binding, 2) &&
                      FocusInClient(display, binding->id)));
}

std::optional<Window> PointChild(Display *display, Window parent, int x, int y) {
    Window child = None;
    int local_x = 0, local_y = 0;
    g_x_error = false;
    const bool translated = XTranslateCoordinates(display, DefaultRootWindow(display), parent, x, y,
                                                   &local_x, &local_y, &child) != 0;
    XSync(display, False);
    if (!translated || g_x_error) return std::nullopt;
    return child;
}

bool PointInClient(Display *display, int x, int y, Window client) {
    Window current = DefaultRootWindow(display);
    for (int depth = 0; depth < 64; ++depth) {
        const auto child = PointChild(display, current, x, y);
        if (!child || *child == None) return false;
        if (*child == client) return true;
        current = *child;
    }
    return false;
}

bool DragHitTest::Watch(Window source) {
    resource_mask_ = ResourceMask(display_, XAllocID(display_)).value_or(0);
    source_owner_ = source & ~resource_mask_;
    window_type_ = XInternAtom(display_, "_NET_WM_WINDOW_TYPE", False);
    dnd_type_ = XInternAtom(display_, "_NET_WM_WINDOW_TYPE_DND", False);
    dnd_selection_ = XInternAtom(display_, "XdndSelection", False);
    int major = 0, minor = 0;
    shape_bounding_ = XShapeQueryVersion(display_, &major, &minor) != 0;
    shape_input_ = shape_bounding_ && (major > 1 || (major == 1 && minor >= 1));
    g_x_error = false;
    XSelectInput(display_, root_, SubstructureNotifyMask);
    XSync(display_, False);
    return !g_x_error;
}

bool DragHitTest::UpdateWindows() {
    if (!press_serial_) return true;
    XEvent event{};
    for (unsigned count = 0; XCheckWindowEvent(display_, root_, SubstructureNotifyMask, &event); ++count) {
        if (count == 4096) return false;
        if (event.xany.send_event || event.xany.serial < press_serial_) continue;
        if (event.type == CreateNotify) created_.insert(event.xcreatewindow.window);
        if (event.type == MapNotify) mapped_.insert(event.xmap.window);
        if (event.type == UnmapNotify) mapped_.erase(event.xunmap.window);
        if (event.type == DestroyNotify) {
            created_.erase(event.xdestroywindow.window);
            mapped_.erase(event.xdestroywindow.window);
        }
        if (created_.size() > 4096 || mapped_.size() > 4096) return false;
    }
    return true;
}

std::optional<std::size_t> DragHitTest::CountInputCapableDnd() const {
    if (!shape_input_) return std::nullopt;
    std::size_t input_capable = 0;
    for (const Window window : created_) {
        if (!mapped_.count(window) || (window & ~resource_mask_) != source_owner_) continue;
        XWindowAttributes attributes{};
        g_x_error = false;
        if (!XGetWindowAttributes(display_, window, &attributes) || g_x_error) return std::nullopt;
        if (!attributes.override_redirect || attributes.c_class != InputOutput) continue;
        const auto type = ReadProperty32(display_, window, window_type_, XA_ATOM, 8);
        if (!type) return std::nullopt;
        if (type->values.empty() || type->values.front() != dnd_type_) continue;
        const Window owner = XGetSelectionOwner(display_, dnd_selection_);
        if (g_x_error) return std::nullopt;
        if (owner == None || owner == window || (owner & ~resource_mask_) != source_owner_) continue;
        int rects_count = -1, order = 0;
        XRectangle *rects = XShapeGetRectangles(display_, window, ShapeInput, &rects_count, &order);
        if (rects) XFree(rects);
        if (g_x_error || rects_count < 0) return std::nullopt;
        // An empty input shape cannot receive the drop, so it never competes
        // with the real feedback window.
        if (rects_count == 0) continue;
        ++input_capable;
    }
    return input_capable;
}

bool DragHitTest::IsDragIcon(Window window, const XWindowAttributes &attributes,
                             std::size_t input_capable_dnd) const {
    if (!resource_mask_ || (window & ~resource_mask_) != source_owner_ ||
        !attributes.override_redirect || attributes.c_class != InputOutput ||
        !created_.count(window) || !mapped_.count(window)) return false;
    if (!shape_input_) return false;
    int count = -1, order = 0;
    XRectangle *rects = XShapeGetRectangles(display_, window, ShapeInput, &count, &order);
    if (rects) XFree(rects);
    if (g_x_error || count < 0) return false;
    // A window with an empty input shape never receives the drop; X and GTK
    // both look through it, so skipping it cannot change input routing.
    if (count == 0) return true;
    const auto type = ReadProperty32(display_, window, window_type_, XA_ATOM, 8);
    if (!type) return false;
    if (type->values.empty() || type->values.front() != dnd_type_) return false;
    // GTK's visual proxy can have a nonempty input shape. Tie it to the
    // source X client's live XDND selection as well as its type. It is only
    // trusted as this drag's feedback when no second input-capable DND window
    // exists; otherwise the drop could route to either and we refuse to guess.
    const Window owner = XGetSelectionOwner(display_, dnd_selection_);
    if (g_x_error) return false;
    if (owner == None || owner == window || (owner & ~resource_mask_) != source_owner_) return false;
    return input_capable_dnd == 1;
}

std::optional<Window> DragHitTest::UnderDragIcons(int x, int y,
                                                  std::size_t input_capable_dnd) const {
    Window root = None, parent = None, *children = nullptr;
    unsigned count = 0;
    if (!XQueryTree(display_, root_, &root, &parent, &children, &count) || g_x_error ||
        root != root_ || count > 4096) {
        if (children) XFree(children);
        return std::nullopt;
    }
    std::optional<Window> hit = Window{None};
    while (count > 0) {
        const Window window = children[--count]; // XQueryTree lists bottom to top.
        XWindowAttributes attributes{};
        if (!XGetWindowAttributes(display_, window, &attributes) || g_x_error) {
            hit.reset();
            break;
        }
        if (attributes.map_state != IsViewable) continue;
        const auto local_x = static_cast<long long>(x) - attributes.x - attributes.border_width;
        const auto local_y = static_cast<long long>(y) - attributes.y - attributes.border_width;
        if (local_x < -attributes.border_width || local_y < -attributes.border_width ||
            local_x >= attributes.width + attributes.border_width ||
            local_y >= attributes.height + attributes.border_width) continue;
        if (shape_bounding_) {
            int count_rects = -1, order = 0;
            XRectangle *rects = XShapeGetRectangles(display_, window, ShapeBounding, &count_rects, &order);
            const bool contains = count_rects > 0 && rects &&
                std::any_of(rects, rects + count_rects, [&](const XRectangle &rect) {
                    return local_x >= rect.x && local_y >= rect.y &&
                        local_x < rect.x + rect.width && local_y < rect.y + rect.height;
                });
            if (rects) XFree(rects);
            if (g_x_error || count_rects < 0) {
                hit.reset();
                break;
            }
            if (!contains) continue;
        }
        const bool icon = IsDragIcon(window, attributes, input_capable_dnd);
        if (g_x_error) {
            hit.reset();
            break;
        }
        if (icon) continue;
        hit = window;
        break;
    }
    if (children) XFree(children);
    return hit;
}

bool MatchDragEndpoint(DragHit &hit, int x, int y, const WindowGeometryProof &proof, bool transit) {
    const Window branch = hit.path.front();
    if (branch != proof.client && (proof.frames.empty() || branch != proof.frames.back().id)) return false;
    for (const Window window : hit.path) {
        if (window == proof.client) {
            hit.client_pid = proof.pid;
            return true;
        }
        const auto &wm = *proof.wm;
        if ((window & ~wm.mask) != (wm.identity & ~wm.mask)) return false;
    }
    // Only transit between distinct clients can cross a proven title bar or border.
    const auto &client = proof.client_bounds;
    return transit && (x < client.x || x >= client.x + client.width ||
                       y < client.y || y >= client.y + client.height);
}

std::optional<DragHit> DragHitTest::At(int x, int y, const WindowGeometryProof &source,
                                     const WindowGeometryProof &destination, DragPhase phase) {
    auto branch = PointChild(display_, root_, x, y);
    // The hit query drains map notifications for windows already on screen.
    if (!branch || !UpdateWindows()) return std::nullopt;
    if (created_.count(*branch)) {
        const auto input_capable_dnd = CountInputCapableDnd();
        if (!input_capable_dnd) return std::nullopt;
        XWindowAttributes attributes{};
        g_x_error = false;
        if (!XGetWindowAttributes(display_, *branch, &attributes) || g_x_error) return std::nullopt;
        if (IsDragIcon(*branch, attributes, *input_capable_dnd)) {
            branch = UnderDragIcons(x, y, *input_capable_dnd);
        }
    }
    if (!branch || g_x_error) return std::nullopt;
    DragHit hit;
    for (int depth = 0; *branch != None; ++depth) {
        if (depth == 64) return std::nullopt;
        hit.path.push_back(*branch);
        branch = PointChild(display_, *branch, x, y);
        if (!branch) return std::nullopt;
    }
    const bool transit = phase == DragPhase::Transit && source.client != destination.client;
    if (hit.path.empty()) hit.matches = transit;
    else if (phase == DragPhase::Source) hit.matches = MatchDragEndpoint(hit, x, y, source, false);
    else hit.matches = MatchDragEndpoint(hit, x, y, destination, transit) ||
        (transit && MatchDragEndpoint(hit, x, y, source, true));
    return hit;
}

bool StraightDragPointMatches(Display *display, unsigned long pid, Atom pid_atom, const WindowBinding &source,
                              const WindowBinding &destination, DragHitTest &hit, int x, int y, DragPhase phase) {
    if (!BoundClientViewable(display, pid, pid_atom, source.id) ||
        !BoundClientViewable(display, pid, pid_atom, destination.id)) return false;
    const auto wm = LoadEwmh(display);
    const auto source_proof = RecheckGeometryProof(wm, pid, source);
    const auto destination_proof = RecheckGeometryProof(wm, pid, destination);
    if (!source_proof || !destination_proof) return false;
    const auto point = hit.At(x, y, *source_proof, *destination_proof, phase);
    return point && point->matches;
}

bool PointMatchesWindow(Display *display, int x, int y, unsigned long pid, Atom pid_atom,
                        const std::optional<WindowBinding> &binding) {
    return binding && WindowBindingMatches(display, pid, pid_atom, *binding, 0) &&
        PointInClient(display, x, y, binding->id);
}

// Strip internal window binding options before the legacy command parsers.
// All four bounds are required together; actual dispatch additionally needs id.
bool ExtractWindowBinding(int *argc, char ***argv, std::vector<char *> *filtered,
                          std::optional<WindowBinding> *binding, std::string_view prefix = "--",
                          std::string_view *anchor_token = nullptr) {
    filtered->assign(*argv, *argv + std::min(*argc, 2));
    WindowBinding parsed; unsigned seen = 0;
    for (int i = 2; i < *argc; ++i) {
        std::string_view option((*argv)[i]);
        if (anchor_token && option == "--anchor-token") {
            if (!anchor_token->empty() || ++i >= *argc) return false;
            *anchor_token = (*argv)[i];
            if (anchor_token->size() != 32 ||
                !std::all_of(anchor_token->begin(), anchor_token->end(),
                             [](char c) { return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f'); })) {
                return false;
            }
            continue;
        }
        if (option.substr(0, prefix.size()) != prefix) {
            filtered->push_back((*argv)[i]);
            continue;
        }
        option.remove_prefix(prefix.size());
        unsigned bit = 0; int *destination = nullptr;
        if (option == "window-x") { bit = 1; destination = &parsed.bounds.x; }
        if (option == "window-y") { bit = 2; destination = &parsed.bounds.y; }
        if (option == "window-width") { bit = 4; destination = &parsed.bounds.width; }
        if (option == "window-height") { bit = 8; destination = &parsed.bounds.height; }
        if (option == "window-id") bit = 16;
        if (option == "geometry-proof") bit = 32;
        if (option == "window-proof") bit = 64;
        if (bit == 0) { filtered->push_back((*argv)[i]); continue; }
        if ((seen & bit) != 0 || ++i >= *argc) return false;
        seen |= bit;
        if (destination) {
            if (!ParseInt((*argv)[i], destination)) return false;
        } else if (bit == 16) {
            const auto id = ParseUnsigned((*argv)[i]);
            if (!id.has_value() || *id == 0 || *id > 0xffffffffUL) return false;
            parsed.id = static_cast<Window>(*id);
        } else if (bit == 32) {
            if (std::string_view((*argv)[i]) != "1") return false;
            parsed.request_proof = true;
        } else {
            const std::string_view proof((*argv)[i]);
            if (proof.empty() || proof.size() > kMaxGeometryProofBytes) return false;
            parsed.proof = proof;
        }
    }
    if (seen) {
        if ((seen & 15) != 15 || !ValidGeometry(parsed.bounds) ||
            (parsed.request_proof && parsed.id != None) ||
            (!parsed.proof.empty() && parsed.id == None)) return false;
        *binding = parsed;
    }
    *argc = static_cast<int>(filtered->size());
    filtered->push_back(nullptr); *argv = filtered->data();
    return true;
}

struct WindowState {
    bool exists = false, minimized = false, maximized = false, active = false;
};

WindowState ReadWindowState(const Ewmh &ewmh, Window window) {
    WindowState state;
    state.exists = Exists(ewmh.display, window);
    if (!state.exists) {
        return state;
    }
    const auto atoms = AtomList(ewmh.display, window, ewmh.net_wm_state);
    const auto icccm = IcccmState(ewmh, window);
    state.minimized = Contains(atoms, ewmh.hidden) || (icccm.has_value() && icccm.value() == 3);
    state.maximized = Contains(atoms, ewmh.max_vert) && Contains(atoms, ewmh.max_horz);
    const auto active = WindowProperty(ewmh.display, ewmh.root, ewmh.active);
    state.active = active.has_value() && active.value() == window;
    return state;
}

std::string StateJson(const WindowState &state) {
    std::string out = "\"exists\":";
    out += state.exists ? "true" : "false";
    out += ",\"minimized\":";
    out += state.minimized ? "true" : "false";
    out += ",\"maximized\":";
    out += state.maximized ? "true" : "false";
    out += ",\"active\":";
    out += state.active ? "true" : "false";
    return out;
}

void SendRootMessage(const Ewmh &ewmh, Window window, Atom type, long l0, long l1, long l2) {
    XEvent event{};
    event.xclient.type = ClientMessage;
    event.xclient.window = window;
    event.xclient.message_type = type;
    event.xclient.format = 32;
    event.xclient.data.l[0] = l0;
    event.xclient.data.l[1] = l1;
    event.xclient.data.l[2] = l2;
    event.xclient.data.l[3] = 1;  // source indication: a normal application
    XSendEvent(ewmh.display, ewmh.root, False, SubstructureRedirectMask | SubstructureNotifyMask,
               &event);
}

struct WindowArgs {
    std::uint64_t pid = 0;
    std::uint64_t deadline_ns = 0;
    Geometry geometry;
    std::string action;
    bool request_proof = false;
    Window expected_window = None;
    std::string proof;
};

std::optional<WindowArgs> ParseWindowArgs(int argc, char **argv, bool action) {
    std::vector<std::string_view> allowed = {"expected-pid", "x", "y", "width", "height",
                                             "deadline-monotonic-ns"};
    if (action) {
        allowed.push_back("action");
        allowed.push_back("window-id");
        allowed.push_back("window-proof");
    } else {
        allowed.push_back("geometry-proof");
    }
    const auto pairs = ParsePairs(argc, argv, allowed);
    if (!pairs) return std::nullopt;
    WindowArgs parsed;
    const auto pid = ParseUnsigned(Pair(*pairs, "expected-pid").value_or(""));
    const auto deadline = ParseUnsigned(Pair(*pairs, "deadline-monotonic-ns").value_or(""));
    if (!pid.has_value() || pid.value() == 0 || pid.value() > static_cast<std::uint64_t>(INT_MAX) ||
        !deadline.has_value() ||
        !ParseInt(Pair(*pairs, "x").value_or(""), &parsed.geometry.x) ||
        !ParseInt(Pair(*pairs, "y").value_or(""), &parsed.geometry.y) ||
        !ParseInt(Pair(*pairs, "width").value_or(""), &parsed.geometry.width) ||
        !ParseInt(Pair(*pairs, "height").value_or(""), &parsed.geometry.height) ||
        !ValidGeometry(parsed.geometry)) {
        return std::nullopt;
    }
    parsed.pid = pid.value();
    parsed.deadline_ns = deadline.value();
    if (const auto proof = Pair(*pairs, "geometry-proof")) {
        if (*proof != "1") return std::nullopt;
        parsed.request_proof = true;
    }
    if (action) {
        parsed.action = Pair(*pairs, "action").value_or("");
        if (parsed.action != "minimize" && parsed.action != "maximize" &&
            parsed.action != "restore" && parsed.action != "close" &&
            parsed.action != "activate") {
            return std::nullopt;
        }
        if (const auto id = Pair(*pairs, "window-id")) {
            const auto parsed_id = ParseUnsigned(*id);
            if (!parsed_id || *parsed_id == 0 || *parsed_id > UINT32_MAX) return std::nullopt;
            parsed.expected_window = static_cast<Window>(*parsed_id);
        }
        if (const auto proof = Pair(*pairs, "window-proof")) {
            if (proof->empty() || proof->size() > kMaxGeometryProofBytes) return std::nullopt;
            parsed.proof = *proof;
        }
        if ((parsed.expected_window != None) != !parsed.proof.empty()) {
            return std::nullopt;
        }
    }
    return parsed;
}

// Shared by every new command: the qualified session and an open display.
Display *OpenQualifiedDisplay(std::optional<std::uint64_t> pid, int *exit_code) {
    if (!SessionIsQualified()) {
        EmitError("unsupported_session", "session_preflight", false);
        *exit_code = kExitUnavailable;
        return nullptr;
    }
    if (pid.has_value() && !PidBelongsToCurrentUser(static_cast<unsigned long>(pid.value()))) {
        EmitError("untrusted_process", "target_preflight", false);
        *exit_code = kExitTargetMismatch;
        return nullptr;
    }
    XSetErrorHandler(HandleXError);
    Display *display = XOpenDisplay(nullptr);
    if (display == nullptr) {
        EmitError("display_unavailable", "x11_preflight", false);
        *exit_code = kExitUnavailable;
    }
    return display;
}

#include "x11_window_title.hpp"

int RunWindow(std::string_view command, int argc, char **argv) {
    InputCancellation cancellation;
    const bool action = command == "window-action";
    const auto args = ParseWindowArgs(argc, argv, action);
    if (!args.has_value()) {
        EmitError("invalid_arguments", "arguments", false);
        return kExitInvalid;
    }
    int exit_code = 0;
    Display *display = OpenQualifiedDisplay(args->pid, &exit_code);
    if (display == nullptr) {
        return exit_code;
    }
    const Ewmh ewmh = LoadEwmh(display);
    const auto pid = static_cast<unsigned long>(args->pid);
    const auto resolve = [&] {
        const bool anchored = args->expected_window != None;
        auto result = ResolveWindow(LoadEwmh(display), pid, args->geometry, args->request_proof || anchored);
        if (anchored && (result.client != args->expected_window ||
            !result.proof || GeometryProofJson(*result.proof) != args->proof)) {
            return WindowResolution{None, {}, "target_window_changed"};
        }
        return result;
    };
    const auto window = resolve();
    if (window.client == None) {
        XCloseDisplay(display);
        EmitError(window.problem, "target_preflight", false);
        return kExitTargetMismatch;
    }
    const WindowState before = ReadWindowState(ewmh, window.client);
    const bool maximize = Contains(ewmh.supported, ewmh.net_wm_state) &&
                          Contains(ewmh.supported, ewmh.max_vert) &&
                          Contains(ewmh.supported, ewmh.max_horz);
    const bool activate = Contains(ewmh.supported, ewmh.active);
    const bool close = Contains(ewmh.supported, ewmh.close);
    if (!action) {
        std::cout << "{\"ok\":true,\"window\":" << window.client
                  << ",\"window_binding\":\"geometry\""
                  << ",\"ewmh\":" << (ewmh.present ? "true" : "false")
                  << ",\"supports\":{\"minimize\":" << (ewmh.present ? "true" : "false")
                  << ",\"maximize\":" << (maximize ? "true" : "false")
                  << ",\"restore\":" << ((before.minimized ? activate : maximize) ? "true" : "false")
                  << ",\"activate\":" << (activate ? "true" : "false")
                  << ",\"close\":" << (close ? "true" : "false") << "}," << StateJson(before)
                  << WindowTitleJson(display, window.client);
        if (window.proof) std::cout << ",\"geometry_proof\":" << GeometryProofJson(*window.proof);
        std::cout << "}" << std::endl;
        XCloseDisplay(display);
        return 0;
    }
    // EWMH source 2 includes clients representing explicit user actions.
    // A desktop automation activate request is not an unsolicited app request.
    const std::string &name = args->action;
    const bool supported = ewmh.present && (name == "minimize" || (name == "maximize" && maximize) ||
                                            (name == "activate" && activate) ||
                                            (name == "close" && close) ||
                                            (name == "restore" && (activate || maximize)));
    if (!supported) {
        XCloseDisplay(display);
        EmitError("window_manager_unsupported", "target_preflight", false);
        return kExitUnavailable;
    }
    const auto current = resolve();
    if (!before.exists || current.client != window.client) {
        XCloseDisplay(display);
        EmitError("target_window_changed", "target_preflight", false);
        return kExitTargetMismatch;
    }
    if (DeadlineExpired(args->deadline_ns)) {
        XCloseDisplay(display);
        EmitError("deadline_exceeded", "pre_dispatch", false);
        return kExitTimeoutBeforeDispatch;
    }
    std::cout << "{\"event\":\"dispatch_started\"}" << std::endl;
    g_x_error = false;
    const Window target = window.client;
    bool restoring_minimized = false;
    if (name == "minimize") {
        XIconifyWindow(display, target, DefaultScreen(display));
    } else if (name == "maximize") {
        SendRootMessage(ewmh, target, ewmh.net_wm_state, 1, static_cast<long>(ewmh.max_vert),
                        static_cast<long>(ewmh.max_horz));
    } else if (name == "restore") {
        if (before.minimized) {
            restoring_minimized = true;
            if (activate) {
                SendRootMessage(ewmh, target, ewmh.active, 2, CurrentTime, 0);
            } else {
                XMapRaised(display, target);
            }
        } else {
            SendRootMessage(ewmh, target, ewmh.net_wm_state, 0, static_cast<long>(ewmh.max_vert),
                            static_cast<long>(ewmh.max_horz));
        }
    } else if (name == "close") {
        SendRootMessage(ewmh, target, ewmh.close, CurrentTime, 2, 0);
    } else {
        SendRootMessage(ewmh, target, ewmh.active, 2, CurrentTime, 0);
    }
    XSync(display, False);
    const bool send_error = g_x_error;
    // Wait (bounded) until the window manager reports the requested state.
    const auto until = std::chrono::steady_clock::now() + std::chrono::seconds(3);
    WindowState after = before;
    bool reached = false;
    while (!send_error) {
        after = ReadWindowState(ewmh, target);
        if (name == "minimize") {
            reached = after.minimized;
        } else if (name == "maximize") {
            reached = after.maximized;
        } else if (name == "restore") {
            reached = after.exists &&
                      (restoring_minimized ? !after.minimized : !after.maximized);
        } else if (name == "close") {
            XWindowAttributes attributes{};
            g_x_error = false;
            const bool alive = XGetWindowAttributes(display, target, &attributes) && !g_x_error;
            reached = !alive || (attributes.map_state == IsUnmapped && !after.minimized);
        } else {
            reached = after.active && !after.minimized;
        }
        if (reached || DeadlineExpired(args->deadline_ns) ||
            std::chrono::steady_clock::now() >= until) {
            break;
        }
        usleep(20'000);
    }
    XCloseDisplay(display);
    if (send_error) {
        EmitError("x11_error", "window_dispatch", true);
        return kExitUnknownEffect;
    }
    std::cout << "{\"ok\":true,\"dispatch_started\":true,\"events\":1,\"window\":" << target
              << ",\"window_binding\":\"geometry\""
              << ",\"action\":\"" << name << "\",\"reached\":" << (reached ? "true" : "false")
              << "," << StateJson(after) << "}" << std::endl;
    return 0;
}

// --- selections ------------------------------------------------------------

struct Selection {
    Display *display = nullptr;
    Window window = None;
    Atom clipboard = None, targets = None, utf8 = None, incr = None, property = None,
         text = None, plain_utf8 = None, plain = None, multiple = None, timestamp = None,
         password_hint = None;
};

Selection OpenSelection(Display *display) {
    Selection selection;
    selection.display = display;
    selection.window =
        XCreateSimpleWindow(display, DefaultRootWindow(display), -10, -10, 1, 1, 0, 0, 0);
    XSelectInput(display, selection.window, PropertyChangeMask);
    auto atom = [&](const char *name) { return XInternAtom(display, name, False); };
    selection.clipboard = atom("CLIPBOARD");
    selection.targets = atom("TARGETS");
    selection.utf8 = atom("UTF8_STRING");
    selection.incr = atom("INCR");
    selection.property = atom("AAD_SELECTION");
    selection.text = atom("TEXT");
    selection.plain_utf8 = atom("text/plain;charset=utf-8");
    selection.plain = atom("text/plain");
    selection.multiple = atom("MULTIPLE");
    selection.timestamp = atom("TIMESTAMP");
    // KDE's (and KeePassXC's) marker for content a clipboard manager must not keep.
    selection.password_hint = atom("x-kde-passwordManagerHint");
    return selection;
}

// Wait for one event of `type` on our window, polling the connection.
bool WaitEvent(Display *display, Window window, int type, XEvent *event,
               std::uint64_t deadline_ns, int max_ms) {
    const auto until = std::chrono::steady_clock::now() + std::chrono::milliseconds(max_ms);
    while (!DeadlineExpired(deadline_ns) && std::chrono::steady_clock::now() < until) {
        if (XCheckTypedWindowEvent(display, window, type, event)) {
            return true;
        }
        pollfd fds[1] = {{ConnectionNumber(display), POLLIN, 0}};
        poll(fds, 1, 10);
    }
    return false;
}

struct Converted {
    Atom type = None;
    int format = 8;
    std::string bytes;
    bool truncated = false;
    bool incremental = false;
};

std::optional<Converted> Convert(const Selection &selection, Atom target, std::size_t limit,
                                 std::uint64_t deadline_ns) {
    XDeleteProperty(selection.display, selection.window, selection.property);
    XConvertSelection(selection.display, selection.clipboard, target, selection.property,
                      selection.window, CurrentTime);
    XFlush(selection.display);
    XEvent event{};
    if (!WaitEvent(selection.display, selection.window, SelectionNotify, &event, deadline_ns,
                   2000) ||
        event.xselection.property == None) {
        return std::nullopt;
    }
    Converted converted;
    Atom actual_type = None;
    int actual_format = 0;
    unsigned long count = 0;
    unsigned long bytes_after = 0;
    unsigned char *data = nullptr;
    g_x_error = false;
    const long longs = static_cast<long>(limit / 4 + 1);
    const int status = XGetWindowProperty(selection.display, selection.window, selection.property,
                                          0, longs, True, AnyPropertyType, &actual_type,
                                          &actual_format, &count, &bytes_after, &data);
    XSync(selection.display, False);
    if (g_x_error || status != Success) {
        if (data != nullptr) XFree(data);
        return std::nullopt;
    }
    converted.type = actual_type;
    converted.format = actual_format;
    if (actual_type == selection.incr) {
        converted.incremental = true;
    } else if (data != nullptr) {
        const std::size_t unit = actual_format == 32 ? sizeof(long)
                                 : actual_format == 16 ? sizeof(short)
                                                       : 1;
        converted.bytes.assign(reinterpret_cast<char *>(data), count * unit);
        converted.truncated = bytes_after > 0;
    }
    if (data != nullptr) {
        XFree(data);
    }
    return converted;
}

std::vector<Atom> TargetsOf(const Selection &selection, std::uint64_t deadline_ns) {
    std::vector<Atom> result;
    const auto converted = Convert(selection, selection.targets, 64 * 1024, deadline_ns);
    if (converted.has_value() && converted->format == 32 && !converted->incremental) {
        const auto *atoms = reinterpret_cast<const Atom *>(converted->bytes.data());
        result.assign(atoms, atoms + converted->bytes.size() / sizeof(Atom));
    }
    return result;
}

std::string Latin1ToUtf8(const std::string &latin1) {
    std::string out;
    for (const char item : latin1) {
        const auto code = static_cast<unsigned char>(item);
        if (code < 0x80) {
            out += item;
        } else {
            out += static_cast<char>(0xc0 | (code >> 6));
            out += static_cast<char>(0x80 | (code & 0x3f));
        }
    }
    return out;
}

// `--<name> N --deadline-monotonic-ns D`, both required; N in 1..maximum.
bool ParseLimitAndDeadline(int argc, char **argv, std::string_view name, std::uint64_t maximum,
                           std::uint64_t *value, std::uint64_t *deadline) {
    const auto pairs = ParsePairs(argc, argv, {name, "deadline-monotonic-ns"});
    if (!pairs.has_value() || pairs->size() != 2) {
        return false;
    }
    const auto parsed = ParseUnsigned(Pair(*pairs, name).value_or(""));
    const auto until = ParseUnsigned(Pair(*pairs, "deadline-monotonic-ns").value_or(""));
    if (!parsed.has_value() || !until.has_value() || parsed.value() < 1 ||
        parsed.value() > maximum) {
        return false;
    }
    *value = parsed.value();
    *deadline = until.value();
    return true;
}

// A read-only proof for accessibility toolkits which report GrabFocus=false
// even when their element already owns focus. Never emit or queue input here.
int RunFocusInfo(int argc, char **argv, std::optional<WindowBinding> binding) {
    std::uint64_t pid = 0;
    std::uint64_t deadline = 0;
    if (!ParseLimitAndDeadline(argc, argv, "expected-pid", static_cast<std::uint64_t>(INT_MAX),
                              &pid, &deadline)) {
        EmitError("invalid_arguments", "arguments", false);
        return kExitInvalid;
    }
    if (DeadlineExpired(deadline)) {
        EmitError("deadline_exceeded", "focus_read", false);
        return kExitTimeoutBeforeDispatch;
    }
    int exit_code = 0;
    Display *display = OpenQualifiedDisplay(pid, &exit_code);
    if (display == nullptr) {
        return exit_code;
    }
    const Atom pid_atom = XInternAtom(display, "_NET_WM_PID", True);
    std::optional<WindowGeometryProof> proof;
    if (binding.has_value()) {
        const auto ewmh = LoadEwmh(display);
        if (!binding->proof.empty()) {
            proof = RecheckGeometryProof(ewmh, static_cast<unsigned long>(pid), *binding);
            if (!proof) {
                binding->id = None;
            } else {
                binding->bounds = proof->client_bounds;
                binding->proof.clear();
            }
        } else if (binding->request_proof) {
            proof = FindGeometryProof(ewmh, static_cast<unsigned long>(pid), binding->bounds);
            binding->id = proof ? proof->client : None;
            if (proof) binding->bounds = proof->client_bounds;
        } else {
            binding->id = ResolveWindow(ewmh, static_cast<unsigned long>(pid), binding->bounds, false).client;
        }
    }
    const bool focused = pid_atom != None &&
                         FocusMatchesWindow(display, static_cast<unsigned long>(pid), pid_atom, binding);
    XCloseDisplay(display);
    if (DeadlineExpired(deadline)) {
        EmitError("deadline_exceeded", "focus_read", false);
        return kExitTimeoutBeforeDispatch;
    }
    std::cout << "{\"ok\":true,\"focused\":" << (focused ? "true" : "false")
              << ",\"expected_pid\":" << pid
              << ",\"window_bound\":" << (binding.has_value() ? "true" : "false")
              << ",\"window\":" << (binding.has_value() ? binding->id : None);
    if (proof) std::cout << ",\"geometry_proof\":" << GeometryProofJson(*proof);
    std::cout << "}" << std::endl;
    return 0;
}

int RunClipboardRead(int argc, char **argv) {
    std::uint64_t limit_value = 0;
    std::uint64_t deadline_value = 0;
    if (!ParseLimitAndDeadline(argc, argv, "max-bytes", 1u << 20, &limit_value,
                               &deadline_value)) {
        EmitError("invalid_arguments", "arguments", false);
        return kExitInvalid;
    }
    const std::optional<std::size_t> limit = static_cast<std::size_t>(limit_value);
    const std::optional<std::uint64_t> deadline = deadline_value;
    int exit_code = 0;
    Display *display = OpenQualifiedDisplay(std::nullopt, &exit_code);
    if (display == nullptr) {
        return exit_code;
    }
    const Selection selection = OpenSelection(display);
    auto finish = [&](const std::string &line, int code) {
        XDestroyWindow(display, selection.window);
        XCloseDisplay(display);
        std::cout << line << std::endl;
        return code;
    };
    if (XGetSelectionOwner(display, selection.clipboard) == None) {
        return finish("{\"ok\":true,\"has_text\":false,\"text\":\"\",\"truncated\":false}", 0);
    }
    const auto targets = TargetsOf(selection, deadline.value());
    if (Contains(targets, selection.password_hint)) {
        return finish("{\"ok\":false,\"code\":\"clipboard_protected\",\"phase\":\"read\","
                      "\"dispatch_started\":false}",
                      kExitProtected);
    }
    const bool utf8 = targets.empty() || Contains(targets, selection.utf8);
    const auto converted =
        Convert(selection, utf8 ? selection.utf8 : XA_STRING, limit.value(), deadline.value());
    if (!converted.has_value() || converted->format != 8) {
        if (DeadlineExpired(deadline.value())) {
            return finish("{\"ok\":false,\"code\":\"deadline_exceeded\",\"phase\":\"read\","
                          "\"dispatch_started\":false}",
                          kExitTimeoutBeforeDispatch);
        }
        return finish("{\"ok\":true,\"has_text\":false,\"text\":\"\",\"truncated\":false}", 0);
    }
    if (converted->incremental) {
        return finish("{\"ok\":false,\"code\":\"clipboard_too_large\",\"phase\":\"read\","
                      "\"dispatch_started\":false}",
                      kExitTooLarge);
    }
    const std::string text = utf8 ? converted->bytes : Latin1ToUtf8(converted->bytes);
    return finish(std::string("{\"ok\":true,\"has_text\":true,\"text\":") + JsonString(text) +
                      ",\"truncated\":" + (converted->truncated ? "true" : "false") + "}",
                  0);
}

// A server timestamp for selection ownership (ICCCM forbids CurrentTime).
Time ServerTime(const Selection &selection, std::uint64_t deadline_ns) {
    const Atom stamp = XInternAtom(selection.display, "AAD_TIMESTAMP", False);
    unsigned char zero = 0;
    XChangeProperty(selection.display, selection.window, stamp, XA_STRING, 8, PropModeAppend,
                    &zero, 0);
    XFlush(selection.display);
    XEvent event{};
    if (WaitEvent(selection.display, selection.window, PropertyNotify, &event, deadline_ns, 1000)) {
        return event.xproperty.time;
    }
    return CurrentTime;
}

struct Item {
    Atom target = None;
    Atom type = None;
    int format = 8;
    std::string bytes;
};

void Reply(Display *display, const XSelectionRequestEvent &request, Atom property) {
    XEvent reply{};
    reply.xselection.type = SelectionNotify;
    reply.xselection.display = display;
    reply.xselection.requestor = request.requestor;
    reply.xselection.selection = request.selection;
    reply.xselection.target = request.target;
    reply.xselection.property = property;
    reply.xselection.time = request.time;
    g_x_error = false;
    XSendEvent(display, request.requestor, False, 0, &reply);
    XSync(display, False);
}

// Answer one request from `items`; returns whether a non-TARGETS item was given.
bool Serve(const Selection &selection, const XSelectionRequestEvent &request,
           const std::vector<Item> &items) {
    const Atom property = request.property == None ? request.target : request.property;
    g_x_error = false;
    if (request.target == selection.targets) {
        std::vector<Atom> atoms = {selection.targets};
        for (const auto &item : items) {
            atoms.push_back(item.target);
        }
        XChangeProperty(selection.display, request.requestor, property, XA_ATOM, 32,
                        PropModeReplace, reinterpret_cast<unsigned char *>(atoms.data()),
                        static_cast<int>(atoms.size()));
        Reply(selection.display, request, g_x_error ? None : property);
        return false;
    }
    for (const auto &item : items) {
        if (item.target != request.target) {
            continue;
        }
        const std::size_t unit = item.format == 32 ? sizeof(long)
                                 : item.format == 16 ? sizeof(short)
                                                     : 1;
        XChangeProperty(selection.display, request.requestor, property, item.type, item.format,
                        PropModeReplace,
                        reinterpret_cast<const unsigned char *>(item.bytes.data()),
                        static_cast<int>(item.bytes.size() / unit));
        XSync(selection.display, False);
        const bool ok = !g_x_error;
        Reply(selection.display, request, ok ? property : None);
        return ok;
    }
    Reply(selection.display, request, None);
    return false;
}

// The previous clipboard's contents, as many targets as fit in one request
// each; nullopt (with *problem) when they cannot all be kept.
std::optional<std::vector<Item>> SaveClipboard(const Selection &selection,
                                               std::uint64_t deadline_ns, std::string *problem) {
    std::vector<Item> saved;
    const std::size_t max_request =
        static_cast<std::size_t>(XExtendedMaxRequestSize(selection.display) != 0
                                     ? XExtendedMaxRequestSize(selection.display)
                                     : XMaxRequestSize(selection.display)) *
            4 -
        256;
    std::size_t total = 0;
    for (const Atom target : TargetsOf(selection, deadline_ns)) {
        if (target == selection.targets || target == selection.multiple ||
            target == selection.timestamp || target == None) {
            continue;
        }
        char *raw = XGetAtomName(selection.display, target);
        const std::string name = raw == nullptr ? "" : raw;
        if (raw != nullptr) XFree(raw);
        if (name == "SAVE_TARGETS" || name == "DELETE" || name.rfind("INSERT_", 0) == 0) {
            continue;
        }
        const auto converted = Convert(selection, target, max_request, deadline_ns);
        if (!converted.has_value()) {
            continue;
        }
        if (converted->incremental || converted->truncated) {
            *problem = "clipboard_too_large";
            return std::nullopt;
        }
        total += converted->bytes.size();
        if (total > kMaxSavedClipboardBytes) {
            *problem = "clipboard_too_large";
            return std::nullopt;
        }
        saved.push_back({target, converted->type, converted->format, converted->bytes});
    }
    return saved;
}

// Restore only the offer this action acquired. The worker has its own session
// and startup bound, then serves the saved contents until ownership changes.
std::string_view RestoreClipboard(const std::vector<Item> &saved, const Selection &offer) {
    const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(2);
    const auto deadline_ns = std::chrono::duration_cast<std::chrono::nanoseconds>(
        deadline.time_since_epoch()).count();
    int ready[2];
    if (pipe(ready) != 0) {
        return "lost";
    }
    const pid_t child = fork();
    if (child < 0) {
        close(ready[0]);
        close(ready[1]);
        return "lost";
    }
    if (child == 0) {
        close(ready[0]);
        if (setsid() == -1) _exit(1);
        g_input_cancelled = 0;
        std::signal(SIGTERM, SIG_DFL);
        std::signal(SIGINT, SIG_DFL);
        std::signal(SIGPIPE, SIG_IGN);
        // Also bound Xlib startup if the X server stops answering. Leave time
        // to report the handoff after its separate two-second deadline.
        alarm(3);
        // Never touch the parent's X connection; just let go of its socket.
        close(ConnectionNumber(offer.display));
        const int null = open("/dev/null", O_RDWR);
        if (null < 0) _exit(1);
        dup2(null, 0);
        dup2(null, 1);
        dup2(null, 2);
        if (null > STDERR_FILENO) close(null);
        Display *display = XOpenDisplay(nullptr);
        if (display == nullptr) {
            _exit(1);
        }
        const Selection selection = OpenSelection(display);
        const Time time = ServerTime(selection, deadline_ns);
        const auto problem = AtomicBurst(display, [&]() -> std::string_view {
            if (XGetSelectionOwner(display, selection.clipboard) != offer.window) {
                return "ownership_changed";
            }
            return DeadlineExpired(deadline_ns) || time == CurrentTime ? "deadline_exceeded" : "";
        }, [&] {
            XSetSelectionOwner(display, selection.clipboard, selection.window, time);
            return XGetSelectionOwner(display, selection.clipboard) == selection.window;
        }, [] {});
        const bool owned = problem.empty();
        alarm(0);
        const char signal = owned ? '1' : problem == "ownership_changed" ? '2' : '0';
        // The pipe only reports the handoff. Keep serving if ownership was
        // acquired even when the parent can no longer receive the status.
        ssize_t written;
        do {
            written = write(ready[1], &signal, 1);
        } while (written < 0 && errno == EINTR);
        close(ready[1]);
        const auto until = std::chrono::steady_clock::now() + std::chrono::hours(1);
        while (owned && std::chrono::steady_clock::now() < until) {
            XEvent event{};
            while (XPending(display) > 0) {
                XNextEvent(display, &event);
                if (event.type == SelectionClear) {
                    _exit(0);
                }
                if (event.type == SelectionRequest) {
                    Serve(selection, event.xselectionrequest, saved);
                }
            }
            pollfd fds[1] = {{ConnectionNumber(display), POLLIN, 0}};
            poll(fds, 1, 500);
        }
        _exit(0);
    }
    close(ready[1]);
    std::string_view result = "unknown";
    pollfd fds[1] = {{ready[0], POLLIN, 0}};
    for (auto now = std::chrono::steady_clock::now(); now < deadline;
         now = std::chrono::steady_clock::now()) {
        const auto left = std::chrono::ceil<std::chrono::milliseconds>(deadline - now).count();
        const int polled = poll(fds, 1, static_cast<int>(left));
        if (polled < 0 && errno == EINTR) continue;
        if (polled > 0) {
            char signal = '0';
            const auto length = read(ready[0], &signal, 1);
            if (length < 0 && errno == EINTR) continue;
            result = signal == '1' ? "restored" : signal == '2' ? "ownership_changed" : "lost";
        }
        break;
    }
    close(ready[0]);
    return result;
}

std::optional<std::vector<KeyCode>> ChordCodes(Display *display,
                                               const std::vector<std::string> &keys) {
    std::vector<KeyCode> chord;
    bool seen_main = false;
    for (std::size_t index = 0; index < keys.size(); ++index) {
        const KeySym symbol = KeyNamed(keys[index]);
        const KeyCode code = symbol == NoSymbol ? 0 : XKeysymToKeycode(display, symbol);
        const bool last = index + 1 == keys.size();
        if (code == 0 || IsModifier(symbol) == last || seen_main) {
            return std::nullopt;
        }
        seen_main = last;
        chord.push_back(code);
    }
    return chord;
}

bool PressChord(Display *display, const std::vector<KeyCode> &chord,
                const std::function<bool()> &allowed = [] { return true; }) {
    bool submitted = true;
    std::vector<KeyCode> pressed;
    char held[32]{};
    XQueryKeymap(display, held);
    for (const KeyCode code : chord) {
        if ((held[code / 8] & (1 << (code % 8))) != 0) return false;
    }
    g_x_error = false;
    for (const KeyCode code : chord) {
        if (!allowed()) { submitted = false; break; }
        if (!XTestFakeKeyEvent(display, code, True, 1)) { submitted = false; break; }
        pressed.push_back(code);
        XSync(display, False);
        if (g_x_error) { submitted = false; break; }
    }
    for (auto code = pressed.rbegin(); code != pressed.rend(); ++code) {
        submitted = XTestFakeKeyEvent(display, *code, False, 1) != 0 && submitted;
    }
    XSync(display, False);
    return submitted && !g_x_error;
}

// The resource-id mask the server gave this connection. Every client gets the
// same mask, and all of one client's windows share the bits outside it, so a
// requestor window (Qt and GTK use an unnamed helper window without
// _NET_WM_PID) is tied to the client that owns a window with the expected pid.
// Xlib keeps base and mask in the documented-private display fields; they are
// only trusted when our own window id is consistent with them.
std::optional<XID> ResourceMask(Display *display, Window own_window) {
    const auto *raw = reinterpret_cast<_XPrivDisplay>(display);
    const XID base = raw->private3;
    const XID mask = raw->private4;
    if (mask == 0 || (base & mask) != 0 || (own_window & ~mask) != base) {
        return std::nullopt;
    }
    return mask;
}

// Whether `requestor` belongs to the X client that owns `pid_window`.
bool SameClient(Display *display, Window requestor, Window pid_window,
                std::optional<XID> mask, unsigned long pid, Atom pid_atom) {
    const auto owner = WindowPid(display, requestor, pid_atom);
    if (owner.has_value()) {
        return owner.value() == pid;
    }
    return mask.has_value() && pid_window != None &&
           (requestor & ~mask.value()) == (pid_window & ~mask.value());
}

enum class PasteReply { Metadata, Text, Rejected, Unsupported, WriteFailed };

PasteReply ServePaste(const Selection &selection, const XSelectionRequestEvent &request,
                     const std::vector<Item> &offer, Window pid_window,
                     std::optional<XID> mask, unsigned long pid, Atom pid_atom) {
    const bool target_client = SameClient(selection.display, request.requestor, pid_window,
                                          mask, pid, pid_atom);
    // Klipper's "prevent empty clipboard" restores its previous item when a
    // denied TARGETS conversion looks empty, taking ownership before the target
    // can paste. Give other clients a nonempty, content-free offer: only the KDE
    // private-content marker. Text and its format list remain target-only.
    // The marker also keeps supporting clipboard managers from storing the text.
    const std::vector<Item> metadata = {
        {selection.password_hint, selection.password_hint, 8, "secret"},
    };
    if (request.target == selection.targets || request.target == selection.password_hint) {
        Serve(selection, request, target_client ? offer : metadata);
        return PasteReply::Metadata;
    }
    if (!target_client) {
        Reply(selection.display, request, None);
        return PasteReply::Rejected;
    }
    const bool supported = std::any_of(
        offer.begin(), offer.end(),
        [&](const Item &item) { return item.target == request.target; });
    const bool served = Serve(selection, request, offer);
    if (!supported) {
        return PasteReply::Unsupported;
    }
    return served ? PasteReply::Text : PasteReply::WriteFailed;
}

// The focused window's ancestor that carries the expected pid.
Window FocusedPidWindow(Display *display, unsigned long pid, Atom pid_atom) {
    Window focus = None;
    int revert_to = 0;
    XGetInputFocus(display, &focus, &revert_to);
    Window current = focus;
    for (int depth = 0; depth < 64 && current != None && current != PointerRoot; ++depth) {
        if (OwnPid(display, current, pid_atom) == pid) {
            return current;
        }
        Window root = None;
        Window parent = None;
        Window *children = nullptr;
        unsigned int count = 0;
        g_x_error = false;
        const Status status = XQueryTree(display, current, &root, &parent, &children, &count);
        XSync(display, False);
        if (children != nullptr) {
            XFree(children);
        }
        if (!status || g_x_error || parent == None || current == root) {
            break;
        }
        current = parent;
    }
    return None;
}

int RunPaste(int argc, char **argv, const std::optional<WindowBinding> &binding,
             std::string_view anchor_token) {
    InputCancellation cancellation;
    std::uint64_t pid_value = 0;
    std::uint64_t deadline_value = 0;
    if (!ParseLimitAndDeadline(argc, argv, "expected-pid", static_cast<std::uint64_t>(INT_MAX),
                               &pid_value, &deadline_value)) {
        EmitError("invalid_arguments", "arguments", false);
        return kExitInvalid;
    }
    const std::optional<std::uint64_t> pid = pid_value;
    const std::optional<std::uint64_t> deadline = deadline_value;
    InputProgress progress("paste", 1);
    std::string text;
    if (anchor_token.empty()) {
        text = ReadStdin(kMaxPasteBytes).value_or("");
    } else if (const auto problem = ReadTextFrame(kMaxPasteBytes, *deadline, &text); !problem.empty()) {
        EmitError(problem, "text_preflight", false);
        return problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitUnsupportedText;
    }
    if (text.empty() || !DecodeUtf8(text).has_value()) {
        EmitError("unsupported_text", "text_preflight", false);
        return kExitUnsupportedText;
    }
    int exit_code = 0;
    Display *display = OpenQualifiedDisplay(pid, &exit_code);
    if (display == nullptr) {
        return exit_code;
    }
    int event_base = 0, error_base = 0, major = 0, minor = 0;
    auto refuse = [&](std::string_view code, std::string_view phase, int exit_code) {
        progress.Emit(display);
        XCloseDisplay(display);
        EmitError(code, phase, false, "untouched");
        return exit_code;
    };
    const Atom pid_atom = XInternAtom(display, "_NET_WM_PID", True);
    if (!XTestQueryExtension(display, &event_base, &error_base, &major, &minor) ||
        pid_atom == None) {
        return refuse("xtest_unavailable", "x11_preflight", kExitUnavailable);
    }
    const KeyCode control = XKeysymToKeycode(display, XK_Control_L);
    const KeyCode v = XKeysymToKeycode(display, XK_v);
    if (control == 0 || v == 0) {
        return refuse("unsupported_key", "key_preflight", kExitInvalid);
    }
    if (!FocusMatchesWindow(display, static_cast<unsigned long>(*pid), pid_atom, binding)) {
        return refuse("focus_owner_mismatch", "target_preflight", kExitTargetMismatch);
    }
    const Selection selection = OpenSelection(display);
    auto fail = [&](std::string_view code, std::string_view phase, bool dispatched,
                    int pre_dispatch_exit, std::string_view restored = "untouched") {
        XDestroyWindow(display, selection.window);
        progress.Emit(display);
        XCloseDisplay(display);
        EmitError(code, phase, dispatched, restored);
        return dispatched ? kExitUnknownEffect : pre_dispatch_exit;
    };
    // Keep what the person had before anything changes.
    const Window previous_owner = XGetSelectionOwner(display, selection.clipboard);
    std::vector<Item> saved;
    if (previous_owner != None) {
        std::string problem;
        auto kept = SaveClipboard(selection, deadline.value(), &problem);
        if (!kept.has_value()) {
            return fail(problem, "clipboard_preflight", false, kExitTooLarge);
        }
        saved = std::move(*kept);
    }
    // A cancelled clipboard read can have returned only part of the original
    // offer. Never replace its owner unless the entire preflight completed.
    if (DeadlineExpired(deadline.value())) {
        return fail("deadline_exceeded", "clipboard_preflight", false, kExitTimeoutBeforeDispatch);
    }
    if (previous_owner != None && saved.empty()) {
        return fail("clipboard_unreadable", "clipboard_preflight", false, kExitUnavailable);
    }
    const std::vector<Item> offer = {
        {selection.utf8, selection.utf8, 8, text},
        {selection.plain_utf8, selection.plain_utf8, 8, text},
        {selection.text, selection.utf8, 8, text},
        {selection.password_hint, selection.password_hint, 8, "secret"},
    };
    const auto mask = ResourceMask(display, selection.window);
    const Time time = ServerTime(selection, *deadline);
    // The caller has just focused the element; give the focus change a moment.
    const auto focus_until = std::chrono::steady_clock::now() + std::chrono::seconds(1);
    while (!FocusMatchesWindow(display, static_cast<unsigned long>(pid.value()), pid_atom, binding) &&
           !DeadlineExpired(deadline.value()) &&
           std::chrono::steady_clock::now() < focus_until) {
        usleep(5000);
    }
    if (DeadlineExpired(*deadline)) {
        return fail("deadline_exceeded", "clipboard_preflight", false, kExitTimeoutBeforeDispatch);
    }
    if (!FocusMatchesWindow(display, static_cast<unsigned long>(*pid), pid_atom, binding)) {
        return fail("focus_owner_mismatch", "target_preflight", false, kExitTargetMismatch);
    }
    if (time == CurrentTime) {
        return fail("clipboard_timestamp_unavailable", "clipboard_preflight", false, kExitUnavailable);
    }
    if (const auto problem = ValidateKeyboardAnchor(anchor_token, 0, display, *pid,
                                                    pid_atom, binding, *deadline); !problem.empty()) {
        return fail(problem, "keyboard_preflight", false,
                    problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitTargetMismatch);
    }
    Window pid_window = None;
    bool dispatched = false;
    bool acquired = false;
    bool attempted = false;
    auto restore = [&]() -> std::string_view {
        if (!acquired) return "untouched";
        if (previous_owner != None) return RestoreClipboard(saved, selection);
        // Destroying this offer's window clears the selection if it is still ours.
        return XGetSelectionOwner(display, selection.clipboard) == selection.window
            ? "cleared" : "ownership_changed";
    };
    const auto problem = AtomicBurst(display, [&]() -> std::string_view {
        if (const auto focus = KeyboardFocusProblem(display, *pid, pid_atom, binding, *deadline);
            !focus.empty()) return focus;
        // A copy made during the save or while awaiting ACK belongs to the user.
        if (XGetSelectionOwner(display, selection.clipboard) != previous_owner) {
            return "clipboard_owner_changed";
        }
        pid_window = FocusedPidWindow(display, *pid, pid_atom);
        if (pid_window == None) return "focus_owner_changed";
        if (const auto keys = VerifyStrokeKeys(display, v, control); !keys.empty()) return keys;
        if (DeadlineExpired(*deadline)) return "deadline_exceeded";
        XSetSelectionOwner(display, selection.clipboard, selection.window, time);
        acquired = XGetSelectionOwner(display, selection.clipboard) == selection.window;
        // The ownership confirmation is a round trip. Cancellation can arrive
        // while we wait, even though the server is grabbed and focus is stable.
        if (DeadlineExpired(*deadline)) return "deadline_exceeded";
        return acquired ? "" : "clipboard_busy";
    }, [&] {
        attempted = true;
        return SubmitKeystroke(display, v, control);
    }, [&] { ReleaseKeystroke(display, v, control); });
    if (attempted) {
        MarkDispatchStarted(dispatched);
        progress.RecordKey(v, binding, control);
    }
    if (!problem.empty()) {
        return fail(problem, "keyboard_dispatch", dispatched,
                    problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitTargetMismatch,
                    restore());
    }
    progress.delivered = 1;
    // Serve the text only to the expected process; wait (bounded) for it.
    bool consumed = false;
    bool lost = false;
    unsigned int selection_requests = 0;
    unsigned int accepted_requests = 0;
    unsigned int rejected_requests = 0;
    unsigned int targets_requests = 0;
    unsigned int metadata_requests = 0;
    unsigned int text_requests = 0;
    unsigned int unsupported_requests = 0;
    unsigned int failed_writes = 0;
    const auto until = std::chrono::steady_clock::now() + std::chrono::seconds(2);
    auto last_target_request = std::chrono::steady_clock::now();
    // Chromium/Electron can request more than one format after receiving the
    // first text conversion. Keep servicing the same offer through a bounded
    // quiet interval, rather than restoring during its remaining conversions.
    constexpr auto kPasteQuiet = std::chrono::milliseconds(250);
    while (!lost && !DeadlineExpired(deadline.value()) &&
           std::chrono::steady_clock::now() < until) {
        if (consumed && std::chrono::steady_clock::now() - last_target_request >= kPasteQuiet) {
            break;
        }
        if (!FocusMatchesWindow(display, static_cast<unsigned long>(*pid), pid_atom, binding)) {
            return fail("focus_owner_changed", "paste_delivery", true, kExitUnknownEffect, restore());
        }
        unsigned batch_events = 0;
        while (!lost && XPending(display) > 0 && !DeadlineExpired(deadline.value()) &&
               std::chrono::steady_clock::now() < until && batch_events++ < 32) {
            XEvent event{};
            XNextEvent(display, &event);
            if (event.type == SelectionClear) {
                lost = true;
            } else if (event.type == SelectionRequest) {
                const auto &request = event.xselectionrequest;
                ++selection_requests;
                if (SameClient(display, request.requestor, pid_window, mask,
                               static_cast<unsigned long>(*pid), pid_atom)) {
                    last_target_request = std::chrono::steady_clock::now();
                }
                const PasteReply reply = ServePaste(
                    selection, request, offer, pid_window, mask,
                    static_cast<unsigned long>(pid.value()), pid_atom);
                consumed = consumed || reply == PasteReply::Text;
                rejected_requests += reply == PasteReply::Rejected;
                accepted_requests += reply != PasteReply::Rejected;
                targets_requests += request.target == selection.targets;
                metadata_requests += reply == PasteReply::Metadata;
                text_requests += reply == PasteReply::Text || reply == PasteReply::WriteFailed;
                unsupported_requests += reply == PasteReply::Unsupported;
                failed_writes += reply == PasteReply::WriteFailed;
            }
        }
        pollfd fds[1] = {{ConnectionNumber(display), POLLIN, 0}};
        poll(fds, 1, 10);
    }
    const auto restored = restore();
    XDestroyWindow(display, selection.window);
    progress.Emit(display);
    XCloseDisplay(display);
    std::cout << "{\"ok\":true,\"dispatch_started\":true,\"events\":4,\"consumed\":"
              << (consumed ? "true" : "false") << ",\"restored\":\"" << restored
              << "\",\"paste_diagnostics\":{\"selection_requests\":" << selection_requests
              << ",\"accepted_requests\":" << accepted_requests
              << ",\"rejected_requests\":" << rejected_requests
              << ",\"targets_requests\":" << targets_requests
              << ",\"metadata_requests\":" << metadata_requests
              << ",\"text_requests\":" << text_requests
              << ",\"unsupported_requests\":" << unsupported_requests
              << ",\"failed_writes\":" << failed_writes
              << ",\"selection_lost\":" << (lost ? "true" : "false")
              << ",\"deadline_exceeded\":" << (DeadlineExpired(deadline.value()) ? "true" : "false")
              << ",\"target_window_found\":" << (pid_window != None ? "true" : "false")
              << ",\"resource_mask_available\":" << (mask.has_value() ? "true" : "false")
              << "}}"
              << std::endl;
    return 0;
}

int RunGlobalKey(int argc, char **argv) {
    InputCancellation cancellation;
    const auto pairs = ParsePairs(argc, argv, {"keys", "deadline-monotonic-ns"});
    if (!pairs.has_value() || pairs->size() != 2) {
        EmitError("invalid_arguments", "arguments", false);
        return kExitInvalid;
    }
    const std::string raw_keys = Pair(*pairs, "keys").value_or("");
    const auto parsed_deadline =
        ParseUnsigned(Pair(*pairs, "deadline-monotonic-ns").value_or(""));
    if (!parsed_deadline.has_value() || raw_keys.empty() || raw_keys.size() > 256) {
        EmitError("invalid_arguments", "arguments", false);
        return kExitInvalid;
    }
    const std::optional<std::uint64_t> deadline = parsed_deadline.value();
    const std::string *raw = &raw_keys;
    std::vector<std::string> keys;
    std::size_t start = 0;
    while (start <= raw->size()) {
        const std::size_t end = std::min(raw->find(',', start), raw->size());
        keys.push_back(raw->substr(start, end - start));
        start = end + 1;
    }
    if (keys.empty() || keys.size() > 6) {
        EmitError("invalid_arguments", "arguments", false);
        return kExitInvalid;
    }
    int exit_code = 0;
    Display *display = OpenQualifiedDisplay(std::nullopt, &exit_code);
    if (display == nullptr) {
        return exit_code;
    }
    int event_base = 0, error_base = 0, major = 0, minor = 0;
    if (!XTestQueryExtension(display, &event_base, &error_base, &major, &minor)) {
        XCloseDisplay(display);
        EmitError("xtest_unavailable", "x11_preflight", false);
        return kExitUnavailable;
    }
    const auto chord = ChordCodes(display, keys);
    if (!chord.has_value()) {
        XCloseDisplay(display);
        EmitError("unsupported_key", "key_preflight", false);
        return kExitInvalid;
    }
    if (DeadlineExpired(deadline.value())) {
        XCloseDisplay(display);
        EmitError("deadline_exceeded", "pre_dispatch", false);
        return kExitTimeoutBeforeDispatch;
    }
    std::cout << "{\"event\":\"dispatch_started\"}" << std::endl;
    const bool ok = PressChord(display, chord.value(), [&] { return !DeadlineExpired(*deadline); });
    XCloseDisplay(display);
    if (!ok) {
        EmitError("x11_error", "keyboard_dispatch", true);
        return kExitUnknownEffect;
    }
    std::cout << "{\"ok\":true,\"dispatch_started\":true,\"events\":" << 2 * chord->size() << "}"
              << std::endl;
    return 0;
}

#include "x11_drag_between.hpp"

#include "x11_timed_click.hpp"
#include "x11_timed_scroll.hpp"

#include "x11_timed_typing.hpp"
#include "x11_timed_drag.hpp"

}  // namespace

int main(int argc, char **argv) {
    if (argc < 2) {
        EmitError("invalid_arguments", "arguments", false);
        return kExitInvalid;
    }
    const std::string_view command(argv[1]);
    if (command == "drag-between") return RunDragBetween(argc, argv);
    if (command == "describe") {
        if (argc != 2) {
            EmitError("invalid_arguments", "arguments", false);
            return kExitInvalid;
        }
        // This protocol handshake does not open a display or touch input state.
        std::cout << R"({"helper":"aad-linux-xtest","protocol":1,"features":["focus-info","type-text","pointer-click","pointer-gesture","drag","key-chord","window-info","window-action","paste","clipboard-read","global-key","record-input","pointer-modifiers","x11-desktop-independent","bounded-hold","window-focus","cooperative-cancel","anchored-drag-path","type-text-keys","anchored-drag-between","anchored-type-text","atomic-key-dispatch","text-event-barrier","text-confirmation-ack-v1","window-geometry-proof-v1","anchored-straight-drag","timed-click-v1","timed-scroll-v1","timed-typing-v1","timed-typing-correction-v1","timed-drag-v1"]})"
                  << std::endl;
        return 0;
    }
    std::optional<WindowBinding> binding;
    std::optional<WindowBinding> destination_binding;
    std::vector<char *> filtered;
    std::vector<char *> filtered_destination;
    std::string_view anchor_token;
    const bool timed_click = command == "timed-click" || command == "timed-click-origin";
    const bool timed_drag = command == "timed-drag";
    const bool timed_scroll = command == "timed-scroll";
    const bool timed_typing = command == "timed-type";
    if ((command != "window-info" && command != "window-action" &&
         !ExtractWindowBinding(&argc, &argv, &filtered, &binding, "--", &anchor_token)) ||
        (!anchor_token.empty() &&
         (!binding || (command != "type-text" && command != "key-chord" && command != "paste" && !timed_click && !timed_drag && !timed_scroll && !timed_typing))) ||
        (binding.has_value() && command != "focus-info" && (binding->id == None || binding->request_proof))) {
        EmitError("invalid_window_binding", "arguments", false);
        return kExitInvalid;
    }
    if (binding.has_value() && command != "focus-info" && command != "type-text" &&
        command != "key-chord" && command != "paste" && command != "pointer-gesture" && command != "drag" && !timed_click && !timed_drag && !timed_scroll && !timed_typing) {
        EmitError("invalid_window_binding", "arguments", false);
        return kExitInvalid;
    }
    if (command == "drag" &&
        !ExtractWindowBinding(&argc, &argv, &filtered_destination, &destination_binding, "--destination-")) {
        EmitError("invalid_window_binding", "arguments", false);
        return kExitInvalid;
    }
    if (command == "record-input") {
        return RunRecordInput(argc, argv);
    }
    if (command == "window-info" || command == "window-action") {
        return RunWindow(command, argc, argv);
    }
    if (command == "clipboard-read") {
        return RunClipboardRead(argc, argv);
    }
    if (command == "focus-info") {
        return RunFocusInfo(argc, argv, binding);
    }
    if (command == "paste") {
        return RunPaste(argc, argv, binding, anchor_token);
    }
    if (command == "global-key") {
        return RunGlobalKey(argc, argv);
    }
    InputCancellation cancellation;
    if (timed_click) return TimedClickCommand(command, argc, argv, binding, anchor_token);
    if (timed_drag) return TimedDragCommand(argc, argv, binding, anchor_token);
    if (timed_scroll) return TimedScrollCommand(argc, argv, binding, anchor_token);
    if (timed_typing) return TimedTypingCommand(argc, argv, binding, anchor_token);
    std::optional<std::uint64_t> expected_pid;
    std::optional<std::uint64_t> deadline_ns;
    std::optional<int> click_x;
    std::optional<int> click_y;
    std::optional<GestureRequest> gesture;
    bool physical_keys = false;
    bool require_event_barrier = false;
    bool confirmation_in_ack = false;
    if (command == "pointer-gesture" || command == "drag" || command == "key-chord") {
        gesture = ParseGesture(command, argc, argv, &expected_pid, &deadline_ns);
        if (!gesture.has_value()) {
            EmitError("invalid_arguments", "arguments", false);
            return kExitInvalid;
        }
        const bool needs_destination_proof = command == "drag" && gesture->path.empty() &&
            binding && !binding->proof.empty();
        if (needs_destination_proof != destination_binding.has_value() ||
            (destination_binding && destination_binding->proof.empty())) {
            EmitError("invalid_window_binding", "arguments", false);
            return kExitInvalid;
        }
    } else if (command == "type-text") {
        const auto pairs = ParsePairs(argc, argv, {"expected-pid", "deadline-monotonic-ns", "mode",
                                                   "text-event-barrier", "text-confirmation-ack"});
        const auto mode = pairs ? Pair(*pairs, "mode") : std::nullopt;
        const auto barrier = pairs ? Pair(*pairs, "text-event-barrier") : std::nullopt;
        if (!pairs || (mode && *mode != "keys") || (barrier && (*barrier != "required" || anchor_token.empty()))) {
            EmitError("invalid_arguments", "arguments", false);
            return kExitInvalid;
        }
        if (const auto confirmation = Pair(*pairs, "text-confirmation-ack")) {
            if (!barrier || *confirmation != "required") {
                EmitError("invalid_arguments", "arguments", false);
                return kExitInvalid;
            }
            confirmation_in_ack = true;
        }
        expected_pid = ParseUnsigned(Pair(*pairs, "expected-pid").value_or(""));
        deadline_ns = ParseUnsigned(Pair(*pairs, "deadline-monotonic-ns").value_or(""));
        physical_keys = mode.has_value();
        require_event_barrier = barrier.has_value();
    } else if (command == "pointer-click") {
        if (argc != 10 || std::string_view(argv[2]) != "--expected-pid" ||
            std::string_view(argv[4]) != "--x" || std::string_view(argv[6]) != "--y" ||
            std::string_view(argv[8]) != "--deadline-monotonic-ns") {
            EmitError("invalid_arguments", "arguments", false);
            return kExitInvalid;
        }
        expected_pid = ParseUnsigned(argv[3]);
        deadline_ns = ParseUnsigned(argv[9]);
        int parsed_x = 0;
        int parsed_y = 0;
        if (!ParseInt(argv[5], &parsed_x) || !ParseInt(argv[7], &parsed_y)) {
            EmitError("invalid_arguments", "arguments", false);
            return kExitInvalid;
        }
        click_x = parsed_x;
        click_y = parsed_y;
    } else {
        EmitError("invalid_arguments", "arguments", false);
        return kExitInvalid;
    }
    if (!expected_pid.has_value() || expected_pid.value() == 0 ||
        expected_pid.value() > static_cast<std::uint64_t>(INT_MAX) ||
        !deadline_ns.has_value()) {
        EmitError("invalid_arguments", "arguments", false);
        return kExitInvalid;
    }
    if (!SessionIsQualified()) {
        EmitError("unsupported_session", "session_preflight", false);
        return kExitUnavailable;
    }
    if (!PidBelongsToCurrentUser(static_cast<unsigned long>(expected_pid.value()))) {
        EmitError("untrusted_process", "target_preflight", false);
        return kExitTargetMismatch;
    }

    std::optional<std::vector<std::uint32_t>> codepoints;
    if (command == "type-text") {
        std::string input;
        if (anchor_token.empty()) {
            auto legacy = ReadStdin(kMaxInputBytes);
            if (!legacy) {
                EmitError("input_too_large", "text_preflight", false);
                return kExitInvalid;
            }
            input = std::move(*legacy);
        } else if (const auto problem = ReadTextFrame(kMaxInputBytes, *deadline_ns, &input);
                   !problem.empty()) {
            EmitError(problem, "text_preflight", false);
            return problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitUnsupportedText;
        }
        codepoints = DecodeUtf8(input);
        if (!codepoints.has_value() || codepoints->empty()) {
            EmitError("unsupported_text", "text_preflight", false);
            return kExitUnsupportedText;
        }
    }
    std::optional<InputProgress> progress;
    if (codepoints) {
        progress.emplace(physical_keys && anchor_token.empty() ? "key" : "codepoint", codepoints->size());
    } else if (command == "key-chord") {
        progress.emplace("chord", 1);
    } else if (command == "drag") {
        progress.emplace("button", 1);
    } else if (gesture) {
        const unsigned count = gesture->mode == "click" ? gesture->count :
                               gesture->mode == "wheel" ? gesture->notches : 0;
        progress.emplace("button", count);
    }
    auto refuse = [&](std::string_view code, std::string_view phase, int exit_code, Display *display = nullptr) {
        if (progress) progress->Emit();
        if (display) XCloseDisplay(display);
        EmitError(code, phase, false);
        return exit_code;
    };
    if (DeadlineExpired(deadline_ns.value())) {
        return refuse("deadline_exceeded", "pre_dispatch", kExitTimeoutBeforeDispatch);
    }

    XSetErrorHandler(HandleXError);
    Display *display = XOpenDisplay(nullptr);
    if (display == nullptr) {
        return refuse("display_unavailable", "x11_preflight", kExitUnavailable);
    }
    int event_base = 0;
    int error_base = 0;
    int major = 0;
    int minor = 0;
    if (!XTestQueryExtension(display, &event_base, &error_base, &major, &minor)) {
        return refuse("xtest_unavailable", "x11_preflight", kExitUnavailable, display);
    }
    const Atom pid_atom = XInternAtom(display, "_NET_WM_PID", True);
    if (pid_atom == None) {
        return refuse("pid_property_unavailable", "target_preflight", kExitTargetMismatch, display);
    }
    while ((command == "type-text" || command == "key-chord" || (gesture.has_value() && !gesture->modifiers.empty())) &&
           !FocusMatchesWindow(display, expected_pid.value(), pid_atom, binding)) {
        if (!anchor_token.empty() || DeadlineExpired(deadline_ns.value())) {
            return refuse("focus_owner_mismatch", "target_preflight", kExitTargetMismatch, display);
        }
        usleep(5000);
    }
    if (gesture.has_value()) {
        return RunGesture(display, command, gesture.value(), expected_pid.value(),
                          deadline_ns.value(), pid_atom, binding, destination_binding, *progress, anchor_token);
    }
    if (command == "pointer-click") {
        if (!click_x.has_value() || !click_y.has_value() ||
            !WindowAtPointBelongsToPid(display, click_x.value(), click_y.value(),
                                       expected_pid.value(), pid_atom)) {
            XCloseDisplay(display);
            EmitError("target_point_mismatch", "target_preflight", false);
            return kExitTargetMismatch;
        }
        bool dispatch_started = false;
        unsigned long event_count = 0;
        auto finish_failure = [&](std::string_view code, std::string_view phase,
                                  int pre_dispatch_exit) {
            XSync(display, False);
            XCloseDisplay(display);
            EmitError(code, phase, dispatch_started);
            return dispatch_started ? kExitUnknownEffect : pre_dispatch_exit;
        };
        if (DeadlineExpired(deadline_ns.value())) {
            return finish_failure("deadline_exceeded", "pre_dispatch",
                                  kExitTimeoutBeforeDispatch);
        }
        if (!WindowAtPointBelongsToPid(display, click_x.value(), click_y.value(),
                                      expected_pid.value(), pid_atom)) {
            return finish_failure("target_point_mismatch", "target_preflight",
                                  kExitTargetMismatch);
        }
        std::cout << "{\"event\":\"dispatch_started\"}" << std::endl;
        dispatch_started = true;
        g_x_error = false;
        bool submitted = XTestFakeMotionEvent(display, -1, click_x.value(), click_y.value(), 1) != 0;
        submitted = XTestFakeButtonEvent(display, 1, True, 1) != 0 && submitted;
        submitted = XTestFakeButtonEvent(display, 1, False, 1) != 0 && submitted;
        event_count += 3;
        XSync(display, False);
        if (!submitted || g_x_error) {
            return finish_failure("x11_error", "pointer_dispatch", kExitUnknownEffect);
        }
        const bool final_error = g_x_error;
        XCloseDisplay(display);
        if (final_error) {
            EmitError("x11_error", "post_dispatch", dispatch_started);
            return dispatch_started ? kExitUnknownEffect : kExitUnavailable;
        }
        std::cout << "{\"ok\":true,\"dispatch_started\":"
                  << (dispatch_started ? "true" : "false")
                  << ",\"events\":" << event_count << "}" << std::endl;
        return 0;
    }

    std::optional<KeyboardEventBarrier> event_barrier;
    if (require_event_barrier) {
        event_barrier = KeyboardEventBarrier::Open(display, binding->id);
        if (!event_barrier) {
            return refuse("text_event_barrier_unavailable", "text_preflight", kExitUnavailable, display);
        }
    }
    if (physical_keys) {
        return RunPhysicalText(display, codepoints.value(), expected_pid.value(),
                               deadline_ns.value(), pid_atom, binding, *progress, anchor_token, event_barrier,
                               confirmation_in_ack);
    }

    XkbStateRec initial{};
    PhysicalMap initial_map(display);
    if (!initial_map.value || XkbGetState(display, XkbUseCoreKbd, &initial) != Success) {
        return refuse("keyboard_map_unavailable", "text_preflight", kExitUnavailable, display);
    }
    if (initial.base_mods != 0 || initial.latched_mods != 0) {
        return refuse("input_already_held", "text_preflight", kExitTargetMismatch, display);
    }
    const KeyCode shift = ShiftKey(initial_map.value, initial);
    auto plan = BuildKeyPlan(display, codepoints.value(), initial_map.value, initial, shift);
    if (!plan.has_value()) {
        return refuse("unsupported_keyboard_mapping", "text_preflight", kExitUnsupportedText, display);
    }

    bool dispatch_started = false;
    unsigned long event_count = 0;
    LentKeys lent(display, plan->lent);
    auto finish_failure = [&](std::string_view code, std::string_view phase,
                              int pre_dispatch_exit) {
        lent.Restore(&progress->keyboard_mapping);
        progress->Emit(display);
        XCloseDisplay(display);
        EmitError(code, phase, dispatch_started);
        return dispatch_started ? kExitUnknownEffect : pre_dispatch_exit;
    };
    if (!lent.Install()) {
        return finish_failure("keyboard_map_failed", "text_preflight", kExitUnsupportedText);
    }
    if (!plan->Settle(display, initial, shift)) {
        return finish_failure("unsupported_keyboard_mapping", "text_preflight", kExitUnsupportedText);
    }
    if (DeadlineExpired(deadline_ns.value())) {
        return finish_failure("deadline_exceeded", "pre_dispatch", kExitTimeoutBeforeDispatch);
    }

    auto intermediate_confirmation = kTextEventWait;
    for (std::size_t index = 0; index < plan->strokes.size(); ++index) {
        if (const auto problem = ValidateKeyboardAnchor(anchor_token, index, display, *expected_pid,
                                                        pid_atom, binding, *deadline_ns,
                                                        confirmation_in_ack ? &intermediate_confirmation : nullptr);
            !problem.empty()) {
            return finish_failure(problem, "keyboard_dispatch",
                                  problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitTargetMismatch);
        }
        const auto &stroke = plan->strokes[index];
        const KeyCode stroke_shift = stroke.shift ? shift : 0;
        bool attempted = false;
        const auto problem = AtomicBurst(display, [&]() -> std::string_view {
            if (const auto focus = KeyboardFocusProblem(display, expected_pid.value(), pid_atom,
                                                        binding, deadline_ns.value()); !focus.empty()) {
                return focus;
            }
            if (const auto keys = PlannedKeyProblem(display, initial, stroke, shift); !keys.empty()) return keys;
            return DeadlineExpired(deadline_ns.value()) ? "deadline_exceeded" : "";
        }, [&] {
            attempted = true;
            return SubmitKeystroke(display, stroke.code, stroke_shift);
        }, [&] { ReleaseKeystroke(display, stroke.code, stroke_shift); });
        if (attempted) {
            MarkDispatchStarted(dispatch_started);
            progress->RecordKey(stroke.code, binding, stroke_shift);
        }
        if (!problem.empty()) {
            return finish_failure(problem, "keyboard_dispatch",
                                  problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitTargetMismatch);
        }
        event_count += stroke_shift ? 4 : 2;
        ++progress->delivered;
        // A native final stroke can close the target. A temporary keycode
        // must stay mapped until the client has processed it.
        const bool intermediate = index + 1 < plan->strokes.size();
        const bool wait_for_client = intermediate || lent.Has(stroke.code);
        if (const auto wait = FinishTextStroke(event_barrier, wait_for_client, display,
                                              *expected_pid, pid_atom, binding, *deadline_ns,
                                              intermediate ? intermediate_confirmation : kTextEventWait); !wait.empty()) {
            return finish_failure(wait, "keyboard_dispatch", kExitTargetMismatch);
        }
    }
    const bool final_error = !lent.Restore(&progress->keyboard_mapping);
    progress->Emit(display);
    XCloseDisplay(display);
    if (final_error) {
        EmitError("x11_error", "post_dispatch", dispatch_started);
        return dispatch_started ? kExitUnknownEffect : kExitUnavailable;
    }
    std::cout << "{\"ok\":true,\"dispatch_started\":"
              << (dispatch_started ? "true" : "false")
              << ",\"events\":" << event_count
              << ",\"codepoints\":" << codepoints->size() << "}"
              << std::endl;
    return 0;
}
