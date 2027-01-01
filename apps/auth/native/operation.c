#include "agent.h"
#include <unistd.h>

#define SERVICE "org.wdeck.System1"
#define OBJECT "/org/wdeck/System1"
#define BUS "org.freedesktop.DBus"
#define QUERY_MS 3000

static GVariant *bus_call(Operation *op, const char *method, GVariant *args, const char *type)
{
    return g_dbus_connection_call_sync(op->bus, BUS, "/org/freedesktop/DBus", BUS,
        method, args, G_VARIANT_TYPE(type), G_DBUS_CALL_FLAGS_NONE, QUERY_MS, NULL, NULL);
}

/* Pin the unique owner for this attempt. Never follow a replacement mid-request. */
gboolean connect_service(Operation *op, const guint8 *id, const guint8 *target)
{
    const char *address = g_getenv("DBUS_SYSTEM_BUS_ADDRESS");
    if (getuid() == 0 || getuid() != geteuid() ||
        (address && !g_str_equal(address, "unix:path=/run/dbus/system_bus_socket")))
        return FALSE;
    op->bus = g_bus_get_sync(G_BUS_TYPE_SYSTEM, NULL, NULL);
    if (!op->bus)
        return FALSE;
    g_dbus_connection_set_exit_on_close(op->bus, FALSE);
    g_autoptr(GVariant) owner = bus_call(op, "GetNameOwner",
        g_variant_new("(s)", SERVICE), "(s)");
    if (!owner) {
        g_autoptr(GVariant) start = bus_call(op, "StartServiceByName",
            g_variant_new("(su)", SERVICE, 0u), "(u)");
        if (!start)
            return FALSE;
        owner = bus_call(op, "GetNameOwner", g_variant_new("(s)", SERVICE), "(s)");
        if (!owner)
            return FALSE;
    }
    g_variant_get(owner, "(s)", &op->owner);
    g_autoptr(GVariant) uid = bus_call(op, "GetConnectionUnixUser",
        g_variant_new("(s)", op->owner), "(u)");
    guint32 user;
    if (!uid)
        return FALSE;
    g_variant_get(uid, "(u)", &user);
    if (user != 0)
        return FALSE;
    g_autoptr(GVariant) pid = bus_call(op, "GetConnectionUnixProcessID",
        g_variant_new("(s)", op->owner), "(u)");
    if (!pid)
        return FALSE;
    g_variant_get(pid, "(u)", &op->owner_pid);
    if (!op->owner_pid)
        return FALSE;
    memcpy(op->id, id, sizeof op->id);
    memcpy(op->target, target, sizeof op->target);
    return TRUE;
}

void disconnect_service(Operation *op)
{
    g_clear_pointer(&op->owner, g_free);
    g_clear_object(&op->bus);
}

static GVariant *binding(Operation *op)
{
    return g_variant_new("(@ay@ay)",
        g_variant_new_fixed_array(G_VARIANT_TYPE_BYTE, op->id, sizeof op->id, 1),
        g_variant_new_fixed_array(G_VARIANT_TYPE_BYTE, op->target, sizeof op->target, 1));
}

guint8 receipt(Operation *op, GVariant *reply)
{
    if (!reply || !g_variant_is_of_type(reply, G_VARIANT_TYPE("(ayayy)")))
        return 0;
    g_autoptr(GVariant) id = g_variant_get_child_value(reply, 0);
    g_autoptr(GVariant) target = g_variant_get_child_value(reply, 1);
    gsize n, m;
    const void *bytes = g_variant_get_fixed_array(id, &n, 1);
    const void *digest = g_variant_get_fixed_array(target, &m, 1);
    if (n != sizeof op->id || m != sizeof op->target ||
        memcmp(bytes, op->id, n) || memcmp(digest, op->target, m))
        return 0;
    guint8 state;
    g_variant_get_child(reply, 2, "y", &state);
    return state <= 7 ? state : 0;
}

guint8 query(Operation *op, gboolean cancel)
{
    g_autoptr(GVariant) reply = g_dbus_connection_call_sync(op->bus, op->owner, OBJECT,
        SERVICE, cancel ? "Cancel" : "Status", binding(op), G_VARIANT_TYPE("(ayayy)"),
        G_DBUS_CALL_FLAGS_NO_AUTO_START, QUERY_MS, NULL, NULL);
    return receipt(op, reply);
}

void apply(Operation *op, GCancellable *cancel, GAsyncReadyCallback completed, gpointer data)
{
    g_dbus_connection_call(op->bus, op->owner, OBJECT, SERVICE, "Apply",
        binding(op), G_VARIANT_TYPE("(ayayy)"), G_DBUS_CALL_FLAGS_NO_AUTO_START,
        G_MAXINT, cancel, completed, data);
}

guint8 wd_status(const guint8 *id, const guint8 *target)
{
    Operation op = {0};
    guint8 result = connect_service(&op, id, target) ? query(&op, FALSE) : 0;
    disconnect_service(&op);
    return result;
}
