cmake_minimum_required(VERSION 3.18)
project(unfr0zen-thread-host LANGUAGES C CXX)
add_subdirectory("${OT_SOURCE}" openthread)
target_sources(ot-daemon PRIVATE ../host-sleep.cpp ../host-cli.cpp)
# Room for main.c's own user commands beside the nest-* set.
target_compile_definitions(ot-config INTERFACE OPENTHREAD_CONFIG_CLI_MAX_USER_CMD_ENTRIES=2)
# The record of Matter's pairing service, whose entries include a name of up to 32 bytes.
target_compile_definitions(ot-config INTERFACE OPENTHREAD_CONFIG_SRP_CLIENT_BUFFERS_TXT_BUFFER_SIZE=255)
# Matter is on IPv6 alone: no look for an IPv4 address of a name that has no IPv6 one.
target_compile_definitions(ot-config INTERFACE OPENTHREAD_CONFIG_DNS_CLIENT_NAT64_ENABLE=0)
# Half an hour between looks at a child's link to its parent, each of which wakes a sleepy end device.
target_compile_definitions(ot-config INTERFACE OPENTHREAD_CONFIG_PARENT_SEARCH_CHECK_INTERVAL=1800)
set_property(
    SOURCE "${OT_SOURCE}/src/posix/main.c" TARGET_DIRECTORY ot-daemon
    APPEND
    PROPERTY COMPILE_DEFINITIONS otSysMainloopPoll=nestThreadMainloopPoll otSysMainloopUpdate=nestThreadMainloopUpdate
)
# The daemon build initializes the CLI from the platform's system.cpp, not main.c.
set_property(
    SOURCE "${OT_SOURCE}/src/posix/platform/system.cpp" TARGET_DIRECTORY openthread-posix
    APPEND
    PROPERTY COMPILE_DEFINITIONS otCliInit=nestThreadCliInit platformRadioUpdateFdSet=nestThreadRadioUpdateFdSet
)
set_property(
    SOURCE "${OT_SOURCE}/src/posix/platform/alarm.cpp" TARGET_DIRECTORY openthread-posix
    APPEND
    PROPERTY COMPILE_DEFINITIONS clock_gettime=nestThreadClock
)
