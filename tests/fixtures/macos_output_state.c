// Read the CoreAudio output-running flag for one fixture-owned PID.
#include <CoreAudio/CoreAudio.h>
#include <stdio.h>
#include <unistd.h>

int main(int argc, char **argv) {
    pid_t pid;
    char extra;
    if (argc != 2 || sscanf(argv[1], "%d%c", &pid, &extra) != 1 || pid <= 0) {
        return 1;
    }

    AudioObjectPropertyAddress property = {
        kAudioHardwarePropertyTranslatePIDToProcessObject,
        kAudioObjectPropertyScopeGlobal,
        kAudioObjectPropertyElementMain
    };
    AudioObjectID process = kAudioObjectUnknown;
    UInt32 size = sizeof(process);
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &property, sizeof(pid), &pid,
                                   &size, &process) != noErr) {
        return 1;
    }
    UInt32 active = 0;
    if (process != kAudioObjectUnknown) {
        property.mSelector = kAudioProcessPropertyIsRunningOutput;
        size = sizeof(active);
        if (AudioObjectGetPropertyData(process, &property, 0, NULL, &size, &active) != noErr) {
            return 1;
        }
    }
    puts(active ? "playing" : "idle");
    return 0;
}
