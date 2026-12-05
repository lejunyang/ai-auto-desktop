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
    const std::vector<std::uint32_t> corrected_text{'A','a','b'};
    const auto corrected = TimedTypingPlan::Parse("2 18 5\n0 100 0 65\n200 100 1 115\n400 100 2 8\n600 100 3 97\n800 100 0 98\n", corrected_text);
    assert(corrected && corrected->typo == 1);
    assert(!TimedTypingPlan::Parse("2 18 5\n0 100 0 65\n200 100 1 115\n400 100 2 9\n600 100 3 97\n800 100 0 98\n", corrected_text));
    for (char verdict : {'g','x'}) {
        int descriptors[2];
        assert(pipe(descriptors) == 0);
        const int saved = dup(STDIN_FILENO);
        assert(saved >= 0 && dup2(descriptors[0], STDIN_FILENO) >= 0);
        close(descriptors[0]);
        const std::string ack = std::string("ack token 0 250 ") + verdict + "\n";
        assert(write(descriptors[1], ack.data(), ack.size()) == static_cast<ssize_t>(ack.size()));
        close(descriptors[1]);
        auto confirmation = TypingMs(0);
        char received = 0;
        assert(ValidateSegment("token",0,UINT64_MAX,[]() -> std::string_view {return {};},1,false,&confirmation,&received).empty());
        assert(confirmation == TypingMs(250) && received == verdict);
        assert(dup2(saved,STDIN_FILENO) >= 0);
        close(saved);
    }
    std::cout << "PASS: versioned typing plan, bounds, text binding and delayed lower bounds" << std::endl;
}
