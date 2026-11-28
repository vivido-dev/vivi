// Read the CoreAudio output-running flag for one fixture-owned PID.
#include <CoreAudio/CoreAudio.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

// Match the default device against this process's output-scoped device list.
static int print_output_transport(AudioObjectID process) {
    AudioObjectPropertyAddress property = {kAudioHardwarePropertyDefaultOutputDevice,
                                           kAudioObjectPropertyScopeGlobal,
                                           kAudioObjectPropertyElementMain};
    AudioObjectID device;
    UInt32 size = sizeof(device);
    if (AudioObjectGetPropertyData(kAudioObjectSystemObject, &property, 0, NULL,
                                   &size, &device) != noErr || device == kAudioObjectUnknown) {
        return 1;
    }
    property.mSelector = kAudioProcessPropertyDevices;
    property.mScope = kAudioObjectPropertyScopeOutput;
    AudioObjectID devices[64];
    if (AudioObjectGetPropertyDataSize(process, &property, 0, NULL, &size) != noErr ||
        size > sizeof(devices) || size % sizeof(devices[0]) != 0 ||
        AudioObjectGetPropertyData(process, &property, 0, NULL, &size, devices) != noErr) {
        return 1;
    }
    for (size_t i = 0; i < size / sizeof(devices[0]); ++i) {
        if (devices[i] == device) {
            UInt32 transport;
            property.mSelector = kAudioDevicePropertyTransportType;
            property.mScope = kAudioObjectPropertyScopeGlobal;
            size = sizeof(transport);
            if (AudioObjectGetPropertyData(device, &property, 0, NULL, &size, &transport) != noErr) {
                return 1;
            }
            printf("%08x\n", (unsigned)transport);
            return 0;
        }
    }
    puts("other-device");
    return 0;
}

int main(int argc, char **argv) {
    pid_t pid;
    char extra;
    int transport = argc == 3 && strcmp(argv[2], "--default-transport") == 0;
    if ((argc != 2 && !transport) || sscanf(argv[1], "%d%c", &pid, &extra) != 1 || pid <= 0) {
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
    if (active && transport) {
        return print_output_transport(process);
    }
    puts(active ? "playing" : "idle");
    return 0;
}
