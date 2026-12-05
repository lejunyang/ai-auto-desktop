// Private X server only. Independently observe real XTest events and held
// state; the test itself plays the AX-validation peer of the private protocol.
#define main aad_xtest_helper_main
#include "../../plugins/linux_atspi/x11_xtest_helper.cpp"
#undef main
#include <stdexcept>

namespace {

void RequireTimed(bool value, const char *message) {
    if (!value) throw std::runtime_error(message);
}

void WriteAll(int fd, const std::string &data) {
    std::size_t written = 0;
    while (written < data.size()) {
        const auto count = write(fd, data.data() + written, data.size() - written);
        if (count < 0 && errno == EINTR) continue;
        RequireTimed(count > 0, "frame write failed");
        written += static_cast<std::size_t>(count);
    }
}

struct TimedMove {
    unsigned at;
    int x;
    int y;
    int overshoot;
};

std::string TimedDragBody(int start_x, int start_y, int source_x, int source_y, int dest_x,
                          int dest_y, unsigned settle, unsigned hold, unsigned release_settle,
                          const std::vector<TimedMove> &approach,
                          const std::vector<std::array<int, 3>> &carry) {
    std::ostringstream out;
    out << start_x << ' ' << start_y << ' ' << source_x << ' ' << source_y << ' ' << dest_x
        << ' ' << dest_y << ' ' << settle << ' ' << hold << ' ' << release_settle << ' '
        << approach.size() << ' ' << carry.size() << '\n';
    for (const auto &move : approach)
        out << move.at << ' ' << move.x << ' ' << move.y << ' ' << move.overshoot << '\n';
    for (const auto &move : carry)
        out << move[0] << ' ' << move[1] << ' ' << move[2] << '\n';
    return out.str();
}

enum class Action { Idle, Stall, Cancel, Geometry, Overlay };

struct Case {
    std::string name;
    std::string body;
    long long budget_ms;
    // Handshake index to act on before acknowledging; -1 means the helper must
    // reject the plan without ever opening a display or asking for a segment.
    int action_index;
    Action action;
    int delay_ms;
    int expect_exit;
    bool expect_dispatch;
    unsigned expect_downs;
    unsigned expect_ups;
    unsigned expect_motions;
    unsigned expect_validations;
};

} // namespace

int main() {
    try {
        setenv("XDG_SESSION_TYPE", "x11", 1);
        Display *display = XOpenDisplay(nullptr);
        RequireTimed(display != nullptr, "private display unavailable");
        XSetErrorHandler(HandleXError);
        const unsigned long pid = getpid();
        const Atom pid_atom = XInternAtom(display, "_NET_WM_PID", False);
        const Window target =
            XCreateSimpleWindow(display, DefaultRootWindow(display), 20, 20, 300, 250, 0, 0, 0);
        XChangeProperty(display, target, pid_atom, XA_CARDINAL, 32, PropModeReplace,
                        reinterpret_cast<const unsigned char *>(&pid), 1);
        XSelectInput(display, target, ButtonPressMask | ButtonReleaseMask | PointerMotionMask |
                                          KeyPressMask | KeyReleaseMask);
        XMapWindow(display, target);
        XSetInputFocus(display, target, RevertToParent, CurrentTime);
        XSync(display, False);
        const auto proof = FindGeometryProof(LoadEwmh(display), pid, Geometry{20, 20, 300, 250});
        RequireTimed(proof.has_value(), "geometry proof unavailable");
        const std::string proof_json = GeometryProofJson(*proof);
        const std::string nonce = "0123456789abcdef0123456789abcdef";

        // A legal plan exercised end to end.
        const auto success = TimedDragBody(
            60, 60, 60, 60, 260, 210, 40, 60, 40,
            {{200, 100, 60, 0}, {600, 60, 60, 0}}, {{100, 160, 140}, {300, 260, 210}});
        // A legal plan whose first handshake returns only after the initial
        // plan budget is gone but before the deadline: the helper must send
        // nothing.
        const auto premove = TimedDragBody(
            60, 60, 60, 60, 260, 210, 40, 60, 40,
            {{200, 100, 60, 0}, {600, 60, 60, 0}}, {{100, 160, 140}, {300, 260, 210}});
        // A legal plan that reaches the press check, where a stalled PrePress
        // handshake leaves too little time for hold+carry+release: the helper
        // must not press the button.
        const auto prepress = TimedDragBody(
            60, 60, 60, 60, 260, 210, 20, 100, 20,
            {{100, 80, 60, 0}, {200, 60, 60, 0}}, {{200, 160, 140}, {400, 260, 210}});

        // Malformed plans the parser must reject before any display work.
        const std::string oversize = "60 60 60 60 260 210 40 60 40 166 0\n";
        const std::string settle_range = "60 60 60 60 60 60 5 60 40 0 0\n";
        const std::string hold_range = "60 60 60 60 60 60 40 0 40 0 0\n";
        const std::string endpoint_mismatch =
            "60 60 60 60 260 210 40 60 40 1 0\n200 100 100 0\n";
        const std::string trailing = "60 60 60 60 60 60 40 60 40 0 0\n1\n";

        const std::vector<Case> cases = {
            // Parse rejects: exit kExitInvalid, no display, no handshake.
            {"oversize", oversize, 3000, -1, Action::Idle, 0, kExitInvalid, false, 0, 0, 0, 0},
            {"settle_range", settle_range, 3000, -1, Action::Idle, 0, kExitInvalid, false, 0, 0, 0,
             0},
            {"hold_range", hold_range, 3000, -1, Action::Idle, 0, kExitInvalid, false, 0, 0, 0, 0},
            {"endpoint_mismatch", endpoint_mismatch, 3000, -1, Action::Idle, 0, kExitInvalid, false,
             0, 0, 0, 0},
            {"trailing", trailing, 3000, -1, Action::Idle, 0, kExitInvalid, false, 0, 0, 0, 0},
            // Budget and cancellation failures before any pointer event.
            {"deadline", premove, 1600, 0, Action::Stall, 700, kExitTimeoutBeforeDispatch, false, 0,
             0, 0, 1},
            {"cancel", premove, 3000, 0, Action::Cancel, 0, kExitTimeoutBeforeDispatch, false, 0, 0,
             0, 1},
            // A stalled PrePress handshake must not press the button.
            {"prepress_budget", prepress, 1100, 1, Action::Stall, 500, kExitUnknownEffect, true, 0,
             0, 2, 2},
            // The window moving after PrePress fails the bound proof before the
            // press; the approach motion is already out, so the effect is
            // unknown but no button is touched.
            {"geometry", success, 3000, 1, Action::Geometry, 0, kExitUnknownEffect, true, 0, 0, 2,
             2},
            // A real overlay on the destination after the press must stop the
            // release, release in place exactly once, and send no extra motion.
            {"overlay", success, 3000, 2, Action::Overlay, 0, kExitUnknownEffect, true, 1, 1, 4, 3},
            {"success", success, 3000, -1, Action::Idle, 0, 0, true, 1, 1, 4, 3},
        };

        for (const auto &mode : cases) {
            XMoveWindow(display, target, 20, 20);
            XRaiseWindow(display, target);
            XSetInputFocus(display, target, RevertToParent, CurrentTime);
            XTestFakeMotionEvent(display, -1, 60, 60, 0);
            XSync(display, False);
            while (XPending(display)) {
                XEvent event{};
                XNextEvent(display, &event);
            }
            const auto until_ns =
                std::chrono::duration_cast<std::chrono::nanoseconds>(
                    std::chrono::steady_clock::now().time_since_epoch())
                    .count() +
                mode.budget_ms * 1000000LL;
            std::vector<std::string> args = {
                "helper", "timed-drag", "--expected-pid", std::to_string(pid),
                "--window-id", std::to_string(target), "--window-x", "20", "--window-y", "20",
                "--window-width", "300", "--window-height", "250", "--window-proof", proof_json,
                "--anchor-token", nonce, "--deadline-monotonic-ns", std::to_string(until_ns)};
            int input[2], output[2];
            RequireTimed(pipe(input) == 0 && pipe(output) == 0, "pipe failed");
            const pid_t worker = fork();
            RequireTimed(worker >= 0, "fork failed");
            if (worker == 0) {
                close(ConnectionNumber(display));
                close(input[1]);
                dup2(input[0], STDIN_FILENO);
                close(input[0]);
                close(output[0]);
                dup2(output[1], STDOUT_FILENO);
                close(output[1]);
                std::vector<char *> raw;
                for (auto &arg : args) raw.push_back(arg.data());
                _exit(aad_xtest_helper_main(static_cast<int>(raw.size()), raw.data()));
            }
            close(input[0]);
            close(output[1]);
            const std::string frame =
                "text " + std::to_string(mode.body.size()) + "\n" + mode.body;
            WriteAll(input[1], frame);
            fcntl(output[0], F_SETFL, fcntl(output[0], F_GETFL) | O_NONBLOCK);
            std::string transcript;
            std::size_t cursor = 0;
            int status = 0;
            unsigned downs = 0, ups = 0, motions = 0, validations = 0;
            bool acted = false;
            Window overlay = None;
            const auto started = std::chrono::steady_clock::now();
            auto events = [&] {
                XSync(display, False);
                while (XPending(display)) {
                    XEvent event{};
                    XNextEvent(display, &event);
                    if (event.type == ButtonPress) ++downs;
                    if (event.type == ButtonRelease) ++ups;
                    if (event.type == MotionNotify) ++motions;
                }
            };
            for (;;) {
                events();
                char bytes[2048];
                ssize_t count;
                while ((count = read(output[0], bytes, sizeof(bytes))) > 0)
                    transcript.append(bytes, static_cast<std::size_t>(count));
                for (;;) {
                    const auto end = transcript.find('\n', cursor);
                    if (end == std::string::npos) break;
                    const auto line = transcript.substr(cursor, end - cursor);
                    cursor = end + 1;
                    if (line.find("validate_segment") == std::string::npos) continue;
                    const auto index = std::stoul(line.substr(line.find("\"index\":") + 8));
                    RequireTimed(index == validations++, "helper requested wrong sequence");
                    if (!acted && static_cast<int>(index) == mode.action_index) {
                        acted = true;
                        switch (mode.action) {
                            case Action::Stall:
                                usleep(static_cast<useconds_t>(mode.delay_ms) * 1000);
                                break;
                            case Action::Cancel:
                                RequireTimed(kill(worker, SIGTERM) == 0, "cancel failed");
                                break;
                            case Action::Geometry:
                                XMoveWindow(display, target, 30, 20);
                                XSync(display, False);
                                break;
                            case Action::Overlay:
                                overlay = XCreateSimpleWindow(
                                    display, DefaultRootWindow(display), 250, 200, 30, 30, 0, 0,
                                    0);
                                XChangeProperty(
                                    display, overlay, pid_atom, XA_CARDINAL, 32, PropModeReplace,
                                    reinterpret_cast<const unsigned char *>(&pid), 1);
                                XMapRaised(display, overlay);
                                XSync(display, False);
                                break;
                            case Action::Idle:
                                break;
                        }
                    }
                    const std::string ack =
                        "ack " + nonce + " " + std::to_string(index) + "\n";
                    WriteAll(input[1], ack);
                }
                if (waitpid(worker, &status, WNOHANG) == worker) break;
                if (std::chrono::steady_clock::now() - started > std::chrono::seconds(5)) {
                    kill(worker, SIGKILL);
                    waitpid(worker, &status, 0);
                    throw std::runtime_error("helper did not finish within the test budget");
                }
                usleep(1000);
            }
            events();
            char bytes[2048];
            ssize_t count;
            while ((count = read(output[0], bytes, sizeof(bytes))) > 0)
                transcript.append(bytes, static_cast<std::size_t>(count));
            close(output[0]);
            if (input[1] >= 0) close(input[1]);
            if (overlay != None) XDestroyWindow(display, overlay);
            RequireTimed(WIFEXITED(status), "helper did not exit cooperatively");
            RequireTimed(WEXITSTATUS(status) == mode.expect_exit,
                         "helper exit code did not match the failure point");
            RequireTimed(downs == mode.expect_downs && ups == mode.expect_ups,
                         "helper button events did not match the failure point");
            // The motion count is exact, so a failed held transaction releases
            // in place: any release-time motion would push the count past the
            // planned approach+carry points.
            RequireTimed(motions == mode.expect_motions,
                         "helper sent the wrong number of pointer motions");
            RequireTimed(validations == mode.expect_validations,
                         "helper requested the wrong number of revalidations");
            RequireTimed(transcript.find(mode.expect_dispatch ? "\"dispatch_started\":true"
                                                             : "\"dispatch_started\":false") !=
                             std::string::npos,
                         "dispatch_started did not match the failure point");
            Window root = None, child = None;
            int rx = 0, ry = 0, wx = 0, wy = 0;
            unsigned mask = 0;
            RequireTimed(XQueryPointer(display, DefaultRootWindow(display), &root, &child, &rx,
                                       &ry, &wx, &wy, &mask) &&
                             !(mask & Button1Mask),
                         "button remains held after the transaction");
            std::cout << "PASS " << mode.name << " exit=" << WEXITSTATUS(status)
                      << " downs=" << downs << " ups=" << ups << " motions=" << motions
                      << " validations=" << validations << '\n';
        }
        XCloseDisplay(display);
        return 0;
    } catch (const std::exception &error) {
        std::cerr << "FAIL: " << error.what() << '\n';
        return 1;
    }
}
