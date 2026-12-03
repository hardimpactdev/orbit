#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (getuid() == 0 || geteuid() == 0)
        return 2;
    if (argc == 2 && strcmp(argv[1], "--version") == 0) {
        printf("Orbit 0.%d.0\n", BUILD);
        return 0;
    }
    if (argc == 3 && strcmp(argv[1], "self-update") == 0 && strcmp(argv[2], "--help") == 0)
        return 0;
    return 1;
}
