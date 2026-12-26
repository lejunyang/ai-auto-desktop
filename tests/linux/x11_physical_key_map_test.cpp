// No display or input: exercise refreshed-map bounds before indexing a modifier.
#define main aad_xtest_helper_main
#include "../../plugins/linux_atspi/x11_xtest_helper.cpp"
#undef main

int main() {
    XkbDescRec descriptor{};
    XkbClientMapRec map{};
    unsigned char modifiers[31]{};
    descriptor.min_key_code = 20;
    descriptor.max_key_code = 30;
    descriptor.map = &map;
    if (PhysicalShift(nullptr, 20) || PhysicalShift(&descriptor, 20)) return 1;
    if (ModifierBits(nullptr, 20) != 0 || ModifierBits(&descriptor, 20) != 0) return 1;
    if (TranslatedSymbol(nullptr, 20, 0, 0) != NoSymbol || TranslatedSymbol(&descriptor, 20, 0, 0) != NoSymbol) return 1;
    map.modmap = modifiers;
    modifiers[20] = ShiftMask;
    modifiers[30] = ShiftMask;
    if (!PhysicalShift(&descriptor, 20) || !PhysicalShift(&descriptor, 30) ||
        PhysicalShift(&descriptor, 19) || PhysicalShift(&descriptor, 31) ||
        PhysicalShift(&descriptor, 255)) return 1;
    modifiers[25] = ControlMask;
    if (ModifierBits(&descriptor, 25) != ControlMask || ModifierBits(&descriptor, 19) != 0 ||
        ModifierBits(&descriptor, 31) != 0 || ModifierBits(&descriptor, 255) != 0) return 1;
    descriptor.max_key_code = 19;
    if (PhysicalShift(&descriptor, 20) || ModifierBits(&descriptor, 25) != 0) return 1;
    std::cout << "PASS: refreshed physical modifier maps reject missing and out-of-range entries\n";
    return 0;
}
