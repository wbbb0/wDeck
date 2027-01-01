/* Standalone user-level identity check. No authority, registration or actions. */
#define POLKIT_AGENT_I_KNOW_API_IS_SUBJECT_TO_CHANGE
#include <polkitagent/polkitagent.h>
#include <unistd.h>

int main(int argc, char **argv)
{
    if (argc != 1 || getuid() == 0 || getuid() != geteuid())
        return 2;

    GTestDBus *test = g_test_dbus_new(G_TEST_DBUS_NONE);
    g_test_dbus_up(test);
    const char *address = g_test_dbus_get_bus_address(test);
    if (!address || !g_setenv("DBUS_SYSTEM_BUS_ADDRESS", address, TRUE))
        return 1;

    GDBusConnection *bus = g_bus_get_sync(G_BUS_TYPE_SYSTEM, NULL, NULL);
    if (!bus)
        return 1;
    PolkitSubject *sender = polkit_system_bus_name_new(g_dbus_connection_get_unique_name(bus));
    PolkitSubject *resolved = polkit_system_bus_name_get_process_sync(
        POLKIT_SYSTEM_BUS_NAME(sender), NULL, NULL);
    PolkitSubject *self = polkit_unix_process_new_for_owner(getpid(), 0, getuid());
    guint64 start = polkit_unix_process_get_start_time(POLKIT_UNIX_PROCESS(self));
    gboolean matched = POLKIT_IS_UNIX_PROCESS(resolved) && start > 0 &&
        polkit_unix_process_get_pid(POLKIT_UNIX_PROCESS(resolved)) == getpid() &&
        polkit_unix_process_get_uid(POLKIT_UNIX_PROCESS(resolved)) == (gint)getuid() &&
        polkit_unix_process_get_start_time(POLKIT_UNIX_PROCESS(resolved)) == start &&
        g_type_is_a(POLKIT_AGENT_TYPE_LISTENER, G_TYPE_OBJECT) &&
        g_type_is_a(POLKIT_AGENT_TYPE_SESSION, G_TYPE_OBJECT);

    g_object_unref(self);
    g_clear_object(&resolved);
    g_object_unref(sender);
    g_object_unref(bus);
    g_test_dbus_down(test);
    g_object_unref(test);
    if (!matched)
        return 1;
    g_print("Private bus: own PID, UID, start time and polkit agent types verified\n");
    return 0;
}
