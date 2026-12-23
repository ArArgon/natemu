/* slice3_expected.hot: the slice-3 hot loop (kick_programs.HOT) from RAX RCX RDX: prints RAX and RDX at its end. */
#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
int main(int argc, char **argv) {
    uint64_t a = strtoull(argv[1], 0, 0), n = strtoull(argv[2], 0, 0), d = strtoull(argv[3], 0, 0);
    for (; n; n--) { a += n; d ^= a; d = d << 7 | d >> 57; }     /* add rax, rcx; xor rdx, rax; rol rdx, 7; dec rcx; jnz */
    printf("%llu %llu\n", (unsigned long long)a, (unsigned long long)d);
    return 0;
}
