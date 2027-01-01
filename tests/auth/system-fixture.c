/* Disposable private service. No component, installer or credential operations. */
#include "agent.h"
#include <sys/stat.h>
#include <unistd.h>

#define SERVICE "org.wdeck.System1"
#define OBJECT "/org/wdeck/System1"
#define METHOD(name) "<method name='" name "'><arg type='ay'/><arg type='ay'/>" \
    "<arg type='ay' direction='out'/><arg type='ay' direction='out'/>" \
    "<arg type='y' direction='out'/></method>"

static void request(GDBusConnection *bus, const char *sender, const char *path,
                    const char *interface, const char *method, GVariant *args,
                    GDBusMethodInvocation *call, gpointer data)
{
    g_autoptr(GVariant) id = g_variant_get_child_value(args, 0);
    g_autoptr(GVariant) target = g_variant_get_child_value(args, 1);
    gsize size;
    const guint8 *bytes = g_variant_get_fixed_array(id, &size, 1);
    g_assert_cmpuint(size, ==, 16);
    gboolean deny = bytes[0] == 0x44;
    guint8 state = deny ? 4 : 5;
    if (g_str_equal(method, "Apply")) {
        PolkitSubject *subject = polkit_system_bus_name_new(sender);
        PolkitDetails *details = polkit_details_new();
        char *op = g_strnfill(32, '1'), *digest = g_strnfill(64, '2');
        polkit_details_insert(details, "wdeck.operation", op);
        polkit_details_insert(details, "wdeck.target", digest);
        GError *error = NULL;
        PolkitAuthorizationResult *result = polkit_authority_check_authorization_sync(
            data, subject, deny ? "org.wdeck.test.active-only" : "org.wdeck.system.apply", details,
            POLKIT_CHECK_AUTHORIZATION_FLAGS_ALLOW_USER_INTERACTION, NULL, &error);
        g_assert_no_error(error);
        g_assert_false(polkit_authorization_result_get_is_authorized(result));
        g_assert_cmpint(polkit_authorization_result_get_dismissed(result), ==, !deny);
        g_assert_false(polkit_authorization_result_get_is_challenge(result));
        g_object_unref(result);
        g_object_unref(subject);
        g_object_unref(details);
        g_free(op);
        g_free(digest);
    }
    gboolean wrong_binding = bytes[0] == 0x33;
    g_dbus_method_invocation_return_value(call, g_variant_new("(@ay@ayy)", id,
        wrong_binding ? id : target, state));
}

static void serve(void)
{
    GError *error = NULL;
    GDBusConnection *bus = g_bus_get_sync(G_BUS_TYPE_SYSTEM, NULL, &error);
    g_assert_no_error(error);
    PolkitAuthority *authority = polkit_authority_get_sync(NULL, &error);
    g_assert_no_error(error);
    const char xml[] = "<node><interface name='" SERVICE "'>"
        METHOD("Apply") METHOD("Status") METHOD("Cancel") "</interface></node>";
    GDBusNodeInfo *node = g_dbus_node_info_new_for_xml(xml, &error);
    g_assert_no_error(error);
    const GDBusInterfaceVTable vtable = {.method_call = request};
    g_dbus_connection_register_object(bus, OBJECT, node->interfaces[0], &vtable,
                                      authority, NULL, &error);
    g_assert_no_error(error);
    g_bus_own_name_on_connection(bus, SERVICE, G_BUS_NAME_OWNER_FLAGS_NONE,
                                 NULL, NULL, NULL, NULL);
    g_main_loop_run(g_main_loop_new(NULL, FALSE));
}

static void check(guint8 first, guint8 digest, guint expected)
{
    guint8 id[16], target[32];
    memset(id, 0x11, sizeof id);
    memset(target, digest, sizeof target);
    id[0] = first;
    Agent *agent = wd_open(id, target);
    g_assert_nonnull(agent);
    Event event = {0};
    while (!wd_next(agent, &event))
        g_usleep(1000);
    g_assert_cmpuint(event.kind, ==, expected);
    if (expected != RECEIPT) {
        if (expected == OFFER)
            g_assert_cmpuint(event.value, ==, 1);
        /* Do not choose an identity or start a PAM conversation. */
        g_assert_cmpuint(wd_reconcile(agent, TRUE), ==, 5);
    } else {
        g_assert_cmpuint(event.value, ==, 4);
        g_assert_false(wd_next(agent, &event));
    }
    wd_free(agent);
    g_assert_cmpuint(wd_status(id, target), ==, first == 0x44 ? 4 : 5);
}

int main(void)
{
    if (g_strcmp0(g_getenv("DBUS_SYSTEM_BUS_ADDRESS"), "unix:path=/run/auth-test-bus"))
        return 2;
    if (getuid() == 0) {
        serve();
        return 1;
    }
    struct stat test, standard;
    g_assert_cmpint(stat("/run/auth-test-bus", &test), ==, 0);
    g_assert_cmpint(stat("/run/dbus/system_bus_socket", &standard), ==, 0);
    g_assert_true(S_ISSOCK(test.st_mode) && test.st_ino == standard.st_ino &&
                  test.st_dev == standard.st_dev);
    g_setenv("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/run/dbus/system_bus_socket", TRUE);
    check(0x11, 0x22, OFFER);
    check(0x12, 0x22, 0);
    check(0x11, 0x23, 0);
    check(0x44, 0x22, RECEIPT);
    guint8 id[16] = {0x33}, target[32] = {0};
    g_assert_cmpuint(wd_status(id, target), ==, 0);
    g_print("Native challenge bound to operation and target, cancelled without PAM\n");
    return 0;
}
