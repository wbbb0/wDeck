/* Private test only. The only possible response to a challenge is dismissal. */
#define POLKIT_AGENT_I_KNOW_API_IS_SUBJECT_TO_CHANGE
#include <polkitagent/polkitagent.h>
#include <stdio.h>
#include <unistd.h>

#define ACTION "org.wdeck.test.challenge"
#define ACTIVE_ONLY "org.wdeck.test.active-only"
#define IFACE "org.wdeck.Test"
#define OBJECT "/org/wdeck/Test"
#define INTERACT POLKIT_CHECK_AUTHORIZATION_FLAGS_ALLOW_USER_INTERACTION

/* The separate, unprivileged service takes no subject or action parameters. */
static void request(GDBusConnection *connection, const char *sender, const char *path,
                    const char *interface, const char *method, GVariant *args,
                    GDBusMethodInvocation *call, gpointer data)
{
    GError *error = NULL;
    PolkitSubject *name = polkit_system_bus_name_new(sender);
    PolkitSubject *subject = name;
    if (g_str_equal(method, "Process")) {
        subject = polkit_system_bus_name_get_process_sync(POLKIT_SYSTEM_BUS_NAME(name),
                                                          NULL, &error);
        g_assert_no_error(error);
        g_assert_nonnull(subject);
    }
    PolkitAuthorizationResult *result = polkit_authority_check_authorization_sync(
        data, subject, ACTION, NULL, INTERACT, NULL, &error);
    g_assert_no_error(error);
    g_assert_false(polkit_authorization_result_get_is_authorized(result));
    g_dbus_method_invocation_return_value(call, g_variant_new("(bb)",
        polkit_authorization_result_get_is_challenge(result),
        polkit_authorization_result_get_dismissed(result)));
    g_object_unref(result);
    if (subject != name)
        g_object_unref(subject);
    g_object_unref(name);
}

static void serve(int ready)
{
    const char xml[] =
        "<node><interface name='" IFACE "'>"
        "<method name='Process'><arg type='b' direction='out'/><arg type='b' direction='out'/></method>"
        "<method name='Bus'><arg type='b' direction='out'/><arg type='b' direction='out'/></method>"
        "</interface></node>";
    const GDBusInterfaceVTable vtable = { .method_call = request };
    GError *error = NULL;
    GDBusConnection *bus = g_bus_get_sync(G_BUS_TYPE_SYSTEM, NULL, &error);
    g_assert_no_error(error);
    PolkitAuthority *authority = polkit_authority_get_sync(NULL, &error);
    g_assert_no_error(error);
    GDBusNodeInfo *node = g_dbus_node_info_new_for_xml(xml, &error);
    g_assert_no_error(error);
    g_dbus_connection_register_object(bus, OBJECT, node->interfaces[0], &vtable,
                                      authority, NULL, &error);
    g_assert_no_error(error);
    dprintf(ready, "%s", g_dbus_connection_get_unique_name(bus));
    close(ready);
    g_main_loop_run(g_main_loop_new(NULL, FALSE));
}

typedef struct {
    PolkitAgentListener parent;
    int started, finished;
    GCancellable *cancel_check;
    gboolean cancelled;
} Probe;
typedef PolkitAgentListenerClass ProbeClass;
G_DEFINE_TYPE(Probe, probe, POLKIT_AGENT_TYPE_LISTENER)

static void dismiss(GCancellable *cancel, gpointer data)
{
    GTask *task = data;
    Probe *probe = g_task_get_source_object(task);
    probe->cancelled = TRUE;
    g_task_return_error_if_cancelled(task);
    g_object_unref(task);
}

static void begin(PolkitAgentListener *listener, const char *action, const char *message,
                  const char *icon, PolkitDetails *details, const char *cookie,
                  GList *identities, GCancellable *cancel, GAsyncReadyCallback callback,
                  gpointer data)
{
    Probe *probe = (Probe *)listener;
    g_assert_cmpstr(action, ==, ACTION);
    g_assert_nonnull(identities);
    g_assert_null(identities->next);
    g_assert_true(POLKIT_IS_UNIX_USER(identities->data));
    g_assert_nonnull(cookie);
    /* Validate the offered identity boundary without initiating PAM. */
    PolkitAgentSession *session = polkit_agent_session_new(identities->data, cookie);
    g_assert_nonnull(session);
    g_object_unref(session);
    ++probe->started;
    GTask *task = g_task_new(listener, cancel, callback, data);
    if (probe->cancel_check) {
        g_cancellable_connect(cancel, G_CALLBACK(dismiss), task, NULL);
        g_cancellable_cancel(probe->cancel_check);
    } else {
        g_task_return_new_error(task, POLKIT_ERROR, POLKIT_ERROR_CANCELLED, "Dismissed");
        g_object_unref(task);
    }
}

static gboolean finish(PolkitAgentListener *listener, GAsyncResult *result, GError **error)
{
    ++((Probe *)listener)->finished;
    return g_task_propagate_boolean(G_TASK(result), error);
}

static void probe_class_init(ProbeClass *klass)
{
    klass->initiate_authentication = begin;
    klass->initiate_authentication_finish = finish;
}

static void probe_init(Probe *probe) {}

static void reply(GObject *bus, GAsyncResult *res, gpointer data)
{
    GError *error = NULL;
    *(GVariant **)data = g_dbus_connection_call_finish(G_DBUS_CONNECTION(bus), res, &error);
    g_assert_no_error(error);
}

static void check(GDBusConnection *bus, const char *service, Probe *probe,
                  const char *method, gboolean expect_prompt)
{
    int before = probe->started;
    GVariant *response = NULL;
    g_dbus_connection_call(bus, service, OBJECT, IFACE, method, NULL, G_VARIANT_TYPE("(bb)"),
                           G_DBUS_CALL_FLAGS_NONE, 5000, NULL, reply, &response);
    while (!response)
        g_main_context_iteration(NULL, TRUE);
    gboolean challenge, dismissed;
    g_variant_get(response, "(bb)", &challenge, &dismissed);
    g_variant_unref(response);
    g_print("Check %s: prompts=%d challenge=%d dismissed=%d\n",
            method, probe->started - before, challenge, dismissed);
    g_assert_cmpint(probe->started - before, ==, expect_prompt);
    g_assert_cmpint(probe->started, ==, probe->finished);
    g_assert_cmpint(challenge, ==, !expect_prompt);
    g_assert_cmpint(dismissed, ==, expect_prompt);
}

static void peer_reply(GObject *child, GAsyncResult *res, gpointer data)
{
    GError *error = NULL;
    char *output = NULL;
    g_subprocess_communicate_utf8_finish(G_SUBPROCESS(child), res, &output, NULL, &error);
    g_assert_no_error(error);
    g_assert_true(g_subprocess_get_successful(G_SUBPROCESS(child)));
    g_assert_cmpstr(g_strstrip(output), ==, "(true, false)");
    g_free(output);
    *(gboolean *)data = TRUE;
}

static void check_peer(const char *service, Probe *probe)
{
    int before = probe->started;
    GError *error = NULL;
    GSubprocess *child = g_subprocess_new(G_SUBPROCESS_FLAGS_STDOUT_PIPE, &error,
        "gdbus", "call", "--system", "--dest", service, "--object-path", OBJECT,
        "--method", IFACE ".Bus", NULL);
    g_assert_no_error(error);
    gboolean done = FALSE;
    g_subprocess_communicate_utf8_async(child, NULL, NULL, peer_reply, &done);
    while (!done)
        g_main_context_iteration(NULL, TRUE);
    g_object_unref(child);
    g_assert_cmpint(probe->started, ==, before);
    g_print("Another process with the same UID did not reach our listener\n");
}

static void cancelled(GObject *authority, GAsyncResult *res, gpointer data)
{
    GError *error = NULL;
    PolkitAuthorizationResult *result = polkit_authority_check_authorization_finish(
        POLKIT_AUTHORITY(authority), res, &error);
    g_assert_null(result);
    g_assert_error(error, G_IO_ERROR, G_IO_ERROR_CANCELLED);
    g_error_free(error);
    *(gboolean *)data = TRUE;
}

int main(void)
{
    if (getuid() == 0 || g_strcmp0(g_getenv("DBUS_SYSTEM_BUS_ADDRESS"),
                                   "unix:path=/run/auth-test-bus") != 0)
        return 2;
    int ready[2];
    g_assert_cmpint(pipe(ready), ==, 0);
    pid_t child = fork();
    g_assert_cmpint(child, >=, 0);
    if (!child) {
        close(ready[0]);
        serve(ready[1]);
        return 1;
    }
    close(ready[1]);
    char service[256] = {0};
    g_assert_cmpint(read(ready[0], service, sizeof service - 1), >, 0);
    close(ready[0]);
    g_assert_true(g_dbus_is_unique_name(service));

    GError *error = NULL;
    GDBusConnection *bus = g_bus_get_sync(G_BUS_TYPE_SYSTEM, NULL, &error);
    g_assert_no_error(error);
    PolkitAuthority *authority = polkit_authority_get_sync(NULL, &error);
    g_assert_no_error(error);
    PolkitSubject *name = polkit_system_bus_name_new(g_dbus_connection_get_unique_name(bus));
    PolkitSubject *process = polkit_unix_process_new_for_owner(getpid(), 0, getuid());
    g_assert_cmpuint(polkit_unix_process_get_start_time(POLKIT_UNIX_PROCESS(process)), >, 0);
    Probe *probe = g_object_new(probe_get_type(), NULL);

    check(bus, service, probe, "Process", FALSE);
    check(bus, service, probe, "Bus", FALSE);

    gpointer handle = polkit_agent_listener_register(POLKIT_AGENT_LISTENER(probe),
        POLKIT_AGENT_REGISTER_FLAGS_NONE, process, OBJECT "/Agent", NULL, &error);
    g_assert_no_error(error);
    g_assert_nonnull(handle);
    g_assert_false(polkit_authority_register_authentication_agent_sync(
        authority, process, "C", OBJECT "/Duplicate", NULL, &error));
    g_assert_error(error, POLKIT_ERROR, POLKIT_ERROR_FAILED);
    g_clear_error(&error);
    g_print("Second registration rejected\n");
    PolkitAuthorizationResult *inactive = polkit_authority_check_authorization_sync(
        authority, name, ACTIVE_ONLY, NULL, INTERACT, NULL, &error);
    g_assert_no_error(error);
    g_assert_false(polkit_authorization_result_get_is_authorized(inactive));
    g_assert_false(polkit_authorization_result_get_is_challenge(inactive));
    g_assert_false(polkit_authorization_result_get_dismissed(inactive));
    g_object_unref(inactive);
    g_print("Active-only action denied without a login session\n");
    check_peer(service, probe);
    check(bus, service, probe, "Process", TRUE);
    check(bus, service, probe, "Bus", TRUE);

    gboolean done = FALSE;
    probe->cancel_check = g_cancellable_new();
    polkit_authority_check_authorization(authority, process, ACTION, NULL, INTERACT,
        probe->cancel_check, cancelled, &done);
    while (!done || !probe->cancelled || probe->finished != probe->started)
        g_main_context_iteration(NULL, TRUE);
    g_clear_object(&probe->cancel_check);
    g_print("Check cancellation reached the listener\n");
    check(bus, service, probe, "Bus", TRUE);
    polkit_agent_listener_unregister(handle);
    check(bus, service, probe, "Process", FALSE);
    check(bus, service, probe, "Bus", FALSE);

    handle = polkit_agent_listener_register(POLKIT_AGENT_LISTENER(probe),
        POLKIT_AGENT_REGISTER_FLAGS_NONE, name, OBJECT "/BusAgent", NULL, &error);
    if (handle) {
        check(bus, service, probe, "Bus", TRUE);
        polkit_agent_listener_unregister(handle);
    } else {
        g_assert_error(error, POLKIT_ERROR, POLKIT_ERROR_FAILED);
        g_print("Bus-name registration rejected\n");
        g_clear_error(&error);
    }
    g_object_unref(probe);
    g_object_unref(process);
    g_object_unref(name);
    g_object_unref(authority);
    g_object_unref(bus);
    return 0;
}
