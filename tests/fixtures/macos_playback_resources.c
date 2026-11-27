// Sample one fixture-owned process. Emit counts, never file paths or socket addresses.
#include <libproc.h>
#include <stdio.h>
#include <string.h>
#include <sys/proc_info.h>

int main(int argc, char **argv) {
    int pid;
    char extra;
    if (argc != 2 || sscanf(argv[1], "%d%c", &pid, &extra) != 1 || pid <= 0) {
        return 1;
    }

    struct proc_fdinfo descriptors[4096];
    int bytes = proc_pidinfo(pid, PROC_PIDLISTFDS, 0, descriptors, sizeof(descriptors));
    if (bytes <= 0 || (size_t)bytes >= sizeof(descriptors) || bytes % sizeof(descriptors[0])) {
        return 1;
    }
    size_t total_fds = (size_t)bytes / sizeof(descriptors[0]);
    size_t sockets = 0;
    for (size_t i = 0; i < total_fds; ++i) {
        sockets += descriptors[i].proc_fdtype == PROX_FDTYPE_SOCKET;
    }

    uint64_t threads[1024];
    bytes = proc_pidinfo(pid, PROC_PIDLISTTHREADS, 0, threads, sizeof(threads));
    if (bytes <= 0 || (size_t)bytes >= sizeof(threads) || bytes % sizeof(threads[0])) {
        return 1;
    }
    size_t total_threads = (size_t)bytes / sizeof(threads[0]);
    size_t writers = 0, readers = 0, audio_workers = 0, connections = 0;
    for (size_t i = 0; i < total_threads; ++i) {
        struct proc_threadinfo thread;
        if (proc_pidinfo(pid, PROC_PIDTHREADINFO, threads[i], &thread, sizeof(thread)) != sizeof(thread)) {
            // A thread may retire in the middle of the snapshot. Retry the complete sample.
            return 1;
        }
        writers += strcmp(thread.pth_name, "vivi-media") == 0;
        readers += strncmp(thread.pth_name, "vivid-track-reader-", strlen("vivid-track-reader-")) == 0;
        connections += strcmp(thread.pth_name, "vivid-1.5-connection") == 0;
        audio_workers += strcmp(thread.pth_name, "vivi-audio") == 0;
    }
    printf("{\"fds\":%zu,\"sockets\":%zu,\"threads\":%zu,\"writers\":%zu,"
           "\"readers\":%zu,\"audio_workers\":%zu,\"connections\":%zu}\n",
           total_fds, sockets, total_threads, writers, readers, audio_workers, connections);
    return 0;
}
