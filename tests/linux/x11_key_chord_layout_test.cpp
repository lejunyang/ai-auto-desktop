// Key chords on a private X server with a second layout group and lock states.
// The application must receive the requested main key symbol with the chord's
// modifiers, or the helper must refuse before any key goes down. The group,
// locks and keymap are never changed by the helper.
#define main aad_xtest_helper_main
#include "../../plugins/linux_atspi/x11_xtest_helper.cpp"
#undef main

#include <stdexcept>

static void RequireChord(bool ok, const std::string &message) {
    if (!ok) throw std::runtime_error(message);
}

int main() {
    try {
        setenv("XDG_SESSION_TYPE", "x11", 1);
        Display *display = XOpenDisplay(nullptr);
        RequireChord(display != nullptr, "private display unavailable");
        XSetErrorHandler(HandleXError);
        const Atom pid_atom = XInternAtom(display, "_NET_WM_PID", False);
        const unsigned long pid = getpid();
        const Window target = XCreateSimpleWindow(display, DefaultRootWindow(display), 20, 20, 180, 180, 0, 0, 0);
        XChangeProperty(display, target, pid_atom, XA_CARDINAL, 32, PropModeReplace,
                        reinterpret_cast<const unsigned char *>(&pid), 1);
        XSelectInput(display, target, KeyPressMask | KeyReleaseMask);
        XMapWindow(display, target);
        XSetInputFocus(display, target, RevertToParent, CurrentTime);
        XSync(display, False);

        auto layout = [&](const char *layouts) {
            XSync(display, False);
            const std::string command = std::string("setxkbmap -layout ") + layouts;
            RequireChord(std::system(command.c_str()) == 0, "setxkbmap failed for " + command);
            XSync(display, False);
        };
        const unsigned num_lock = XkbKeysymToModifiers(display, XK_Num_Lock);
        auto set_state = [&](unsigned group, bool caps, bool num) {
            XkbLockGroup(display, XkbUseCoreKbd, group);
            XkbLockModifiers(display, XkbUseCoreKbd, LockMask | num_lock,
                             (caps ? LockMask : 0) | (num ? num_lock : 0));
            XSync(display, False);
        };
        auto state = [&] {
            XkbStateRec value{};
            RequireChord(XkbGetState(display, XkbUseCoreKbd, &value) == Success, "cannot read keyboard state");
            return value;
        };
        auto mapping = [&] {
            int minimum = 0, maximum = 0, width = 0;
            XDisplayKeycodes(display, &minimum, &maximum);
            KeySym *symbols = XGetKeyboardMapping(display, static_cast<KeyCode>(minimum), maximum - minimum + 1, &width);
            RequireChord(symbols != nullptr && width > 0, "cannot read keymap");
            std::vector<KeySym> result(symbols, symbols + (maximum - minimum + 1) * width);
            XFree(symbols);
            return result;
        };
        auto nothing_held = [&] {
            char keys[32]{};
            XQueryKeymap(display, keys);
            return std::all_of(std::begin(keys), std::end(keys), [](char value) { return value == 0; });
        };

        struct Press { KeyCode code; unsigned state; KeySym symbol; std::chrono::steady_clock::time_point at; };
        struct Result {
            int exit_code = -1;
            std::vector<Press> presses;
            std::vector<std::chrono::steady_clock::time_point> releases;
            std::string output;
        };
        const std::string token = "0123456789abcdef0123456789abcdef";
        // `before_ack` runs when the helper is waiting for the anchor ACK, after
        // its preflight; `on_press` runs on each delivered key press.
        auto invoke = [&](const std::string &keys, unsigned hold_ms = 0,
                          std::function<void()> before_ack = {},
                          std::function<void(const Press &, pid_t)> on_press = {}) {
            XSync(display, False);
            while (XPending(display)) { XEvent event{}; XNextEvent(display, &event); }
            const auto deadline = std::chrono::duration_cast<std::chrono::nanoseconds>(
                std::chrono::steady_clock::now().time_since_epoch()).count() + 3000000000LL;
            std::vector<std::string> args{"helper", "key-chord", "--expected-pid", std::to_string(pid),
                "--deadline-monotonic-ns", std::to_string(deadline), "--keys", keys,
                "--window-id", std::to_string(target), "--window-x", "20", "--window-y", "20",
                "--window-width", "180", "--window-height", "180"};
            if (hold_ms) args.insert(args.end(), {"--hold-ms", std::to_string(hold_ms)});
            if (before_ack) args.insert(args.end(), {"--anchor-token", token});
            int input[2], output[2];
            RequireChord(pipe(input) == 0 && pipe(output) == 0, "pipe failed");
            const pid_t worker = fork();
            RequireChord(worker >= 0, "fork failed");
            if (worker == 0) {
                close(ConnectionNumber(display));
                close(input[1]); dup2(input[0], STDIN_FILENO); close(input[0]);
                close(output[0]); dup2(output[1], STDOUT_FILENO); close(output[1]);
                std::vector<char *> raw;
                for (auto &arg : args) raw.push_back(arg.data());
                _exit(aad_xtest_helper_main(static_cast<int>(raw.size()), raw.data()));
            }
            close(input[0]); close(output[1]);
            fcntl(output[0], F_SETFL, fcntl(output[0], F_GETFL) | O_NONBLOCK);
            Result result;
            bool acked = !before_ack;
            if (acked) close(input[1]);
            auto read_output = [&] {
                char bytes[4096];
                ssize_t count = 0;
                while ((count = read(output[0], bytes, sizeof(bytes))) > 0) {
                    result.output.append(bytes, static_cast<std::size_t>(count));
                }
            };
            auto drain = [&] {
                XSync(display, False);
                while (XPending(display)) {
                    XEvent event{};
                    XNextEvent(display, &event);
                    const auto now = std::chrono::steady_clock::now();
                    if (event.type == KeyRelease) result.releases.push_back(now);
                    if (event.type != KeyPress) continue;
                    unsigned consumed = 0;
                    KeySym symbol = NoSymbol;
                    XkbLookupKeySym(display, static_cast<KeyCode>(event.xkey.keycode), event.xkey.state,
                                    &consumed, &symbol);
                    result.presses.push_back({static_cast<KeyCode>(event.xkey.keycode), event.xkey.state, symbol, now});
                    if (on_press) on_press(result.presses.back(), worker);
                    XSync(display, False);
                }
            };
            int status = 0;
            const auto until = std::chrono::steady_clock::now() + std::chrono::seconds(5);
            for (;;) {
                drain();
                read_output();
                if (!acked && result.output.find("validate_segment") != std::string::npos) {
                    before_ack();
                    const std::string ack = "ack " + token + " 0\n";
                    RequireChord(write(input[1], ack.data(), ack.size()) == static_cast<ssize_t>(ack.size()), "ack write failed");
                    close(input[1]);
                    acked = true;
                }
                if (waitpid(worker, &status, WNOHANG) == worker) break;
                if (std::chrono::steady_clock::now() > until) {
                    kill(worker, SIGKILL); waitpid(worker, &status, 0);
                    throw std::runtime_error("key chord helper did not terminate: " + keys);
                }
                usleep(200);
            }
            if (!acked) close(input[1]);
            drain();
            read_output();
            close(output[0]);
            RequireChord(WIFEXITED(status), "helper did not exit cleanly");
            result.exit_code = WEXITSTATUS(status);
            return result;
        };
        auto describe = [](const std::string &name, const Result &result) {
            std::string text = name + ": exit " + std::to_string(result.exit_code) + ", presses";
            for (const auto &press : result.presses) {
                const char *symbol = XKeysymToString(press.symbol);
                text += " " + std::to_string(press.code) + "/" + (symbol ? symbol : "?") + "/state=" + std::to_string(press.state);
            }
            return text + ", output " + result.output;
        };
        // A delivered chord: every press released, the last press is the main
        // key with the expected symbol and exactly the expected modifiers.
        auto delivered = [&](const std::string &name, const Result &result, KeySym symbol, unsigned modifiers) {
            const auto text = describe(name, result);
            RequireChord(result.exit_code == 0 && !result.presses.empty(), "chord failed: " + text);
            RequireChord(result.presses.size() == result.releases.size() && nothing_held(), "chord left keys held: " + text);
            const auto &main_key = result.presses.back();
            RequireChord(main_key.symbol == symbol, "wrong main key symbol: " + text);
            const unsigned chord_bits = ShiftMask | ControlMask | Mod1Mask | Mod4Mask;
            RequireChord((main_key.state & chord_bits) == modifiers, "wrong chord modifiers: " + text);
        };
        auto refused = [&](const std::string &name, const Result &result, int exit_code, const std::string &code) {
            const auto text = describe(name, result);
            RequireChord(result.exit_code == exit_code && result.presses.empty() && result.releases.empty() &&
                         result.output.find(code) != std::string::npos &&
                         result.output.find("\"dispatch_started\":false") != std::string::npos,
                         "chord was not refused before dispatch: " + text);
        };
        auto stopped = [&](const std::string &name, const Result &result, std::size_t presses, const std::string &code) {
            const auto text = describe(name, result);
            RequireChord(result.exit_code == kExitUnknownEffect && result.presses.size() == presses &&
                         result.releases.size() == presses && nothing_held() &&
                         result.output.find(code) != std::string::npos &&
                         result.output.find("\"dispatch_started\":true") != std::string::npos,
                         "interrupted chord did not stop and release its own keys: " + text);
        };
        unsigned cases = 0;

        // de as the second group: z and y swap places, Ctrl+Z must stay Ctrl+Z.
        layout("us,de");
        set_state(1, false, false);
        const auto de_map = mapping();
        const KeyCode us_z = XKeysymToKeycode(display, XK_z);
        auto de_z = invoke("ctrl,z");
        delivered("de ctrl,z", de_z, XK_z, ControlMask); ++cases;
        RequireChord(de_z.presses.back().code != us_z, "de ctrl,z reused the US z position");
        delivered("de ctrl,shift,z", invoke("ctrl,shift,z"), XK_Z, ControlMask | ShiftMask); ++cases;
        delivered("de ctrl,y", invoke("ctrl,y"), XK_y, ControlMask); ++cases;
        delivered("de ctrl,a", invoke("ctrl,a"), XK_a, ControlMask); ++cases;
        const auto held = invoke("ctrl,z", 200);
        delivered("de ctrl,z hold", held, XK_z, ControlMask); ++cases;
        RequireChord(held.releases.front() - held.presses.back().at >= std::chrono::milliseconds(190),
                     "hold did not keep the chord down: " + describe("de hold", held));
        RequireChord(state().group == 1 && state().locked_mods == 0 && mapping() == de_map,
                     "de chords changed the group, locks or keymap");

        // The first group keeps the core mapping's choice.
        set_state(0, false, false);
        const auto us_undo = invoke("ctrl,z");
        delivered("us ctrl,z", us_undo, XK_z, ControlMask); ++cases;
        RequireChord(us_undo.presses.back().code == us_z, "us ctrl,z moved off the usual key");

        // Group, lock and keymap changes stop the chord and release only its keys.
        set_state(1, false, false);
        refused("group change before the first key", invoke("ctrl,z", 0, [&] { set_state(0, false, false); }),
                kExitTargetMismatch, "keyboard_state_changed"); ++cases;
        set_state(1, false, false);
        stopped("group change during hold", invoke("ctrl,z", 1000, {}, [&](const Press &press, pid_t) {
            if (press.symbol == XK_z) set_state(0, false, false);
        }), 2, "keyboard_state_changed"); ++cases;
        set_state(1, false, false);
        stopped("caps lock during hold", invoke("ctrl,shift,z", 1000, {}, [&](const Press &press, pid_t) {
            if (press.symbol == XK_Z) set_state(1, true, false);
        }), 3, "keyboard_state_changed"); ++cases;
        set_state(1, false, false);
        stopped("cancel during hold", invoke("ctrl,z", 1000, {}, [&](const Press &press, pid_t worker) {
            if (press.symbol == XK_z) kill(worker, SIGTERM);
        }), 2, "deadline_exceeded"); ++cases;
        // Rewrites one symbol of a key in every group; the rest of the keymap stays.
        auto remap = [&](KeyCode code, KeySym from, KeySym to) {
            int width = 0;
            KeySym *symbols = XGetKeyboardMapping(display, code, 1, &width);
            RequireChord(symbols != nullptr && width > 0, "cannot change fixture keymap");
            for (int index = 0; index < width; ++index) {
                if (symbols[index] == from) symbols[index] = to;
            }
            XChangeKeyboardMapping(display, code, width, symbols, 1);
            XFree(symbols);
            XSync(display, False);
        };
        set_state(1, false, false);
        stopped("keymap change during hold", invoke("ctrl,z", 1000, {}, [&](const Press &press, pid_t) {
            if (press.symbol == XK_z) remap(press.code, XK_z, XK_x);
        }), 2, "keyboard_mapping_changed"); ++cases;
        // Only the Shift level changes: unshifted the key still types z, but
        // ctrl,shift,z would reach the application as Ctrl+Shift+X.
        layout("us,de");
        set_state(1, false, false);
        const KeyCode de_z_code = de_z.presses.back().code;
        // The helper's input_progress must tell the caller what reached the target.
        auto progress = [&](const std::string &name, const Result &result, const std::string &fields) {
            RequireChord(result.output.find("\"event\":\"input_progress\"") != std::string::npos &&
                         result.output.find(fields) != std::string::npos,
                         name + ": input_progress lacks " + fields + ": " + describe(name, result));
        };
        const auto shift_level_before = invoke("ctrl,shift,z", 0, [&] {
            remap(de_z_code, XK_Z, XK_X);
            unsigned consumed = 0;
            KeySym lower = NoSymbol, upper = NoSymbol;
            XkbLookupKeySym(display, de_z_code, XkbBuildCoreState(0, 1), &consumed, &lower);
            XkbLookupKeySym(display, de_z_code, XkbBuildCoreState(ShiftMask, 1), &consumed, &upper);
            RequireChord(lower == XK_z && upper == XK_X, "fixture did not change only the Shift level");
        });
        refused("shift level change before the first key", shift_level_before, kExitTargetMismatch,
                "keyboard_mapping_changed"); ++cases;
        progress("shift level change before the first key", shift_level_before, "\"delivered\":0,");
        layout("us,de");
        set_state(1, false, false);
        const auto shift_level_hold = invoke("ctrl,shift,z", 1000, {}, [&](const Press &press, pid_t) {
            if (press.symbol == XK_Z) remap(press.code, XK_Z, XK_X);
        });
        stopped("shift level change during hold", shift_level_hold, 3, "keyboard_mapping_changed"); ++cases;
        progress("shift level change during hold", shift_level_hold, "\"released\":true");
        RequireChord(shift_level_hold.releases.front() - shift_level_hold.presses.back().at <
                     std::chrono::milliseconds(900), "hold was not cut short by the Shift level change");
        // Preflight refuses a key whose Shift level no longer holds the letter.
        layout("us,de");
        set_state(1, false, false);
        remap(de_z_code, XK_Z, XK_X);
        refused("shift level without the letter", invoke("ctrl,shift,z"), kExitUnsupportedText,
                "unsupported_keyboard_mapping"); ++cases;
        delivered("unshifted level still the letter", invoke("ctrl,z"), XK_z, ControlMask); ++cases;
        layout("us,de");
        set_state(1, false, false);

        // A modifier held outside the action is neither used nor released.
        const KeyCode shift = XKeysymToKeycode(display, XK_Shift_L);
        XTestFakeKeyEvent(display, shift, True, 0);
        XSync(display, False);
        refused("external shift", invoke("ctrl,z"), kExitTargetMismatch, "input_already_held"); ++cases;
        char keys[32]{};
        XQueryKeymap(display, keys);
        RequireChord(KeyIsDown(keys, shift), "external shift was released");
        XTestFakeKeyEvent(display, shift, False, 0);
        XSync(display, False);

        // Group, Caps Lock and Num Lock matrix. ru has no Latin letters in its
        // group: those chords are refused, never sent as Cyrillic or by group switch.
        struct Layout { const char *layouts; unsigned group; bool latin; };
        for (const auto &item : {Layout{"us", 0, true}, Layout{"us,de", 1, true}, Layout{"us,ru", 1, false}}) {
            layout(item.layouts);
            for (int locks = 0; locks < 4; ++locks) {
                const bool caps = (locks & 1) != 0, num = (locks & 2) != 0;
                set_state(item.group, caps, num);
                const auto before = state();
                const auto before_map = mapping();
                const std::string name = std::string(item.layouts) + " group " + std::to_string(item.group) +
                                         (caps ? " caps" : "") + (num ? " num" : "");
                if (item.latin) {
                    delivered(name + " ctrl,a", invoke("ctrl,a"), caps ? XK_A : XK_a, ControlMask);
                    delivered(name + " ctrl,shift,z", invoke("ctrl,shift,z"), caps ? XK_z : XK_Z, ControlMask | ShiftMask);
                } else {
                    refused(name + " ctrl,a", invoke("ctrl,a"), kExitUnsupportedText, "unsupported_keyboard_mapping");
                    refused(name + " ctrl,shift,z", invoke("ctrl,shift,z"), kExitUnsupportedText, "unsupported_keyboard_mapping");
                }
                delivered(name + " shift,end", invoke("shift,end"), XK_End, ShiftMask);
                delivered(name + " f5", invoke("f5"), XK_F5, 0);
                delivered(name + " ctrl,1", invoke("ctrl,1"), XK_1, ControlMask);
                delivered(name + " home", invoke("home"), XK_Home, 0);
                cases += 6;
                const auto after = state();
                RequireChord(after.group == before.group && after.locked_mods == before.locked_mods &&
                             mapping() == before_map, name + ": chord changed the group, locks or keymap");
            }
        }
        RequireChord(nothing_held(), "test left keys held");
        std::cout << "PASS: " << cases << " key chords kept their symbols across us/de/ru groups and lock states, "
                  << "refused unproducible keys before dispatch, and stopped on group/lock/keymap change\n";
        return 0;
    } catch (const std::exception &error) {
        std::cerr << "FAIL: " << error.what() << '\n';
        return 1;
    }
}
