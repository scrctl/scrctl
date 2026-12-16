/* Process-local Linux viewer. spice-gtk owns the primary surface, dirty
 * rectangles, scan code translation, pointer grabs and guest cursor. */
#include <spice-client-gtk.h>
#include <spice/vd_agent.h>

typedef struct {
    GtkWidget *window;
    SpiceDisplay *display;
    SpiceGtkSession *gtk_session;
    gint channel;
    gint monitor;
    gboolean view_only;
    gboolean clipboard;
    gboolean resize;
    gboolean file_drop;
    gboolean can_drop;
    gboolean can_resize;
    gboolean can_clipboard;
    gboolean single_monitor;
    gboolean extra_channel;
    guint width;
    guint height;
    gboolean shown;
    gboolean done;
    gint status;
    guint timeout;
} Viewer;

static void finish(Viewer *v, int status)
{
    if (v->done)
        return;
    v->done = TRUE;
    v->status = status;
    if (gtk_main_level() > 0)
        gtk_main_quit();
}

static gboolean close_window(GtkWidget *widget, GdkEvent *event, Viewer *v)
{
    (void)widget;
    (void)event;
    finish(v, 0);
    return TRUE;
}

static gboolean timed_out(gpointer data)
{
    Viewer *v = data;
    v->timeout = 0;
    g_printerr("scrctl: SPICE display channel %d did not become ready\n", v->channel);
    finish(v, 1);
    return G_SOURCE_REMOVE;
}

static void ready_changed(SpiceDisplay *display, GParamSpec *spec, Viewer *v)
{
    (void)spec;
    gboolean ready = FALSE;
    g_object_get(display, "ready", &ready, NULL);
    if (!ready || v->shown || v->done)
        return;
    v->shown = TRUE;
    g_source_remove(v->timeout);
    v->timeout = 0;
    gtk_widget_show_all(v->window);
    gtk_widget_grab_focus(GTK_WIDGET(display));
}

static void update_options(Viewer *v)
{
    gboolean clipboard = v->clipboard && v->can_clipboard;
    gboolean resize = v->resize && v->can_resize && v->single_monitor && !v->extra_channel;
    g_object_set(v->gtk_session, "auto-clipboard", clipboard, NULL);
    if (v->display) {
        GtkWidget *widget = GTK_WIDGET(v->display);
        if (v->file_drop && v->can_drop) {
            GtkTargetEntry target = { "text/uri-list", 0, 0 };
            gtk_drag_dest_set(widget, GTK_DEST_DEFAULT_ALL, &target, 1, GDK_ACTION_COPY);
        } else {
            gtk_drag_dest_unset(widget);
        }
        gboolean active;
        g_object_get(v->display, "resize-guest", &active, NULL);
        if (resize != active)
            g_object_set(v->display, "resize-guest", resize, NULL);
    }

    // Report geometry from the display channel only. A guest can advertise a
    // preferred mode without actually switching to it.
    GString *title = g_string_new("Scrctl — SPICE");
    if (v->width && v->height)
        g_string_append_printf(title, " — %u × %u", v->width, v->height);
    if (v->view_only)
        g_string_append(title, " (view only)");
    if (v->file_drop && v->can_drop)
        g_string_append(title, " (file drop enabled)");
    if ((v->file_drop && !v->can_drop) || (v->clipboard && !clipboard) || (v->resize && !v->can_resize))
        g_string_append(title, " (waiting for guest capabilities)");
    if (v->resize && v->width && (!v->single_monitor || v->extra_channel))
        g_string_append(title, " (resize requires a single primary monitor)");
    gtk_window_set_title(GTK_WINDOW(v->window), title->str);
    g_string_free(title, TRUE);
}

static void monitors_changed(SpiceDisplayChannel *channel, GParamSpec *spec, Viewer *v)
{
    (void)spec;
    GArray *heads = NULL;
    g_object_get(channel, "monitors", &heads, NULL);
    v->width = v->height = 0;
    v->single_monitor = FALSE;
    if (heads) {
        for (guint i = 0; i < heads->len; ++i) {
            SpiceDisplayMonitorConfig head = g_array_index(heads, SpiceDisplayMonitorConfig, i);
            if (head.id != (guint)v->monitor)
                continue;
            v->width = head.width;
            v->height = head.height;
            v->single_monitor = heads->len == 1 && head.id == 0 && v->channel == 0 &&
                                head.width && head.height;
            break;
        }
        g_array_unref(heads);
    }
    update_options(v);
}

static void update_agent(SpiceMainChannel *main, Viewer *v)
{
    gboolean agent = FALSE;
    g_object_get(main, "agent-connected", &agent, NULL);
    v->can_drop = agent &&
        !spice_main_channel_agent_test_capability(main, VD_AGENT_CAP_FILE_XFER_DISABLED);
    v->can_clipboard = agent &&
        spice_main_channel_agent_test_capability(main, VD_AGENT_CAP_CLIPBOARD_BY_DEMAND);
    v->can_resize = agent &&
        spice_main_channel_agent_test_capability(main, VD_AGENT_CAP_MONITORS_CONFIG);
    update_options(v);
}

static void channel_event(SpiceChannel *channel, SpiceChannelEvent event, Viewer *v)
{
    if (v->done)
        return;
    if (event >= SPICE_CHANNEL_ERROR_CONNECT) {
        g_printerr("scrctl: SPICE %s error (%d)\n", G_OBJECT_TYPE_NAME(channel), event);
        finish(v, 1);
    } else if (event == SPICE_CHANNEL_CLOSED) {
        if (!v->shown)
            g_printerr("scrctl: SPICE closed before the display was ready\n");
        finish(v, v->shown ? 0 : 1);
    }
}

static void channel_new(SpiceSession *session, SpiceChannel *channel, Viewer *v)
{
    gint id;
    g_object_get(channel, "channel-id", &id, NULL);
    if (SPICE_IS_MAIN_CHANNEL(channel)) {
        g_signal_connect(channel, "main-agent-update", G_CALLBACK(update_agent), v);
        update_agent(SPICE_MAIN_CHANNEL(channel), v);
    } else if (SPICE_IS_DISPLAY_CHANNEL(channel)) {
        if (id != v->channel) {
            // Do not send a partial layout after seeing another display channel.
            v->extra_channel = TRUE;
            update_options(v);
            return;
        }
        // Construct after the main handshake so the mouse mode is known.
        // The widget attaches to the session's existing and future channels.
        if (!v->display) {
            v->display = spice_display_new_with_monitor(session, id, v->monitor);
            g_object_set(v->display, "disable-inputs", v->view_only,
                         "resize-guest", FALSE, "grab-keyboard", !v->view_only,
                         "grab-mouse", !v->view_only, "scaling", TRUE,
                         "only-downscale", FALSE, NULL);
            gtk_drag_dest_unset(GTK_WIDGET(v->display));
            gtk_container_add(GTK_CONTAINER(v->window), GTK_WIDGET(v->display));
            g_signal_connect(v->display, "notify::ready", G_CALLBACK(ready_changed), v);
        }
        g_signal_connect(channel, "notify::monitors", G_CALLBACK(monitors_changed), v);
        monitors_changed(SPICE_DISPLAY_CHANNEL(channel), NULL, v);
    } else {
        return;
    }
    g_signal_connect(channel, "channel-event", G_CALLBACK(channel_event), v);
}

// Register before the GTK audio manager. It can automatically connect
// both channel types, so never forward a record channel to that manager.
static void exclude_record(SpiceSession *session, SpiceChannel *channel, gpointer unused)
{
    (void)unused;
    if (SPICE_IS_RECORD_CHANNEL(channel))
        g_signal_stop_emission_by_name(session, "channel-new");
}

int scrctl_spice_view(const char *socket, const char *host, const char *port,
                      const char *ca_file, const char *ticket, int channel, int monitor, int view_only, int clipboard,
                      int resize, int file_drop, int playback)
{
    if (!gtk_init_check(NULL, NULL)) {
        g_printerr("scrctl: SPICE needs a graphical desktop\n");
        return 1;
    }
    SpiceSession *session = spice_session_new();
    if (socket) {
        g_object_set(session, "unix-path", socket, NULL);
    } else {
        const gchar *channels[] = {"all", NULL};
        g_object_set(session, "host", host, "tls-port", port, "ca-file", ca_file,
                     "secure-channels", channels, "verify", SPICE_SESSION_VERIFY_HOSTNAME, NULL);
    }
    if (*ticket)
        g_object_set(session, "password", ticket, NULL);
    g_object_set(session, "read-only", view_only,
                 "enable-audio", playback, "enable-usbredir", FALSE,
                 "enable-smartcard", FALSE, NULL);
    g_signal_connect(session, "channel-new", G_CALLBACK(exclude_record), NULL);
    // Create before connecting so no pre-existing channels can be picked up.
    if (playback && !spice_audio_get(session, NULL)) {
        g_printerr("scrctl: SPICE audio backend unavailable\n");
        g_object_unref(session);
        return 1;
    }
    Viewer v = {
        .window = gtk_window_new(GTK_WINDOW_TOPLEVEL),
        .monitor = monitor,
        .view_only = view_only,
        .gtk_session = spice_gtk_session_get(session),
        .channel = channel,
        .clipboard = clipboard && !view_only,
        .resize = resize && !view_only,
        .file_drop = file_drop && !view_only,
    };
    g_object_set(v.gtk_session, "auto-clipboard", FALSE, "auto-usbredir", FALSE,
                 "sync-modifiers", !view_only, NULL);
    gtk_window_set_title(GTK_WINDOW(v.window), "Scrctl — SPICE");
    gtk_window_set_default_size(GTK_WINDOW(v.window), 960, 600);
    g_signal_connect(v.window, "delete-event", G_CALLBACK(close_window), &v);
    g_signal_connect(session, "channel-new", G_CALLBACK(channel_new), &v);
    v.timeout = g_timeout_add_seconds(15, timed_out, &v);
    if (!spice_session_connect(session)) {
        g_printerr("scrctl: cannot start SPICE session\n");
        finish(&v, 1);
    }
    if (!v.done)
        gtk_main();
    if (v.timeout)
        g_source_remove(v.timeout);
    g_signal_handlers_disconnect_by_data(session, &v);
    GList *channels = spice_session_get_channels(session);
    for (GList *item = channels; item; item = item->next) {
        g_signal_handlers_disconnect_by_data(item->data, &v);
    }
    g_list_free(channels);
    gtk_widget_destroy(v.window);
    spice_session_disconnect(session);
    g_object_unref(session);
    return v.status;
}
