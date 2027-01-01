#pragma once
#define POLKIT_AGENT_I_KNOW_API_IS_SUBJECT_TO_CHANGE
#include <polkitagent/polkitagent.h>

typedef struct Agent Agent;
typedef struct {
    guint32 kind, value;
    guint32 ids[16];
    char text[1025];
} Event;

typedef struct {
    guint8 id[16], target[32];
    GDBusConnection *bus;
    char *owner;
    guint32 owner_pid;
} Operation;

enum { OFFER = 1, PROMPT, NOTICE, CLOSED, RECEIPT, LOST };

gboolean connect_service(Operation *op, const guint8 *id, const guint8 *target);
void disconnect_service(Operation *op);
guint8 query(Operation *op, gboolean cancel);
void apply(Operation *op, GCancellable *cancel, GAsyncReadyCallback completed, gpointer data);
guint8 receipt(Operation *op, GVariant *reply);

Agent *wd_open(const guint8 *id, const guint8 *target);
void wd_free(Agent *agent);
gboolean wd_next(Agent *agent, Event *event);
gboolean wd_choose(Agent *agent, guint32 index);
gboolean wd_answer(Agent *agent, const char *text);
guint8 wd_reconcile(Agent *agent, gboolean cancel);
guint8 wd_status(const guint8 *id, const guint8 *target);
