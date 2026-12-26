/* A WebKitGTK 4.1 window whose page reports its DOM events on stdout.
 * WebKitGTK embeds the web process's accessible tree under an AtkSocket:
 * the socket reports ChildCount=1 while GetChildren is empty. */
#include <gtk/gtk.h>
#include <stdio.h>
#include <webkit2/webkit2.h>

static void on_message(WebKitUserContentManager *manager, WebKitJavascriptResult *result,
                       gpointer data) {
  (void)manager;
  (void)data;
  char *text = jsc_value_to_string(webkit_javascript_result_get_js_value(result));
  printf("%s\n", text);
  fflush(stdout);
  g_free(text);
}

static void on_terminated(WebKitWebView *view, WebKitWebProcessTerminationReason reason,
                          gpointer data) {
  (void)view;
  (void)data;
  printf("web-process-terminated reason=%d\n", (int)reason);
  fflush(stdout);
}

int main(int argc, char **argv) {
  gtk_init(&argc, &argv);
  if (argc != 2) {
    fprintf(stderr, "usage: %s <url>\n", argv[0]);
    return 2;
  }
  GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
  gtk_window_set_title(GTK_WINDOW(window), "AAD WebKit Fixture");
  gtk_window_set_default_size(GTK_WINDOW(window), 900, 800);
  WebKitUserContentManager *manager = webkit_user_content_manager_new();
  g_signal_connect(manager, "script-message-received::log", G_CALLBACK(on_message), NULL);
  webkit_user_content_manager_register_script_message_handler(manager, "log");
  GtkWidget *view = webkit_web_view_new_with_user_content_manager(manager);
  g_signal_connect(view, "web-process-terminated", G_CALLBACK(on_terminated), NULL);
  gtk_container_add(GTK_CONTAINER(window), view);
  g_signal_connect(window, "destroy", G_CALLBACK(gtk_main_quit), NULL);
  webkit_web_view_load_uri(WEBKIT_WEB_VIEW(view), argv[1]);
  gtk_widget_show_all(window);
  gtk_main();
  return 0;
}
