/* Deterministic scalar workload. No file access in the timed region. */
#define _POSIX_C_SOURCE 200809L
#include <stdint.h>
#include <stdio.h>
#include <time.h>

static uint64_t now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec*1000000000 + t.tv_nsec;
}

int main(void) {
    uint32_t x = 1;
    for (int run=0;run<6;++run) {
        uint64_t start = now();
        for (unsigned i=0;i<10000000;++i) {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
        }
        printf("scalar %u %llu\n", x, (unsigned long long)(now()-start));
    }
    return 0;
}
