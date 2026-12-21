#include <cstdio>
int main() {
    std::puts("ready");
    std::fflush(stdout);
    unsigned n;
    while (std::scanf("%u", &n) == 1) {
        std::puts(n >= 128 ? "hit" : "idle");
        std::fflush(stdout);
    }
}
