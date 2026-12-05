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

struct Case {
    std::string name;
    std::string body;
    long long budget_ms;
    int delay_index;
    int delay_ms;
    int expect_exit;
    bool expect_dispatch;
    bool expect_motion;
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
        const std::vector<Case> cases = {
            {"premove_budget", premove, 1600, 0, 700, kExitTimeoutBeforeDispatch, false, false},
            {"prepress_budget", prepress, 1100, 1, 500, kExitUnknownEffect, true, true},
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
            bool stalled = false;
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
                    if (!stalled && static_cast<int>(index) == mode.delay_index) {
                        stalled = true;
                        usleep(static_cast<useconds_t>(mode.delay_ms) * 1000);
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
            RequireTimed(WIFEXITED(status), "helper did not exit cooperatively");
            RequireTimed(WEXITSTATUS(status) == mode.expect_exit,
                         "helper exit code did not match the budget failure");
            RequireTimed(downs == 0 && ups == 0, "budget failure pressed the button");
            RequireTimed((motions != 0) == mode.expect_motion,
                         "budget failure sent the wrong amount of motion");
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
                         "button remains held after the budget failure");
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
