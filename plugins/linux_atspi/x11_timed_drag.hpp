// Included by x11_xtest_helper.cpp after x11_timed_click.hpp.
// One held drag: an unbuttoned approach to the source, a proven press, a
// held curve whose every point is checked against the live X11 hit chain,
// then a proven release over the destination.
struct TimedDragPlan {
    struct Move { unsigned at; int x; int y; bool overshoot; };
    int start_x, start_y, source_x, source_y, dest_x, dest_y;
    unsigned settle, hold, release_settle;
    std::vector<Move> approach;
    std::vector<Move> carry;

    static std::optional<TimedDragPlan> Parse(const std::string &body) {
        std::istringstream input(body);
        TimedDragPlan plan{};
        unsigned approach_count = 0, carry_count = 0;
        if (!(input >> plan.start_x >> plan.start_y >> plan.source_x >> plan.source_y
                    >> plan.dest_x >> plan.dest_y >> plan.settle >> plan.hold
                    >> plan.release_settle >> approach_count >> carry_count) ||
            approach_count > 165 || carry_count > 165 ||
            plan.settle < 12 || plan.settle > 80 ||
            plan.hold == 0 || plan.hold > 5000 ||
            plan.release_settle < 12 || plan.release_settle > 80) return std::nullopt;
        unsigned previous = 0;
        for (unsigned i = 0; i < approach_count; ++i) {
            Move move{};
            int overshoot = 0;
            if (!(input >> move.at >> move.x >> move.y >> overshoot) ||
                move.at <= previous || move.at > 1300 ||
                (overshoot != 0 && overshoot != 1)) return std::nullopt;
            move.overshoot = overshoot != 0;
            plan.approach.push_back(move);
            previous = move.at;
        }
        // The carry is a second plan with its own zero-based clock.
        previous = 0;
        for (unsigned i = 0; i < carry_count; ++i) {
            Move move{};
            if (!(input >> move.at >> move.x >> move.y) ||
                move.at <= previous || move.at > 1300) return std::nullopt;
            plan.carry.push_back(move);
            previous = move.at;
        }
        const int approach_x = plan.approach.empty() ? plan.start_x : plan.approach.back().x;
        const int approach_y = plan.approach.empty() ? plan.start_y : plan.approach.back().y;
        if (approach_x != plan.source_x || approach_y != plan.source_y) return std::nullopt;
        const int carry_x = plan.carry.empty() ? plan.source_x : plan.carry.back().x;
        const int carry_y = plan.carry.empty() ? plan.source_y : plan.carry.back().y;
        if (carry_x != plan.dest_x || carry_y != plan.dest_y) return std::nullopt;
        std::string extra;
        if (input >> extra) return std::nullopt;
        return plan;
    }
};

int RunTimedDrag(Display *display, unsigned long pid, Atom pid_atom,
                 const WindowBinding &binding, std::uint64_t deadline,
                 std::string_view token, const TimedDragPlan &plan) {
    constexpr unsigned buttons = Button1Mask | Button2Mask | Button3Mask | Button4Mask | Button5Mask;
    constexpr unsigned modifiers = ShiftMask | ControlMask | Mod1Mask | Mod3Mask | Mod4Mask | Mod5Mask;
    InputProgress progress("pointer_event", plan.approach.size() + plan.carry.size() + 2);
    TimedClickProgress drag;
    progress.proven_window = binding.id;
    bool dispatched = false;
    int x = plan.start_x, y = plan.start_y;
    auto hit = [&](int px, int py) {
        return px >= 0 && py >= 0 && px < DisplayWidth(display, DefaultScreen(display)) &&
            py < DisplayHeight(display, DefaultScreen(display)) && PointInClient(display, px, py, binding.id);
    };
    DragHitTest drag_hit(display);
    bool watching = false;
    // Before the button is down only the pointer position and the window
    // binding matter; once held, the toolkit's feedback icon sits under the
    // pointer and only the drag hit test can look through it.
    auto live = [&](bool pressed) -> std::string_view {
        if (DeadlineExpired(deadline)) return "deadline_exceeded";
        if (!WindowBindingMatches(display, pid, pid_atom, binding, 0) ||
            !FocusInClient(display, binding.id)) return "focus_owner_changed";
        const auto pointer = TimedPointerState(display);
        if (!pointer || pointer->x != x || pointer->y != y) return "pointer_position_changed";
        if ((pointer->mask & (buttons | modifiers)) != (pressed ? Button1Mask : 0))
            return "pointer_state_changed";
        return {};
    };
    auto drag_problem = [&](int px, int py, DragPhase phase) -> std::string_view {
        if (DeadlineExpired(deadline)) return "deadline_exceeded";
        if (!watching) return "x11_error";
        if (!StraightDragPointMatches(display, pid, pid_atom, binding, binding, drag_hit, px, py, phase))
            return "drag_endpoint_changed";
        if (!FocusInClient(display, binding.id)) return "focus_owner_changed";
        return {};
    };
    auto finish = [&](std::string_view problem) {
        if (drag.down_attempted && !drag.up_confirmed) {
            // Release only the button this transaction pressed. No escape
            // motion: a release in place keeps the effect unknown instead of
            // routing input to an unrelated point.
            (void) AtomicBurst(display, []() -> std::string_view { return {}; }, [&] {
                const auto pointer = TimedPointerState(display);
                if (pointer && (pointer->mask & Button1Mask) == 0) return true;
                return XTestFakeButtonEvent(display, 1, False, 0) != 0;
            }, [] {});
            XSync(display, False);
        }
        progress.Emit(display, &drag);
        XCloseDisplay(display);
        if (!problem.empty()) {
            EmitError(problem, "timed_drag", dispatched);
            return dispatched ? kExitUnknownEffect :
                (problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitTargetMismatch);
        }
        std::cout << "{\"ok\":true,\"dispatch_started\":true,\"events\":"
                  << progress.delivered << "}" << std::endl;
        return 0;
    };
    if (const auto problem = live(false); !problem.empty()) return finish(problem);
    if (!hit(plan.start_x, plan.start_y) || !hit(plan.source_x, plan.source_y) ||
        !hit(plan.dest_x, plan.dest_y)) return finish("target_point_mismatch");
    unsigned char mapping[256]{};
    if (XGetPointerMapping(display, mapping, sizeof(mapping)) < 1 || mapping[0] != 1)
        return finish("unsupported_pointer_mapping");

    using Clock = std::chrono::steady_clock;
    using Ms = std::chrono::milliseconds;
    auto wait = [&](Clock::time_point until, bool pressed) -> std::string_view {
        for (;;) {
            if (const auto problem = live(pressed); !problem.empty()) return problem;
            const auto now = Clock::now();
            if (now >= until) return {};
            const auto delay = std::min(until - now, Clock::duration(Ms(5)));
            usleep(static_cast<useconds_t>(std::chrono::duration_cast<std::chrono::microseconds>(delay).count()));
        }
    };
    std::size_t phase = 0;
    auto revalidate = [&](bool pressed) {
        return ValidateSegment(token, phase++, deadline, [&] { return live(pressed); }, 1, true);
    };
    auto inject = [&](bool pressed, const auto &verify, const auto &emit) {
        return AtomicBurst(display, [&]() -> std::string_view {
            if (const auto problem = live(pressed); !problem.empty()) return problem;
            return verify();
        }, [&] {
            if (DeadlineExpired(deadline)) return false;
            MarkDispatchStarted(dispatched);
            return emit();
        }, [] {});
    };
    Clock::time_point approach_start{};
    // Unexecuted plan time from `now`, measured against the deadline. The
    // pre-press settle and the held part are only counted when they are still
    // ahead; Rust already reserved cleanup outside this helper's deadline.
    auto remaining_needed = [&](Clock::time_point now, std::size_t next_approach,
                                bool settle, bool held) -> long long {
        long long need = 0;
        if (!plan.approach.empty() && next_approach < plan.approach.size()) {
            const auto elapsed = std::chrono::duration_cast<Ms>(now - approach_start).count();
            need = std::max<long long>(0, static_cast<long long>(plan.approach.back().at) - elapsed);
        }
        if (settle) need += plan.settle;
        if (held) need += plan.hold + (plan.carry.empty() ? 0 : plan.carry.back().at) +
                           plan.release_settle;
        return need;
    };
    auto plan_fits = [&](Clock::time_point now, std::size_t next_approach,
                         bool settle, bool held) {
        const auto end_ns = std::chrono::duration_cast<std::chrono::nanoseconds>(
            (now + Ms(remaining_needed(now, next_approach, settle, held))).time_since_epoch())
                                .count();
        return end_ns >= 0 && static_cast<std::uint64_t>(end_ns) < deadline;
    };
    // Both endpoints must still resolve before the pointer leaves the start.
    if (const auto problem = revalidate(false); !problem.empty()) return finish(problem);
    // The PreMove reobservation can consume the budget Rust estimated before
    // launching the helper. Recheck the whole plan now, after that handshake
    // and before the first pointer event, so an unfinishable plan sends
    // nothing at all.
    approach_start = Clock::now();
    if (!plan_fits(approach_start, 0, true, true)) return finish("deadline_exceeded");

    auto previous = approach_start;
    bool overshoot_checked = false;
    for (std::size_t index = 0; index < plan.approach.size(); ++index) {
        const auto &move = plan.approach[index];
        if (move.overshoot && !overshoot_checked) {
            if (const auto problem = revalidate(false); !problem.empty()) return finish(problem);
            // The overshoot reobservation pauses dispatch. Do not resume if
            // the rest of the plan no longer fits.
            if (!plan_fits(Clock::now(), index, true, true)) return finish("deadline_exceeded");
            overshoot_checked = true;
        }
        const auto due = std::max(approach_start + Ms(move.at), previous + Ms(4));
        if (const auto problem = wait(due, false); !problem.empty()) return finish(problem);
        const auto sent = inject(false, [&]() -> std::string_view {
            return hit(move.x, move.y) ? "" : "target_point_mismatch";
        }, [&] { return XTestFakeMotionEvent(display, -1, move.x, move.y, 0) != 0; });
        if (!sent.empty()) return finish(sent);
        x = move.x;
        y = move.y;
        ++progress.delivered;
        ++drag.moves;
        previous = Clock::now();
    }
    // Pre-press settle, then prove the source and destination once more.
    if (const auto problem = wait(previous + Ms(plan.settle), false); !problem.empty()) return finish(problem);
    if (const auto problem = revalidate(false); !problem.empty()) return finish(problem);
    // Once the button is down only the hold, carry and release settle remain.
    // Reject here if that tail can no longer finish, before any button event.
    if (!plan_fits(Clock::now(), plan.approach.size(), false, true))
        return finish("deadline_exceeded");
    if (!hit(plan.source_x, plan.source_y) || !hit(plan.dest_x, plan.dest_y))
        return finish("target_point_mismatch");
    if (!drag_hit.Watch(binding.id)) return finish("x11_error");
    watching = true;
    drag_hit.MarkPress();
    const auto press_check = Clock::now();
    const auto down = inject(false, [&]() -> std::string_view {
        return hit(x, y) ? "" : "target_point_mismatch";
    }, [&] {
        drag.down_attempted = true;
        progress.attempted_buttons = Button1Mask;
        return XTestFakeButtonEvent(display, 1, True, 0) != 0;
    });
    if (!down.empty()) return finish(down);
    drag.press_check_ms = std::chrono::duration_cast<Ms>(Clock::now() - press_check).count();
    ++progress.delivered;

    // Hold at the source, then prove both endpoints under the held button.
    const auto held_since = Clock::now();
    if (const auto problem = wait(held_since + Ms(plan.hold), true); !problem.empty()) return finish(problem);
    if (const auto problem = drag_problem(plan.source_x, plan.source_y, DragPhase::Source); !problem.empty())
        return finish(problem);
    if (const auto problem = drag_problem(plan.dest_x, plan.dest_y, DragPhase::Destination); !problem.empty())
        return finish(problem);

    const auto carry_start = Clock::now();
    previous = carry_start;
    for (std::size_t index = 0; index < plan.carry.size(); ++index) {
        const auto &move = plan.carry[index];
        const auto phase_at = index + 1 == plan.carry.size() ? DragPhase::Destination : DragPhase::Transit;
        const auto due = std::max(carry_start + Ms(move.at), previous + Ms(4));
        if (const auto problem = wait(due, true); !problem.empty()) return finish(problem);
        if (const auto problem = drag_problem(move.x, move.y, phase_at); !problem.empty()) return finish(problem);
        // While the button is held the toolkit's feedback icon sits under the
        // pointer, so only the drag hit test (not a plain PointInClient walk)
        // can prove the point still routes into the bound client.
        const auto sent = inject(true, [&]() -> std::string_view {
            return drag_problem(move.x, move.y, phase_at);
        }, [&] { return XTestFakeMotionEvent(display, -1, move.x, move.y, 0) != 0; });
        if (!sent.empty()) return finish(sent);
        x = move.x;
        y = move.y;
        ++progress.delivered;
        ++drag.moves;
        previous = Clock::now();
    }
    // Release settle, then prove the destination before the button comes up.
    if (const auto problem = wait(previous + Ms(plan.release_settle), true); !problem.empty()) return finish(problem);
    if (const auto problem = revalidate(true); !problem.empty()) return finish(problem);
    if (const auto problem = drag_problem(plan.dest_x, plan.dest_y, DragPhase::Destination); !problem.empty())
        return finish(problem);
    const auto release_check = Clock::now();
    // The button-up decides where the data lands, so it gets the same
    // in-grab destination proof as every held move. The check above is an
    // early-failure shortcut; this one closes the window between that check
    // and the server actually processing the release.
    const auto up = inject(true, [&]() -> std::string_view {
        return drag_problem(plan.dest_x, plan.dest_y, DragPhase::Destination);
    }, [&] {
        return XTestFakeButtonEvent(display, 1, False, 0) != 0;
    });
    if (!up.empty()) return finish(up);
    const auto released = TimedPointerState(display);
    if (!released || (released->mask & Button1Mask) != 0) return finish("release_unconfirmed");
    drag.release_check_ms = std::chrono::duration_cast<Ms>(Clock::now() - release_check).count();
    drag.up_confirmed = true;
    ++progress.delivered;
    return finish({});
}

int TimedDragCommand(int argc, char **argv, const std::optional<WindowBinding> &binding,
                     std::string_view token) {
    const auto args = ParsePairs(argc, argv, {"expected-pid", "deadline-monotonic-ns"});
    // A plain integer avoids GCC 11's std::optional false positive; a missing
    // or unparsable pid becomes 0, which the preflight check rejects.
    const auto pid = args ? ParseUnsigned(Pair(*args, "expected-pid").value_or("")).value_or(0) : 0;
    const auto deadline = args ? ParseUnsigned(Pair(*args, "deadline-monotonic-ns").value_or("")) : std::nullopt;
    auto fail = [](std::string_view problem, int code, Display *display = nullptr) {
        if (display) XCloseDisplay(display);
        EmitError(problem, "timed_drag_preflight", false);
        return code;
    };
    if (pid == 0 || pid > INT_MAX || !deadline || !binding || binding->proof.empty() ||
        token.empty())
        return fail("invalid_arguments", kExitInvalid);
    const auto expected_pid = static_cast<unsigned long>(pid);
    const auto expected_deadline = *deadline;
    if (!SessionIsQualified()) return fail("unsupported_session", kExitUnavailable);
    if (!PidBelongsToCurrentUser(expected_pid)) return fail("untrusted_process", kExitTargetMismatch);
    std::string body;
    if (const auto problem = ReadTextFrame(16384, expected_deadline, &body); !problem.empty())
        return fail(problem, kExitInvalid);
    const auto plan = TimedDragPlan::Parse(body);
    if (!plan) return fail("invalid_arguments", kExitInvalid);
    if (DeadlineExpired(expected_deadline)) return fail("deadline_exceeded", kExitTimeoutBeforeDispatch);
    XSetErrorHandler(HandleXError);
    Display *display = XOpenDisplay(nullptr);
    if (!display) return fail("display_unavailable", kExitUnavailable);
    int event_base = 0, error_base = 0, major = 0, minor = 0;
    if (!XTestQueryExtension(display, &event_base, &error_base, &major, &minor))
        return fail("xtest_unavailable", kExitUnavailable, display);
    const Atom pid_atom = XInternAtom(display, "_NET_WM_PID", True);
    if (pid_atom == None || !FocusMatchesWindow(display, expected_pid, pid_atom, binding))
        return fail("focus_owner_changed", kExitTargetMismatch, display);
    return RunTimedDrag(display, expected_pid, pid_atom, *binding, expected_deadline, token, *plan);
}
