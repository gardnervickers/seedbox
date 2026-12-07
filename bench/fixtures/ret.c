/* ret MODE N: one call/return chain of chain.S per launch (measurement only).
 *
 * seedbox-bench fixture. chain.S is the shadow-stack campaign's chain bench;
 * this driver replaces its main.c, which took the best of five repetitions
 * (selection the runner's statistics must not see), with one timed run inside
 * the window.h markers. MODE is A, B, C, D, E, F, G, fibA, fibC or walk; N is
 * the loop count (fib depth for fibA/fibC, walks for walk). */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "window.h"

extern long run_A(long), run_B(long), run_C(long), run_D(long), run_fibA(long), run_fibC(long),
    run_walk(long), run_E(long), run_F(long), run_G(long);

static const struct {
    const char *name;
    long (*fn)(long);
} chains[] = {
    {"A", run_A}, {"B", run_B}, {"C", run_C}, {"D", run_D}, {"E", run_E}, {"F", run_F},
    {"G", run_G}, {"fibA", run_fibA}, {"fibC", run_fibC}, {"walk", run_walk},
};

int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: ret MODE N\n");
        return 2;
    }
    for (size_t i = 0; i < sizeof chains / sizeof *chains; i++) {
        if (strcmp(chains[i].name, argv[1])) continue;
        long n = atol(argv[2]);
        bench_mark("bench.start");
        uint64_t t0 = bench_now_ns();
        long check = chains[i].fn(n);
        uint64_t t1 = bench_now_ns();
        bench_mark("bench.end");
        printf("ret %s %ld wall_ns=%llu check=%ld\n", argv[1], n, (unsigned long long)(t1 - t0), check);
        return 0;
    }
    fprintf(stderr, "unknown chain %s\n", argv[1]);
    return 2;
}
