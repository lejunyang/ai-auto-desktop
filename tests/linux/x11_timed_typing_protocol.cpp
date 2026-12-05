#define main aad_helper_main
#include "../../plugins/linux_atspi/x11_xtest_helper.cpp"
#undef main
#include <cassert>

int main() {
    const std::vector<std::uint32_t> text{'A', 'a', '!'};
    const auto plan = TimedTypingPlan::Parse("2 18 3\n0 115 0 65\n231 116 0 97\n416 125 0 33\n", text);
    assert(plan && plan->seed == 18 && plan->strokes.size() == 3);
    const auto start = TypingClock::time_point{};
    assert(TypingDue(start, start, *plan, 0) == start);
    assert(TypingDue(start, start, *plan, 1) == start + TypingMs(231));
    // A late first press shifts the next interval; it never catches up in a burst.
    assert(TypingDue(start, start + TypingMs(400), *plan, 1) == start + TypingMs(631));
    for (const auto *body : {
        "1 18 3\n0 115 0 65\n231 116 0 97\n416 125 0 33\n",
        "2 18 2\n0 115 0 65\n231 116 0 97\n",
        "2 18 3\n1 115 0 65\n231 116 0 97\n416 125 0 33\n",
        "2 18 3\n0 301 0 65\n231 116 0 97\n416 125 0 33\n",
        "2 18 3\n0 115 0 65\n231 116 0 98\n416 125 0 33\n",
        "2 18 3\n0 115 0 65\n231 116 0 97\n231 125 0 33\n",
        "2 18 3\n0 115 1 65\n231 116 0 97\n416 125 0 33\n",
        "2 18 3\n0 115 0 65\n231 116 0 97\n416 125 0 33\nextra",
    }) assert(!TimedTypingPlan::Parse(body, text));
    std::cout << "PASS: versioned typing plan, bounds, text binding and delayed lower bounds" << std::endl;
}
