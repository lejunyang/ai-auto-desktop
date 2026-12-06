// Offline protocol validation: deliberately does not open an X display.
#define main aad_xtest_helper_main
#include "../../plugins/linux_atspi/x11_xtest_helper.cpp"
#undef main

#include <stdexcept>

int main() {
    try {
        for (unsigned button = 4; button <= 7; ++button) {
            const auto plan = TimedScrollPlan::Parse("20 30 " + std::to_string(button) + " 3\n32\n33\n");
            if (!plan || plan->button != button || plan->notches != 3 || plan->DurationMs() != 65)
                throw std::runtime_error("direction, detents or timing changed in the pipe");
        }
        if (!TimedScrollPlan::Parse("20 30 5 1\n")) throw std::runtime_error("single detent rejected");
        std::string maximum = "20 30 5 30\n";
        for (unsigned i = 1; i < 30; ++i) maximum += "90\n";
        const auto plan = TimedScrollPlan::Parse(maximum);
        if (!plan || plan->DurationMs() != 2610) throw std::runtime_error("bounded plan rejected");
        for (const auto *bad : {"20 30 1 3 32 33", "20 30 8 1", "20 30 5 0", "20 30 5 31",
                               "20 30 5 -1", "20 30 5 3 32", "20 30 5 3 12 32", "20 30 5 3 32 91",
                               "20 30 5 3 32 -1", "20 30 5 1 32", "20 30 5 1 trailing"}) {
            if (TimedScrollPlan::Parse(bad)) throw std::runtime_error("malformed plan accepted");
        }
        std::cout << "PASS: 6 valid and 11 invalid wheel plans without a display" << std::endl;
        return 0;
    } catch (const std::exception &error) {
        std::cerr << error.what() << std::endl;
        return 1;
    }
}
