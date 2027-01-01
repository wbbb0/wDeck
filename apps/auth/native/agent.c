#include "agent.h"
#include <unistd.h>

#define ACTION "org.wdeck.system.apply"
#define PATH "/org/wdeck/Auth"

struct Agent {
    PolkitAgentListener parent;
    GMainContext *context;
    Operation operation;
    gpointer registration;
    GCancellable *call;
    gboolean waiting, stopped, unsupported;
    GQueue events;
    GTask *challenge;
    guint returning;
    GSource *cancel;
    GPtrArray *identities;
    char *cookie;
    PolkitAgentSession *session;
    gboolean awaiting_answer;
};
typedef PolkitAgentListenerClass AgentClass;
G_DEFINE_TYPE(Agent, agent, POLKIT_AGENT_TYPE_LISTENER)

static Event *push(Agent *agent, guint32 kind, guint32 value, const char *text)
{
    if (agent->events.length == 8 || (text && strnlen(text, 1025) > 1024)) {
        agent->unsupported = TRUE;
        return NULL;
    }
    Event *event = g_new0(Event, 1);
    event->kind = kind;
    event->value = value;
    if (text)
        g_strlcpy(event->text, text, sizeof event->text);
    g_queue_push_tail(&agent->events, event);
    return event;
}

static gboolean matches(const char *hex, const guint8 *expected, gsize size)
{
    static const char digits[] = "0123456789abcdef";
    for (gsize i = 0; i < size; ++i)
        if (hex[2*i] != digits[expected[i] >> 4] || hex[2*i+1] != digits[expected[i] & 15])
            return FALSE;
    return TRUE;
}

/* polkit expands the action message but does not forward custom detail keys. */
static gboolean bound(Operation *op, PolkitDetails *details, const char *message)
{
    char caller[16], subject[16];
    g_snprintf(caller, sizeof caller, "%u", op->owner_pid);
    g_snprintf(subject, sizeof subject, "%u", (guint)getpid());
    if (!message || !details ||
        g_strcmp0(caller, polkit_details_lookup(details, "polkit.caller-pid")) ||
        g_strcmp0(subject, polkit_details_lookup(details, "polkit.subject-pid")))
        return FALSE;
    gsize length = strnlen(message, 1025);
    if (length < 99 || length > 1024)
        return FALSE;
    const char *suffix = message + length - 99;
    return suffix[0] == '[' && suffix[33] == '/' && suffix[98] == ']' &&
        matches(suffix + 1, op->id, 16) && matches(suffix + 34, op->target, 32);
}

static void retire(Agent *agent, gboolean dismiss)
{
    if (!agent->challenge)
        return;
    GTask *task = g_steal_pointer(&agent->challenge);
    agent->awaiting_answer = FALSE;
    g_source_destroy(agent->cancel);
    g_clear_pointer(&agent->cancel, g_source_unref);
    if (agent->session) {
        g_signal_handlers_disconnect_by_data(agent->session, agent);
        if (dismiss)
            polkit_agent_session_cancel(agent->session);
        g_clear_object(&agent->session);
    }
    g_clear_pointer(&agent->identities, g_ptr_array_unref);
    g_clear_pointer(&agent->cookie, g_free);
    ++agent->returning;
    if (dismiss)
        g_task_return_new_error(task, POLKIT_ERROR, POLKIT_ERROR_CANCELLED, "Dismissed");
    else
        g_task_return_boolean(task, TRUE);
    g_object_unref(task);
    push(agent, CLOSED, 0, NULL);
}

static gboolean cancelled(GCancellable *cancel, gpointer data)
{
    retire(data, TRUE);
    return G_SOURCE_REMOVE;
}

static void begin(PolkitAgentListener *listener, const char *action, const char *message,
                  const char *icon, PolkitDetails *details, const char *cookie,
                  GList *identities, GCancellable *cancel, GAsyncReadyCallback callback,
                  gpointer data)
{
    Agent *agent = (Agent *)listener;
    GTask *task = g_task_new(listener, cancel, callback, data);
    guint n = 0;
    if (!agent->waiting || agent->stopped || agent->challenge || !cancel ||
        g_cancellable_is_cancelled(cancel) || !cookie || !*cookie ||
        !g_str_equal(action, ACTION))
        goto reject;
    if (!identities || !bound(&agent->operation, details, message)) {
        agent->unsupported = TRUE;
        goto reject;
    }
    for (GList *it = identities; it; it = it->next)
        if (++n > 16 || !POLKIT_IS_UNIX_USER(it->data)) {
            agent->unsupported = TRUE;
            goto reject;
        }
    Event *event = push(agent, OFFER, n, NULL);
    if (!event)
        goto reject;
    agent->identities = g_ptr_array_new_with_free_func(g_object_unref);
    for (GList *it = identities; it; it = it->next) {
        event->ids[agent->identities->len] = polkit_unix_user_get_uid(it->data);
        g_ptr_array_add(agent->identities, g_object_ref(it->data));
    }
    agent->challenge = task;
    agent->cookie = g_strdup(cookie);
    agent->cancel = g_cancellable_source_new(cancel);
    g_source_set_callback(agent->cancel, G_SOURCE_FUNC(cancelled), agent, NULL);
    g_source_attach(agent->cancel, agent->context);
    return;
reject:
    ++agent->returning;
    g_task_return_new_error(task, POLKIT_ERROR, POLKIT_ERROR_CANCELLED, "Not active");
    g_object_unref(task);
}

static gboolean finish(PolkitAgentListener *listener, GAsyncResult *result, GError **error)
{
    --((Agent *)listener)->returning;
    return g_task_propagate_boolean(G_TASK(result), error);
}

static void agent_class_init(AgentClass *klass)
{
    klass->initiate_authentication = begin;
    klass->initiate_authentication_finish = finish;
}
static void agent_init(Agent *agent) {}

static void prompt(PolkitAgentSession *session, const char *text, gboolean echo, Agent *agent)
{
    if (agent->awaiting_answer || !text || !*text)
        agent->unsupported = TRUE;
    else {
        agent->awaiting_answer = TRUE;
        push(agent, PROMPT, echo, text);
    }
}

static void info(PolkitAgentSession *session, const char *text, Agent *agent)
{
    push(agent, NOTICE, FALSE, text);
}

static void failure(PolkitAgentSession *session, const char *text, Agent *agent)
{
    push(agent, NOTICE, TRUE, text);
}

static void completed(PolkitAgentSession *session, gboolean authenticated, Agent *agent)
{
    /* Authentication completion is not an operation receipt. */
    retire(agent, FALSE);
}

static gboolean active(Agent *agent)
{
    return agent->waiting && !agent->stopped && agent->challenge &&
        !g_cancellable_is_cancelled(g_task_get_cancellable(agent->challenge));
}

gboolean wd_choose(Agent *agent, guint32 index)
{
    if (!active(agent) || agent->session || index >= agent->identities->len)
        return FALSE;
    agent->session = polkit_agent_session_new(g_ptr_array_index(agent->identities, index),
                                               agent->cookie);
    g_clear_pointer(&agent->cookie, g_free);
    g_signal_connect(agent->session, "request", G_CALLBACK(prompt), agent);
    g_signal_connect(agent->session, "show-info", G_CALLBACK(info), agent);
    g_signal_connect(agent->session, "show-error", G_CALLBACK(failure), agent);
    g_signal_connect(agent->session, "completed", G_CALLBACK(completed), agent);
    polkit_agent_session_initiate(agent->session);
    return TRUE;
}

gboolean wd_answer(Agent *agent, const char *text)
{
    if (!active(agent) || !agent->session || !agent->awaiting_answer)
        return FALSE;
    agent->awaiting_answer = FALSE;
    polkit_agent_session_response(agent->session, text);
    return TRUE;
}

static void applied(GObject *bus, GAsyncResult *result, gpointer data)
{
    Agent *agent = data;
    g_autoptr(GVariant) reply = g_dbus_connection_call_finish(G_DBUS_CONNECTION(bus),
                                                              result, NULL);
    agent->waiting = FALSE;
    guint8 state = receipt(&agent->operation, reply);
    push(agent, state ? RECEIPT : LOST, state, NULL);
}

static void stop(Agent *agent)
{
    agent->stopped = TRUE;
    retire(agent, TRUE);
    if (agent->waiting)
        g_cancellable_cancel(agent->call);
    while (agent->waiting || agent->returning)
        g_main_context_iteration(agent->context, TRUE);
}

void wd_free(Agent *agent)
{
    stop(agent);
    if (agent->registration)
        polkit_agent_listener_unregister(agent->registration);
    g_clear_object(&agent->call);
    disconnect_service(&agent->operation);
    g_queue_clear_full(&agent->events, g_free);
    g_main_context_pop_thread_default(agent->context);
    g_main_context_unref(agent->context);
    g_object_unref(agent);
}

Agent *wd_open(const guint8 *id, const guint8 *target)
{
    Agent *agent = g_object_new(agent_get_type(), NULL);
    agent->context = g_main_context_new();
    g_main_context_push_thread_default(agent->context);
    if (connect_service(&agent->operation, id, target)) {
        PolkitSubject *subject = polkit_unix_process_new_for_owner(getpid(), 0, getuid());
        if (polkit_unix_process_get_start_time(POLKIT_UNIX_PROCESS(subject)))
            agent->registration = polkit_agent_listener_register(POLKIT_AGENT_LISTENER(agent),
                POLKIT_AGENT_REGISTER_FLAGS_NONE, subject, PATH, NULL, NULL);
        g_object_unref(subject);
    }
    if (!agent->registration) {
        wd_free(agent);
        return NULL;
    }
    return agent;
}

gboolean wd_next(Agent *agent, Event *event)
{
    if (!agent->call) {
        agent->waiting = TRUE;
        agent->call = g_cancellable_new();
        apply(&agent->operation, agent->call, applied, agent);
    }
    for (int i = 0; i < 8 && g_main_context_iteration(agent->context, FALSE); ++i) {}
    if (agent->unsupported || g_dbus_connection_is_closed(agent->operation.bus)) {
        event->kind = agent->unsupported ? 0 : LOST;
        return TRUE;
    }
    Event *next = g_queue_pop_head(&agent->events);
    if (!next)
        return FALSE;
    *event = *next;
    g_free(next);
    return TRUE;
}

guint8 wd_reconcile(Agent *agent, gboolean cancel)
{
    stop(agent);
    if (cancel && agent->call) {
        guint8 answer = query(&agent->operation, TRUE);
        if (answer)
            return answer;
    }
    return query(&agent->operation, FALSE);
}
