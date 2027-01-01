/* Stands in for libatomic.so.1 where a Linux system has none (a stock Ubuntu 24.04 has it only once a C compiler is
 * installed): Node asks it for this one function, always for eight bytes, and doesn't start without it.
 * build.rs builds it into the client, which writes it beside its own Node only on such a system (src/usage.rs).
 * Any other size stops Node, which is reported, instead of answering wrong. */
#include <stdint.h>

#define SAME_SIZE(T) \
    case sizeof(T):  \
        return __atomic_compare_exchange_n((T *)at, (T *)expected, *(T *)desired, 0, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST)

/* Under a name of its own in C, since the compiler has a built-in of this one. */
_Bool exchange(__SIZE_TYPE__ size, void *at, void *expected, void *desired, int stored, int not_stored)
    __asm__("__atomic_compare_exchange");

_Bool exchange(__SIZE_TYPE__ size, void *at, void *expected, void *desired, int stored, int not_stored) {
    (void)stored;
    (void)not_stored; /* The strongest order serves any asked for. */
    switch (size) {
        SAME_SIZE(uint8_t);
        SAME_SIZE(uint16_t);
        SAME_SIZE(uint32_t);
        SAME_SIZE(uint64_t);
    }
    __builtin_trap();
}
