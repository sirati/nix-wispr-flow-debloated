// Event-driven idle timer interposer for macOS Wispr Flow Companion.
//
// Companion runs three polling DispatchSourceTimers continuously while idle:
//   - com.wispr-flow.ipcClient.messageQueue        (10 ms, 100 wakeups/s)
//   - com.wispr-flow.keyboardService.keyEventQueue (10 ms, 100 wakeups/s)
//   - com.wispr-flow.dockObserver.detectDockChangeQueue (500 ms, 2 wakeups/s)
//
// Both 10 ms queues do nothing when empty, burning ~2% of a core continuously.
// This dylib interposes Swift's DispatchSource timer creation/resume/cancel
// plus CGEventTapCreate and IOHIDManagerRegisterInputValueCallback, and
// observes NSFileHandleDataAvailableNotification:
//   - messageQueue and keyEventQueue timers arm immediately on stdin/input
//     activity (0-1 ms start, 10 ms repeat) and disarm to DISPATCH_TIME_FOREVER
//     after 500 ms of inactivity.
//   - detectDockChangeQueue polls every 30 s (5 s leeway) and refreshes within
//     200 ms on display configuration changes.
//
// Set WISPR_COMPANION_NO_IDLE_FIX=1 to bypass all interposing.

#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <IOKit/hid/IOHIDManager.h>
#include <dispatch/dispatch.h>
#include <dlfcn.h>
#include <os/lock.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define DYLD_INTERPOSE(_replacement, _replacee) \
    __attribute__((used)) static struct { \
        const void *replacement; \
        const void *replacee; \
    } _interpose_##_replacee \
        __attribute__((section("__DATA,__interpose,interposing"))) = { \
            (const void *)(unsigned long)&_replacement, \
            (const void *)(unsigned long)&_replacee, \
        };

// Swift libswiftDispatch symbols interposed via companion-idle-trampoline.S.
extern void wispr_real_makeTimerSource(void)
    __asm__("_$sSo18OS_dispatch_sourceC8DispatchE15makeTimerSource5flags5queueSo0a1_b1_C6_timer_pAbCE0F5FlagsV_So0a1_b1_I0CSgtFZ");
extern void wispr_real_sourceResume(void)
    __asm__("_$sSo18OS_dispatch_sourceP8DispatchE6resumeyyF");
extern void wispr_real_sourceCancel(void)
    __asm__("_$sSo18OS_dispatch_sourceP8DispatchE6cancelyyF");

extern void wispr_interpose_makeTimerSource(void);
extern void wispr_interpose_resume(void);
extern void wispr_interpose_cancel(void);

static const char *const kQueueMsg = "com.wispr-flow.ipcClient.messageQueue";
static const char *const kQueueKey = "com.wispr-flow.keyboardService.keyEventQueue";
static const char *const kQueueDock = "com.wispr-flow.dockObserver.detectDockChangeQueue";

static const uint64_t kStartupGraceNs = 1500ULL * NSEC_PER_MSEC;
static const uint64_t kIdleWindowNs = 500ULL * NSEC_PER_MSEC;
static const uint64_t kActiveRepeatNs = 10ULL * NSEC_PER_MSEC;
static const uint64_t kActiveLeewayNs = 1ULL * NSEC_PER_MSEC;
static const uint64_t kDockInitialDelayNs = 200ULL * NSEC_PER_MSEC;
static const uint64_t kDockIntervalNs = 30ULL * NSEC_PER_SEC;
static const uint64_t kDockLeewayNs = 5ULL * NSEC_PER_SEC;

static bool g_disabled = false;

static dispatch_queue_t ctrl_queue(void) {
    static dispatch_once_t once;
    static dispatch_queue_t q;
    dispatch_once(&once, ^{
        q = dispatch_queue_create("com.wispr-flow.idle-interposer.ctrl", DISPATCH_QUEUE_SERIAL);
    });
    return q;
}

static uint64_t now_ns(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

typedef struct {
    os_unfair_lock lock;
    dispatch_source_t timer;
    dispatch_source_t disarm_timer;
    _Atomic bool armed;
    _Atomic uint64_t last_event_ns;
    uint64_t start_delay_ns;
} wispr_idle_slot_t;

static wispr_idle_slot_t g_msg_slot = {
    .lock = OS_UNFAIR_LOCK_INIT,
    .start_delay_ns = 1ULL * NSEC_PER_MSEC,
};

static wispr_idle_slot_t g_key_slot = {
    .lock = OS_UNFAIR_LOCK_INIT,
    .start_delay_ns = 0,
};

typedef struct {
    os_unfair_lock lock;
    dispatch_source_t timer;
} wispr_dock_slot_t;

static wispr_dock_slot_t g_dock_slot = {
    .lock = OS_UNFAIR_LOCK_INIT,
};

static void disarm_check(wispr_idle_slot_t *s);

static void schedule_disarm_locked(wispr_idle_slot_t *s, uint64_t delay_ns) {
    if (!s->disarm_timer) {
        s->disarm_timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, ctrl_queue());
        dispatch_source_set_event_handler(s->disarm_timer, ^{
            disarm_check(s);
        });
        dispatch_resume(s->disarm_timer);
    }
    dispatch_source_set_timer(
        s->disarm_timer,
        dispatch_time(DISPATCH_TIME_NOW, (int64_t)delay_ns),
        DISPATCH_TIME_FOREVER,
        50ULL * NSEC_PER_MSEC);
}

static void disarm_check(wispr_idle_slot_t *s) {
    os_unfair_lock_lock(&s->lock);
    if (!s->timer || !atomic_load_explicit(&s->armed, memory_order_relaxed)) {
        os_unfair_lock_unlock(&s->lock);
        return;
    }
    uint64_t now = now_ns();
    uint64_t last = atomic_load_explicit(&s->last_event_ns, memory_order_seq_cst);
    if (now < last || (now - last) < kIdleWindowNs) {
        uint64_t rem = (now < last) ? kIdleWindowNs : (kIdleWindowNs - (now - last));
        if (rem < 20ULL * NSEC_PER_MSEC) {
            rem = 20ULL * NSEC_PER_MSEC;
        }
        schedule_disarm_locked(s, rem);
        os_unfair_lock_unlock(&s->lock);
        return;
    }
    // Dekker handoff with wake_slot: publish armed=false, then re-read
    // last_event_ns. A concurrent producer either wrote last_event_ns before
    // our re-read (we stay armed) or observes armed=false and waits on s->lock.
    atomic_store_explicit(&s->armed, false, memory_order_seq_cst);
    uint64_t last2 = atomic_load_explicit(&s->last_event_ns, memory_order_seq_cst);
    if (last2 != last) {
        atomic_store_explicit(&s->armed, true, memory_order_seq_cst);
        schedule_disarm_locked(s, kIdleWindowNs);
        os_unfair_lock_unlock(&s->lock);
        return;
    }
    dispatch_source_set_timer(s->timer, DISPATCH_TIME_FOREVER, DISPATCH_TIME_FOREVER, 0);
    os_unfair_lock_unlock(&s->lock);
}

static void wake_slot(wispr_idle_slot_t *s) {
    if (g_disabled) {
        return;
    }
    atomic_store_explicit(&s->last_event_ns, now_ns(), memory_order_seq_cst);
    if (atomic_load_explicit(&s->armed, memory_order_seq_cst)) {
        return;
    }
    os_unfair_lock_lock(&s->lock);
    if (s->timer && !atomic_load_explicit(&s->armed, memory_order_relaxed)) {
        dispatch_time_t start = s->start_delay_ns
            ? dispatch_time(DISPATCH_TIME_NOW, (int64_t)s->start_delay_ns)
            : DISPATCH_TIME_NOW;
        dispatch_source_set_timer(s->timer, start, kActiveRepeatNs, kActiveLeewayNs);
        atomic_store_explicit(&s->armed, true, memory_order_seq_cst);
        schedule_disarm_locked(s, kIdleWindowNs);
    }
    os_unfair_lock_unlock(&s->lock);
}

static void attach_idle_slot(wispr_idle_slot_t *s, dispatch_source_t source) {
    dispatch_source_t old = NULL;
    os_unfair_lock_lock(&s->lock);
    if (s->timer != source) {
        old = s->timer;
        dispatch_retain(source);
        s->timer = source;
    }
    atomic_store_explicit(&s->last_event_ns, now_ns(), memory_order_seq_cst);
    atomic_store_explicit(&s->armed, true, memory_order_seq_cst);
    schedule_disarm_locked(s, kStartupGraceNs);
    os_unfair_lock_unlock(&s->lock);
    if (old) {
        dispatch_release(old);
    }
}

static void detach_idle_slot(wispr_idle_slot_t *s, void *source) {
    dispatch_source_t old = NULL;
    os_unfair_lock_lock(&s->lock);
    if (s->timer == (dispatch_source_t)source) {
        old = s->timer;
        s->timer = NULL;
        atomic_store_explicit(&s->armed, false, memory_order_seq_cst);
        if (s->disarm_timer) {
            dispatch_source_set_timer(s->disarm_timer, DISPATCH_TIME_FOREVER, DISPATCH_TIME_FOREVER, 0);
        }
    }
    os_unfair_lock_unlock(&s->lock);
    if (old) {
        dispatch_release(old);
    }
}

static void attach_dock_slot(dispatch_source_t source) {
    dispatch_source_t old = NULL;
    os_unfair_lock_lock(&g_dock_slot.lock);
    if (g_dock_slot.timer != source) {
        old = g_dock_slot.timer;
        dispatch_retain(source);
        g_dock_slot.timer = source;
    }
    dispatch_source_set_timer(
        source,
        dispatch_time(DISPATCH_TIME_NOW, (int64_t)kDockInitialDelayNs),
        kDockIntervalNs,
        kDockLeewayNs);
    os_unfair_lock_unlock(&g_dock_slot.lock);
    if (old) {
        dispatch_release(old);
    }
}

static void kick_dock_slot(void) {
    if (g_disabled) {
        return;
    }
    os_unfair_lock_lock(&g_dock_slot.lock);
    if (g_dock_slot.timer) {
        dispatch_source_set_timer(
            g_dock_slot.timer,
            dispatch_time(DISPATCH_TIME_NOW, (int64_t)kDockInitialDelayNs),
            kDockIntervalNs,
            kDockLeewayNs);
    }
    os_unfair_lock_unlock(&g_dock_slot.lock);
}

static void detach_dock_slot(void *source) {
    dispatch_source_t old = NULL;
    os_unfair_lock_lock(&g_dock_slot.lock);
    if (g_dock_slot.timer == (dispatch_source_t)source) {
        old = g_dock_slot.timer;
        g_dock_slot.timer = NULL;
    }
    os_unfair_lock_unlock(&g_dock_slot.lock);
    if (old) {
        dispatch_release(old);
    }
}

typedef enum {
    TIMER_KIND_NONE = 0,
    TIMER_KIND_MSG = 1,
    TIMER_KIND_KEY = 2,
    TIMER_KIND_DOCK = 3,
} wispr_timer_kind_t;

#define MAX_PENDING_TIMERS 16
typedef struct {
    void *source;
    wispr_timer_kind_t kind;
} wispr_pending_t;

static os_unfair_lock g_pending_lock = OS_UNFAIR_LOCK_INIT;
static wispr_pending_t g_pending[MAX_PENDING_TIMERS];
static unsigned g_pending_next = 0;

void wispr_on_make_timer_source(void *source, void *queue) {
    if (g_disabled || !source || !queue) {
        return;
    }
    const char *label = dispatch_queue_get_label((dispatch_queue_t)queue);
    if (!label) {
        return;
    }
    wispr_timer_kind_t kind = TIMER_KIND_NONE;
    if (strcmp(label, kQueueMsg) == 0) {
        kind = TIMER_KIND_MSG;
    } else if (strcmp(label, kQueueKey) == 0) {
        kind = TIMER_KIND_KEY;
    } else if (strcmp(label, kQueueDock) == 0) {
        kind = TIMER_KIND_DOCK;
    } else {
        return;
    }
    os_unfair_lock_lock(&g_pending_lock);
    for (int i = 0; i < MAX_PENDING_TIMERS; i++) {
        if (g_pending[i].source == source) {
            g_pending[i].kind = kind;
            os_unfair_lock_unlock(&g_pending_lock);
            return;
        }
    }
    unsigned idx = g_pending_next++ % MAX_PENDING_TIMERS;
    g_pending[idx].source = source;
    g_pending[idx].kind = kind;
    os_unfair_lock_unlock(&g_pending_lock);
}

void wispr_on_source_resume(void *source) {
    if (g_disabled || !source) {
        return;
    }
    wispr_timer_kind_t kind = TIMER_KIND_NONE;
    os_unfair_lock_lock(&g_pending_lock);
    for (int i = 0; i < MAX_PENDING_TIMERS; i++) {
        if (g_pending[i].source == source) {
            kind = g_pending[i].kind;
            g_pending[i].source = NULL;
            g_pending[i].kind = TIMER_KIND_NONE;
            break;
        }
    }
    os_unfair_lock_unlock(&g_pending_lock);
    switch (kind) {
        case TIMER_KIND_MSG:
            attach_idle_slot(&g_msg_slot, (dispatch_source_t)source);
            break;
        case TIMER_KIND_KEY:
            attach_idle_slot(&g_key_slot, (dispatch_source_t)source);
            break;
        case TIMER_KIND_DOCK:
            attach_dock_slot((dispatch_source_t)source);
            break;
        case TIMER_KIND_NONE:
            break;
    }
}

void wispr_on_source_cancel(void *source) {
    if (!source) {
        return;
    }
    os_unfair_lock_lock(&g_pending_lock);
    for (int i = 0; i < MAX_PENDING_TIMERS; i++) {
        if (g_pending[i].source == source) {
            g_pending[i].source = NULL;
            g_pending[i].kind = TIMER_KIND_NONE;
        }
    }
    os_unfair_lock_unlock(&g_pending_lock);
    detach_idle_slot(&g_msg_slot, source);
    detach_idle_slot(&g_key_slot, source);
    detach_dock_slot(source);
}

typedef struct {
    CGEventTapCallBack cb;
    void *user_info;
} wispr_tap_ctx_t;

static CGEventRef wispr_tap_trampoline(
    CGEventTapProxy proxy,
    CGEventType type,
    CGEventRef event,
    void *user_info)
{
    wispr_tap_ctx_t *ctx = (wispr_tap_ctx_t *)user_info;
    CGEventRef ret = ctx->cb(proxy, type, event, ctx->user_info);
    wake_slot(&g_key_slot);
    return ret;
}

static CFMachPortRef wispr_CGEventTapCreate(
    CGEventTapLocation tap,
    CGEventTapPlacement place,
    CGEventTapOptions options,
    CGEventMask events_of_interest,
    CGEventTapCallBack callback,
    void *user_info)
{
    if (g_disabled || callback == NULL) {
        return CGEventTapCreate(tap, place, options, events_of_interest, callback, user_info);
    }
    wispr_tap_ctx_t *ctx = malloc(sizeof(*ctx));
    if (!ctx) {
        return CGEventTapCreate(tap, place, options, events_of_interest, callback, user_info);
    }
    ctx->cb = callback;
    ctx->user_info = user_info;
    CFMachPortRef port = CGEventTapCreate(
        tap, place, options, events_of_interest, wispr_tap_trampoline, ctx);
    if (!port) {
        free(ctx);
    }
    return port;
}

typedef struct {
    IOHIDManagerRef manager;
    IOHIDValueCallback cb;
    void *context;
} wispr_hid_slot_t;

#define MAX_HID_SLOTS 32
static os_unfair_lock g_hid_lock = OS_UNFAIR_LOCK_INIT;
static wispr_hid_slot_t g_hid_slots[MAX_HID_SLOTS];

static void wispr_hid_trampoline(
    void *context,
    IOReturn result,
    void *sender,
    IOHIDValueRef value)
{
    wispr_hid_slot_t *slot = (wispr_hid_slot_t *)context;
    os_unfair_lock_lock(&g_hid_lock);
    IOHIDValueCallback cb = slot->cb;
    void *orig_ctx = slot->context;
    os_unfair_lock_unlock(&g_hid_lock);
    if (cb) {
        cb(orig_ctx, result, sender, value);
    }
    wake_slot(&g_key_slot);
}

static void wispr_IOHIDManagerRegisterInputValueCallback(
    IOHIDManagerRef manager,
    IOHIDValueCallback callback,
    void *context)
{
    if (g_disabled || callback == NULL) {
        os_unfair_lock_lock(&g_hid_lock);
        for (int i = 0; i < MAX_HID_SLOTS; i++) {
            if (g_hid_slots[i].manager == manager) {
                g_hid_slots[i].cb = NULL;
                g_hid_slots[i].context = NULL;
            }
        }
        os_unfair_lock_unlock(&g_hid_lock);
        IOHIDManagerRegisterInputValueCallback(manager, callback, context);
        return;
    }
    os_unfair_lock_lock(&g_hid_lock);
    wispr_hid_slot_t *slot = NULL;
    for (int i = 0; i < MAX_HID_SLOTS; i++) {
        if (g_hid_slots[i].manager == manager) {
            slot = &g_hid_slots[i];
            break;
        }
    }
    if (!slot) {
        for (int i = 0; i < MAX_HID_SLOTS; i++) {
            if (g_hid_slots[i].manager == NULL) {
                slot = &g_hid_slots[i];
                slot->manager = manager;
                break;
            }
        }
    }
    if (slot) {
        slot->cb = callback;
        slot->context = context;
    }
    os_unfair_lock_unlock(&g_hid_lock);
    if (slot) {
        IOHIDManagerRegisterInputValueCallback(manager, wispr_hid_trampoline, slot);
    } else {
        IOHIDManagerRegisterInputValueCallback(manager, callback, context);
    }
}

static void strip_self_from_dyld_insert(void) {
    const char *env = getenv("DYLD_INSERT_LIBRARIES");
    if (!env || !*env) {
        return;
    }
    Dl_info info;
    if (!dladdr((const void *)&strip_self_from_dyld_insert, &info) || !info.dli_fname) {
        return;
    }
    size_t self_len = strlen(info.dli_fname);
    size_t env_len = strlen(env);
    char *out = malloc(env_len + 1);
    if (!out) {
        return;
    }
    size_t out_len = 0;
    const char *p = env;
    while (*p) {
        const char *colon = strchr(p, ':');
        size_t seg_len = colon ? (size_t)(colon - p) : strlen(p);
        if (!(seg_len == self_len && memcmp(p, info.dli_fname, self_len) == 0)) {
            if (out_len > 0) {
                out[out_len++] = ':';
            }
            memcpy(out + out_len, p, seg_len);
            out_len += seg_len;
        }
        if (!colon) {
            break;
        }
        p = colon + 1;
    }
    out[out_len] = '\0';
    if (out_len == 0) {
        unsetenv("DYLD_INSERT_LIBRARIES");
    } else {
        setenv("DYLD_INSERT_LIBRARIES", out, 1);
    }
    free(out);
}

__attribute__((constructor))
static void wispr_companion_idle_init(void) {
    strip_self_from_dyld_insert();
    const char *no_fix = getenv("WISPR_COMPANION_NO_IDLE_FIX");
    if (no_fix && strcmp(no_fix, "1") == 0) {
        g_disabled = true;
        return;
    }
    NSNotificationCenter *nc = [NSNotificationCenter defaultCenter];
    [nc addObserverForName:NSFileHandleDataAvailableNotification
                    object:nil
                     queue:nil
                usingBlock:^(NSNotification *note) {
                    (void)note;
                    wake_slot(&g_msg_slot);
                }];
    [nc addObserverForName:@"NSApplicationDidChangeScreenParametersNotification"
                    object:nil
                     queue:nil
                usingBlock:^(NSNotification *note) {
                    (void)note;
                    kick_dock_slot();
                }];
}

DYLD_INTERPOSE(wispr_interpose_makeTimerSource, wispr_real_makeTimerSource)
DYLD_INTERPOSE(wispr_interpose_resume, wispr_real_sourceResume)
DYLD_INTERPOSE(wispr_interpose_cancel, wispr_real_sourceCancel)
DYLD_INTERPOSE(wispr_CGEventTapCreate, CGEventTapCreate)
DYLD_INTERPOSE(wispr_IOHIDManagerRegisterInputValueCallback, IOHIDManagerRegisterInputValueCallback)
