/*
 * Colima's bundled Linux environment relay. Rebuild both static artifacts
 * from the repository root with Zig 0.17.1:
 *
 *   cd crates/barge-containers/src/transport
 *   for arch in x86_64 aarch64; do
 *     zig cc -target "$arch-linux-musl" -std=c11 -Oz -static -s \
 *       -ffunction-sections -fdata-sections -Wl,--gc-sections \
 *       -o "env_relay-$arch.elf" env_relay.c
 *   done
 *
 * `effigy containers:relay-check` runs this recipe into a temporary directory
 * and compares both outputs byte-for-byte with the committed artifacts.
 *
 * Stdin starts with a little-endian 64-bit byte count, then NUL-separated
 * KEY=VALUE entries. Leave the rest of stdin untouched for the workload.
 */
#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int read_exact(void *buffer, size_t remaining)
{
    unsigned char *next = buffer;
    while (remaining != 0) {
        size_t chunk = remaining < 65536 ? remaining : 65536;
        ssize_t n = read(STDIN_FILENO, next, chunk);
        if (n < 0 && errno == EINTR)
            continue;
        if (n <= 0)
            return -1;
        next += (size_t)n;
        remaining -= (size_t)n;
    }
    return 0;
}

static int load_environment(void)
{
    unsigned char header[8];
    if (read_exact(header, sizeof header) != 0)
        return -1;

    uint64_t size = 0;
    for (size_t i = sizeof header; i > 0; --i)
        size = (size << 8) | header[i - 1];
    if (size == 0 || size > PTRDIFF_MAX)
        return -1;

    char *frame = malloc((size_t)size);
    if (frame == NULL)
        return -1;
    int result = -1;
    if (read_exact(frame, (size_t)size) == 0 && frame[size - 1] == '\0') {
        char *end = frame + size;
        char *entry = frame;
        while (entry < end) {
            char *next = entry + strlen(entry) + 1;
            char *equals = strchr(entry, '=');
            if (equals == NULL)
                break;
            *equals = '\0';
            if (setenv(entry, equals + 1, 1) != 0)
                break;
            entry = next;
        }
        if (entry == end)
            result = 0;
    }
    free(frame);
    return result;
}

int main(int argc, char **argv)
{
    /* Only the public executable was staged. Remove it before reading stdin. */
    if (argc >= 3 && unlink(argv[0]) == 0 &&
        (argv[1][0] == '\0' || chdir(argv[1]) == 0) &&
        load_environment() == 0) {
        execvp(argv[2], &argv[2]);
    }
    static const char error[] = "barge environment relay failed\n";
    (void)write(STDERR_FILENO, error, sizeof error - 1);
    return 125;
}
