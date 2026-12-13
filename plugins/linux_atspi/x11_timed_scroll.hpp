// Included after x11_timed_click.hpp to share its actual pointer query.
// Matches VERIFICATION_GROUP_NOTCHES in crates/aad-linux/src/atspi/timed_scroll.rs:
// the provider fully proves the target before detents 1, 4, 7...
constexpr unsigned kVerificationGroupNotches = 3;

struct TimedScrollPlan {
    int x = 0, y = 0;
    unsigned button = 0, notches = 0;
    std::vector<unsigned> intervals;

    unsigned DurationMs() const {
        unsigned total = 0;
        for (unsigned ms : intervals) total += ms;
        return total;
    }

    static std::optional<TimedScrollPlan> Parse(const std::string &body) {
        std::istringstream input(body);
        TimedScrollPlan plan;
        if (!(input >> plan.x >> plan.y >> plan.button >> plan.notches) ||
            plan.button < 4 || plan.button > 7 || plan.notches < 1 || plan.notches > 30)
            return std::nullopt;
        for (unsigned i = 1; i < plan.notches; ++i) {
            unsigned ms = 0;
            if (!(input >> ms) || ms < 13 || ms > 90) return std::nullopt;
            plan.intervals.push_back(ms);
        }
        std::string extra;
        if (input >> extra) return std::nullopt;
        return plan;
    }
};

int RunTimedScroll(Display *display, unsigned long pid, Atom pid_atom,
                   const WindowBinding &binding, std::uint64_t deadline,
                   std::string_view token, const TimedScrollPlan &plan) {
    using Clock = std::chrono::steady_clock;
    using Ms = std::chrono::milliseconds;
    constexpr unsigned idle_mask = Button1Mask | Button2Mask | Button3Mask | Button4Mask | Button5Mask |
        ShiftMask | ControlMask | Mod1Mask | Mod3Mask | Mod4Mask | Mod5Mask;
    InputProgress progress("wheel_detent", plan.notches);
    TimedScrollProgress scroll;
    progress.proven_window = binding.id;
    bool dispatched = false;
    bool owned = false;
    auto pointer = TimedPointerState(display);
    int x = pointer ? pointer->x : -1, y = pointer ? pointer->y : -1;
    const auto start = Clock::now();
    const auto event_barrier = KeyboardEventBarrier::Open(display, binding.id);
    auto live = [&]() -> std::string_view {
        if (DeadlineExpired(deadline)) return "deadline_exceeded";
        if (!WindowBindingMatches(display, pid, pid_atom, binding, 0)) return "target_window_changed";
        if (!PointInClient(display, plan.x, plan.y, binding.id)) return "target_point_mismatch";
        const auto current = TimedPointerState(display);
        if (!current || current->x != x || current->y != y) return "pointer_position_changed";
        if ((current->mask & idle_mask) != 0) return "input_already_held";
        return {};
    };
    auto release = [&] {
        if (owned) {
            scroll.release_confirmed = XTestFakeButtonEvent(display, plan.button, False, 0) != 0;
            XSync(display, False);
            scroll.release_confirmed = scroll.release_confirmed && !g_x_error;
            if (scroll.release_confirmed) owned = false;
        }
    };
    auto finish = [&](std::string_view problem) {
        if (owned) {
            const auto cleanup = AtomicBurst(display, []() -> std::string_view { return {}; }, [&] {
                release();
                return scroll.release_confirmed;
            }, [] {});
            if (!cleanup.empty()) scroll.release_confirmed = false;
        }
        // XQueryPointer has no release-state mask for horizontal wheel buttons.
        // Keep submission/cleanup success intact, but never claim confirmation.
        if (plan.button > 5) scroll.release_confirmed = false;
        progress.Emit(display, nullptr, &scroll);
        XCloseDisplay(display);
        if (!problem.empty()) {
            EmitError(problem, "timed_scroll", dispatched);
            return dispatched ? kExitUnknownEffect :
                (problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitTargetMismatch);
        }
        std::cout << "{\"ok\":true,\"dispatch_started\":true,\"events\":" << progress.delivered << "}" << std::endl;
        return 0;
    };
    if (const auto problem = live(); !problem.empty()) return finish(problem);
    auto verify = [&]() -> std::string_view {
        if (const auto problem = live(); !problem.empty()) return problem;
        unsigned char mapping[256]{};
        if (XGetPointerMapping(display, mapping, sizeof(mapping)) < static_cast<int>(plan.button) ||
            mapping[plan.button - 1] != plan.button) return "unsupported_pointer_mapping";
        return {};
    };
    std::size_t phase = 0;
    auto revalidate = [&] {
        return ValidateSegment(token, phase++, deadline, live, 1, true);
    };
    if (const auto problem = revalidate(); !problem.empty()) return finish(problem);
    const auto ready = Clock::now() + Ms(plan.DurationMs() + 50);
    if (static_cast<std::uint64_t>(std::chrono::duration_cast<std::chrono::nanoseconds>(ready.time_since_epoch()).count()) >= deadline)
        return finish("deadline_exceeded");
    const auto moved = AtomicBurst(display, verify, [&] {
        if (DeadlineExpired(deadline)) return false;
        MarkDispatchStarted(dispatched);
        return XTestFakeMotionEvent(display, -1, plan.x, plan.y, 0) != 0;
    }, [] {});
    if (!moved.empty()) return finish(moved);
    scroll.pointer_moved = true;
    x = plan.x;
    y = plan.y;
    auto previous = Clock::now();
    for (unsigned index = 0; index < plan.notches; ++index) {
        // A delayed revalidation never causes subsequent detents to catch up.
        // Count the complete interval from the previous confirmed release.
        const auto due = previous + Ms(index == 0 ? 0 : plan.intervals[index - 1]);
        while (Clock::now() < due) {
            if (const auto problem = live(); !problem.empty()) return finish(problem);
            const auto delay = std::min(due - Clock::now(), Clock::duration(Ms(5)));
            if (delay > Clock::duration::zero())
                usleep(static_cast<useconds_t>(std::chrono::duration_cast<std::chrono::microseconds>(delay).count()));
        }
        const auto check_start = Clock::now();
        if (const auto problem = revalidate(); !problem.empty()) return finish(problem);
        scroll.check_ms.push_back(std::chrono::duration_cast<Ms>(Clock::now() - check_start).count());
        const auto sent = AtomicBurst(display, verify, [&] {
            if (DeadlineExpired(deadline)) return false;
            owned = true;
            scroll.release_confirmed = false;
            ++scroll.attempted;
            const bool down = XTestFakeButtonEvent(display, plan.button, True, 0) != 0;
            const bool up = XTestFakeButtonEvent(display, plan.button, False, 0) != 0;
            return down && up;
        }, release);
        if (!sent.empty()) return finish(sent);
        owned = false;
        scroll.release_confirmed = true;
        ++progress.delivered;
        scroll.dispatch_ms.push_back(std::chrono::duration_cast<Ms>(Clock::now() - start).count());
        previous = Clock::now();
        scroll.barrier_wait_ms.push_back(0);
        // Let the application consume a group's last detent before the next
        // full AT-SPI proof occupies its main loop. XSync only drains the
        // server; the EWMH ping drains the target's client queue. The wait
        // overlaps the next planned interval, which still starts at release.
        if (event_barrier && (index + 1) % kVerificationGroupNotches == 0 && index + 1 < plan.notches) {
            const auto barrier_start = Clock::now();
            const auto problem = event_barrier->Wait(deadline, kTextEventWait);
            scroll.barrier_wait_ms.back() = std::chrono::duration_cast<Ms>(Clock::now() - barrier_start).count();
            if (!problem.empty())
                return finish(problem == "text_stroke_unconfirmed" ? "scroll_event_unconfirmed" : problem);
        }
    }
    return finish({});
}

int TimedScrollCommand(int argc, char **argv, const std::optional<WindowBinding> &binding,
                       std::string_view token) {
    const auto args = ParsePairs(argc, argv, {"expected-pid", "deadline-monotonic-ns"});
    // A plain integer avoids GCC 11's std::optional false positive; a missing
    // or unparsable pid becomes 0, which the preflight check rejects.
    const auto pid = args ? ParseUnsigned(Pair(*args, "expected-pid").value_or("")).value_or(0) : 0;
    const auto deadline = args ? ParseUnsigned(Pair(*args, "deadline-monotonic-ns").value_or("")) : std::nullopt;
    auto fail = [](std::string_view problem, int code, Display *display = nullptr) {
        if (display) XCloseDisplay(display);
        EmitError(problem, "timed_scroll_preflight", false);
        return code;
    };
    if (pid == 0 || pid > INT_MAX || !deadline || !binding || binding->proof.empty() || token.empty())
        return fail("invalid_arguments", kExitInvalid);
    const auto expected_pid = static_cast<unsigned long>(pid);
    const auto expected_deadline = *deadline;
    if (!SessionIsQualified()) return fail("unsupported_session", kExitUnavailable);
    if (!PidBelongsToCurrentUser(expected_pid)) return fail("untrusted_process", kExitTargetMismatch);
    std::string body;
    if (const auto problem = ReadTextFrame(1024, expected_deadline, &body); !problem.empty()) return fail(problem, kExitInvalid);
    const auto plan = TimedScrollPlan::Parse(body);
    if (!plan) return fail("invalid_arguments", kExitInvalid);
    if (DeadlineExpired(expected_deadline)) return fail("deadline_exceeded", kExitTimeoutBeforeDispatch);
    XSetErrorHandler(HandleXError);
    Display *display = XOpenDisplay(nullptr);
    if (!display) return fail("display_unavailable", kExitUnavailable);
    int event_base = 0, error_base = 0, major = 0, minor = 0;
    if (!XTestQueryExtension(display, &event_base, &error_base, &major, &minor)) return fail("xtest_unavailable", kExitUnavailable, display);
    const Atom pid_atom = XInternAtom(display, "_NET_WM_PID", True);
    if (pid_atom == None || !WindowBindingMatches(display, expected_pid, pid_atom, *binding, 0)) return fail("target_window_changed", kExitTargetMismatch, display);
    return RunTimedScroll(display, expected_pid, pid_atom, *binding, expected_deadline, token, *plan);
}
