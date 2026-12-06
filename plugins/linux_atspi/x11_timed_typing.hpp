// Included after the common keyboard guards, mapping and frame codec.
struct TimedTypingPlan {
    struct Stroke { unsigned down, hold, role; std::uint32_t cp; };
    unsigned version = 0;
    std::uint32_t seed = 0;
    std::optional<std::size_t> typo;
    std::vector<Stroke> strokes;

    static std::optional<TimedTypingPlan> Parse(const std::string &body,
                                               const std::vector<std::uint32_t> &text) {
        std::istringstream input(body);
        TimedTypingPlan plan;
        unsigned count = 0;
        if (!(input >> plan.version >> plan.seed >> count) || plan.version != 2 ||
            text.empty() || (count != text.size() && count != text.size()+2) || count > kMaxInputBytes) return std::nullopt;
        unsigned previous = 0;
        for (unsigned i = 0; i < count; ++i) {
            Stroke stroke{};
            if (!(input >> stroke.down >> stroke.hold >> stroke.role >> stroke.cp) ||
                stroke.role > 3 || stroke.hold < 47 || stroke.hold > 300 ||
                (i == 0 ? stroke.down != 0 : stroke.down <= previous) ||
                stroke.down > 30000 - stroke.hold) return std::nullopt;
            plan.strokes.push_back(stroke);
            previous = stroke.down;
        }
        std::string extra;
        if (input >> extra) return std::nullopt;
        std::size_t character = 0;
        for (std::size_t i = 0; i < plan.strokes.size(); ++i) {
            const auto &stroke = plan.strokes[i];
            if (character >= text.size()) return std::nullopt;
            if (stroke.role == 0) {
                if (stroke.cp != text[character++]) return std::nullopt;
            } else if (stroke.role == 1) {
                if (plan.typo || i+2 >= plan.strokes.size() || stroke.cp == text[character] ||
                    !((stroke.cp >= 'a' && stroke.cp <= 'z') || (stroke.cp >= 'A' && stroke.cp <= 'Z')) ||
                    plan.strokes[i+1].role != 2 || plan.strokes[i+1].cp != 8 ||
                    plan.strokes[i+2].role != 3 || plan.strokes[i+2].cp != text[character++]) return std::nullopt;
                plan.typo = i;
                i += 2;
            } else return std::nullopt;
        }
        if (character != text.size()) return std::nullopt;
        return plan;
    }
};

using TypingClock = std::chrono::steady_clock;
using TypingMs = std::chrono::milliseconds;

// Keep the planned interval as a lower bound even after a delayed proof or
// client acknowledgement. The whole remaining schedule moves forward.
TypingClock::time_point TypingDue(TypingClock::time_point start,
                                  TypingClock::time_point previous,
                                  const TimedTypingPlan &plan, std::size_t index) {
    if (index == 0) return start;
    return std::max(start + TypingMs(plan.strokes[index].down),
                    previous + TypingMs(plan.strokes[index].down - plan.strokes[index - 1].down));
}

int RunTimedTyping(Display *display, unsigned long pid, Atom pid_atom,
                   const WindowBinding &window, std::uint64_t deadline,
                   std::string_view token, const TimedTypingPlan &plan, bool physical) {
    const std::optional<WindowBinding> binding(window);
    InputProgress progress("codepoint", plan.strokes.size());
    progress.proven_window = window.id;
    bool dispatched = false;
    KeyCode held = 0, held_shift = 0;
    std::optional<KeyCode> repeat_disabled;
    unsigned long events = 0;
    XkbStateRec initial{};
    PhysicalMap initial_map(display);
    std::vector<PhysicalStroke> mapped;
    std::vector<DynamicMapping> dynamic;
    std::vector<std::vector<KeySym>> original;
    int per_code = 0;
    bool mapping_changed = false;
    auto restore_repeat = [&] {
        if (!repeat_disabled) return true;
        XKeyboardControl controls{};
        controls.key = *repeat_disabled;
        controls.auto_repeat_mode = AutoRepeatModeOn;
        XChangeKeyboardControl(display, KBKey | KBAutoRepeatMode, &controls);
        XSync(display, False);
        if (g_x_error) return false;
        repeat_disabled.reset();
        return true;
    };
    auto restore = [&] {
        if (!mapping_changed) return true;
        g_x_error = false;
        for (std::size_t i = 0; i < dynamic.size(); ++i)
            XChangeKeyboardMapping(display, dynamic[i].keycode, per_code, original[i].data(), 1);
        XSync(display, False);
        mapping_changed = false;
        return !g_x_error;
    };
    auto finish = [&](std::string_view problem) {
        if (held) {
            (void) AtomicBurst(display, []() -> std::string_view { return {}; }, [&] {
                ReleaseKeystroke(display, held, held_shift);
                return restore_repeat();
            }, [] {});
            held = held_shift = 0;
        }
        if (!restore_repeat()) problem = "keyboard_restore_failed";
        if (!restore()) problem = "keyboard_restore_failed";
        progress.Emit(display);
        XCloseDisplay(display);
        if (!problem.empty()) {
            EmitError(problem, dispatched ? "keyboard_dispatch" : "text_preflight", dispatched);
            return dispatched ? kExitUnknownEffect :
                (problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitTargetMismatch);
        }
        std::cout << "{\"ok\":true,\"dispatch_started\":true,\"events\":" << events
                  << ",\"codepoints\":" << plan.strokes.size() << "}" << std::endl;
        return 0;
    };
    if (!initial_map.value || XkbGetState(display, XkbUseCoreKbd, &initial) != Success)
        return finish("keyboard_map_unavailable");
    if (initial.base_mods || initial.latched_mods) return finish("input_already_held");
    KeyCode shift = 0;
    for (int code = initial_map.value->min_key_code; code <= initial_map.value->max_key_code; ++code) {
        if (PhysicalShift(initial_map.value, static_cast<KeyCode>(code))) {
            unsigned consumed = 0;
            KeySym symbol = NoSymbol;
            if (!XkbTranslateKeyCode(initial_map.value, static_cast<KeyCode>(code),
                XkbBuildCoreState(initial.locked_mods,initial.group),&consumed,&symbol)
                || (symbol != XK_Shift_L && symbol != XK_Shift_R)) continue;
            shift = static_cast<KeyCode>(code);
            break;
        }
    }
    if (physical) {
        for (const auto &stroke : plan.strokes) {
            const KeySym wanted = stroke.cp == '\n' ? XK_Return : stroke.cp == 8 ? XK_BackSpace :
                stroke.cp <= 0xff ? static_cast<KeySym>(stroke.cp) : static_cast<KeySym>(0x01000000U | stroke.cp);
            bool found = false;
            for (int shifted = 0; shifted <= 1 && !found; ++shifted) {
                if (shifted && !shift) continue;
                for (int code = initial_map.value->min_key_code; code <= initial_map.value->max_key_code; ++code) {
                    if (PhysicalSymbol(initial_map.value, static_cast<KeyCode>(code), initial.group,
                                       initial.locked_mods | (shifted ? ShiftMask : 0), wanted)) {
                        mapped.push_back({static_cast<KeyCode>(code), shifted != 0, wanted});
                        found = true;
                        break;
                    }
                }
            }
            if (!found) return finish("unsupported_keyboard_mapping");
        }
    } else {
        int minimum = 0, maximum = 0;
        XDisplayKeycodes(display, &minimum, &maximum);
        KeySym *map = XGetKeyboardMapping(display, static_cast<KeyCode>(minimum), maximum - minimum + 1, &per_code);
        if (!map || per_code < 1) {
            if (map) XFree(map);
            return finish("keyboard_map_unavailable");
        }
        std::vector<std::uint32_t> chars;
        for (const auto &stroke : plan.strokes) chars.push_back(stroke.cp);
        const auto spares = FindUnusedKeycodes(display, minimum, maximum, per_code, map);
        const auto keys = BuildKeyPlan(chars, minimum, maximum, per_code, map, spares);
        if (keys) {
            dynamic = keys->dynamic_mappings;
            for (const auto &entry : dynamic) {
                const int offset = (entry.keycode - minimum) * per_code;
                original.emplace_back(map + offset, map + offset + per_code);
            }
            for (std::size_t i = 0; i < keys->strokes.size(); ++i) {
                const auto &stroke = keys->strokes[i];
                const auto cp = chars[i];
                const KeySym symbol = cp == '\n' ? XK_Return : cp <= 0xff ? cp : (0x01000000U | cp);
                mapped.push_back({stroke.keycode, stroke.shift, symbol});
            }
        }
        XFree(map);
        if (!keys) return finish("unsupported_keyboard_mapping");
        mapping_changed = !dynamic.empty();
        for (const auto &entry : dynamic) {
            std::vector<KeySym> replacement(static_cast<std::size_t>(per_code), NoSymbol);
            replacement[0] = entry.keysym;
            XChangeKeyboardMapping(display, entry.keycode, per_code, replacement.data(), 1);
        }
        XSync(display, False);
        if (g_x_error) return finish("keyboard_map_failed");
        if (mapping_changed) usleep(50'000);
    }
    PhysicalMap prepared_map(display);
    for (const auto &stroke : mapped) {
        if ((stroke.shift && !shift) || !PhysicalSymbol(prepared_map.value, stroke.code, initial.group,
            initial.locked_mods | (stroke.shift ? ShiftMask : 0), stroke.symbol))
            return finish("unsupported_keyboard_mapping");
    }
    const auto barrier = KeyboardEventBarrier::Open(display, window.id);
    if (!barrier) return finish("text_event_barrier_unavailable");
    auto live = [&](const PhysicalStroke &stroke, bool pressed) -> std::string_view {
        if (const auto problem = KeyboardFocusProblem(display, pid, pid_atom, binding, deadline); !problem.empty())
            return problem;
        XkbStateRec state{};
        if (XkbGetState(display, XkbUseCoreKbd, &state) != Success) return "keyboard_map_unavailable";
        if (state.group != initial.group || state.locked_mods != initial.locked_mods || state.latched_mods ||
            state.base_mods != (pressed && stroke.shift ? ShiftMask : 0)) return "keyboard_state_changed";
        char keys[32]{};
        if (!XQueryKeymap(display, keys)) return "x11_error";
        for (unsigned code = 0; code < 256; ++code) {
            const bool owned = pressed && (code == stroke.code || (stroke.shift && code == shift));
            if (KeyIsDown(keys, static_cast<KeyCode>(code)) != owned) return "input_already_held";
        }
        PhysicalMap current(display);
        if (!PhysicalSymbol(current.value, stroke.code, state.group,
                            state.locked_mods | (stroke.shift ? ShiftMask : 0), stroke.symbol) ||
            (stroke.shift && !PhysicalShift(current.value, shift))) return "keyboard_mapping_changed";
        return DeadlineExpired(deadline) ? "deadline_exceeded" : "";
    };
    auto wait = [&](TypingClock::time_point until, const PhysicalStroke &stroke, bool pressed) -> std::string_view {
        for (;;) {
            if (const auto problem = live(stroke, pressed); !problem.empty()) return problem;
            const auto now = TypingClock::now();
            if (now >= until) return {};
            const auto delay = std::min(until - now, TypingClock::duration(TypingMs(5)));
            usleep(static_cast<useconds_t>(std::chrono::duration_cast<std::chrono::microseconds>(delay).count()));
        }
    };
    auto confirmation = kTextEventWait;
    auto start = TypingClock::now(), previous = start;
    for (std::size_t i = 0; i < mapped.size(); ++i) {
        const auto &stroke = mapped[i];
        if (const auto problem = wait(TypingDue(start, previous, plan, i), stroke, false); !problem.empty())
            return finish(problem);
        // Recheck the exact accessibility element after the interval wait.
        char decision = 'g';
        const bool correction = plan.strokes[i].role == 1 || plan.strokes[i].role == 2;
        if (const auto problem = ValidateSegment(token, i, deadline, [&] { return live(stroke, false); },
                                                 1, true, i == 0 ? &confirmation : nullptr,
                                                 correction ? &decision : nullptr); !problem.empty())
            return finish(problem);
        if (decision == 'x') return finish("caret_proof_failed");
        const auto problem = AtomicBurst(display, [&] { return live(stroke, false); }, [&] {
            held = stroke.code;
            held_shift = stroke.shift ? shift : 0;
            // A long hold must still deliver one character or one BackSpace.
            // Disable only the owned key's repeat, preserving its original bit.
            XKeyboardState keyboard{};
            if (!XGetKeyboardControl(display, &keyboard)) return false;
            if (KeyIsDown(keyboard.auto_repeats, held)) {
                repeat_disabled = held;
                XKeyboardControl controls{};
                controls.key = held;
                controls.auto_repeat_mode = AutoRepeatModeOff;
                XChangeKeyboardControl(display, KBKey | KBAutoRepeatMode, &controls);
                XSync(display, False);
                if (g_x_error) return false;
            }
            progress.RecordKey(held, binding, held_shift);
            MarkDispatchStarted(dispatched);
            if (held_shift && !XTestFakeKeyEvent(display, held_shift, True, 0)) return false;
            return XTestFakeKeyEvent(display, held, True, 0) != 0;
        }, [&] { ReleaseKeystroke(display, held, held_shift); });
        if (!problem.empty()) return finish(problem);
        // XSync in the down burst has confirmed server processing. Start the
        // full hold here so scheduling/transport delay cannot shorten it.
        const auto down = TypingClock::now();
        if (i == 0) start = down;
        ++progress.delivered;
        if (const auto problem = wait(down + TypingMs(plan.strokes[i].hold), stroke, true); !problem.empty())
            return finish(problem);
        const auto released = AtomicBurst(display, [&] { return live(stroke, true); }, [&] {
            const bool released = XTestFakeKeyEvent(display, held, False, 0) &&
                   (!held_shift || XTestFakeKeyEvent(display, held_shift, False, 0));
            return restore_repeat() && released;
        }, [&] { ReleaseKeystroke(display, held, held_shift); });
        if (!released.empty()) return finish(released);
        held = held_shift = 0;
        const auto up = TypingClock::now();
        events += stroke.shift ? 4 : 2;
        std::cout << "{\"event\":\"stroke\",\"index\":" << i
                  << ",\"down_ms\":" << std::chrono::duration_cast<TypingMs>(down - start).count()
                  << ",\"up_ms\":" << std::chrono::duration_cast<TypingMs>(up - start).count() << "}" << std::endl;
        const bool intermediate = i + 1 < mapped.size();
        const bool dynamic_last = std::any_of(dynamic.begin(), dynamic.end(),
            [&](const DynamicMapping &entry) { return entry.keycode == stroke.code; });
        if (const auto problem = FinishTextStroke(barrier, intermediate || dynamic_last, display, pid, pid_atom,
                                                  binding, deadline, intermediate ? confirmation : kTextEventWait);
            !problem.empty()) return finish(problem);
        previous = down;
    }
    return finish({});
}

int TimedTypingCommand(int argc, char **argv, const std::optional<WindowBinding> &binding,
                       std::string_view token) {
    auto refuse = [&](std::string_view problem) {
        EmitError(problem, "text_preflight", false);
        return problem == "deadline_exceeded" ? kExitTimeoutBeforeDispatch : kExitInvalid;
    };
    const auto pairs = ParsePairs(argc, argv, {"expected-pid", "deadline-monotonic-ns", "mode",
                                              "text-event-barrier", "text-confirmation-ack"});
    if (!pairs || !binding || token.empty()) return refuse("invalid_arguments");
    const auto pid = ParseUnsigned(Pair(*pairs, "expected-pid").value_or(""));
    const auto deadline = ParseUnsigned(Pair(*pairs, "deadline-monotonic-ns").value_or(""));
    const auto mode = Pair(*pairs, "mode").value_or("");
    if (!pid || *pid == 0 || *pid > INT_MAX || !deadline || (mode != "keys" && mode != "unicode") ||
        Pair(*pairs, "text-event-barrier") != "required" || Pair(*pairs, "text-confirmation-ack") != "required")
        return refuse("invalid_arguments");
    std::string text, body;
    if (const auto problem = ReadTextFrame(kMaxInputBytes, *deadline, &text); !problem.empty()) return refuse(problem);
    if (const auto problem = ReadTextFrame(256 * 1024, *deadline, &body, "plan"); !problem.empty()) return refuse(problem);
    const auto chars = DecodeUtf8(text);
    const auto plan = chars ? TimedTypingPlan::Parse(body, *chars) : std::nullopt;
    if (!plan) return refuse("invalid_typing_plan");
    if (plan->typo && (mode != "keys" || chars->size() < 3 ||
        !std::all_of(chars->begin(), chars->end(), [](auto cp) {return cp >= 32 && cp <= 126;})))
        return refuse("invalid_typing_plan");
    if (!SessionIsQualified()) return refuse("unsupported_session");
    if (!PidBelongsToCurrentUser(static_cast<unsigned long>(*pid))) return refuse("untrusted_process");
    if (DeadlineExpired(*deadline)) return refuse("deadline_exceeded");
    XSetErrorHandler(HandleXError);
    Display *display = XOpenDisplay(nullptr);
    if (!display) return refuse("display_unavailable");
    int event = 0, error = 0, major = 0, minor = 0;
    const Atom pid_atom = XInternAtom(display, "_NET_WM_PID", True);
    if (!XTestQueryExtension(display, &event, &error, &major, &minor) || pid_atom == None) {
        XCloseDisplay(display);
        return refuse("xtest_unavailable");
    }
    return RunTimedTyping(display, static_cast<unsigned long>(*pid), pid_atom, *binding, *deadline, token, *plan, mode == "keys");
}
